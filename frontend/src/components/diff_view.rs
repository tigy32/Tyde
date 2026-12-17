use std::cell::RefCell;
use std::sync::Arc;

use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::spawn_local;

use crate::code_intel_dom::{
    TimeoutClosureSlot, caret_at_point, clear_timeout_timer, is_identifier_byte,
    line_byte_for_utf16_col, node_to_element, utf16_col_in_code,
};
use crate::components::code_intel_ui::{
    CodeIntelContextMenu, CodeIntelMenuState, CodeIntelMenuTarget,
};
use crate::components::find_bar::{FindBar, FindState, render_text_with_highlights, reveal_match};
use crate::components::review_layer::{build_review_decorations, install_drag_listeners};
use crate::line_source::FileLines;
use crate::send::send_frame;
use crate::state::{AppState, DiffViewMode, DiffViewState, FileResourceKey, TabId, TabScrollState};
use crate::syntax_highlight::{
    LineHighlighter, LineTokens, color_to_css, compute_hunk_tokens, syntax_for_path,
};

use protocol::{
    DiffContextMode, FrameKind, ProjectDiffRevision, ProjectDiffScope, ProjectFileVersion,
    ProjectGitDiffFile, ProjectGitDiffHunk, ProjectGitDiffLine, ProjectGitDiffLineKind,
    ProjectGitDiffPayload, ProjectId, ProjectPath, ProjectReadDiffPayload, ProjectRootPath,
    ProjectStageHunkPayload, ReviewDiffSide, StreamPath,
};

/// Map a path's extension to a syntect language token (`"rs"`, `"ts"`,
/// etc.) the highlight worker can resolve. Empty string means "let the
/// worker fall back to path-based detection".
fn syntax_token_for_path(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "rs" => "rs",
        "ts" | "tsx" => "ts",
        "js" | "jsx" => "js",
        "py" => "py",
        "go" => "go",
        "java" => "java",
        "c" => "c",
        "cpp" | "cc" | "cxx" | "h" | "hpp" => "cpp",
        "css" => "css",
        "html" => "html",
        "json" => "json",
        "md" => "md",
        "sh" | "bash" => "sh",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        _ => return None,
    })
}

/// Main-thread fallback used when the highlight worker can't be
/// instantiated (wasm-bindgen-test, worker init failure). Tokenizes in
/// 50-line chunks, yielding to the browser between each so input
/// events / first paint don't get starved. Writes into per-line signals
/// so re-renders are bounded to the lines that actually changed.
async fn run_fallback_diff_highlight(
    syntax: &'static syntect::parsing::SyntaxReference,
    lines: Vec<String>,
    signals: Vec<ArcRwSignal<Option<LineTokens>>>,
    perf_key: String,
    task_t0: f64,
) {
    next_macrotask().await;
    let mut hl = LineHighlighter::new(syntax);
    let mut first_chunk_logged = false;
    const CHUNK: usize = 50;
    let mut i = 0usize;
    while i < lines.len() {
        let end = (i + CHUNK).min(lines.len());
        for (j, line) in lines.iter().enumerate().take(end).skip(i) {
            let toks = hl.highlight_one(line);
            if let Some(sig) = signals.get(j) {
                sig.set(Some(toks));
            }
        }
        if !first_chunk_logged {
            first_chunk_logged = true;
            let dt = crate::perf::now_ms() - task_t0;
            crate::perf::log_phase(
                "diff_open",
                "hl_first_chunk",
                &perf_key,
                &format!(" through={end} took={dt:.1}ms via=fallback"),
            );
        }
        i = end;
        next_macrotask().await;
    }
    let dt = crate::perf::now_ms() - task_t0;
    crate::perf::log_phase(
        "diff_open",
        "hl_finished",
        &perf_key,
        &format!(" lines={} took={dt:.1}ms via=fallback", lines.len()),
    );
}

/// Yield to the browser event loop. Used to chunk expensive synchronous
/// work (syntax highlighting, in particular) so the main thread doesn't
/// freeze on large diffs.
async fn next_macrotask() {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

/// Reactive view of per-hunk syntax tokens for the unified renderer.
/// One `ArcRwSignal` per line — when a chunk lands, only the affected
/// line signals fire, so re-renders are bounded to the lines that
/// actually changed instead of every visible row tracking a single
/// shared signal. With the prior shared-signal design, a 200-line chunk
/// landing while 100 rows were on screen triggered 100 row re-renders
/// per chunk, which manifested as 200–400 ms main-thread blocks.
#[derive(Clone)]
struct HunkTokensView {
    signals: Arc<Vec<Vec<ArcRwSignal<Option<LineTokens>>>>>,
}

impl HunkTokensView {
    fn new(per_line: Vec<Vec<ArcRwSignal<Option<LineTokens>>>>) -> Self {
        Self {
            signals: Arc::new(per_line),
        }
    }

    fn read(&self, hi: usize, li: usize) -> Option<LineTokens> {
        self.signals
            .get(hi)
            .and_then(|h| h.get(li))
            .map(|s| s.get())
            .unwrap_or(None)
    }
}

/// Invoked when the user presses the pointer down on a line-number gutter
/// (the canonical one for that line: `.diff-gutter-new` for Added/Context,
/// `.diff-gutter-old` for Removed). Used by review mode to start a
/// click+drag line-range selection. The diff renderer always calls
/// `prevent_default()` on the event before invoking the callback so OS
/// text-selection doesn't kick in mid-drag.
pub type GutterPointerDownFn =
    std::sync::Arc<dyn Fn(ProjectRootPath, String, ReviewDiffSide, u32) + Send + Sync + 'static>;

/// Returns an extra CSS class to attach to a rendered diff line, or `None`
/// to leave the row unchanged. The callback is read inside the line's
/// reactive `class` closure, so changes to the underlying signals (e.g. a
/// drag-selection range) flow through to the DOM without a remount.
pub type LineExtraClassFn = std::sync::Arc<
    dyn Fn(ProjectRootPath, String, ReviewDiffSide, u32) -> Option<&'static str>
        + Send
        + Sync
        + 'static,
>;

/// Renders an inline gutter button inside the file header (one per file).
/// Always-rendered — review mode uses it for the small `+ comment on file`
/// affordance next to the path label.
pub type GutterActionFileHeaderFn =
    std::sync::Arc<dyn Fn(ProjectRootPath, String) -> AnyView + Send + Sync + 'static>;

/// The last two arguments are the old and new line numbers visible on
/// this row. Unified context represents both sides. Returning
/// `None` skips the slot for that line — this is what callers do when
/// no thread (composer/comments/suggestions) is anchored here, so the
/// row contributes zero extra DOM.
pub type DecorationLineFn = std::sync::Arc<
    dyn Fn(ProjectRootPath, String, Option<u32>, Option<u32>) -> Option<AnyView>
        + Send
        + Sync
        + 'static,
>;

/// Renders an inline decoration block under the file header (one per file).
pub type DecorationFileHeaderFn =
    std::sync::Arc<dyn Fn(ProjectRootPath, String) -> Option<AnyView> + Send + Sync + 'static>;

/// Bundle of optional review-mode hooks passed down through the diff
/// renderer. The decoration callbacks are responsible for returning
/// `None` when they have nothing to render — virtualization stays on
/// regardless. Lines without a thread therefore contribute no extra DOM,
/// so a 1500-line file with a handful of comments stays virtualized.
#[derive(Clone, Default)]
pub struct DiffDecorations {
    pub(crate) review: Option<super::review_layer::ReviewSurface>,
    pub gutter_pointer_down: Option<GutterPointerDownFn>,
    pub line_extra_class: Option<LineExtraClassFn>,
    pub gutter_action_for_file_header: Option<GutterActionFileHeaderFn>,
    pub decoration_below_line: Option<DecorationLineFn>,
    pub decoration_below_file_header: Option<DecorationFileHeaderFn>,
}

const SBS_MIN_FRACTION: f64 = 0.05;
const SBS_MAX_FRACTION: f64 = 0.95;

/// Initial estimates used by virtualization until the first measurement
/// effect refines them. Match `file_view`'s constants so behavior is
/// consistent across the two views.
const INITIAL_LINE_HEIGHT_ESTIMATE: f64 = 18.0;
const INITIAL_VIEWPORT_HEIGHT_ESTIMATE: f64 = 600.0;
/// Buffer rows rendered outside the visible viewport on each side. Larger
/// values reduce mount/unmount churn during fast scroll at the cost of a
/// slightly bigger DOM. 80 keeps ~3 viewports in DOM at once on typical
/// laptop displays — enough that wheel-scrolls don't outrun the buffer.
const OVERSCAN_LINES: f64 = 80.0;
/// Below this rendered-row total we render every row up front (no spacers,
/// no scroll math). Keeps the small-diff path identical in DOM shape and
/// preserves layout assertions for tiny test diffs.
const VIRTUALIZE_THRESHOLD: usize = 200;

fn measured_code_line_height(element: &web_sys::Element) -> Result<f64, String> {
    let window = web_sys::window().ok_or("Diff viewport has no window")?;
    let style = window
        .get_computed_style(element)
        .map_err(|error| format!("Could not read diff styles: {error:?}"))?
        .ok_or("Diff viewport has no computed style")?;
    let value = style
        .get_property_value("--code-line-height")
        .map_err(|error| format!("Could not read code line height: {error:?}"))?;
    let height: f64 = value
        .trim()
        .strip_suffix("px")
        .ok_or("Code line height must use pixels")?
        .parse()
        .map_err(|error| format!("Could not parse code line height: {error}"))?;
    if !height.is_finite() || height <= 0.0 {
        return Err("Code line height must be finite and positive".to_owned());
    }
    Ok(height)
}

fn tab_scroll_state_from_element(el: &web_sys::Element) -> TabScrollState {
    TabScrollState {
        scroll_top: el.scroll_top(),
    }
}

/// Geometry signals shared between `DiffContent` and any descendant that
/// needs to virtualize its rows against the global scroll position. The
/// scroll signal is updated by `DiffContent`'s `on:scroll`; size signals
/// are refined by a measurement effect on first paint.
#[derive(Clone, Copy)]
struct DiffScroll {
    scroll_ref: NodeRef<leptos::html::Div>,
    body_ref: NodeRef<leptos::html::Div>,
    content_height: RwSignal<f64>,
    file_tops: RwSignal<Vec<f64>>,
    scroll_top: RwSignal<f64>,
    viewport_height: RwSignal<f64>,
    line_height: RwSignal<f64>,
}

impl DiffScroll {
    // File headers, review threads and binary placeholders have real heights,
    // not code-row heights. Find and both virtualizers share these origins.
    fn measure_body(self) {
        let Some(body) = self.body_ref.get_untracked() else {
            return;
        };
        let height = f64::from(body.offset_height());
        if self.content_height.get_untracked() != height {
            self.content_height.set(height);
        }
        let origin = body.get_bounding_client_rect().top();
        let bodies = body
            .query_selector_all(":scope > .diff-file > [data-diff-body]")
            .expect("diff body selector");
        let tops: Vec<_> = (0..bodies.length())
            .map(|i| {
                let file: web_sys::Element = bodies.item(i).unwrap().unchecked_into();
                file.get_bounding_client_rect().top() - origin
            })
            .collect();
        if self.file_tops.with_untracked(|prev| *prev != tops) {
            self.file_tops.set(tops);
        }
    }

    fn file_top(self, file: usize) -> Option<f64> {
        self.file_tops.with(|tops| tops.get(file).copied())
    }

    fn visible_window(self, file: usize, items: usize) -> Memo<(usize, usize)> {
        Memo::new(move |_| {
            let Some(top) = self.file_top(file) else {
                return (0, 0);
            };
            let lh = self.line_height.get();
            let y = self.scroll_top.get() - top;
            let start = (y / lh - OVERSCAN_LINES).floor().max(0.0) as usize;
            let end = ((y + self.viewport_height.get()) / lh + OVERSCAN_LINES)
                .ceil()
                .max(0.0) as usize;
            (start.min(items), end.min(items))
        })
    }
}

#[component]
pub fn DiffView(
    #[prop(optional)] tab_id: Option<TabId>,
    /// Explicit owning project identity for live (non-frozen) diffs. Keys
    /// `diff_contents` and addresses context-mode refetches to the tab's own
    /// project/host — not whatever project happens to be active — so a diff
    /// tab keeps showing/refetching its own project even after the active
    /// project changes, and two same-root projects never collide. Omitted
    /// only for frozen-payload (review-snapshot) diffs, which never touch
    /// `diff_contents` or refetch.
    #[prop(optional)]
    host_id: Option<String>,
    #[prop(optional)] project_id: Option<protocol::ProjectId>,
    root: ProjectRootPath,
    scope: ProjectDiffScope,
    #[prop(optional)] revision: ProjectDiffRevision,
    path: String,
    /// When `Some`, drives the diff from a frozen payload Memo instead of
    /// `state.diff_contents` and skips refetches on context-mode change.
    /// The payload list is filtered by `(root, scope)` and the matching
    /// payload's files filtered to `path` if non-empty.
    #[prop(optional)]
    frozen_payload: Option<Memo<Option<Vec<ProjectGitDiffPayload>>>>,
    #[prop(optional)] decorations: Signal<DiffDecorations>,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    // Review mode is implied by `frozen_payload`: the caller is rendering
    // a review's frozen snapshot and wants the chrome that doesn't apply
    // (LAYOUT toggle, CONTEXT toggle, scope badge) suppressed.
    let review_mode = frozen_payload.is_some();

    // Live diffs are keyed by the tab's explicit project identity (+ root,
    // scope, path). `None` only in frozen-payload mode, which reads the
    // snapshot memo instead of `diff_contents`.
    let diff_key: Option<crate::state::DiffKey> = match (host_id.clone(), project_id.clone()) {
        (Some(h), Some(p)) => Some(crate::state::DiffKey::with_revision(
            h,
            p,
            root.clone(),
            scope,
            revision.clone(),
            path.clone(),
        )),
        _ => None,
    };
    let frozen_for_diff = frozen_payload;
    let diff_root = root.clone();
    let diff_path = path.clone();
    let diff_key_for_diff = diff_key.clone();
    let diff = move || -> Option<DiffViewState> {
        if let Some(memo) = frozen_for_diff {
            let payloads = memo.get()?;
            let matched = payloads
                .into_iter()
                .find(|p| p.root == diff_root && p.scope == scope)?;
            let files: Vec<ProjectGitDiffFile> = if diff_path.is_empty() {
                matched.files
            } else {
                matched
                    .files
                    .into_iter()
                    .filter(|f| f.relative_path == diff_path)
                    .collect()
            };
            return Some(DiffViewState {
                root: matched.root,
                scope: matched.scope,
                path: if diff_path.is_empty() {
                    None
                } else {
                    Some(diff_path.clone())
                },
                context_mode: matched.context_mode,
                pending: false,
                files,
            });
        }
        let key = diff_key_for_diff.as_ref()?;
        state.diff_contents.with(|diffs| diffs.get(key).cloned())
    };

    // Reactive effect: when the context-mode signal differs from the stored
    // entry's requested mode, dispatch a fresh ProjectReadDiff to the tab's
    // OWN project/host (not the active project). Disabled in frozen-payload
    // mode because the snapshot does not refetch.
    let frozen_for_effect = frozen_payload.is_some();
    let effect_state = state.clone();
    let effect_key = diff_key.clone();
    let effect_host = host_id.clone();
    let effect_project = project_id.clone();
    Effect::new(move |_| {
        if frozen_for_effect {
            return;
        }
        let (Some(key), Some(host_id), Some(project_id)) = (
            effect_key.clone(),
            effect_host.clone(),
            effect_project.clone(),
        ) else {
            return;
        };
        let signal_mode = effect_state.diff_context_mode.get();
        let Some(current) = effect_state
            .diff_contents
            .with(|diffs| diffs.get(&key).cloned())
        else {
            return;
        };
        if current.context_mode == signal_mode {
            return;
        }
        let stream = StreamPath(format!("/project/{}", project_id.0));
        let root = current.root.clone();
        let scope = current.scope;
        let revision = key.revision.clone();
        let path = current.path.clone();
        let request_id = crate::state::next_client_request_id("project-diff");
        effect_state.diff_request_ids.update(|requests| {
            requests.insert(key.clone(), request_id.clone());
        });
        effect_state.diff_request_errors.update(|errors| {
            errors.remove(&key);
        });

        let path_for_update = path.clone();
        let root_for_update = root.clone();
        effect_state.diff_contents.update(|diffs| {
            let previous = diffs.get(&key);
            let next = DiffViewState::for_request(
                previous,
                root_for_update,
                scope,
                path_for_update,
                signal_mode,
            );
            diffs.insert(key.clone(), next);
        });

        let payload = ProjectReadDiffPayload {
            request_id: Some(request_id.clone()),
            root,
            scope,
            revision,
            path,
            context_mode: signal_mode,
            out_of_band: false,
        };
        let failure_state = effect_state.clone();
        let failure_key = key.clone();
        spawn_local(async move {
            if let Err(e) = crate::send::send_frame_unreported(
                &host_id,
                stream,
                FrameKind::ProjectReadDiff,
                &payload,
            )
            .await
            {
                log::error!("failed to send ProjectReadDiff on context-mode change: {e}");
                let is_current = failure_state
                    .diff_request_ids
                    .with_untracked(|requests| requests.get(&failure_key) == Some(&request_id));
                if is_current {
                    failure_state.diff_request_ids.update(|requests| {
                        requests.remove(&failure_key);
                    });
                    failure_state.diff_request_errors.update(|errors| {
                        errors.insert(failure_key.clone(), e.clone());
                    });
                    failure_state.diff_contents.update(|diffs| {
                        if let Some(diff) = diffs.get_mut(&failure_key) {
                            diff.pending = false;
                        }
                    });
                }
            }
        });
    });

    // Expansion is addressed with the tab's own identity — including for a
    // committed range, where code intel is withheld but a full-context read of
    // the same revisions is still exactly right.
    let expand_context = match (diff_key.clone(), host_id.clone(), project_id.clone()) {
        (Some(key), Some(host_id), Some(project_id)) if !review_mode => Some(DiffExpandContext {
            host_id,
            project_id,
            key,
            root: root.clone(),
            scope,
            revision: revision.clone(),
            path: (!path.is_empty()).then(|| path.clone()),
        }),
        _ => None,
    };

    let historical = !matches!(revision, ProjectDiffRevision::WorkingTree);
    let content_host_id = (!historical).then(|| host_id.clone()).flatten();
    let content_project_id = (!historical).then(|| project_id.clone()).flatten();
    if let (Some(tab), Some(key)) = (tab_id, diff_key.clone()) {
        let pending = state.pending_diff_line;
        let errors = state.diff_request_errors;
        Effect::new(move |_| {
            if pending.get().is_some_and(|(target, ..)| target == tab)
                && errors.with(|errors| errors.contains_key(&key))
            {
                pending.set(None);
            }
        });
    }
    let error_state = state.clone();
    let error_key = diff_key.clone();
    let diff_error = move || {
        let key = error_key.as_ref()?;
        error_state
            .diff_request_errors
            .with(|errors| errors.get(key).cloned())
    };
    let content_revision = revision.clone();
    let find_state = FindState::new(state.find_bar_open);
    let markdown_view = RwSignal::new(if review_mode {
        MarkdownView::Source
    } else {
        MarkdownView::Rendered
    });
    let markdown_files = Memo::new(move |_| {
        let Some(key) = &diff_key else {
            return MarkdownFiles::None;
        };
        state.diff_contents.with(|diffs| {
            let Some(diff) = diffs.get(key) else {
                return MarkdownFiles::None;
            };
            if !diff.files.iter().any(markdown_file) {
                MarkdownFiles::None
            } else if diff.files.iter().all(markdown_file) {
                MarkdownFiles::All
            } else {
                MarkdownFiles::Mixed
            }
        })
    });
    let find_open = state.find_bar_open;
    let center_zone = state.center_zone;
    Effect::new(move |_| {
        let open = find_open.get();
        match markdown_view.get_untracked() {
            MarkdownView::Rendered
                if open
                    && markdown_files.get() != MarkdownFiles::None
                    && center_zone.with(|zone| zone.active_tab_id() == tab_id) =>
            {
                markdown_view.set(MarkdownView::Find)
            }
            MarkdownView::Find if !open => markdown_view.set(MarkdownView::Source),
            _ => {}
        }
    });
    view! {
        <div class="diff-view">
            {(!review_mode).then(|| view! { <DiffToolbar markdown_files=markdown_files markdown_view=markdown_view /> })}
            <FindBar find=find_state.clone() />
            {move || {
                if let Some(message) = diff_error() {
                    return view! {
                        <div class="diff-empty" role="alert" data-test="diff-request-error">
                            <p class="placeholder-text">{format!("Could not load diff: {message}")}</p>
                        </div>
                    }.into_any();
                }
                match diff() {
                    Some(dv) if dv.pending && dv.files.is_empty() => view! {
                        <div class="diff-empty">
                            <p class="placeholder-text">"Loading diff…"</p>
                        </div>
                    }.into_any(),
                    Some(dv) => view! {
                        <DiffContent
                            markdown_view=markdown_view
                            find_state=find_state.clone()
                            tab_id=tab_id
                            diff=dv
                            decorations=decorations.get()
                            host_id=content_host_id.clone()
                            project_id=content_project_id.clone()
                            revision=content_revision.clone()
                            review_mode=review_mode
                            expand=expand_context.clone()
                        />
                    }.into_any(),
                    None => view! {
                        <div class="diff-empty">
                            <p class="placeholder-text">"Select a file to view its diff"</p>
                        </div>
                    }.into_any(),
                }
            }}
        </div>
    }
}

/// A normal git-diff tab that is also a review surface. It mounts a plain
/// `DiffView` over the *live* (non-frozen) diff payload and, when the
/// project that owns this tab's root has a Draft review, layers the same
/// review decorations the standalone workbench uses on top of it —
/// drag-to-comment gutters, inline thread regions, and a file-level comment
/// affordance. This is how reviews are reached from the normal diff
/// surfaces instead of routing the user into a separate `ReviewView`
/// workbench.
///
/// The review is bound to the tab's *explicit* `(host_id, project_id)` —
/// carried in `TabContent::Diff`, not guessed from `root` — so switching the
/// active project can't change which review decorates an already-open tab,
/// and two projects/hosts that happen to share a root path string still bind
/// to their own review.
///
/// When there is no Draft review, a thin banner offers to start one; we do
/// not fabricate an optimistic review or show comment affordances until a
/// real Draft exists (server-confirmed via `ReviewListChanged`).
#[component]
pub fn ReviewableDiffView(
    tab_id: TabId,
    host_id: String,
    project_id: protocol::ProjectId,
    root: ProjectRootPath,
    scope: ProjectDiffScope,
    #[prop(optional)] revision: ProjectDiffRevision,
    path: String,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    // Combined HEAD-to-worktree diffs have no stable identity when staged and
    // unstaged versions of the same path coexist. The two explicit scopes are
    // independently reviewable and remain distinct in ReviewLocation.
    if scope == ProjectDiffScope::Uncommitted
        && matches!(revision, ProjectDiffRevision::WorkingTree)
    {
        return view! {
            <DiffView
                tab_id=tab_id
                host_id=host_id
                project_id=project_id
                root=root
                scope=scope
                revision=revision
                path=path
            />
        }
        .into_any();
    }

    // Composer + drag-selection signals are owned here so the decorations
    // and the window-level drag listeners share them. Listeners install
    // once for the lifetime of the tab.
    let composer = RwSignal::new(None);
    let drag_selection = RwSignal::new(None);
    install_drag_listeners(drag_selection, composer);

    // Reactively resolve this project's single workspace Draft review.
    // `(host, id)` when one exists, `None` otherwise. One review spans all of
    // the project's roots, so the lookup is keyed by project alone; this diff
    // tab renders only its own root's slice of that review (its decorations
    // filter comments by `ReviewLocation.root`). Only changes when the draft
    // id changes (create / submit / cancel) — adding a comment does not flip
    // it, so the diff below does not remount on every comment.
    //
    // We start from the Draft summary (cheap, arrives first), but if we hold
    // the full record we require *its* live status to still be Draft: a live
    // `StatusChanged` updates `state.reviews` before `review_summaries`
    // refreshes, so trusting a stale Draft summary alone would keep inline
    // comment affordances enabled on an already-submitted review. When the
    // full record is absent we keep the summary's Draft id so the first
    // subscribe can fetch it.
    let draft_state = state.clone();
    let draft_host = host_id.clone();
    let draft_project = project_id.clone();
    let draft: Memo<Option<(String, protocol::ReviewId)>> = Memo::new(move |_| {
        let id = draft_state.review_summaries.with(|m| {
            m.get(&draft_project).and_then(|sums| {
                crate::components::review_view::pick_workspace_draft(sums)
                    .map(|summary| summary.id.clone())
            })
        })?;
        let live_non_draft = draft_state.reviews.with(|r| {
            r.get(&id)
                .map(|rev| !matches!(rev.status, protocol::ReviewStatus::Draft))
                .unwrap_or(false)
        });
        if live_non_draft {
            return None;
        }
        Some((draft_host.clone(), id))
    });
    let is_draft: Memo<bool> = Memo::new(move |_| draft.get().is_some());

    // Reactively keep the draft review subscribed so the diff can render its
    // comments and suggestions. The shared helper tracks the draft target,
    // resubscribes when the draft id changes, and retries on send failure /
    // record loss / reconnect.
    crate::components::review_view::subscribe_review_reactive(&state, draft);

    let review_revision = revision.clone();
    let decorations = Signal::derive(move || {
        let Some((review_host, review_id)) = draft.get() else {
            return DiffDecorations::default();
        };
        let hooks = build_review_decorations(
            composer,
            drag_selection,
            review_id,
            review_host,
            is_draft,
            match scope {
                ProjectDiffScope::Unstaged => protocol::ReviewTarget::UnstagedDiff,
                ProjectDiffScope::Staged => protocol::ReviewTarget::StagedDiff,
                ProjectDiffScope::Uncommitted => match &review_revision {
                    ProjectDiffRevision::CommittedRange { base_oid, tip_oid } => {
                        protocol::ReviewTarget::CommittedDiff {
                            base_oid: base_oid.clone(),
                            tip_oid: tip_oid.clone(),
                        }
                    }
                    ProjectDiffRevision::WorkingTree => unreachable!(),
                },
            },
        );
        DiffDecorations {
            review: Some(hooks.surface),
            gutter_pointer_down: Some(hooks.gutter_pointer_down),
            line_extra_class: Some(hooks.line_extra_class),
            gutter_action_for_file_header: Some(hooks.gutter_action_for_file_header),
            decoration_below_line: Some(hooks.decoration_below_line),
            decoration_below_file_header: Some(hooks.decoration_below_file_header),
        }
    });
    view! {
        <div class="reviewable-diff">
            <DiffView
                tab_id=tab_id
                host_id=host_id
                project_id=project_id
                root=root
                scope=scope
                revision=revision
                path=path
                decorations=decorations
            />
        </div>
    }
    .into_any()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkdownView {
    Source,
    Rendered,
    // Find needs source rows but must retain the full document it opened on.
    Find,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkdownFiles {
    None,
    Mixed,
    All,
}

fn markdown_file(file: &ProjectGitDiffFile) -> bool {
    !searchable_hunks(file).is_empty() && crate::markdown::is_markdown_path(&file.relative_path)
}

fn anchor_in_hunks(file: &ProjectGitDiffFile, anchor: &protocol::ReviewAnchor) -> bool {
    let protocol::ReviewAnchor::LineRange {
        side,
        start_line,
        end_line,
    } = anchor
    else {
        return true;
    };
    file.hunks.iter().any(|hunk| {
        let (start, count) = match side {
            ReviewDiffSide::Old => (hunk.old_start, hunk.old_count),
            ReviewDiffSide::New => (hunk.new_start, hunk.new_count),
        };
        *start_line >= start && *end_line < start.saturating_add(count)
    })
}

fn needs_document_context(file: &ProjectGitDiffFile, mode: DiffContextMode) -> bool {
    mode == DiffContextMode::Hunks
        && !matches!(
            file.change_kind,
            Some(protocol::ProjectGitChangeKind::Added | protocol::ProjectGitChangeKind::Deleted)
        )
}

#[component]
fn DiffToolbar(
    markdown_files: Memo<MarkdownFiles>,
    markdown_view: RwSignal<MarkdownView>,
) -> impl IntoView {
    let rendered = Memo::new(move |_| markdown_view.get() == MarkdownView::Rendered);
    let state = expect_context::<AppState>();
    let view_mode = state.diff_view_mode;
    let context_mode = state.diff_context_mode;
    let find_open = state.find_bar_open;
    let source_controls = move || {
        if rendered.get() && markdown_files.get() == MarkdownFiles::All {
            "none"
        } else {
            ""
        }
    };

    view! {
        <div class="diff-toolbar">
            {move || (markdown_files.get() != MarkdownFiles::None).then(|| view! {
                <div class="settings-segmented-control" role="group" aria-label="Markdown view">
                    <button
                        class="segment" class:active=move || !rendered.get()
                        aria-pressed=move || (!rendered.get()).to_string()
                        on:click=move |_| markdown_view.set(MarkdownView::Source)
                    >"Source"</button>
                    <button
                        class="segment" class:active=move || rendered.get()
                        aria-pressed=move || rendered.get().to_string()
                        on:click=move |_| {
                            find_open.set(false);
                            markdown_view.set(MarkdownView::Rendered);
                        }
                    >"Rendered"</button>
                </div>
            })}
            <div class="diff-toolbar-group" style:display=source_controls>
                <span class="diff-toolbar-label">"Layout"</span>
                <div class="settings-segmented-control">
                    <button
                        class=move || if view_mode.get() == DiffViewMode::Unified { "segment active" } else { "segment" }
                        on:click=move |_| set_diff_view_mode(view_mode, DiffViewMode::Unified)
                    >
                        "Unified"
                    </button>
                    <button
                        class=move || if view_mode.get() == DiffViewMode::SideBySide { "segment active" } else { "segment" }
                        on:click=move |_| set_diff_view_mode(view_mode, DiffViewMode::SideBySide)
                    >
                        "Side by Side"
                    </button>
                </div>
            </div>
            <div class="diff-toolbar-group" style:display=source_controls>
                <span class="diff-toolbar-label">"Context"</span>
                <div class="settings-segmented-control" role="group" aria-label="Context">
                    <button
                        class=move || if context_mode.get() == DiffContextMode::Hunks { "segment active" } else { "segment" }
                        aria-pressed=move || (context_mode.get() == DiffContextMode::Hunks).to_string()
                        on:click=move |_| set_diff_context_mode(context_mode, DiffContextMode::Hunks)
                    >
                        "Hunks"
                    </button>
                    <button
                        class=move || if context_mode.get() == DiffContextMode::FullFile { "segment active" } else { "segment" }
                        aria-pressed=move || (context_mode.get() == DiffContextMode::FullFile).to_string()
                        on:click=move |_| set_diff_context_mode(context_mode, DiffContextMode::FullFile)
                    >
                        "Full File"
                    </button>
                </div>
            </div>
        </div>
    }
}

fn set_diff_view_mode(signal: RwSignal<DiffViewMode>, mode: DiffViewMode) {
    signal.set(mode);
    crate::components::settings_panel::persist_diff_view_mode(mode);
}

fn set_diff_context_mode(signal: RwSignal<DiffContextMode>, mode: DiffContextMode) {
    signal.set(mode);
    crate::components::settings_panel::persist_diff_context_mode(mode);
}

/// Mirror `node_ref`'s `client_width` into the `--diff-scrollport-width`
/// CSS custom property on the same element, kept current via a
/// `ResizeObserver`. The property cascades to descendants, so
/// `.review-thread-region` / `.review-comment-card` /
/// `.review-composer` use the *closest* ancestor that sets the var:
///
/// * `.diff-content` publishes the outer scrollport width — unified
///   diffs and SBS file-header decorations bind to this.
/// * each `.diff-pane` publishes its own width — comments rendered
///   inside an SBS pane bind to the pane (narrower) value, so a long
///   comment doesn't stretch past the visible pane.
///
/// Single observer per element, eagerly seeded on mount so first
/// paint has a bounded width, and disconnected on cleanup. No
/// polling, no rAF loop, no shared signal.
fn install_scrollport_width_observer(node_ref: NodeRef<leptos::html::Div>) {
    type Slot = Option<(
        web_sys::ResizeObserver,
        Closure<dyn FnMut(JsValue, JsValue)>,
    )>;
    let slot: StoredValue<Slot, LocalStorage> = StoredValue::new_local(None);
    Effect::new(move |_| {
        let Some(el) = node_ref.get() else {
            return;
        };
        if slot.with_value(|s| s.is_some()) {
            return;
        }
        let html_el: web_sys::HtmlElement = (*el).clone();
        let write_width = move |el: &web_sys::HtmlElement| {
            let w = el.client_width();
            if w > 0 {
                let _ = el
                    .style()
                    .set_property("--diff-scrollport-width", &format!("{w}px"));
            }
        };
        // Seed once so the first paint already has a bounded width.
        write_width(&html_el);
        let el_for_cb = html_el.clone();
        let cb =
            Closure::<dyn FnMut(JsValue, JsValue)>::new(move |_entries: JsValue, _: JsValue| {
                write_width(&el_for_cb);
            });
        if let Ok(observer) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            let element: web_sys::Element = html_el.unchecked_into();
            observer.observe(&element);
            slot.update_value(|s| *s = Some((observer, cb)));
        }
    });
    on_cleanup(move || {
        slot.update_value(|s| {
            if let Some((observer, _cb)) = s.take() {
                observer.disconnect();
            }
        });
    });
}

fn stage_hunk(root: ProjectRootPath, relative_path: String, hunk_id: String) {
    let state = expect_context::<AppState>();
    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let project_id = active_project.project_id.clone();
    let stream = StreamPath(format!("/project/{}", project_id.0));
    spawn_local(async move {
        let payload = ProjectStageHunkPayload {
            path: ProjectPath {
                root,
                relative_path,
            },
            hunk_id,
        };
        if let Err(e) = send_frame(
            &active_project.host_id,
            stream,
            FrameKind::ProjectStageHunk,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectStageHunk: {e}");
        }
    });
}

// ── Code intelligence over the diff's new side ──────────────────────────────
//
// Code intel answers questions about the file **on disk**. A diff row is only a
// legitimate place to ask one when the text in that row is the text on disk, so
// every request passes two independent gates:
//
// 1. `new_side_matches_worktree` — a per-scope precondition, checked before we
//    subscribe at all. Exact, not a guess (see the doc comment).
// 2. The row-text equality check in `diff_target_at_point` — a per-row check at
//    the moment of use, because the diff payload is a snapshot and the file may
//    have been rewritten (by an agent, a rebase, an editor) since it was
//    fetched. A row whose rendered text no longer matches the file at that line
//    number is declined outright rather than answered against shifted offsets.
//
// The old side is never eligible: removed text does not exist on disk, so there
// is no honest answer. Those rows stay inert.

/// Whether the **new side** of `scope`'s diff for `relative_path` is
/// byte-identical to the file in the working tree.
///
/// - `Unstaged` / `Uncommitted` compare against the working tree, so their new
///   side *is* the file on disk by construction. (Untracked files are read
///   straight off disk and appended — `read_diff_with_runner` in
///   `server/src/project_stream.rs` — so they hold too.)
/// - `Staged` compares HEAD to the *index*, which is a different object than
///   the working tree. It coincides exactly when the file has nothing unstaged:
///   git guarantees index == worktree then. That makes this an exact
///   precondition rather than a content heuristic — a sampled text comparison
///   could not distinguish "identical" from "shifted but coincidentally equal
///   on the lines the diff happens to show".
fn new_side_matches_worktree(
    state: &AppState,
    project_id: &ProjectId,
    root: &ProjectRootPath,
    relative_path: &str,
    scope: ProjectDiffScope,
) -> bool {
    match scope {
        ProjectDiffScope::Unstaged | ProjectDiffScope::Uncommitted => true,
        ProjectDiffScope::Staged => state.git_status.with_untracked(|status| {
            status.get(project_id).is_some_and(|roots| {
                roots
                    .iter()
                    .find(|candidate| &candidate.root == root)
                    .is_some_and(|candidate| {
                        candidate
                            .files
                            .iter()
                            .find(|file| file.relative_path == relative_path)
                            // No status entry means we cannot prove the index
                            // matches the worktree, so we decline. Failing
                            // closed keeps a wrong answer off the screen.
                            .is_some_and(|file| file.unstaged.is_none() && !file.untracked)
                    })
            })
        }),
    }
}

/// A diff row resolved to a position in the underlying file.
struct DiffCodeIntelTarget {
    key: FileResourceKey,
    version: ProjectFileVersion,
    /// 0-based index of the file line this row shows.
    line_idx: usize,
    /// Absolute byte offset into the file on disk.
    offset: u32,
    /// The file's line containing `offset`, for the identifier-char gate.
    line_text: String,
    line_byte: u32,
    /// The row's `.diff-text` element, so the Cmd-link overlay can measure a
    /// sub-range of the rendered line without re-querying the DOM.
    code: web_sys::Element,
    anchor_left: f64,
    anchor_top: f64,
    anchor_bottom: f64,
}

/// Owning identity for a diff tab's code-intel requests. Absent for review
/// snapshots, which carry no project identity and are frozen against a diff we
/// cannot prove still matches the worktree — both reasons to stay inert.
#[derive(Clone)]
struct DiffCodeIntelContext {
    tab: TabId,
    host_id: String,
    project_id: ProjectId,
    root: ProjectRootPath,
    scope: ProjectDiffScope,
}

/// Per-file `FileLines` cache for one mounted diff, so a mousemove burst does
/// not rebuild the line-offset table on every event. Keyed by file and
/// invalidated on version change.
type DiffLinesCache =
    RefCell<std::collections::HashMap<FileResourceKey, (ProjectFileVersion, FileLines)>>;

/// Why a point over the diff has no code-intel position behind it.
///
/// Every variant is a case the diff viewer must not answer, and all but
/// `NotOverCode` are worth *saying out loud* — a Cmd+click that resolves
/// nothing is otherwise indistinguishable from a broken feature.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DiffTargetMiss {
    /// The pointer is not over diff code (gutter, spacer, blank pane cell).
    /// The only silent case: there was no plausible symbol to ask about.
    NotOverCode,
    /// The old side. Removed text does not exist on disk, so there is no
    /// position to resolve.
    RemovedLine,
    /// A staged diff for a file that also has unstaged changes: the index and
    /// the working tree differ, so the row's line number does not address the
    /// file the language server has open.
    IndexDiffersFromWorktree,
    /// Contents and subscription have not arrived yet.
    NotReady,
    /// The file changed under the diff snapshot: this row's text is no longer
    /// what the file has at that line.
    RowStale,
}

impl DiffTargetMiss {
    /// User-facing explanation, or `None` when there is nothing worth saying.
    fn reason(&self) -> Option<&'static str> {
        match self {
            Self::NotOverCode => None,
            Self::RemovedLine => {
                Some("Removed lines do not exist on disk, so they have no code intelligence")
            }
            Self::IndexDiffersFromWorktree => Some(
                "This file has unstaged changes, so the staged diff does not match the file \
                 on disk",
            ),
            Self::NotReady => Some("Code intelligence is still loading for this file"),
            Self::RowStale => Some(
                "This file changed since the diff was loaded — reload it to use code \
                      intelligence here",
            ),
        }
    }
}

/// Resolve a viewport point over a diff to a position in the file on disk, or
/// the reason there is none. Never guesses.
fn diff_target_at_point(
    state: &AppState,
    context: &DiffCodeIntelContext,
    cache: &DiffLinesCache,
    client_x: f64,
    client_y: f64,
) -> Result<DiffCodeIntelTarget, DiffTargetMiss> {
    let caret = caret_at_point(client_x, client_y).ok_or(DiffTargetMiss::NotOverCode)?;
    let element = node_to_element(&caret.node).ok_or(DiffTargetMiss::NotOverCode)?;
    let row = element
        .closest(".diff-line")
        .ok()
        .flatten()
        .ok_or(DiffTargetMiss::NotOverCode)?;

    // New side only. In unified mode `data-anchor-side` is "new" for Added and
    // Context rows; in side-by-side it is "new" for the right pane. Reading
    // `data-anchor-new-line` (rather than `data-anchor-line`) matters in
    // side-by-side, where the *pair's* new line number is stamped on both
    // panes' rows — the left pane of a Removed/Added pair would otherwise
    // resolve a removed line against the added line's number.
    match row.get_attribute("data-anchor-side").as_deref() {
        Some("new") => {}
        Some("old") => return Err(DiffTargetMiss::RemovedLine),
        _ => return Err(DiffTargetMiss::NotOverCode),
    }
    let line_number: u32 = row
        .get_attribute("data-anchor-new-line")
        .and_then(|attr| attr.parse().ok())
        .ok_or(DiffTargetMiss::NotOverCode)?;
    let line_idx = line_number
        .checked_sub(1)
        .ok_or(DiffTargetMiss::NotOverCode)? as usize;

    let relative_path = row
        .closest(".diff-file")
        .ok()
        .flatten()
        .and_then(|file| file.get_attribute("data-diff-path"))
        .ok_or(DiffTargetMiss::NotOverCode)?;

    if !new_side_matches_worktree(
        state,
        &context.project_id,
        &context.root,
        &relative_path,
        context.scope,
    ) {
        return Err(DiffTargetMiss::IndexDiffersFromWorktree);
    }

    let key = FileResourceKey {
        host_id: context.host_id.clone(),
        project_id: context.project_id.clone(),
        path: ProjectPath {
            root: context.root.clone(),
            relative_path,
        },
    };

    // This diff tab must own the file's code intel. Without the hold the
    // contents in `open_files` belong to someone else (a file tab), the
    // subscription may not exist, and any result we asked for would be dropped
    // by the occurrence guard on arrival — so decline rather than round-trip.
    if !state.diff_tab_holds_code_intel(context.tab, &key) {
        return Err(DiffTargetMiss::NotReady);
    }

    let (version, lines) = held_file_lines(state, cache, &key).ok_or(DiffTargetMiss::NotReady)?;
    if line_idx >= lines.len() {
        return Err(DiffTargetMiss::RowStale);
    }
    let file_line = lines.line(line_idx).to_owned();

    // The row's rendered text must still be the file's text at that line. The
    // diff payload is a snapshot; if the file moved underneath it, answering
    // here would resolve a different symbol than the one on screen.
    let code = row
        .query_selector(".diff-text")
        .ok()
        .flatten()
        .ok_or(DiffTargetMiss::NotOverCode)?;
    if code.text_content().unwrap_or_default() != file_line {
        return Err(DiffTargetMiss::RowStale);
    }

    let code_node: &web_sys::Node = code.unchecked_ref();
    let utf16_col = utf16_col_in_code(code_node, &caret.node, caret.offset)
        .ok_or(DiffTargetMiss::NotOverCode)?;
    let line_byte = line_byte_for_utf16_col(&file_line, utf16_col);
    let (anchor_left, anchor_top, anchor_bottom) = match caret.rect {
        Some(rect) => (rect.left(), rect.top(), rect.bottom()),
        None => (client_x, client_y, client_y + 16.0),
    };
    Ok(DiffCodeIntelTarget {
        key,
        version,
        line_idx,
        offset: lines.line_start(line_idx) + line_byte,
        line_text: file_line,
        line_byte,
        code,
        anchor_left,
        anchor_top,
        anchor_bottom,
    })
}

/// The held contents of `key` as a `FileLines`, or `None` if the diff view has
/// not pulled them yet (or the read came back missing/binary).
fn held_file_lines(
    state: &AppState,
    cache: &DiffLinesCache,
    key: &FileResourceKey,
) -> Option<(ProjectFileVersion, FileLines)> {
    // Resolve the version without copying the text: mousemove fires constantly,
    // and cloning a large file's contents on every event would be the most
    // expensive thing in the handler.
    let version = state.open_files.with_untracked(|files| {
        let file = files.get(key)?;
        if file.missing || file.is_binary || file.contents.is_none() {
            return None;
        }
        Some(file.version)
    })?;
    if let Some((cached_version, lines)) = cache.borrow().get(key)
        && *cached_version == version
    {
        return Some((version, lines.clone()));
    }
    // Cold, or the file changed on disk — rebuild the line-offset table.
    let contents = state
        .open_files
        .with_untracked(|files| files.get(key).and_then(|file| file.contents.clone()))?;
    let lines = FileLines::new(&contents);
    cache
        .borrow_mut()
        .insert(key.clone(), (version, lines.clone()));
    Some((version, lines))
}

/// Ensure the file under a pointer is held (contents + subscription), so the
/// *next* interaction over it can resolve. Called on hover before any request:
/// subscribing lazily, per file the user actually points at, is what keeps a
/// whole-root diff from `didOpen`-ing hundreds of documents in the language
/// server.
fn ensure_diff_file_held(
    state: &AppState,
    context: &DiffCodeIntelContext,
    client_x: f64,
    client_y: f64,
) {
    let Some(row) = caret_at_point(client_x, client_y)
        .and_then(|caret| node_to_element(&caret.node))
        .and_then(|element| element.closest(".diff-line").ok().flatten())
    else {
        return;
    };
    if row.get_attribute("data-anchor-side").as_deref() != Some("new") {
        return;
    }
    let Some(relative_path) = row
        .closest(".diff-file")
        .ok()
        .flatten()
        .and_then(|file| file.get_attribute("data-diff-path"))
    else {
        return;
    };
    if !new_side_matches_worktree(
        state,
        &context.project_id,
        &context.root,
        &relative_path,
        context.scope,
    ) {
        return;
    }
    let key = FileResourceKey {
        host_id: context.host_id.clone(),
        project_id: context.project_id.clone(),
        path: ProjectPath {
            root: context.root.clone(),
            relative_path,
        },
    };
    crate::actions::hold_file_for_diff_code_intel(state, context.tab, &key);
}

/// Debounce before firing a hover request, matching `file_view`'s delay so the
/// two surfaces feel the same.
const DIFF_HOVER_DEBOUNCE_MS: i32 = 250;

/// Where to draw the Cmd-held "this is clickable" underline, in coordinates
/// relative to the diff's scrollport.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DiffCmdLink {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

/// UTF-16 column of byte offset `byte` within `line` — the inverse of
/// `line_byte_for_utf16_col`, needed to address rendered text through a DOM
/// `Range`, which counts in UTF-16.
fn utf16_col_for_line_byte(line: &str, byte: u32) -> u32 {
    line.get(..byte as usize)
        .unwrap_or(line)
        .encode_utf16()
        .count() as u32
}

/// Locate the (text node, in-node UTF-16 offset) for column `utf16_col` within
/// `code`'s rendered text. Walks the same node order `utf16_col_in_code` sums,
/// so the two are exact inverses over the same DOM.
fn text_node_at_utf16_col(code: &web_sys::Node, utf16_col: u32) -> Option<(web_sys::Node, u32)> {
    let mut seen = 0u32;
    let nodes = crate::code_intel_dom::descendant_text_nodes(code);
    for node in &nodes {
        let len = node
            .text_content()
            .unwrap_or_default()
            .encode_utf16()
            .count() as u32;
        if utf16_col <= seen + len {
            return Some((node.clone(), utf16_col - seen));
        }
        seen += len;
    }
    // A column exactly at the end of the last node is still addressable.
    nodes.last().map(|node| {
        let len = node
            .text_content()
            .unwrap_or_default()
            .encode_utf16()
            .count() as u32;
        (node.clone(), len)
    })
}

/// Measure the on-screen box of the identifier under a resolved target, when
/// the pushed model says it is navigable.
///
/// Drawn as an overlay rather than by splitting the row's spans. The file
/// viewer splits because it also paints diagnostic squiggles, but the diff needs
/// exactly one transient range, and the per-row text path is the one a wasm test
/// guards against mangling (root `CLAUDE.md`) — an overlay cannot alter a single
/// rendered character. `None` when nothing is navigable there.
fn diff_cmd_link_box(
    state: &AppState,
    target: &DiffCodeIntelTarget,
    lines: &FileLines,
    scrollport: &web_sys::Element,
) -> Option<DiffCmdLink> {
    let code_intel_key = crate::state::CodeIntelKey::from(&target.key);
    let range = state.code_intel.with_untracked(|map| {
        map.get(&code_intel_key)?
            .navigable_range_at(target.version, target.offset)
    })?;

    // Clamp the file-absolute range to the rendered line: a definition span can
    // legitimately cover more than one line, and we only draw on this one.
    let line_start = lines.line_start(target.line_idx);
    let line_end = lines.line_content_end(target.line_idx);
    let start = range.start.max(line_start);
    let end = range.end.min(line_end);
    if end <= start {
        return None;
    }

    let start_col = utf16_col_for_line_byte(&target.line_text, start - line_start);
    let end_col = utf16_col_for_line_byte(&target.line_text, end - line_start);
    let code_node: &web_sys::Node = target.code.unchecked_ref();
    let (start_node, start_offset) = text_node_at_utf16_col(code_node, start_col)?;
    let (end_node, end_offset) = text_node_at_utf16_col(code_node, end_col)?;

    let dom_range = web_sys::Range::new().ok()?;
    dom_range.set_start(&start_node, start_offset).ok()?;
    dom_range.set_end(&end_node, end_offset).ok()?;
    let rect = dom_range.get_bounding_client_rect();
    if rect.width() <= 0.0 {
        return None;
    }
    // Convert to scrollport-relative coordinates so the overlay stays put while
    // the diff is scrolled by other means (it is cleared on scroll anyway).
    let host = scrollport.get_bounding_client_rect();
    Some(DiffCmdLink {
        left: rect.left() - host.left() + scrollport.scroll_left() as f64,
        top: rect.top() - host.top() + scrollport.scroll_top() as f64,
        width: rect.width(),
        height: rect.height(),
    })
}

/// A settled pointer over a new-side identifier fires one `code_intel_hover`.
fn maybe_request_diff_hover(
    state: &AppState,
    context: &DiffCodeIntelContext,
    cache: &DiffLinesCache,
    client_x: f64,
    client_y: f64,
) {
    let Ok(target) = diff_target_at_point(state, context, cache, client_x, client_y) else {
        crate::actions::dismiss_hover(state);
        return;
    };
    if !is_identifier_byte(&target.line_text, target.line_byte) {
        crate::actions::dismiss_hover(state);
        return;
    }
    // Already showing/awaiting a hover for this exact identifier: leave it.
    if state.code_intel_hover.with_untracked(|hover| {
        hover.as_ref().is_some_and(|popover| {
            popover.tab == context.tab
                && popover.key == target.key
                && popover.offset == target.offset
        })
    }) {
        return;
    }
    crate::actions::request_hover(
        state,
        context.tab,
        target.key,
        target.version,
        target.offset,
        target.anchor_left,
        target.anchor_top,
        target.anchor_bottom,
    );
}

#[component]
fn DiffContent(
    markdown_view: RwSignal<MarkdownView>,
    find_state: FindState,
    tab_id: Option<TabId>,
    diff: DiffViewState,
    decorations: DiffDecorations,
    #[prop(optional_no_strip)] host_id: Option<String>,
    #[prop(optional_no_strip)] project_id: Option<ProjectId>,
    #[prop(optional)] revision: ProjectDiffRevision,
    #[prop(optional)] review_mode: bool,
    /// Identity used to fetch the full-context read that backs "expand
    /// context". `None` for a frozen review snapshot, which has no project to
    /// refetch from and therefore offers no expansion.
    #[prop(optional_no_strip)]
    expand: Option<DiffExpandContext>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let initial_scroll_state = tab_id.and_then(|id| state.tab_scroll_state_untracked(id));
    let scope_label = match &revision {
        ProjectDiffRevision::CommittedRange { base_oid, tip_oid } => format!(
            "committed {}…{}",
            base_oid.chars().take(8).collect::<String>(),
            tip_oid.chars().take(8).collect::<String>()
        ),
        ProjectDiffRevision::WorkingTree => match diff.scope {
            ProjectDiffScope::Staged => "staged".to_owned(),
            ProjectDiffScope::Unstaged => "unstaged".to_owned(),
            ProjectDiffScope::Uncommitted => "uncommitted".to_owned(),
        },
    };
    let diff_root = diff.root.clone();
    let diff_scope = diff.scope;
    let context_mode = diff.context_mode;
    let perf_key = format!(
        "diff:{}:{}",
        diff.root.0,
        diff.path.clone().unwrap_or_default()
    );
    crate::perf::log_phase("diff_open", "content_mount", &perf_key, "");
    let mount_t0 = crate::perf::now_ms();

    // ── Revealing the context git omitted ──────────────────────────────
    // `expansions` holds, per file, the half-open slices of that file's
    // full-context line list that are currently rendered. Absent means "just
    // the hunks git gave us". Everything downstream — search indices, the
    // virtual-scroll row model, syntax highlighting — is derived from the
    // expanded files, so revealing context stays consistent across all of it
    // instead of only changing what is painted.
    let scroll_ref: NodeRef<leptos::html::Div> = NodeRef::new();
    let window_body_ref: NodeRef<leptos::html::Div> = NodeRef::new();
    let content_height = RwSignal::new(0.0);
    // Scroll geometry. Pre-seed line/viewport height estimates so the
    // visible window is bounded from the very first paint, before the
    // measurement effect runs. Mirrors `file_view` exactly.
    let scroll_top =
        RwSignal::new(initial_scroll_state.map_or(0.0_f64, |scroll| scroll.scroll_top as f64));
    let viewport_height = RwSignal::new(INITIAL_VIEWPORT_HEIGHT_ESTIMATE);
    let line_height = RwSignal::new(INITIAL_LINE_HEIGHT_ESTIMATE);
    let geometry_measured = RwSignal::new(false);
    let scroll_ctx = DiffScroll {
        scroll_ref,
        body_ref: window_body_ref,
        content_height,
        file_tops: RwSignal::new(Vec::new()),
        scroll_top,
        viewport_height,
        line_height,
    };
    provide_context(scroll_ctx);

    let base_files = Arc::new(diff.files.clone());
    let expansions: RwSignal<std::collections::HashMap<String, ExpandRegions>> =
        RwSignal::new(std::collections::HashMap::new());
    // Every click while the read is in flight, in the order they were made.
    // The read is deduplicated; the user's actions are not, so a second click
    // is a second increment and a click on another file is that file's first.
    let queued_expand: RwSignal<Vec<ExpandTarget>> = RwSignal::new(Vec::new());
    let expand_key = expand.as_ref().map(|expand| expand.key.clone());
    let expand_source: Memo<Option<crate::state::DiffExpandSource>> = {
        let state = state.clone();
        let key = expand_key.clone();
        Memo::new(move |_| {
            let key = key.as_ref()?;
            state
                .diff_expand_sources
                .with(|sources| sources.get(key).cloned())
        })
    };
    let expand_status: Memo<DiffExpandStatus> = Memo::new(move |_| match expand_source.get() {
        None => DiffExpandStatus::Idle,
        Some(source) if source.pending => DiffExpandStatus::Pending,
        Some(source) => match source.error {
            Some(message) => DiffExpandStatus::Failed(message),
            None => DiffExpandStatus::Ready,
        },
    });

    // A hunk can start inside a fence, omit a link definition or hide a
    // thread. Reveal the complete Markdown document through the same
    // revision-bound read as manual expansion, including after a refresh.
    let required_documents = {
        let review = decorations.review.clone();
        let root = diff_root.clone();
        let documents = base_files.clone();
        Memo::new(move |_| {
            documents
                .iter()
                .filter(|file| {
                    markdown_file(file)
                        && needs_document_context(file, context_mode)
                        && (markdown_view.get() != MarkdownView::Source
                            || review.as_ref().is_some_and(|review| {
                                review.has_thread(&root, &file.relative_path, &|a| {
                                    !anchor_in_hunks(file, a)
                                })
                            }))
                })
                .map(|file| file.relative_path.clone())
                .collect::<std::collections::HashSet<_>>()
        })
    };
    if let Some(ctx) = expand.clone()
        && !diff.pending
    {
        let state = state.clone();
        Effect::new(move |_| {
            if required_documents.with(|documents| !documents.is_empty())
                && expand_status.get() == DiffExpandStatus::Idle
            {
                request_expand_source(&state, &ctx);
            }
        });
    }

    let files_for_memo = base_files.clone();
    let expanded_files: Memo<Arc<Vec<ExpandedDiffFile>>> = Memo::new(move |_| {
        let source = expand_source.get();
        let regions_by_path = expansions.get();
        let required = required_documents.get();
        let rendered = markdown_view.get() == MarkdownView::Rendered;
        Arc::new(
            files_for_memo
                .iter()
                .map(|base| {
                    let reveal = required.contains(&base.relative_path);
                    let mut entry =
                        expand_one_file(base, source.as_ref(), &regions_by_path, reveal);
                    if rendered && markdown_file(base) {
                        entry.markdown = MarkdownDisplay::Document;
                    }
                    if reveal {
                        match expand_status.get() {
                            DiffExpandStatus::Failed(message) => {
                                entry.markdown = MarkdownDisplay::Error(message)
                            }
                            DiffExpandStatus::Ready if !entry.ui.expandable => {
                                entry.markdown = MarkdownDisplay::Error(
                                    "The file changed while loading Markdown.".to_owned(),
                                )
                            }
                            DiffExpandStatus::Ready => {}
                            _ => entry.markdown = MarkdownDisplay::Loading,
                        }
                        // Never offer to collapse the context required by a
                        // visible document, search result or review thread.
                        entry.ui.expandable = false;
                    }
                    entry
                })
                .collect(),
        )
    });
    let view_mode = state.diff_view_mode;
    let layout = Memo::new(move |_| {
        Arc::new(diff_layout(
            &expanded_files.get(),
            context_mode,
            view_mode.get(),
        ))
    });
    let windowed = Memo::new(move |_| layout.get().windowed);
    let restored_initial_scroll = std::rc::Rc::new(std::cell::Cell::new(false));
    let restored_for_find = restored_initial_scroll.clone();
    // The Markdown placeholder, hunks, and full source can each publish a
    // different layout in the same tab. Only scroll against measured rows.
    let measured_layout = RwSignal::new(None::<Arc<DiffLayout>>);
    let layout_published = Memo::new(move |_| {
        measured_layout.with(|measured| measured.as_ref() == Some(&layout.get()))
    });
    let reveal = move |index: usize| {
        if !layout_published.get() {
            return false;
        }
        let Some(port) = scroll_ref.get() else {
            return false;
        };
        let (file, row) = layout.get_untracked().search_rows[index];
        let Some(top) = scroll_ctx.file_top(file) else {
            return false;
        };
        viewport_height.track();
        let height = line_height.get_untracked();
        let revealed = reveal_match(
            port.unchecked_into(),
            scroll_top,
            height,
            top + row as f64 * height,
            index,
            tab_id,
        );
        if revealed {
            restored_for_find.set(true);
        }
        revealed
    };
    if !diff.pending
        && let (Some(tab), Some(ctx)) = (tab_id, expand.clone())
    {
        let state = state.clone();
        let base_files = base_files.clone();
        let reveal = reveal.clone();
        Effect::new(move |_| {
            let Some((target, side, number)) = state.pending_diff_line.get() else {
                return;
            };
            if tab != target {
                return;
            }
            if markdown_view.get() == MarkdownView::Rendered && base_files.iter().any(markdown_file)
            {
                markdown_view.set(MarkdownView::Source);
                return;
            }
            let files = expanded_files.get();
            if let [entry] = files.as_slice() {
                match &entry.markdown {
                    MarkdownDisplay::Loading => return,
                    MarkdownDisplay::Error(message) => {
                        state.pending_diff_line.set(None);
                        crate::components::header::report_user_error(message.clone());
                        return;
                    }
                    MarkdownDisplay::Source | MarkdownDisplay::Document => {}
                }
            }
            if let Some(index) = source_line_index(&files, &ctx.key.path, side, number) {
                if reveal(index) {
                    state.pending_diff_line.set(None);
                }
                return;
            }
            // Reviews can anchor context that the current hunk view omits.
            if context_mode == DiffContextMode::Hunks
                && let [entry] = files.as_slice()
                && entry.ui.expandable
                && !expansions.with(|regions| regions.contains_key(&entry.file.relative_path))
            {
                // A failed read leaves the displayed hunks unchanged. Observe
                // its status independently of the memo that builds those rows.
                match expand_status.get() {
                    DiffExpandStatus::Idle => {
                        request_expand_source(&state, &ctx);
                        return;
                    }
                    DiffExpandStatus::Pending => return,
                    DiffExpandStatus::Failed(error) => {
                        state.pending_diff_line.set(None);
                        crate::components::header::report_user_error(error);
                        return;
                    }
                    DiffExpandStatus::Ready => {
                        let target = ExpandTarget::All {
                            path: entry.file.relative_path.clone(),
                        };
                        if expand_source.with_untracked(|source| {
                            apply_expand_action(
                                &base_files,
                                source.as_ref().expect("ready context read"),
                                expansions,
                                &target,
                            )
                        }) {
                            return;
                        }
                    }
                }
            }
            state.pending_diff_line.set(None);
            crate::components::header::report_user_error(
                "The reviewed line is not available in this diff.",
            );
        });
    }
    // A source row can be outside the virtual window at the document's
    // pixel offset. Bring a draft back by source coordinate, as Find does.
    if let Some(review) = &decorations.review
        && base_files.iter().any(markdown_file)
    {
        let composer = review.composer;
        let find = state.find_bar_open;
        let reveal = reveal.clone();
        Effect::new(move |_| {
            if markdown_view.get() != MarkdownView::Source
                || !layout_published.get()
                || find.get_untracked()
            {
                return;
            }
            let files = expanded_files.get();
            let Some(draft) = composer.get_untracked() else {
                return;
            };
            let protocol::ReviewAnchor::LineRange { side, end_line, .. } = draft.location.anchor
            else {
                return;
            };
            if !crate::markdown::is_markdown_path(&draft.location.relative_path) {
                return;
            }
            let index = source_line_index(&files, &draft.location.relative_path, side, end_line);
            let Some(index) = index else { return };
            let reveal = reveal.clone();
            leptos::task::spawn_local_scoped_with_cancellation(async move {
                leptos::task::tick().await;
                scroll_ctx.measure_body();
                leptos::task::tick().await;
                untrack(|| reveal(index));
            });
        });
    }
    let per_file_expand: Memo<Arc<std::collections::HashMap<String, FileExpandUi>>> =
        Memo::new(move |_| {
            Arc::new(
                expanded_files
                    .get()
                    .iter()
                    .map(|entry| (entry.file.relative_path.clone(), entry.ui.clone()))
                    .collect(),
            )
        });

    if let Some(expand_ctx) = expand.clone() {
        let act_state = state.clone();
        let act_base = base_files.clone();
        let act: Arc<dyn Fn(ExpandAction) + Send + Sync> = Arc::new(move |action: ExpandAction| {
            let source = act_state
                .diff_expand_sources
                .with_untracked(|sources| sources.get(&expand_ctx.key).cloned());
            let target = resolve_expand_target(&act_base, source.as_ref(), expansions, action);
            if let ExpandTarget::Collapse { path } = &target {
                let anchor = capture_expansion_anchor(scroll_ref, expanded_files, context_mode);
                expansions.update(|regions| {
                    regions.remove(path);
                });
                restore_expansion_anchor(scroll_ctx, expanded_files, context_mode, anchor);
                return;
            }
            match source {
                Some(source) if !source.pending && source.error.is_none() => {
                    // Revealed lines land *above* the control that asked for
                    // them, so without this the rows the user was reading
                    // slide down the screen. Pin the first row in the viewport
                    // instead.
                    let anchor = capture_expansion_anchor(scroll_ref, expanded_files, context_mode);
                    apply_expand_action(&act_base, &source, expansions, &target);
                    restore_expansion_anchor(scroll_ctx, expanded_files, context_mode, anchor);
                }
                // Nothing to reveal from yet: remember what the user asked for
                // and replay it the moment the full-context read lands, so the
                // first click does what it says instead of only fetching.
                // Nothing moves here, so there is nothing to anchor yet — the
                // rows slide when the read lands, and the viewport is captured
                // then.
                _ => {
                    queued_expand.update(|queue| queue.push(target));
                    request_expand_source(&act_state, &expand_ctx);
                }
            }
        });
        provide_context(DiffExpandUi {
            status: expand_status,
            per_file: per_file_expand,
            act,
        });

        let replay_base = base_files.clone();
        Effect::new(move |_| {
            if queued_expand.with(|queue| queue.is_empty()) {
                return;
            }
            let Some(source) = expand_source.get() else {
                return;
            };
            if source.pending {
                return;
            }
            let targets = queued_expand.try_update(std::mem::take).unwrap_or_default();
            if source.error.is_some() {
                return;
            }
            // The read is asynchronous, so the user may have scrolled while it
            // was in flight. Anchor on where the viewport is now: replaying a
            // click-time offset would undo that scroll.
            let anchor = capture_expansion_anchor(scroll_ref, expanded_files, context_mode);
            for target in &targets {
                apply_expand_action(&replay_base, &source, expansions, target);
            }
            restore_expansion_anchor(scroll_ctx, expanded_files, context_mode, anchor);
        });
    }

    // Flatten all diff lines into a searchable list so each rendered line
    // knows its flat search index. Deriving it from `expanded_files` is what
    // keeps Find pointing at the right lines after context is revealed — the
    // list it searches grows with the rows on screen. Kept in its own memo so
    // typing in the find bar re-searches without rebuilding the list.
    let search_lines: Memo<Arc<Vec<String>>> = Memo::new(move |_| {
        let files = expanded_files.get();
        let mut lines: Vec<String> = Vec::new();
        for entry in files.iter() {
            for hunk in entry.source_hunks() {
                lines.extend(hunk.lines.iter().map(|line| line.text.clone()));
            }
        }
        Arc::new(lines)
    });
    find_state.bind(
        Signal::derive(move || crate::line_source::LineSource::Owned(search_lines.get())),
        reveal,
    );
    provide_context(find_state);

    let prep_dt = crate::perf::now_ms() - mount_t0;
    let total_lines: usize = diff
        .files
        .iter()
        .flat_map(|f| f.hunks.iter())
        .map(|h| h.lines.len())
        .sum();
    crate::perf::log_phase(
        "diff_open",
        "prep_done",
        &perf_key,
        &format!(" lines={total_lines} took={prep_dt:.1}ms"),
    );

    let restored_initial_scroll_for_effect = restored_initial_scroll.clone();
    let scroll_ref_for_restore = scroll_ref;
    let state_for_restore = state.clone();
    Effect::new(move |_| {
        if restored_initial_scroll_for_effect.get() {
            return;
        }
        let (Some(tab_id), Some(saved)) = (tab_id, initial_scroll_state) else {
            return;
        };
        let height = content_height.get();
        if !geometry_measured.get() || height == 0.0 {
            return;
        }
        let restored = restored_initial_scroll_for_effect.clone();
        let state = state_for_restore.clone();
        spawn_local(async move {
            leptos::task::tick().await;
            let Some(el) = scroll_ref_for_restore.try_get_untracked().flatten() else {
                return;
            };
            let Some(body) = window_body_ref.try_get_untracked().flatten() else {
                return;
            };
            // The first measurement can still contain estimated-height spacers.
            // Restore only after the measured body and native extent are published.
            if !geometry_measured.get_untracked()
                || restored.get()
                || body.offset_height() as f64 != height
            {
                return;
            }
            restored.set(true);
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
    let perf_key_for_measure = perf_key.clone();
    let measure_logged = std::rc::Rc::new(std::cell::Cell::new(false));
    Effect::new(move |_| {
        let Some(el) = scroll_ref.get() else { return };
        let Some(body) = window_body_ref.get() else {
            return;
        };
        let element: web_sys::Element = el.clone().unchecked_into();
        let body_element: web_sys::Element = body.clone().unchecked_into();
        let measurement_element = element.clone();
        let measure_logged = measure_logged.clone();
        let perf_key = perf_key_for_measure.clone();
        let restored_initial_scroll = restored_initial_scroll.clone();
        let measure = move || {
            let vh = el.client_height() as f64;
            if viewport_height.get_untracked() != vh {
                viewport_height.set(vh);
            }
            let lh = match measured_code_line_height(&measurement_element) {
                Ok(height) => height,
                Err(error) => {
                    geometry_measured.set(false);
                    crate::components::header::report_user_error(error);
                    return;
                }
            };
            if line_height.get_untracked() != lh {
                line_height.set(lh);
            }
            geometry_measured.set(true);
            if !measure_logged.replace(true) {
                crate::perf::log_phase(
                    "diff_open",
                    "first_paint_measured",
                    &perf_key,
                    &format!(" viewport_h={vh:.0} line_h={lh:.1}"),
                );
            }
            scroll_ctx.measure_body();
            let st = el.scroll_top() as f64;
            if (initial_scroll_state.is_none() || restored_initial_scroll.get())
                && scroll_top.get_untracked() != st
            {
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
                "Could not observe diff viewport size: {error:?}"
            )),
        }
    });

    // The first layout uses estimated spacer heights. Publish their measured
    // replacements without depending on a later ResizeObserver paint.
    Effect::new(move |_| {
        let measured = layout.get();
        line_height.track();
        viewport_height.track();
        window_body_ref.track();
        if !geometry_measured.get() {
            return;
        }
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            leptos::task::tick().await;
            scroll_ctx.measure_body();
            if measured_layout.with_untracked(|previous| previous.as_ref() != Some(&measured)) {
                measured_layout.set(Some(measured));
            }
        });
    });

    // Publish the diff scrollport's visible width as a CSS custom
    // property so descendants (review thread regions, comment cards,
    // composer) can size themselves to the visible viewport instead
    // of expanding to the diff's inner scroll width. Without this, a
    // long diff line forces `.diff-content` wide enough to need
    // horizontal scrolling, and `position: sticky` review cards
    // inherit that wide intrinsic width — pushing the comment
    // off-screen and forcing the user to scroll sideways to read it.
    //
    // SBS mode additionally installs a per-pane observer (see
    // `install_scrollport_width_observer` calls below `.diff-pane`
    // node_refs in `render_sbs_*`), so a comment rendered inside an
    // SBS pane uses the pane's width, not the wider diff content
    // width. CSS custom property inheritance picks the closest
    // ancestor that sets the var, so the pane override "wins" for
    // descendants while elements outside any pane (e.g. file-header
    // decorations) still see the outer `.diff-content` value.
    install_scrollport_width_observer(scroll_ref);

    // ── Code intelligence (hover + go-to-definition) over the new side ──────
    // Only a live diff tab with a project identity qualifies: review snapshots
    // are frozen against a diff we cannot prove still matches the worktree.
    let code_intel_context = match (tab_id, host_id, project_id) {
        (Some(tab), Some(host_id), Some(project_id)) if !review_mode => {
            Some(DiffCodeIntelContext {
                tab,
                host_id,
                project_id,
                root: diff.root.clone(),
                scope: diff.scope,
            })
        }
        _ => None,
    };
    // `Rc`, not `Arc`: the cache never leaves this component's (single-threaded)
    // event handlers.
    let lines_cache: std::rc::Rc<DiffLinesCache> =
        std::rc::Rc::new(RefCell::new(std::collections::HashMap::new()));
    let hover_timer: TimeoutClosureSlot = StoredValue::new_local(None);
    on_cleanup(move || clear_timeout_timer(hover_timer));

    // Scroll handler: write the native scrollTop straight into the
    // signal. Leptos batches reactive updates within the same task, so
    // a burst of native scroll events still only re-renders the visible
    // window once per microtask. Earlier we throttled with
    // `request_animation_frame`, but the rAF callback never fires
    // reliably in this Tauri WKWebView — the visible window stayed at
    // its initial range and AI-suggestion rows that lived hundreds of
    // lines down were unreachable because no scroll ever propagated
    // into the virtualization math.
    let state_for_scroll = state.clone();
    let scroll_hover_state = state.clone();
    let scroll_has_code_intel = code_intel_context.is_some();
    let on_scroll = move |_: web_sys::Event| {
        if let Some(el) = scroll_ref.get_untracked() {
            scroll_top.set(el.scroll_top() as f64);
            if let Some(tab_id) = tab_id {
                let element: web_sys::Element = el.clone().unchecked_into();
                state_for_scroll
                    .save_tab_scroll_state(tab_id, tab_scroll_state_from_element(&element));
            }
        }
        // A scroll moves the hovered span out from under the popover: cancel a
        // pending request and supersede any in flight.
        if scroll_has_code_intel {
            clear_timeout_timer(hover_timer);
            crate::actions::dismiss_hover(&scroll_hover_state);
        }
    };

    // Cmd-held underline under the symbol the pointer is on, so a navigable
    // identifier is visibly clickable instead of something you have to guess at.
    // Cleared whenever the thing it points at could have moved.
    let cmd_link: RwSignal<Option<DiffCmdLink>> = RwSignal::new(None);
    let hover_point: RwSignal<Option<(f64, f64)>> = RwSignal::new(None);

    let mousemove_context = code_intel_context.clone();
    let mousemove_state = state.clone();
    let mousemove_cache = lines_cache.clone();
    let on_mousemove = move |ev: web_sys::MouseEvent| {
        let Some(context) = mousemove_context.as_ref() else {
            return;
        };
        let Some(window) = web_sys::window() else {
            return;
        };
        clear_timeout_timer(hover_timer);
        let client_x = ev.client_x() as f64;
        let client_y = ev.client_y() as f64;
        hover_point.set(Some((client_x, client_y)));
        // Pull contents + subscription for whatever file the pointer is over,
        // before the debounce, so the request that follows has something to
        // resolve against.
        ensure_diff_file_held(&mousemove_state, context, client_x, client_y);

        let state = mousemove_state.clone();
        let context = context.clone();
        let cache = mousemove_cache.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            maybe_request_diff_hover(&state, &context, &cache, client_x, client_y);
        });
        if let Ok(id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            DIFF_HOVER_DEBOUNCE_MS,
        ) {
            hover_timer.update_value(|slot| *slot = Some((id, cb)));
        }
    };

    // Recompute the underline whenever either input changes: the pointer moving
    // while Cmd is down, or Cmd going down while the pointer is already
    // parked on a symbol. Both must light it up.
    {
        let link_state = state.clone();
        let link_context = code_intel_context.clone();
        let link_cache = lines_cache.clone();
        let cmd_held = state.cmd_held;
        Effect::new(move |_| {
            let held = cmd_held.get();
            let point = hover_point.get();
            let Some(context) = link_context.as_ref() else {
                return;
            };
            let (Some((x, y)), true) = (point, held) else {
                if cmd_link.get_untracked().is_some() {
                    cmd_link.set(None);
                }
                return;
            };
            let Some(scrollport) = scroll_ref.get_untracked() else {
                return;
            };
            let scrollport: web_sys::Element = scrollport.clone().unchecked_into();
            let next = diff_target_at_point(&link_state, context, &link_cache, x, y)
                .ok()
                .filter(|target| is_identifier_byte(&target.line_text, target.line_byte))
                .and_then(|target| {
                    let (_, lines) = held_file_lines(&link_state, &link_cache, &target.key)?;
                    diff_cmd_link_box(&link_state, &target, &lines, &scrollport)
                });
            if cmd_link.get_untracked() != next {
                cmd_link.set(next);
            }
        });
    }

    let leave_state = state.clone();
    let leave_has_code_intel = code_intel_context.is_some();
    let on_mouseleave = move |_: web_sys::MouseEvent| {
        if !leave_has_code_intel {
            return;
        }
        clear_timeout_timer(hover_timer);
        hover_point.set(None);
        cmd_link.set(None);
        crate::actions::dismiss_hover(&leave_state);
    };

    // Cmd/Ctrl+click go-to-definition. Falls through to the on-demand
    // `code_intel_navigate` when no target has been pushed yet, exactly like the
    // file viewer. When the row cannot be resolved, say why rather than doing
    // nothing — an explicit action that silently no-ops is indistinguishable
    // from a broken feature.
    let click_context = code_intel_context.clone();
    let click_state = state.clone();
    let click_cache = lines_cache.clone();
    let on_click = move |ev: web_sys::MouseEvent| {
        let Some(context) = click_context.as_ref() else {
            return;
        };
        if !(ev.ctrl_key() || ev.meta_key()) {
            return;
        }
        match diff_target_at_point(
            &click_state,
            context,
            &click_cache,
            ev.client_x() as f64,
            ev.client_y() as f64,
        ) {
            Ok(target) => {
                ev.prevent_default();
                crate::actions::navigate_to_definition(
                    &click_state,
                    context.tab,
                    target.key,
                    target.version,
                    target.offset,
                );
            }
            Err(miss) => {
                if let Some(reason) = miss.reason() {
                    ev.prevent_default();
                    click_state
                        .code_intel_notice
                        .set(Some(crate::state::CodeIntelNotice {
                            tab: context.tab,
                            message: reason.to_owned(),
                        }));
                }
            }
        }
    };

    // Right-click menu: Go to Definition / Show References, the same two actions
    // the file viewer offers, against the position under the pointer. A row that
    // cannot be resolved still opens the menu, disabled, carrying the reason.
    let context_menu: RwSignal<Option<CodeIntelMenuState>> = RwSignal::new(None);
    let menu_context = code_intel_context.clone();
    let menu_state = state.clone();
    let menu_cache = lines_cache.clone();
    let on_contextmenu = move |ev: web_sys::MouseEvent| {
        let Some(context) = menu_context.as_ref() else {
            return;
        };
        let x = ev.client_x() as f64;
        let y = ev.client_y() as f64;
        match diff_target_at_point(&menu_state, context, &menu_cache, x, y) {
            Ok(target) => {
                ev.prevent_default();
                let disabled_reason = crate::components::code_intel_ui::status_disabled_reason(
                    &menu_state,
                    &crate::state::CodeIntelKey::from(&target.key),
                    target.version,
                    Some(target.offset),
                );
                context_menu.set(Some(CodeIntelMenuState {
                    x,
                    y,
                    target: Some(CodeIntelMenuTarget {
                        tab_id: context.tab,
                        key: target.key.clone(),
                        version: target.version,
                        offset: target.offset,
                    }),
                    disabled_reason,
                }));
            }
            Err(miss) => {
                // Nothing plausible under the pointer: leave the browser menu.
                let Some(reason) = miss.reason() else { return };
                ev.prevent_default();
                context_menu.set(Some(CodeIntelMenuState {
                    x,
                    y,
                    target: None,
                    disabled_reason: Some(reason.to_owned()),
                }));
            }
        }
    };

    if let Some(context) = code_intel_context.as_ref() {
        crate::components::code_intel_ui::install_notice_auto_clear(context.tab);
    }
    let notice_signal = state.code_intel_notice;
    let notice_tab = code_intel_context.as_ref().map(|context| context.tab);

    view! {
        <>
            {move || {
                let tab = notice_tab?;
                notice_signal.with(|notice| {
                    let notice = notice.as_ref().filter(|notice| notice.tab == tab)?;
                    Some(view! {
                        <div
                            class="diff-code-intel-notice"
                            data-test="diff-code-intel-notice"
                        >
                            {notice.message.clone()}
                        </div>
                    })
                })
            }}
            <div
                // Reactive *class*, not style: `install_scrollport_width_observer`
                // owns an inline custom property on this element, and a reactive
                // style binding would clobber it.
                class=move || if cmd_link.get().is_some() {
                    "diff-content diff-content-cmd-link"
                } else {
                    "diff-content"
                }
                node_ref=scroll_ref
                on:scroll=on_scroll
                on:mousemove=on_mousemove
                on:mouseleave=on_mouseleave
                on:click=on_click
                on:contextmenu=on_contextmenu
            >
                {move || cmd_link.get().map(|link| view! {
                    <div
                        class="diff-cmd-link"
                        data-test="diff-cmd-link"
                        style=format!(
                            "left: {}px; top: {}px; width: {}px; height: {}px;",
                            link.left, link.top, link.width, link.height,
                        )
                    ></div>
                })}
                // Publish rows and their offset together; native scrolling must not
                // translate the last complete window into an unpainted spacer.
                <div class="diff-window" class:diff-windowed=move || windowed.get()>
                    <div class="diff-window-body" node_ref=window_body_ref
                        style:top=move || if windowed.get() { format!("{}px", -scroll_top.get()) } else { "auto".to_owned() }
                        style:min-height=move || format!("{}px", viewport_height.get())
                    >
                {move || {
                    let files = expanded_files.get();
                    let mut search_offset = 0;
                    files.iter().enumerate().map(|(fi, entry)| {
                            let hunk_offsets = entry.source_hunks().iter().map(|hunk| {
                                let offset = search_offset;
                                search_offset += hunk.lines.len();
                                offset
                            }).collect::<Vec<_>>();
                            view! {
                                <DiffFileView
                                    markdown=entry.markdown.clone()
                                    file=entry.file.clone()
                                    scope_label=scope_label.clone()
                                    scope=diff_scope
                                    root=diff_root.clone()
                                    context_mode=context_mode
                                    hunk_offsets=hunk_offsets
                                    file_index=fi
                                    decorations=decorations.clone()
                                    review_mode=review_mode
                                />
                            }
                        })
                        .collect::<Vec<_>>()
                }}
                    </div>
                </div>
                <div class="diff-extent" style:height=move || format!("{}px", if windowed.get() { content_height.get() } else { 0.0 })></div>
            </div>
            {move || {
                // A miss still opens the menu — disabled, carrying its reason —
                // so an unanswerable row explains itself instead of offering
                // actions that would do nothing.
                context_menu.get().map(|menu| view! {
                    <CodeIntelContextMenu
                        menu=context_menu
                        x=menu.x
                        y=menu.y
                        target=menu.target.clone()
                        disabled_reason=menu.disabled_reason.clone()
                    />
                })
            }}
        </>
    }
}

#[derive(Default, PartialEq)]
struct DiffLayout {
    search_rows: Vec<(usize, usize)>,
    windowed: bool,
}

fn searchable_hunks(file: &ProjectGitDiffFile) -> &[ProjectGitDiffHunk] {
    if file.is_binary || file.unmerged {
        &[]
    } else {
        &file.hunks
    }
}

// Find and virtualization must agree on the same row, particularly when
// a removal and its replacement share one row in side-by-side mode.
fn diff_layout(
    files: &[ExpandedDiffFile],
    context: DiffContextMode,
    mode: DiffViewMode,
) -> DiffLayout {
    let mut layout = DiffLayout::default();
    for (file, entry) in files.iter().enumerate() {
        let mut row = 0;
        for hunk in entry.source_hunks() {
            row += usize::from(context == DiffContextMode::Hunks);
            match mode {
                DiffViewMode::Unified => {
                    layout
                        .search_rows
                        .extend((row..row + hunk.lines.len()).map(|row| (file, row)));
                    row += hunk.lines.len();
                }
                DiffViewMode::SideBySide => {
                    let start = layout.search_rows.len();
                    layout
                        .search_rows
                        .resize(start + hunk.lines.len(), (file, 0));
                    for (left, right) in sbs_search_indices(&hunk.lines, start) {
                        for cell in [left, right].into_iter().flatten() {
                            layout.search_rows[cell] = (file, row);
                        }
                        row += 1;
                    }
                }
            }
        }
        row += usize::from(entry.ui.shows_trailing_boundary(context));
        layout.windowed |= row >= VIRTUALIZE_THRESHOLD;
    }
    layout
}

/// Unified rows for expansion anchors. Expanding adds only context rows,
/// so the change in row count is identical in both layouts.
fn rendered_rows_for_file(
    file: &ProjectGitDiffFile,
    context_mode: DiffContextMode,
    has_footer: bool,
) -> usize {
    // Unmerged, binary, and no-hunk files render the file header plus a
    // single placeholder row instead of hunks. Counting it keeps the per-file
    // virtual-scroll offsets aligned in multi-file diffs.
    if file.unmerged || file.is_binary || file.hunks.is_empty() {
        return 2;
    }
    let mut total = 1; // file header
    for hunk in &file.hunks {
        if context_mode == DiffContextMode::Hunks {
            total += 1;
        }
        total += hunk.lines.len();
    }
    if has_footer {
        total += 1;
    }
    total
}

#[component]
fn DiffFileView(
    markdown: MarkdownDisplay,
    file: ProjectGitDiffFile,
    scope_label: String,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    context_mode: DiffContextMode,
    hunk_offsets: Vec<usize>,
    file_index: usize,
    #[prop(optional)] decorations: DiffDecorations,
    #[prop(optional)] review_mode: bool,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let view_mode_sig = state.diff_view_mode;
    let relative_path = file.relative_path.clone();

    let initial_split = match classify_diff_file(&file) {
        DiffFileKind::PureAdd => 0.0,
        DiffFileKind::PureDelete => 1.0,
        DiffFileKind::Mixed => 0.5,
    };
    let split = RwSignal::new(initial_split);

    on_cleanup(clear_sbs_drag_listeners);

    let file_for_view = file.clone();
    let offsets_for_view = hunk_offsets.clone();
    let root_for_view = root.clone();
    let path_for_view = relative_path.clone();

    let syntax_theme = state.syntax_theme;

    let decorations_for_view = decorations.clone();
    let header_decoration_root = root.clone();
    let header_decoration_path = relative_path.clone();
    let header_decoration_cb = decorations.decoration_below_file_header.clone();

    let header_action_root = root.clone();
    let header_action_path = relative_path.clone();
    let header_action_cb = decorations.gutter_action_for_file_header.clone();

    // Binary files (and files git reports with no textual hunks, e.g. a
    // pure mode change) have no lines to render line-anchored comments on.
    // We render a clear placeholder instead of an empty diff body and skip
    // the hunk renderer entirely. The file header still carries the
    // file-level comment affordance + thread region, so the user can leave
    // a file-scoped comment on a binary change.
    let is_unmerged = file.unmerged;
    let is_binary = file.is_binary;
    let show_placeholder = is_unmerged || is_binary || file.hunks.is_empty();
    let placeholder_text = if is_unmerged {
        "Unmerged file — resolve conflicts in the file, then stage it"
    } else if is_binary {
        "Binary file changed"
    } else {
        "No textual changes"
    };
    let placeholder_test = if is_unmerged {
        "diff-unmerged-placeholder"
    } else {
        "diff-binary-placeholder"
    };

    // `data-diff-path` lets a pointer hit-test resolve which file a row belongs
    // to in an all-files diff, where many `.diff-file` blocks share one
    // scrollport. Code intel needs the path to address the project stream.
    let data_path = relative_path.clone();
    view! {
        <div class="diff-file" data-diff-path=data_path>
            <div class="diff-file-header">
                <span class="diff-file-path">{protocol::visible_file_path(&file.relative_path)}</span>
                {(!review_mode).then(|| view! { <span class="diff-scope-badge">{scope_label}</span> })}
                {(!show_placeholder && markdown == MarkdownDisplay::Source && context_mode == DiffContextMode::Hunks)
                    .then(|| file_expand_actions_view(&relative_path))
                    .flatten()}
                {header_action_cb.as_ref().map(|cb| {
                    cb(header_action_root.clone(), header_action_path.clone())
                })}
            </div>
            {move || header_decoration_cb.as_ref().and_then(|cb| {
                cb(header_decoration_root.clone(), header_decoration_path.clone())
            })}
            {if show_placeholder {
                view! {
                    <div data-diff-body="" class="diff-binary-placeholder" data-test=placeholder_test>
                        {placeholder_text}
                    </div>
                }.into_any()
            } else {
                let file_for_view = file_for_view.clone();
                let offsets_for_view = offsets_for_view.clone();
                let root_for_view = root_for_view.clone();
                let path_for_view = path_for_view.clone();
                let decorations_for_view = decorations_for_view.clone();
                view! {
                    {move || {
                        // Subscribe to syntax_theme so changing the active theme
                        // re-renders the diff with re-tokenized colors. Tokens are
                        // computed eagerly inside render_*_virtualized; reading
                        // the signal here causes that work to re-run on change.
                        let _ = syntax_theme.get();
                        match &markdown {
                            MarkdownDisplay::Document => return super::markdown_review::diff_document(
                                &file_for_view,
                                ProjectPath { root: root_for_view.clone(), relative_path: path_for_view.clone() },
                                decorations_for_view.review.clone(),
                            ),
                            MarkdownDisplay::Loading => return view! {
                                <div data-diff-body="" class="diff-binary-placeholder">"Loading Markdown…"</div>
                            }.into_any(),
                            MarkdownDisplay::Error(message) => return view! {
                                <div data-diff-body="" class="diff-binary-placeholder" role="alert">{message.clone()}</div>
                            }.into_any(),
                            MarkdownDisplay::Source => {}
                        }
                        match view_mode_sig.get() {
                            DiffViewMode::Unified => render_unified_virtualized(UnifiedVirtualizedArgs {
                                file: file_for_view.clone(),
                                hunk_offsets: offsets_for_view.clone(),
                                context_mode,
                                scope,
                                root: root_for_view.clone(),
                                relative_path: path_for_view.clone(),
                                file_index,
                                decorations: decorations_for_view.clone(),
                            }),
                            DiffViewMode::SideBySide => render_sbs_virtualized(
                                file_for_view.clone(),
                                offsets_for_view.clone(),
                                context_mode,
                                scope,
                                root_for_view.clone(),
                                path_for_view.clone(),
                                split,
                                file_index,
                                decorations_for_view.clone(),
                            ),
                        }
                    }}
                }.into_any()
            }}
        </div>
    }
}

fn render_unified_hunks(
    file: ProjectGitDiffFile,
    hunk_offsets: Vec<usize>,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    decorations: DiffDecorations,
) -> AnyView {
    let hunk_count = file.hunks.len();
    let footer = (context_mode == DiffContextMode::Hunks)
        .then(|| gap_footer_view(&relative_path, hunk_count))
        .flatten();
    let previous_hunks = file.hunks.clone();
    view! {
        <div data-diff-body="" class="diff-hunks">
            {file.hunks.into_iter().enumerate().map(|(hi, hunk)| {
                let offset = hunk_offsets[hi];
                let decorations = decorations.clone();
                let previous_hunk = hi.checked_sub(1).and_then(|prev| previous_hunks.get(prev).cloned());
                view! {
                    <UnifiedHunk hunk=hunk previous_hunk=previous_hunk hi=hi context_mode=context_mode line_offset=offset scope=scope root=root.clone() relative_path=relative_path.clone() decorations=decorations />
                }
            }).collect::<Vec<_>>()}
            {footer}
        </div>
    }
    .into_any()
}

/// A row below the file header and its review thread.
#[derive(Clone)]
enum UnifiedFileItem {
    HunkHeader { hi: usize },
    Line { hi: usize, li: usize },
    // The omitted-context boundary between the last hunk and end of file.
    GapFooter,
}

fn build_unified_file_items(
    file: &ProjectGitDiffFile,
    context_mode: DiffContextMode,
    has_footer: bool,
) -> Vec<UnifiedFileItem> {
    let mut items = Vec::new();
    for (hi, hunk) in file.hunks.iter().enumerate() {
        if context_mode == DiffContextMode::Hunks {
            items.push(UnifiedFileItem::HunkHeader { hi });
        }
        for li in 0..hunk.lines.len() {
            items.push(UnifiedFileItem::Line { hi, li });
        }
    }
    if has_footer {
        items.push(UnifiedFileItem::GapFooter);
    }
    items
}

/// Per-file unified virtualized renderer. Reads the global `DiffScroll`
/// context, computes its own visible window clipped to its row range, and
/// emits top/bottom spacers + a `<For>` over visible items so off-screen
/// rows incur zero DOM/paint cost. Falls through to the non-virtualized
/// path for tiny files (preserves DOM shape for layout assertions).
struct UnifiedVirtualizedArgs {
    file: ProjectGitDiffFile,
    hunk_offsets: Vec<usize>,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    file_index: usize,
    decorations: DiffDecorations,
}

fn render_unified_virtualized(args: UnifiedVirtualizedArgs) -> AnyView {
    let UnifiedVirtualizedArgs {
        file,
        hunk_offsets,
        context_mode,
        scope,
        root,
        relative_path,
        file_index,
        decorations,
    } = args;
    let _ruv_t0 = crate::perf::now_ms();
    let _ruv_key = format!("diff:{}:{relative_path}", root.0);
    let items = Arc::new(build_unified_file_items(
        &file,
        context_mode,
        context_mode == DiffContextMode::Hunks && has_trailing_gap(&relative_path),
    ));
    let total_items = items.len();
    crate::perf::log_phase(
        "diff_open",
        "ruv_build_items",
        &_ruv_key,
        &format!(
            " items={total_items} took={:.1}ms",
            crate::perf::now_ms() - _ruv_t0
        ),
    );

    if total_items < VIRTUALIZE_THRESHOLD {
        // Small file: render every row up front. Keeps DOM shape identical
        // to the pre-virtualization path for layout-assertion tests.
        return render_unified_hunks(
            file,
            hunk_offsets,
            context_mode,
            scope,
            root,
            relative_path,
            decorations,
        );
    }

    let scroll = expect_context::<DiffScroll>();
    let file_arc = Arc::new(file);
    let hunk_offsets = Arc::new(hunk_offsets);

    // Tokenization runs in the highlight worker (separate JS thread) so
    // the main thread isn't blocked. Each line gets its OWN reactive
    // signal — when the worker streams a chunk back, only the lines
    // covered by that chunk re-render, instead of every visible row
    // being invalidated by a single shared signal.
    //
    // Without these two together, opening a 3000-line Rust diff caused
    // 200–470 ms main-thread freezes recurring for ~3.5 s (every
    // 50-line worker chunk re-rendered ~100 visible rows; plus the
    // tokenization itself ran on the main thread).
    let syntax = syntax_for_path(&relative_path);
    let perf_key_u = format!("diff:{}:{relative_path}", root.0);
    let total_lines: usize = file_arc.hunks.iter().map(|h| h.lines.len()).sum();
    const HIGHLIGHT_LINE_CAP: usize = 50_000;

    let _signals_t0 = crate::perf::now_ms();
    let per_line_signals: Vec<Vec<ArcRwSignal<Option<LineTokens>>>> = file_arc
        .hunks
        .iter()
        .map(|h| (0..h.lines.len()).map(|_| ArcRwSignal::new(None)).collect())
        .collect();
    crate::perf::log_phase(
        "diff_open",
        "ruv_alloc_signals",
        &perf_key_u,
        &format!(
            " lines={total_lines} took={:.1}ms",
            crate::perf::now_ms() - _signals_t0
        ),
    );

    if let Some(syn) = syntax
        && total_lines <= HIGHLIGHT_LINE_CAP
    {
        // Build the flat (hi, li) → flat_index mapping the worker's
        // start-index responses get translated through.
        let flat_to_pos: Vec<(usize, usize)> = file_arc
            .hunks
            .iter()
            .enumerate()
            .flat_map(|(hi, h)| (0..h.lines.len()).map(move |li| (hi, li)))
            .collect();

        // Snapshot lines for the worker. One String alloc per line — for
        // a 3000-line diff that's ~3 ms of work, well below the
        // perceptual threshold and amortized by getting the work off
        // the main thread.
        let lines_owned: Vec<String> = file_arc
            .hunks
            .iter()
            .flat_map(|h| h.lines.iter().map(|l| l.text.clone()))
            .collect();

        // Per-line signal handles for the worker callback.
        let signals_for_cb: Vec<ArcRwSignal<Option<LineTokens>>> = file_arc
            .hunks
            .iter()
            .enumerate()
            .flat_map(|(hi, h)| {
                let row = &per_line_signals[hi];
                (0..h.lines.len()).map(move |li| row[li].clone())
            })
            .collect();

        let syntax_name = syntax_token_for_path(&relative_path)
            .unwrap_or("")
            .to_owned();
        let theme_name = expect_context::<AppState>().syntax_theme.get_untracked();
        let key_for_done = perf_key_u.clone();
        let key_for_first = perf_key_u.clone();
        let total_for_done = total_lines;
        let task_t0 = crate::perf::now_ms();
        let first_chunk_logged = std::rc::Rc::new(std::cell::Cell::new(false));
        let first_logged_for_cb = first_chunk_logged.clone();

        // Prefer the worker. Fall back to the main-thread chunked path
        // if the worker can't be spawned (wasm-bindgen-test environment,
        // or worker init failure). The fallback also yields between
        // chunks and uses per-line signals so a fallback file open
        // still doesn't lock up the main thread the way the prior
        // shared-signal design did.
        if let Some(client) = crate::highlight_worker::shared() {
            let on_chunk = Box::new(move |start: usize, tokens: Vec<LineTokens>| {
                if !first_logged_for_cb.get() {
                    first_logged_for_cb.set(true);
                    let dt = crate::perf::now_ms() - task_t0;
                    crate::perf::log_phase(
                        "diff_open",
                        "hl_first_chunk",
                        &key_for_first,
                        &format!(" through={} took={dt:.1}ms", start + tokens.len()),
                    );
                }
                for (offset, toks) in tokens.into_iter().enumerate() {
                    let idx = start + offset;
                    if let Some(sig) = signals_for_cb.get(idx) {
                        sig.set(Some(toks));
                    }
                }
            });
            let on_done = Box::new(move || {
                let dt = crate::perf::now_ms() - task_t0;
                crate::perf::log_phase(
                    "diff_open",
                    "hl_finished",
                    &key_for_done,
                    &format!(" lines={total_for_done} took={dt:.1}ms via=worker"),
                );
            });
            let _ = syn;
            let _ = flat_to_pos;
            let task_id = client.highlight_file_concurrent(
                if syntax_name.is_empty() {
                    relative_path.clone()
                } else {
                    syntax_name
                },
                theme_name,
                lines_owned,
                on_chunk,
                on_done,
            );
            on_cleanup(move || {
                if let Some(client) = crate::highlight_worker::shared() {
                    client.cancel_task(task_id);
                }
            });
        } else {
            spawn_local(run_fallback_diff_highlight(
                syn,
                lines_owned,
                signals_for_cb,
                perf_key_u.clone(),
                task_t0,
            ));
        }
    }

    let hunk_tokens = HunkTokensView::new(per_line_signals);

    let visible_window = scroll.visible_window(file_index, total_items);

    let items_for_each = items.clone();
    let lh_for_top = scroll.line_height;
    let lh_for_bottom = scroll.line_height;
    let window_for_top = visible_window;
    let window_for_bottom = visible_window;

    view! {
        <div data-diff-body="" class="diff-hunks">
            {move || {
                let (start, _) = window_for_top.get();
                let h = start as f64 * lh_for_top.get();
                (h > 0.0).then(|| view! {
                    <div class="diff-virt-spacer" style=format!("height: {h}px;")></div>
                })
            }}
            <For
                each=move || {
                    let (s, e) = visible_window.get();
                    (s..e).collect::<Vec<usize>>()
                }
                key=|i| *i
                let:i
            >
                {
                    let item = items_for_each[i].clone();
                    let file = file_arc.clone();
                    let hunk_offsets = hunk_offsets.clone();
                    let hunk_tokens = hunk_tokens.clone();
                    let root = root.clone();
                    let path = relative_path.clone();
                    let decorations = decorations.clone();
                    render_unified_item(
                        &item,
                        file.as_ref(),
                        hunk_offsets.as_ref(),
                        &hunk_tokens,
                        context_mode,
                        scope,
                        &root,
                        &path,
                        &decorations,
                    )
                }
            </For>
            {move || {
                let (_, end) = window_for_bottom.get();
                let h = total_items.saturating_sub(end) as f64 * lh_for_bottom.get();
                (h > 0.0).then(|| view! {
                    <div class="diff-virt-spacer" style=format!("height: {h}px;")></div>
                })
            }}
        </div>
    }
    .into_any()
}

/// Render a single item from the per-file unified items list.
#[allow(clippy::too_many_arguments)]
fn render_unified_item(
    item: &UnifiedFileItem,
    file: &ProjectGitDiffFile,
    hunk_offsets: &[usize],
    hunk_tokens: &HunkTokensView,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: &ProjectRootPath,
    relative_path: &str,
    decorations: &DiffDecorations,
) -> AnyView {
    match *item {
        UnifiedFileItem::HunkHeader { hi } => hunk_header_view(
            hi.checked_sub(1).and_then(|prev| file.hunks.get(prev)),
            &file.hunks[hi],
            hi,
            root,
            relative_path,
            scope == ProjectDiffScope::Unstaged && context_mode == DiffContextMode::Hunks,
        ),
        UnifiedFileItem::GapFooter => {
            gap_footer_view(relative_path, file.hunks.len()).unwrap_or_else(|| ().into_any())
        }
        UnifiedFileItem::Line { hi, li } => {
            let hunk = &file.hunks[hi];
            let line = &hunk.lines[li];
            let search_idx = hunk_offsets[hi] + li;
            let base_class = line_class(line.kind);
            let prefix = line_prefix(line.kind);
            let old_str = line
                .old_line_number
                .map(|n| n.to_string())
                .unwrap_or_default();
            let new_str = line
                .new_line_number
                .map(|n| n.to_string())
                .unwrap_or_default();
            let text = line.text.clone();
            let hunk_tokens_clone = hunk_tokens.clone();
            let find = use_context::<FindState>();
            let find_for_class = find.clone();
            let find_for_text = find;
            let kind = line.kind;
            let (anchor_side, anchor_line_no) = match kind {
                ProjectGitDiffLineKind::Removed => (ReviewDiffSide::Old, line.old_line_number),
                ProjectGitDiffLineKind::Added | ProjectGitDiffLineKind::Context => (
                    ReviewDiffSide::New,
                    line.new_line_number.or(line.old_line_number),
                ),
            };
            let pointer_down_cb = decorations.gutter_pointer_down.clone();
            let extra_class_cb = decorations.line_extra_class.clone();
            let (old, new) = (line.old_line_number, line.new_line_number);
            let line_decoration_cb = decorations.decoration_below_line.clone();
            let class_root = root.clone();
            let class_path = relative_path.to_owned();
            let decoration_root = root.clone();
            let decoration_path = relative_path.to_owned();
            let pdown_root = root.clone();
            let pdown_path = relative_path.to_owned();
            let line_class_closure = move || {
                let mut s = diff_line_class(base_class, search_idx, &find_for_class);
                if let (Some(cb), Some(n)) = (extra_class_cb.as_ref(), anchor_line_no)
                    && let Some(extra) = cb(class_root.clone(), class_path.clone(), anchor_side, n)
                {
                    s.push(' ');
                    s.push_str(extra);
                }
                s
            };
            let anchor_side_str = match anchor_side {
                ReviewDiffSide::Old => "old",
                ReviewDiffSide::New => "new",
            };
            let anchor_line_attr = anchor_line_no.map(|n| n.to_string()).unwrap_or_default();
            // Per-side line numbers for drag-selection: lets the
            // window-level pointermove listener look up "what line is the
            // cursor over on the side the drag started on?" even when the
            // cursor is over a row whose primary anchor side doesn't
            // match (e.g. drag started on +new, cursor over a Removed
            // line). Empty string means the row has no counterpart on
            // that side.
            let anchor_old_line_attr = line
                .old_line_number
                .map(|n| n.to_string())
                .unwrap_or_default();
            let anchor_new_line_attr = line
                .new_line_number
                .map(|n| n.to_string())
                .unwrap_or_default();
            let pointer_active = pointer_down_cb.is_some() && anchor_line_no.is_some();
            let old_clickable = pointer_active && anchor_side == ReviewDiffSide::Old;
            let new_clickable = pointer_active && anchor_side == ReviewDiffSide::New;
            let old_class = if old_clickable {
                "diff-gutter diff-gutter-old diff-gutter-clickable"
            } else {
                "diff-gutter diff-gutter-old"
            };
            let new_class = if new_clickable {
                "diff-gutter diff-gutter-new diff-gutter-clickable"
            } else {
                "diff-gutter diff-gutter-new"
            };
            let cb_for_old = pointer_down_cb.clone();
            let cb_for_new = pointer_down_cb.clone();
            let pdown_root_old = pdown_root.clone();
            let pdown_path_old = pdown_path.clone();
            let pdown_root_new = pdown_root;
            let pdown_path_new = pdown_path;
            view! {
                <>
                    <div
                        class=line_class_closure
                        data-find-idx=search_idx
                        data-anchor-side=anchor_side_str
                        data-anchor-line=anchor_line_attr
                        data-anchor-old-line=anchor_old_line_attr
                        data-anchor-new-line=anchor_new_line_attr
                    >
                        <span
                            class=old_class
                            data-line-num=old_str
                            title=if old_clickable { "Click or drag to comment" } else { "" }
                            on:pointerdown=move |ev: web_sys::PointerEvent| {
                                if !old_clickable { return; }
                                let Some(cb) = cb_for_old.as_ref() else { return };
                                let Some(n) = anchor_line_no else { return };
                                ev.prevent_default();
                                cb(pdown_root_old.clone(), pdown_path_old.clone(), ReviewDiffSide::Old, n);
                            }
                        ></span>
                        <span
                            class=new_class
                            data-line-num=new_str
                            title=if new_clickable { "Click or drag to comment" } else { "" }
                            on:pointerdown=move |ev: web_sys::PointerEvent| {
                                if !new_clickable { return; }
                                let Some(cb) = cb_for_new.as_ref() else { return };
                                let Some(n) = anchor_line_no else { return };
                                ev.prevent_default();
                                cb(pdown_root_new.clone(), pdown_path_new.clone(), ReviewDiffSide::New, n);
                            }
                        ></span>
                        <span class="diff-prefix" data-prefix=prefix></span>
                        {move || {
                            // Reactive read so the row re-renders as
                            // chunked syntax tokens land via the lazy
                            // ArcRwSignal. For Eager paths this is a
                            // plain Arc lookup with no signal track.
                            let tokens = hunk_tokens_clone.read(hi, li);
                            render_diff_text(&text, tokens.as_ref(), search_idx, &find_for_text)
                        }}
                    </div>
                    {move || line_decoration_cb.as_ref().and_then(|cb| {
                        cb(decoration_root.clone(), decoration_path.clone(), old, new)
                    })}
                </>
            }
            .into_any()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SbsSide {
    Left,
    Right,
}

/// Per-hunk dual highlight: `(old_per_line, new_per_line)`.
/// Per-hunk pair of per-line reactive token signals — one entry per
/// hunk line on each side. `None` at an index means that line never
/// appears on that side (e.g. an Added line on the Old side).
type DualHunkTokenSignals = (
    Vec<Option<ArcRwSignal<Option<LineTokens>>>>,
    Vec<Option<ArcRwSignal<Option<LineTokens>>>>,
);

#[allow(clippy::too_many_arguments)]
fn render_sbs_panes(
    file: ProjectGitDiffFile,
    hunk_offsets: Vec<usize>,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    split: RwSignal<f64>,
    decorations: DiffDecorations,
) -> AnyView {
    let pair_ref = NodeRef::<leptos::html::Div>::new();
    let left_pane_ref = NodeRef::<leptos::html::Div>::new();
    let right_pane_ref = NodeRef::<leptos::html::Div>::new();

    // Per-pane scrollport observers: review comment decorations
    // render inside whichever pane matches their anchor side, so
    // they need the pane's own width (not the wider diff-content
    // width) to stay inside the visible viewport in SBS mode.
    install_scrollport_width_observer(left_pane_ref);
    install_scrollport_width_observer(right_pane_ref);

    // No synchronous tokenization on the main thread — same architecture
    // as `render_sbs_virtualized`. Per-line signals are allocated up
    // front; the worker streams tokens into them. The eager path used
    // to call `compute_hunk_tokens_dual` here, blocking the main
    // thread for ~3 s on a 2000-line file in SBS mode.
    let syntax = syntax_for_path(&relative_path);
    let perf_key = format!("diff:{}:{relative_path}", root.0);
    let total_lines: usize = file.hunks.iter().map(|h| h.lines.len()).sum();

    let mut hunk_old_signals: Vec<Vec<Option<ArcRwSignal<Option<LineTokens>>>>> =
        Vec::with_capacity(file.hunks.len());
    let mut hunk_new_signals: Vec<Vec<Option<ArcRwSignal<Option<LineTokens>>>>> =
        Vec::with_capacity(file.hunks.len());
    let mut hunk_tokens: Vec<DualHunkTokenSignals> = Vec::with_capacity(file.hunks.len());
    for hunk in file.hunks.iter() {
        let mut old_sigs: Vec<Option<ArcRwSignal<Option<LineTokens>>>> =
            Vec::with_capacity(hunk.lines.len());
        let mut new_sigs: Vec<Option<ArcRwSignal<Option<LineTokens>>>> =
            Vec::with_capacity(hunk.lines.len());
        for line in &hunk.lines {
            old_sigs.push(match line.kind {
                ProjectGitDiffLineKind::Removed | ProjectGitDiffLineKind::Context => {
                    Some(ArcRwSignal::new(None))
                }
                ProjectGitDiffLineKind::Added => None,
            });
            new_sigs.push(match line.kind {
                ProjectGitDiffLineKind::Added | ProjectGitDiffLineKind::Context => {
                    Some(ArcRwSignal::new(None))
                }
                ProjectGitDiffLineKind::Removed => None,
            });
        }
        hunk_old_signals.push(old_sigs.clone());
        hunk_new_signals.push(new_sigs.clone());
        hunk_tokens.push((old_sigs, new_sigs));
    }
    crate::perf::log_phase(
        "diff_open",
        "sbs_pairs_built",
        &perf_key,
        &format!(" hunks={} lines={total_lines}", file.hunks.len()),
    );

    if syntax.is_some() {
        // Spawn both sides independently. Each returned task is cancelled
        // by its view cleanup, so another mounted file does not clobber
        // this file's highlighting.
        spawn_sbs_side_highlight(
            relative_path.clone(),
            &file.hunks,
            ProjectGitDiffSide::Old,
            &hunk_old_signals,
            perf_key.clone(),
        );
        spawn_sbs_side_highlight(
            relative_path.clone(),
            &file.hunks,
            ProjectGitDiffSide::New,
            &hunk_new_signals,
            perf_key.clone(),
        );
    }

    let file_left = file.clone();
    let file_right = file.clone();
    let offsets_left = hunk_offsets.clone();
    let offsets_right = hunk_offsets.clone();
    let root_left = root.clone();
    let root_right = root.clone();
    let path_left = relative_path.clone();
    let path_right = relative_path.clone();
    let tokens_left = hunk_tokens.clone();
    let tokens_right = hunk_tokens;

    let left_style = move || {
        let pct = (split.get() * 100.0).clamp(0.0, 100.0);
        format!("flex: 0 0 {pct:.4}%")
    };

    let on_divider_mousedown = move |ev: web_sys::MouseEvent| {
        ev.prevent_default();
        start_divider_drag(pair_ref, split);
    };

    // Same horizontal scroll-sync handlers as in `render_sbs_virtualized`.
    // Both code paths use the same `.diff-pane` selector so the CSS
    // `scrollbar-width: none` applies to both; the JS sync below makes
    // the panes scroll together horizontally so corresponding columns
    // stay aligned for visual diff comparison.
    let on_left_scroll = move |_: web_sys::Event| {
        let Some(left) = left_pane_ref.get_untracked() else {
            return;
        };
        let Some(right) = right_pane_ref.get_untracked() else {
            return;
        };
        let lsl = left.scroll_left();
        if right.scroll_left() != lsl {
            right.set_scroll_left(lsl);
        }
    };
    let on_right_scroll = move |_: web_sys::Event| {
        let Some(left) = left_pane_ref.get_untracked() else {
            return;
        };
        let Some(right) = right_pane_ref.get_untracked() else {
            return;
        };
        let rsl = right.scroll_left();
        if left.scroll_left() != rsl {
            left.set_scroll_left(rsl);
        }
    };

    view! {
        <div data-diff-body="" class="diff-pair" node_ref=pair_ref>
            <div
                class="diff-pane diff-pane-left"
                style=left_style
                node_ref=left_pane_ref
                on:scroll=on_left_scroll
            >
                {render_sbs_pane_content(
                    SbsSide::Left,
                    file_left,
                    offsets_left,
                    context_mode,
                    scope,
                    root_left,
                    path_left,
                    tokens_left,
                    decorations.clone(),
                )}
            </div>
            <div
                class="diff-divider"
                title="Drag to resize"
                on:mousedown=on_divider_mousedown
            ></div>
            <div
                class="diff-pane diff-pane-right"
                node_ref=right_pane_ref
                on:scroll=on_right_scroll
            >
                {render_sbs_pane_content(
                    SbsSide::Right,
                    file_right,
                    offsets_right,
                    context_mode,
                    scope,
                    root_right,
                    path_right,
                    tokens_right,
                    decorations,
                )}
            </div>
        </div>
    }
    .into_any()
}

#[allow(clippy::too_many_arguments)]
fn render_sbs_pane_content(
    side: SbsSide,
    file: ProjectGitDiffFile,
    hunk_offsets: Vec<usize>,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    hunk_tokens: Vec<DualHunkTokenSignals>,
    decorations: DiffDecorations,
) -> AnyView {
    let find = use_context::<FindState>();
    let show_stage_btn = scope == ProjectDiffScope::Unstaged && side == SbsSide::Right;
    let show_header = context_mode == DiffContextMode::Hunks;

    let hunk_count = file.hunks.len();
    let mut hunk_views: Vec<AnyView> = Vec::with_capacity(hunk_count);
    for hi in 0..hunk_count {
        let hunk = &file.hunks[hi];
        let line_offset = hunk_offsets[hi];
        let lines = hunk.lines.clone();
        let indices = sbs_search_indices(&lines, line_offset);
        let (old_sigs, new_sigs) = hunk_tokens[hi].clone();
        let rows = pair_lines_side_by_side_with_token_signals(lines, &old_sigs, &new_sigs);

        let cell_views: Vec<AnyView> = rows
            .into_iter()
            .zip(indices)
            .map(|(row, (left_idx, right_idx))| {
                render_sbs_paired_row(
                    row,
                    side,
                    left_idx,
                    right_idx,
                    find.clone(),
                    &root,
                    &relative_path,
                    &decorations,
                )
            })
            .collect();

        let header_view = show_header.then(|| {
            hunk_header_view(
                hi.checked_sub(1).and_then(|prev| file.hunks.get(prev)),
                &file.hunks[hi],
                hi,
                &root,
                &relative_path,
                show_stage_btn,
            )
        });

        hunk_views.push(
            view! {
                <div class="diff-hunk diff-hunk-side-by-side">
                    {header_view}
                    {cell_views}
                </div>
            }
            .into_any(),
        );
    }

    if show_header && let Some(footer) = gap_footer_view(&relative_path, hunk_count) {
        hunk_views.push(footer);
    }

    hunk_views.into_any()
}

/// Per-hunk pre-pairing for SBS virtualization: the paired rows
/// (`pair_lines_side_by_side_with_tokens` output) plus the per-row
/// (left_idx, right_idx) search indices used by find highlighting.
type HunkPairs = (Vec<SideBySideRow>, Vec<(Option<usize>, Option<usize>)>);

/// One vertical row inside a virtualized SBS file (after the file header,
/// which is rendered separately above the `.diff-pair`). PairedRow indices
/// are into the corresponding hunk's pre-pairing.
#[derive(Clone)]
enum SbsItem {
    HunkHeader { hi: usize },
    PairedRow { hi: usize, ri: usize },
    // The omitted-context boundary between the last hunk and end of file.
    GapFooter,
}

fn build_sbs_file_items(
    _file: &ProjectGitDiffFile,
    hunk_pairs: &[HunkPairs],
    context_mode: DiffContextMode,
    has_footer: bool,
) -> Vec<SbsItem> {
    let mut items = Vec::new();
    for (hi, (rows, _)) in hunk_pairs.iter().enumerate() {
        if context_mode == DiffContextMode::Hunks {
            items.push(SbsItem::HunkHeader { hi });
        }
        for ri in 0..rows.len() {
            items.push(SbsItem::PairedRow { hi, ri });
        }
    }
    if has_footer {
        items.push(SbsItem::GapFooter);
    }
    items
}

/// Per-file SBS virtualized renderer. Pre-pairs every hunk, builds an
/// item list, and emits a `.diff-pair` whose left and right panes both
/// render top spacer + a `<For>` over the same visible-window slice +
/// bottom spacer. Both panes share the visible_window memo so they stay
/// row-aligned even as scroll progresses. Falls through to the eager
/// `render_sbs_panes` path for tiny diffs.
#[allow(clippy::too_many_arguments)]
fn render_sbs_virtualized(
    file: ProjectGitDiffFile,
    hunk_offsets: Vec<usize>,
    context_mode: DiffContextMode,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    split: RwSignal<f64>,
    file_index: usize,
    decorations: DiffDecorations,
) -> AnyView {
    // Pair rows + search indices synchronously (cheap), but do ZERO syntect
    // work on the main thread. Each line gets its own old-side and
    // new-side `ArcRwSignal<Option<LineTokens>>`; the worker streams
    // tokens in via per-line signal updates so only the rows that
    // actually changed re-render. This mirrors the unified path's
    // architecture — without it, opening a 2000-line file in SBS mode
    // froze the main thread for ~3.4 s while compute_hunk_tokens_dual
    // ran inline.
    let sbs_t0 = crate::perf::now_ms();
    let syntax = syntax_for_path(&relative_path);
    let perf_key = format!("diff:{}:{relative_path}", root.0);
    let mut hunk_pairs: Vec<HunkPairs> = Vec::with_capacity(file.hunks.len());
    let mut total_lines = 0usize;
    // For each hunk, allocate per-line signals AND build the pair list
    // referencing those signals. The pairing function fills `tokens` on
    // each cell with a clone of the signal handle for that line/side.
    let mut hunk_old_signals: Vec<Vec<Option<ArcRwSignal<Option<LineTokens>>>>> =
        Vec::with_capacity(file.hunks.len());
    let mut hunk_new_signals: Vec<Vec<Option<ArcRwSignal<Option<LineTokens>>>>> =
        Vec::with_capacity(file.hunks.len());
    for (hi, hunk) in file.hunks.iter().enumerate() {
        let line_offset = hunk_offsets[hi];
        let lines = hunk.lines.clone();
        let indices = sbs_search_indices(&lines, line_offset);
        let n = hunk.lines.len();
        // Build per-line signal slots. Old slot is Some only for
        // Removed/Context (the lines that appear on the left); New slot
        // is Some only for Added/Context. This matches what
        // compute_hunk_tokens_dual returns and avoids allocating
        // unreachable signals.
        let mut old_sigs: Vec<Option<ArcRwSignal<Option<LineTokens>>>> = Vec::with_capacity(n);
        let mut new_sigs: Vec<Option<ArcRwSignal<Option<LineTokens>>>> = Vec::with_capacity(n);
        for line in &hunk.lines {
            old_sigs.push(match line.kind {
                ProjectGitDiffLineKind::Removed | ProjectGitDiffLineKind::Context => {
                    Some(ArcRwSignal::new(None))
                }
                ProjectGitDiffLineKind::Added => None,
            });
            new_sigs.push(match line.kind {
                ProjectGitDiffLineKind::Added | ProjectGitDiffLineKind::Context => {
                    Some(ArcRwSignal::new(None))
                }
                ProjectGitDiffLineKind::Removed => None,
            });
        }
        total_lines += n;
        let pairs = pair_lines_side_by_side_with_token_signals(lines, &old_sigs, &new_sigs);
        hunk_pairs.push((pairs, indices));
        hunk_old_signals.push(old_sigs);
        hunk_new_signals.push(new_sigs);
    }
    let hunk_pairs = Arc::new(hunk_pairs);
    let sbs_dt = crate::perf::now_ms() - sbs_t0;
    crate::perf::log_phase(
        "diff_open",
        "sbs_pairs_built",
        &perf_key,
        &format!(
            " hunks={} lines={total_lines} took={sbs_dt:.1}ms",
            file.hunks.len(),
        ),
    );

    // Spawn ONE worker request per side per file (not per hunk). The
    // worker's `active_task` is single-slot, so per-hunk requests would
    // cancel earlier hunks before they emitted any chunks — leaving
    // most of the file uncolored. One request per side ships every
    // hunk's lines for that side as a single stream; the callback maps
    // chunks back to (hunk_idx, line_idx) for the per-line signals.
    if syntax.is_some() {
        // Spawn both sides independently. Each returned task is cancelled
        // by its view cleanup, so another mounted file does not clobber
        // this file's highlighting.
        spawn_sbs_side_highlight(
            relative_path.clone(),
            &file.hunks,
            ProjectGitDiffSide::Old,
            &hunk_old_signals,
            perf_key.clone(),
        );
        spawn_sbs_side_highlight(
            relative_path.clone(),
            &file.hunks,
            ProjectGitDiffSide::New,
            &hunk_new_signals,
            perf_key.clone(),
        );
    }

    let items = Arc::new(build_sbs_file_items(
        &file,
        &hunk_pairs,
        context_mode,
        context_mode == DiffContextMode::Hunks && has_trailing_gap(&relative_path),
    ));
    let total_items = items.len();

    if total_items < VIRTUALIZE_THRESHOLD {
        // Small file: keep DOM shape identical to pre-virtualization.
        return render_sbs_panes(
            file,
            hunk_offsets,
            context_mode,
            scope,
            root,
            relative_path,
            split,
            decorations,
        );
    }

    let scroll = expect_context::<DiffScroll>();
    let pair_ref = NodeRef::<leptos::html::Div>::new();
    let left_pane_ref = NodeRef::<leptos::html::Div>::new();
    let right_pane_ref = NodeRef::<leptos::html::Div>::new();

    // Per-pane scrollport observers: see the eager `render_sbs_panes`
    // path for the rationale. SBS comment decorations render inside
    // their anchor-side pane and must clamp to the pane width.
    install_scrollport_width_observer(left_pane_ref);
    install_scrollport_width_observer(right_pane_ref);

    // Horizontal scroll-sync handlers wired directly via `on:scroll`
    // below. When either pane scrolls, copy scrollLeft to the other
    // pane. The "set only if different" check breaks the feedback loop
    // — once both panes match, the other pane's scroll-event handler
    // sees equal values and exits.
    //
    // Goal: make SBS panes feel like a single horizontally-scrollable
    // surface (combined with the hidden CSS scrollbars on `.diff-pane`)
    // so corresponding columns of code stay visually aligned even on
    // wide-line diffs.
    let on_left_scroll = move |_: web_sys::Event| {
        let Some(left) = left_pane_ref.get_untracked() else {
            return;
        };
        let Some(right) = right_pane_ref.get_untracked() else {
            return;
        };
        let lsl = left.scroll_left();
        if right.scroll_left() != lsl {
            right.set_scroll_left(lsl);
        }
    };
    let on_right_scroll = move |_: web_sys::Event| {
        let Some(left) = left_pane_ref.get_untracked() else {
            return;
        };
        let Some(right) = right_pane_ref.get_untracked() else {
            return;
        };
        let rsl = right.scroll_left();
        if left.scroll_left() != rsl {
            left.set_scroll_left(rsl);
        }
    };

    let visible_window = scroll.visible_window(file_index, total_items);

    let left_style = move || {
        let pct = (split.get() * 100.0).clamp(0.0, 100.0);
        format!("flex: 0 0 {pct:.4}%")
    };

    let on_divider_mousedown = move |ev: web_sys::MouseEvent| {
        ev.prevent_default();
        start_divider_drag(pair_ref, split);
    };

    let pane_left = render_sbs_pane_virtualized(
        SbsSide::Left,
        file.clone(),
        hunk_pairs.clone(),
        items.clone(),
        visible_window,
        scroll,
        scope,
        context_mode,
        root.clone(),
        relative_path.clone(),
        decorations.clone(),
    );
    let pane_right = render_sbs_pane_virtualized(
        SbsSide::Right,
        file,
        hunk_pairs,
        items,
        visible_window,
        scroll,
        scope,
        context_mode,
        root,
        relative_path,
        decorations,
    );

    view! {
        <div data-diff-body="" class="diff-pair" node_ref=pair_ref>
            <div
                class="diff-pane diff-pane-left"
                style=left_style
                node_ref=left_pane_ref
                on:scroll=on_left_scroll
            >
                {pane_left}
            </div>
            <div
                class="diff-divider"
                title="Drag to resize"
                on:mousedown=on_divider_mousedown
            ></div>
            <div
                class="diff-pane diff-pane-right"
                node_ref=right_pane_ref
                on:scroll=on_right_scroll
            >
                {pane_right}
            </div>
        </div>
    }
    .into_any()
}

/// Render one virtualized SBS pane. Spacers + `<For>` over the visible
/// item slice; per-item rendering picks the cell for `side` and reuses
/// the same gutter / search-aware logic as the eager pane.
#[allow(clippy::too_many_arguments)]
fn render_sbs_pane_virtualized(
    side: SbsSide,
    file: ProjectGitDiffFile,
    hunk_pairs: Arc<Vec<HunkPairs>>,
    items: Arc<Vec<SbsItem>>,
    visible_window: Memo<(usize, usize)>,
    scroll: DiffScroll,
    scope: ProjectDiffScope,
    context_mode: DiffContextMode,
    root: ProjectRootPath,
    relative_path: String,
    decorations: DiffDecorations,
) -> AnyView {
    let total_items = items.len();
    let lh_for_top = scroll.line_height;
    let lh_for_bottom = scroll.line_height;
    let window_top = visible_window;
    let window_bottom = visible_window;

    view! {
        <>
            {move || {
                let (start, _) = window_top.get();
                let h = start as f64 * lh_for_top.get();
                (h > 0.0).then(|| view! {
                    <div class="diff-virt-spacer" style=format!("height: {h}px;")></div>
                })
            }}
            <For
                each=move || {
                    let (s, e) = visible_window.get();
                    (s..e).collect::<Vec<usize>>()
                }
                key=|i| *i
                let:i
            >
                {
                    let item = items[i].clone();
                    let file = file.clone();
                    let hunk_pairs = hunk_pairs.clone();
                    let root = root.clone();
                    let path = relative_path.clone();
                    let decorations = decorations.clone();
                    render_sbs_item(
                        side,
                        &item,
                        &file,
                        hunk_pairs.as_ref(),
                        scope,
                        context_mode,
                        &root,
                        &path,
                        &decorations,
                    )
                }
            </For>
            {move || {
                let (_, end) = window_bottom.get();
                let h = total_items.saturating_sub(end) as f64 * lh_for_bottom.get();
                (h > 0.0).then(|| view! {
                    <div class="diff-virt-spacer" style=format!("height: {h}px;")></div>
                })
            }}
        </>
    }
    .into_any()
}

#[allow(clippy::too_many_arguments)]
fn render_sbs_item(
    side: SbsSide,
    item: &SbsItem,
    file: &ProjectGitDiffFile,
    hunk_pairs: &[HunkPairs],
    scope: ProjectDiffScope,
    context_mode: DiffContextMode,
    root: &ProjectRootPath,
    relative_path: &str,
    decorations: &DiffDecorations,
) -> AnyView {
    match *item {
        // Header is identical-ish on both sides; show the stage button only
        // on the right pane (matching the eager path). The expand controls
        // render in both panes so the two stay row-aligned.
        SbsItem::HunkHeader { hi } => hunk_header_view(
            hi.checked_sub(1).and_then(|prev| file.hunks.get(prev)),
            &file.hunks[hi],
            hi,
            root,
            relative_path,
            scope == ProjectDiffScope::Unstaged
                && side == SbsSide::Right
                && context_mode == DiffContextMode::Hunks,
        ),
        SbsItem::GapFooter => {
            gap_footer_view(relative_path, file.hunks.len()).unwrap_or_else(|| ().into_any())
        }
        SbsItem::PairedRow { hi, ri } => {
            let (rows, indices) = &hunk_pairs[hi];
            let row = rows[ri].clone();
            let (left_idx, right_idx) = indices[ri];
            let find = use_context::<FindState>();
            render_sbs_paired_row(
                row,
                side,
                left_idx,
                right_idx,
                find,
                root,
                relative_path,
                decorations,
            )
        }
    }
}

thread_local! {
    static SBS_DRAG_LISTENERS: RefCell<Option<SbsDragListeners>> = const { RefCell::new(None) };
}

struct SbsDragListeners {
    window: web_sys::Window,
    mousemove: Closure<dyn Fn(web_sys::MouseEvent)>,
    mouseup: Closure<dyn Fn(web_sys::MouseEvent)>,
}

impl SbsDragListeners {
    fn remove(self) {
        let _ = self.window.remove_event_listener_with_callback(
            "mousemove",
            self.mousemove.as_ref().unchecked_ref(),
        );
        let _ = self
            .window
            .remove_event_listener_with_callback("mouseup", self.mouseup.as_ref().unchecked_ref());
    }
}

fn clear_sbs_drag_listeners() {
    SBS_DRAG_LISTENERS.with(|slot| {
        if let Some(handle) = slot.borrow_mut().take() {
            handle.remove();
        }
    });
}

fn start_divider_drag(pair_ref: NodeRef<leptos::html::Div>, split: RwSignal<f64>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    clear_sbs_drag_listeners();

    if let Some(body) = window.document().and_then(|d| d.body()) {
        let _ = body.style().set_property("cursor", "col-resize");
        let _ = body.style().set_property("user-select", "none");
    }

    let mousemove = Closure::<dyn Fn(web_sys::MouseEvent)>::new(move |ev: web_sys::MouseEvent| {
        let Some(el) = pair_ref.get_untracked() else {
            return;
        };
        let rect = el.get_bounding_client_rect();
        let width = rect.width();
        if width <= 0.0 {
            return;
        }
        let x = ev.client_x() as f64 - rect.left();
        let f = (x / width).clamp(SBS_MIN_FRACTION, SBS_MAX_FRACTION);
        split.set(f);
    });

    let mouseup = Closure::<dyn Fn(web_sys::MouseEvent)>::new(move |_: web_sys::MouseEvent| {
        clear_sbs_drag_listeners();
        if let Some(body) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.body())
        {
            let _ = body.style().remove_property("cursor");
            let _ = body.style().remove_property("user-select");
        }
    });

    let _ =
        window.add_event_listener_with_callback("mousemove", mousemove.as_ref().unchecked_ref());
    let _ = window.add_event_listener_with_callback("mouseup", mouseup.as_ref().unchecked_ref());

    SBS_DRAG_LISTENERS.with(|slot| {
        slot.borrow_mut().replace(SbsDragListeners {
            window,
            mousemove,
            mouseup,
        });
    });
}

// ── Revealing the context git omitted around a hunk ──────────────────────
//
// Hunk mode asks git for `-U3`, so everything outside three lines of a change
// is simply absent from the payload — there is nothing client-side to reveal.
// The omitted lines are sourced by a second, full-context read of the *same*
// diff (`-U9999999`): same git invocation, same revisions, same edit script,
// only more surrounding context. That makes revealed lines exact rather than
// reconstructed, and carries deletions, renames, and
// "\ No newline at end of file" markers through unchanged.
//
// Every rendered hunk is a half-open `[start, end)` slice of that full-context
// line list. Revealing grows a slice; two slices that grow into each other are
// unioned by `normalize_expand_regions`, which is what makes the obsolete
// separator disappear and guarantees no line is ever rendered twice.

/// Lines revealed by one click on a directional expander. Big enough to be
/// worth a click, small enough not to bury the change that is being read.
const EXPAND_STEP_LINES: usize = 20;

/// Half-open slices of a file's full-context line list, sorted and disjoint.
type ExpandRegions = Vec<(usize, usize)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExpandDir {
    /// Reveal lines directly above the hunk below the gap.
    Up,
    /// Reveal lines directly below the hunk above the gap.
    Down,
    /// Reveal the whole gap, up to the neighbouring hunk or file boundary.
    All,
}

/// What the user clicked, in the coordinates of what was on screen when they
/// clicked it.
#[derive(Clone, PartialEq, Eq, Debug)]
enum ExpandAction {
    /// `gap` is the index of the rendered hunk *below* the boundary, so the
    /// gap after the last hunk is `hunks.len()`.
    Gap {
        path: String,
        gap: usize,
        dir: ExpandDir,
    },
    All {
        path: String,
    },
    Collapse {
        path: String,
    },
}

/// The same request, named so it still means the same boundary later.
///
/// Revealing context merges neighbouring regions, so a rendered ordinal stops
/// addressing the boundary it was taken from as soon as anything above it
/// merges. That is survivable while a click is applied immediately, but not
/// for the clicks queued behind a full-context read: the first replayed action
/// can merge the regions the rest are counted against. The base hunk below a
/// boundary never moves, so name it by that.
#[derive(Clone, PartialEq, Eq, Debug)]
enum ExpandTarget {
    Gap {
        path: String,
        base_hunk: usize,
        dir: ExpandDir,
    },
    All {
        path: String,
    },
    Collapse {
        path: String,
    },
}

impl ExpandTarget {
    fn path(&self) -> &str {
        match self {
            Self::Gap { path, .. } | Self::All { path } | Self::Collapse { path } => path,
        }
    }
}

/// Whether the full-context read that backs expansion is available.
#[derive(Clone, PartialEq, Eq, Debug)]
enum DiffExpandStatus {
    /// Not requested yet — the first expander click fetches it.
    Idle,
    Pending,
    Ready,
    Failed(String),
}

/// What the renderers need to know about one file's expansion state.
#[derive(Clone, PartialEq, Eq, Debug)]
struct FileExpandUi {
    /// False when omitted context cannot be sourced for this file — it is
    /// binary, it has no textual hunks, or the full-context read disagrees
    /// with the hunks on screen. No expander is offered in that case rather
    /// than one that would do nothing.
    expandable: bool,
    /// Whether this file currently shows more than the hunks git gave it.
    expanded: bool,
    /// Lines omitted after the last rendered hunk, or `None` while the
    /// full-context read has not landed and the file's length is unknown.
    trailing_gap: Option<usize>,
}

/// Expansion controls and state, published to the whole diff subtree by
/// `DiffContent`. Absent from context entirely when this diff cannot expand
/// (a frozen review snapshot, which has no project identity to refetch with).
#[derive(Clone)]
struct DiffExpandUi {
    status: Memo<DiffExpandStatus>,
    per_file: Memo<Arc<std::collections::HashMap<String, FileExpandUi>>>,
    act: Arc<dyn Fn(ExpandAction) + Send + Sync>,
}

/// A full-context file's lines, in order. `-U9999999` yields one hunk per
/// file, but concatenating is correct for any hunk count.
fn full_context_lines(file: &ProjectGitDiffFile) -> Vec<ProjectGitDiffLine> {
    file.hunks
        .iter()
        .flat_map(|hunk| hunk.lines.iter().cloned())
        .collect()
}

/// Locate each of `base`'s hunks inside the full-context line list, returning
/// one half-open range per hunk.
///
/// Returns `None` when the two reads disagree — the file changed between them,
/// or git produced something we cannot line up. Declining is the only honest
/// answer: revealing lines from a different version of the file would put text
/// on screen that was never at those line numbers.
///
/// Matching every hunk is not enough on its own: a change the hunks do not
/// know about, in a part of the file they do not cover, also means the diff
/// moved on. Expanding from that read would render a change the payload never
/// reported while the hunk still carries the id of a *differently numbered*
/// server-side hunk, so its stage button would stage something other than what
/// it is attached to. Every line outside the located hunks must therefore be
/// unchanged context.
fn locate_base_regions(
    base: &ProjectGitDiffFile,
    full: &[ProjectGitDiffLine],
) -> Option<ExpandRegions> {
    let mut by_new: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    let mut by_old: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (index, line) in full.iter().enumerate() {
        if let Some(number) = line.new_line_number {
            by_new.entry(number).or_insert(index);
        }
        if let Some(number) = line.old_line_number {
            by_old.entry(number).or_insert(index);
        }
    }

    let mut regions: ExpandRegions = Vec::with_capacity(base.hunks.len());
    let mut previous_end = 0usize;
    for hunk in &base.hunks {
        let first = hunk.lines.first()?;
        let start = match (first.new_line_number, first.old_line_number) {
            (Some(number), _) => *by_new.get(&number)?,
            (None, Some(number)) => *by_old.get(&number)?,
            (None, None) => return None,
        };
        let end = start.checked_add(hunk.lines.len())?;
        if end > full.len() || start < previous_end || full[start..end] != hunk.lines[..] {
            return None;
        }
        regions.push((start, end));
        previous_end = end;
    }

    let changed = |lines: &[ProjectGitDiffLine]| {
        lines
            .iter()
            .any(|line| line.kind != ProjectGitDiffLineKind::Context)
    };
    let mut covered = 0usize;
    for &(start, end) in &regions {
        if changed(&full[covered..start]) {
            return None;
        }
        covered = end;
    }
    if changed(&full[covered..]) {
        return None;
    }
    Some(regions)
}

/// Sort, union, and merge touching regions. Regions that merely touch are
/// merged too: nothing is omitted between them, so rendering a separator
/// there would claim context is hidden when none is.
fn normalize_expand_regions(mut regions: ExpandRegions) -> ExpandRegions {
    regions.retain(|(start, end)| start < end);
    regions.sort_unstable();
    let mut merged: ExpandRegions = Vec::with_capacity(regions.len());
    for (start, end) in regions {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Grow the region(s) touching the boundary above rendered hunk `gap`.
///
/// A directional step stops at the boundary's own gap. It is offered as
/// "reveal N more lines" of *this* gap, so running past the neighbouring hunk
/// into the context beyond it would reveal lines the control never claimed —
/// and more than the "Expand N lines" button beside it offers.
fn apply_expand(regions: &mut ExpandRegions, gap: usize, dir: ExpandDir, total: usize) {
    match dir {
        ExpandDir::Up => {
            let floor = gap
                .checked_sub(1)
                .and_then(|index| regions.get(index))
                .map_or(0, |region| region.1);
            if let Some(region) = regions.get_mut(gap) {
                region.0 = region.0.saturating_sub(EXPAND_STEP_LINES).max(floor);
            }
        }
        ExpandDir::Down => {
            let ceiling = regions.get(gap).map_or(total, |region| region.0);
            if let Some(index) = gap.checked_sub(1)
                && let Some(region) = regions.get_mut(index)
            {
                region.1 = region.1.saturating_add(EXPAND_STEP_LINES).min(ceiling);
            }
        }
        ExpandDir::All => {
            let below_start = regions.get(gap).map(|region| region.0);
            match (gap.checked_sub(1), below_start) {
                // Between two hunks, or after the last one: grow the hunk
                // above until it meets its neighbour / the end of the file.
                (Some(index), below) => {
                    if let Some(region) = regions.get_mut(index) {
                        region.1 = below.unwrap_or(total);
                    }
                }
                // Above the first hunk: grow it up to the start of the file.
                (None, Some(_)) => {
                    if let Some(region) = regions.get_mut(0) {
                        region.0 = 0;
                    }
                }
                (None, None) => {}
            }
        }
    }
    *regions = normalize_expand_regions(std::mem::take(regions));
}

/// Build the hunks to render for `regions`, plus the number of lines still
/// omitted after the last one.
///
/// A region that still covers exactly one original hunk keeps that hunk's
/// `hunk_id`, so "stage hunk" keeps addressing the same server-side hunk. A
/// region that has merged several of them gets an empty id and no stage
/// button: it is no longer a hunk git would stage.
fn build_expanded_hunks(
    base: &ProjectGitDiffFile,
    full: &[ProjectGitDiffLine],
    base_regions: &ExpandRegions,
    regions: &ExpandRegions,
) -> (Vec<ProjectGitDiffHunk>, usize) {
    let mut hunks = Vec::with_capacity(regions.len());
    let mut previous_end = 0usize;
    for &(start, end) in regions {
        let covered: Vec<usize> = base_regions
            .iter()
            .enumerate()
            .filter(|&(_, &(base_start, base_end))| base_start >= start && base_end <= end)
            .map(|(index, _)| index)
            .collect();
        // Untouched region: reuse the payload's own hunk verbatim so an
        // un-expanded file renders exactly what it renders today.
        if let [index] = covered[..]
            && base_regions[index] == (start, end)
        {
            hunks.push(base.hunks[index].clone());
            previous_end = end;
            continue;
        }
        let lines = full[start..end].to_vec();
        let old_numbers: Vec<u32> = lines
            .iter()
            .filter_map(|line| line.old_line_number)
            .collect();
        let new_numbers: Vec<u32> = lines
            .iter()
            .filter_map(|line| line.new_line_number)
            .collect();
        hunks.push(ProjectGitDiffHunk {
            hunk_id: match covered[..] {
                [index] => base.hunks[index].hunk_id.clone(),
                _ => String::new(),
            },
            old_start: old_numbers.first().copied().unwrap_or(0),
            old_count: old_numbers.len() as u32,
            new_start: new_numbers.first().copied().unwrap_or(0),
            new_count: new_numbers.len() as u32,
            lines,
        });
        previous_end = end;
    }
    (hunks, full.len().saturating_sub(previous_end))
}

/// A rendered row used to hold the viewport still while rows are inserted
/// around it: enough to find the same row again after the re-render, where it
/// sat relative to the top of the scrollport, and which virtual-scroll row it
/// was. The row index is what makes the correction survive a large expansion:
/// a virtualized file renders only a window around the current scroll
/// position, so revealing several hundred lines above the viewport moves the
/// anchored row out of the document entirely and leaves nothing to measure.
#[derive(Clone, PartialEq)]
struct DiffScrollAnchor {
    path: String,
    side: String,
    line: u32,
    offset: f64,
    row: Option<usize>,
}

impl DiffScrollAnchor {
    fn selector(&self) -> String {
        format!(
            ".diff-file[data-diff-path=\"{}\"] \
             .diff-line[data-anchor-side=\"{}\"][data-anchor-line=\"{}\"]",
            escape_css_string(&self.path),
            escape_css_string(&self.side),
            self.line,
        )
    }
}

fn escape_css_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The virtual-scroll row index of the row an anchor names, derived from the
/// same row model the spacers are sized from (`rendered_rows_for_file`).
///
/// Revealed lines are always context, and a context line occupies one row in
/// both layouts, so a unified-mode walk answers for side-by-side too.
fn anchor_row_index(
    files: &[ExpandedDiffFile],
    context_mode: DiffContextMode,
    anchor: &DiffScrollAnchor,
) -> Option<usize> {
    let mut row = 0usize;
    for entry in files {
        if entry.file.relative_path != anchor.path {
            row += rendered_rows_for_file(
                &entry.file,
                context_mode,
                entry.ui.shows_trailing_boundary(context_mode),
            );
            continue;
        }
        row += 1; // the file header
        for hunk in &entry.file.hunks {
            if context_mode == DiffContextMode::Hunks {
                row += 1; // the hunk header
            }
            for line in &hunk.lines {
                let number = match anchor.side.as_str() {
                    "old" => line.old_line_number,
                    _ => line.new_line_number,
                };
                if number == Some(anchor.line) {
                    return Some(row);
                }
                row += 1;
            }
        }
        return None;
    }
    None
}

/// The first row at or below the top of the scrollport, if any. Revealing
/// context inserts rows above it, which is exactly the case where holding the
/// viewport still matters — the user asked to see more of the same code, not
/// to be moved somewhere else in the file.
fn capture_diff_scroll_anchor(
    scrollport: &web_sys::Element,
    files: &[ExpandedDiffFile],
    context_mode: DiffContextMode,
) -> Option<DiffScrollAnchor> {
    let viewport_top = scrollport.get_bounding_client_rect().top();
    let rows = scrollport.query_selector_all(".diff-line").ok()?;
    for index in 0..rows.length() {
        let row: web_sys::Element = rows.item(index)?.dyn_into().ok()?;
        let rect = row.get_bounding_client_rect();
        if rect.bottom() <= viewport_top {
            continue;
        }
        let path = row
            .closest(".diff-file")
            .ok()
            .flatten()
            .and_then(|file| file.get_attribute("data-diff-path"))?;
        let side = row.get_attribute("data-anchor-side")?;
        let line = row
            .get_attribute("data-anchor-line")
            .filter(|line| !line.is_empty())?
            .parse::<u32>()
            .ok()?;
        let mut anchor = DiffScrollAnchor {
            path,
            side,
            line,
            offset: rect.top() - viewport_top,
            row: None,
        };
        anchor.row = anchor_row_index(files, context_mode, &anchor);
        return Some(anchor);
    }
    None
}

/// Put the anchored row back where it was. Returns false when it could only
/// be approximated from the row model because the row is not in the document
/// — a virtualized file renders a window around the current scroll position,
/// and a large expansion moves the row out of it.
fn restore_diff_scroll_anchor(
    scrollport: &web_sys::Element,
    scroll_top: RwSignal<f64>,
    anchor: &DiffScrollAnchor,
    files: &[ExpandedDiffFile],
    context_mode: DiffContextMode,
) -> Result<bool, String> {
    if let Ok(Some(row)) = scrollport.query_selector(&anchor.selector()) {
        let viewport_top = scrollport.get_bounding_client_rect().top();
        let drift = (row.get_bounding_client_rect().top() - viewport_top) - anchor.offset;
        if drift.abs() >= 0.5 {
            scrollport.set_scroll_top(scrollport.scroll_top() + drift.round() as i32);
            scroll_top.set(scrollport.scroll_top() as f64);
        }
        return Ok(true);
    }
    // Nothing to measure, but the row model knows which row the anchor became,
    // and every row inserted between the two positions is a revealed context
    // line one row tall. Scrolling by that much brings the row back inside the
    // window, where the next pass can measure it exactly.
    let (Some(before), Some(after)) = (anchor.row, anchor_row_index(files, context_mode, anchor))
    else {
        return Ok(true);
    };
    let shift = (after as f64 - before as f64) * measured_code_line_height(scrollport)?;
    if shift != 0.0 {
        scrollport.set_scroll_top(scrollport.scroll_top() + shift.round() as i32);
        scroll_top.set(scrollport.scroll_top() as f64);
    }
    Ok(false)
}

/// The scrollport element, or `None` once this diff is gone.
fn diff_scrollport_element(scroll_ref: NodeRef<leptos::html::Div>) -> Option<web_sys::Element> {
    scroll_ref
        .try_get_untracked()
        .flatten()
        .map(|element| (*element).clone().unchecked_into())
}

/// Where the viewport is before an expansion moves the rows under it.
fn capture_expansion_anchor(
    scroll_ref: NodeRef<leptos::html::Div>,
    expanded_files: Memo<Arc<Vec<ExpandedDiffFile>>>,
    context_mode: DiffContextMode,
) -> Option<DiffScrollAnchor> {
    let element = diff_scrollport_element(scroll_ref)?;
    let files = expanded_files.try_get_untracked()?;
    capture_diff_scroll_anchor(&element, &files, context_mode)
}

/// Put it back there now that the expansion has been applied.
fn restore_expansion_anchor(
    scroll: DiffScroll,
    expanded_files: Memo<Arc<Vec<ExpandedDiffFile>>>,
    context_mode: DiffContextMode,
    anchor: Option<DiffScrollAnchor>,
) {
    let Some(anchor) = anchor else { return };
    schedule_anchor_restore_pass(scroll, expanded_files, context_mode, anchor, 1);
}

fn schedule_anchor_restore_pass(
    scroll: DiffScroll,
    expanded_files: Memo<Arc<Vec<ExpandedDiffFile>>>,
    context_mode: DiffContextMode,
    anchor: DiffScrollAnchor,
    retries: u8,
) {
    request_animation_frame(move || {
        let Some(body) = scroll.body_ref.try_get_untracked().flatten() else {
            return;
        };
        // Expansion can grow a pinned body before ResizeObserver publishes its
        // native extent. Commit that extent before setting a target offset.
        scroll.content_height.set(body.offset_height() as f64);
        spawn_local(async move {
            leptos::task::tick().await;
            let (Some(files), Some(scrollport)) = (
                expanded_files.try_get_untracked(),
                diff_scrollport_element(scroll.scroll_ref),
            ) else {
                return;
            };
            match restore_diff_scroll_anchor(
                &scrollport,
                scroll.scroll_top,
                &anchor,
                &files,
                context_mode,
            ) {
                Ok(true) => return,
                Ok(false) if retries == 0 => return,
                Ok(false) => {}
                Err(error) => {
                    crate::components::header::report_user_error(error);
                    return;
                }
            }
            schedule_anchor_restore_pass(scroll, expanded_files, context_mode, anchor, retries - 1);
        });
    });
}

/// Identity needed to issue the full-context read that backs expansion for one
/// diff. Absent for a frozen review snapshot: it carries no project to refetch
/// from, so those diffs offer no expansion rather than a control that cannot
/// work.
#[derive(Clone)]
struct DiffExpandContext {
    host_id: String,
    project_id: ProjectId,
    key: crate::state::DiffKey,
    root: ProjectRootPath,
    scope: ProjectDiffScope,
    revision: ProjectDiffRevision,
    path: Option<String>,
}

#[derive(Clone, PartialEq)]
enum MarkdownDisplay {
    Source,
    Document,
    Loading,
    Error(String),
}

/// One file as it is currently rendered, plus what its expand controls need.
#[derive(Clone, PartialEq)]
struct ExpandedDiffFile {
    markdown: MarkdownDisplay,
    file: ProjectGitDiffFile,
    ui: FileExpandUi,
}

impl ExpandedDiffFile {
    fn source_hunks(&self) -> &[ProjectGitDiffHunk] {
        if self.markdown == MarkdownDisplay::Source {
            searchable_hunks(&self.file)
        } else {
            &[]
        }
    }
}

fn source_line_index(
    files: &[ExpandedDiffFile],
    path: &str,
    side: ReviewDiffSide,
    number: u32,
) -> Option<usize> {
    files
        .iter()
        .flat_map(|entry| {
            entry
                .source_hunks()
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .map(|line| (&entry.file.relative_path, line))
        })
        .position(|(file, line)| {
            file == path
                && match side {
                    ReviewDiffSide::Old => line.old_line_number == Some(number),
                    ReviewDiffSide::New => line.new_line_number == Some(number),
                }
        })
}

impl FileExpandUi {
    /// Whether a boundary row belongs below this file's last hunk.
    fn shows_trailing_boundary(&self, context_mode: DiffContextMode) -> bool {
        context_mode == DiffContextMode::Hunks
            && self.expandable
            && self.trailing_gap.is_some_and(|gap| gap > 0)
    }
}

/// Derive the hunks to render for one file from its hunk-mode payload, the
/// full-context read (when it has landed), and the regions the user revealed.
fn expand_one_file(
    base: &ProjectGitDiffFile,
    source: Option<&crate::state::DiffExpandSource>,
    regions_by_path: &std::collections::HashMap<String, ExpandRegions>,
    reveal_document: bool,
) -> ExpandedDiffFile {
    // Binary blobs, unmerged files, and files with no textual hunks have no
    // omitted context to reveal, and nothing to anchor a region to.
    let renderable = !base.is_binary && !base.unmerged && !base.hunks.is_empty();
    let located = source
        .filter(|source| !source.pending && source.error.is_none())
        .and_then(|source| {
            let full = source
                .files
                .iter()
                .find(|file| file.relative_path == base.relative_path)
                .map(full_context_lines)?;
            let base_regions = locate_base_regions(base, &full)?;
            Some((full, base_regions))
        });

    let Some((full, base_regions)) = located else {
        // A read that landed but does not line up with the hunks on screen
        // means the file changed underneath the diff. Withdraw the controls
        // rather than reveal lines from a different version of the file.
        let source_settled = source.is_some_and(|source| !source.pending && source.error.is_none());
        // The same evidence condemns the stage button. `hunk_id` addresses the
        // server's hunk by position, and a file that moved on has had its
        // hunks renumbered, so staging this row would stage whatever now sits
        // at that index. Drop the id — the renderer already treats an id-less
        // hunk as unstageable — and let the refresh restore it.
        let moved_on = renderable && source_settled;
        return ExpandedDiffFile {
            markdown: MarkdownDisplay::Source,
            file: if moved_on {
                ProjectGitDiffFile {
                    hunks: base
                        .hunks
                        .iter()
                        .map(|hunk| ProjectGitDiffHunk {
                            hunk_id: String::new(),
                            ..hunk.clone()
                        })
                        .collect(),
                    ..base.clone()
                }
            } else {
                base.clone()
            },
            ui: FileExpandUi {
                expandable: renderable && !source_settled,
                expanded: false,
                trailing_gap: None,
            },
        };
    };

    // Include all context without merging the original stage targets. Each
    // region covers one verified server hunk up to the start of the next.
    let regions = if reveal_document {
        let mut regions = Vec::with_capacity(base_regions.len());
        let mut start = 0;
        for &(next, _) in base_regions.iter().skip(1) {
            regions.push((start, next));
            start = next;
        }
        regions.push((start, full.len()));
        regions
    } else {
        regions_by_path
            .get(&base.relative_path)
            .cloned()
            .unwrap_or_else(|| base_regions.clone())
    };
    let (hunks, trailing_gap) = build_expanded_hunks(base, &full, &base_regions, &regions);
    ExpandedDiffFile {
        markdown: MarkdownDisplay::Source,
        file: ProjectGitDiffFile {
            hunks,
            ..base.clone()
        },
        ui: FileExpandUi {
            expandable: renderable,
            expanded: regions != base_regions,
            trailing_gap: Some(trailing_gap),
        },
    }
}

/// Fold one user action into `expansions`. Returns false when the
/// full-context read cannot back it, in which case nothing is changed.
fn apply_expand_action(
    base_files: &[ProjectGitDiffFile],
    source: &crate::state::DiffExpandSource,
    expansions: RwSignal<std::collections::HashMap<String, ExpandRegions>>,
    target: &ExpandTarget,
) -> bool {
    let path = target.path();
    let Some(base) = base_files
        .iter()
        .find(|file| file.relative_path == path)
        .filter(|file| !file.hunks.is_empty())
    else {
        return false;
    };
    let Some(full) = source
        .files
        .iter()
        .find(|file| file.relative_path == path)
        .map(full_context_lines)
    else {
        return false;
    };
    let Some(base_regions) = locate_base_regions(base, &full) else {
        return false;
    };
    let total = full.len();
    match target {
        ExpandTarget::Collapse { .. } => expansions.update(|regions| {
            regions.remove(path);
        }),
        ExpandTarget::All { .. } => expansions.update(|regions| {
            regions.insert(path.to_owned(), normalize_expand_regions(vec![(0, total)]));
        }),
        ExpandTarget::Gap { base_hunk, dir, .. } => expansions.update(|regions| {
            let file_regions = regions
                .entry(path.to_owned())
                .or_insert_with(|| base_regions.clone());
            if let Some(gap) = gap_above_base_hunk(file_regions, &base_regions, *base_hunk) {
                apply_expand(file_regions, gap, *dir, total);
            }
        }),
    }
    true
}

/// Which base hunk sits directly below rendered boundary `gap`.
fn base_hunk_below_gap(regions: &ExpandRegions, base_regions: &ExpandRegions, gap: usize) -> usize {
    let Some(region) = regions.get(gap) else {
        return base_regions.len();
    };
    base_regions
        .iter()
        .position(|base| region.0 <= base.0 && base.1 <= region.1)
        .unwrap_or(base_regions.len())
}

/// Which rendered boundary now sits directly above base hunk `base_hunk`, or
/// `None` if there is no longer a boundary there.
///
/// A boundary only survives while its hunk still starts a rendered region.
/// Once an earlier expansion has merged the two hunks either side of it, the
/// gap it named is revealed and gone — and the region now containing the hunk
/// begins somewhere else entirely, so resolving to that region's own boundary
/// would expand a gap the user never clicked on.
fn gap_above_base_hunk(
    regions: &ExpandRegions,
    base_regions: &ExpandRegions,
    base_hunk: usize,
) -> Option<usize> {
    let Some(base) = base_regions.get(base_hunk) else {
        return Some(regions.len());
    };
    let index = regions
        .iter()
        .position(|region| region.0 <= base.0 && base.1 <= region.1)?;
    let region = regions[index];
    let first = base_regions
        .iter()
        .position(|candidate| region.0 <= candidate.0 && candidate.1 <= region.1)?;
    (first == base_hunk).then_some(index)
}

/// Re-express a click on a rendered boundary as the base hunk below it, so the
/// request survives any merging that happens before it is applied.
fn resolve_expand_target(
    base_files: &[ProjectGitDiffFile],
    source: Option<&crate::state::DiffExpandSource>,
    expansions: RwSignal<std::collections::HashMap<String, ExpandRegions>>,
    action: ExpandAction,
) -> ExpandTarget {
    let (path, gap, dir) = match action {
        ExpandAction::All { path } => return ExpandTarget::All { path },
        ExpandAction::Collapse { path } => return ExpandTarget::Collapse { path },
        ExpandAction::Gap { path, gap, dir } => (path, gap, dir),
    };
    // Nothing revealed for this file yet — every rendered boundary is still
    // the base one it was built from.
    let Some(regions) = expansions.with_untracked(|map| map.get(&path).cloned()) else {
        return ExpandTarget::Gap {
            path,
            base_hunk: gap,
            dir,
        };
    };
    let base_regions = source
        .filter(|source| !source.pending && source.error.is_none())
        .and_then(|source| {
            let base = base_files.iter().find(|file| file.relative_path == path)?;
            let full = source
                .files
                .iter()
                .find(|file| file.relative_path == path)
                .map(full_context_lines)?;
            locate_base_regions(base, &full)
        });
    let base_hunk = match base_regions {
        Some(base_regions) => base_hunk_below_gap(&regions, &base_regions, gap),
        None => gap,
    };
    ExpandTarget::Gap {
        path,
        base_hunk,
        dir,
    }
}

/// Dispatch the full-context read for a diff, unless one is already in flight
/// or has already landed. Addressed to the diff's *own* project stream, with
/// the same root/scope/revision/path as the hunks on screen — that identity is
/// what makes the revealed lines the right ones.
fn request_expand_source(state: &AppState, expand: &DiffExpandContext) {
    let settled = state.diff_expand_sources.with_untracked(|sources| {
        sources
            .get(&expand.key)
            .is_some_and(|source| source.pending || source.error.is_none())
    });
    if settled {
        return;
    }
    let request_id = crate::state::next_client_request_id("project-diff-expand");
    state.diff_expand_request_ids.update(|requests| {
        requests.insert(expand.key.clone(), request_id.clone());
    });
    state.diff_expand_sources.update(|sources| {
        sources.insert(
            expand.key.clone(),
            crate::state::DiffExpandSource {
                pending: true,
                error: None,
                files: Vec::new(),
            },
        );
    });

    let payload = ProjectReadDiffPayload {
        request_id: Some(request_id.clone()),
        root: expand.root.clone(),
        scope: expand.scope,
        revision: expand.revision.clone(),
        path: expand.path.clone(),
        context_mode: DiffContextMode::FullFile,
        // The diff on screen stays in hunk mode: this read must not become
        // what the connection's automatic refreshes deliver.
        out_of_band: true,
    };
    let stream = StreamPath(format!("/project/{}", expand.project_id.0));
    let host_id = expand.host_id.clone();
    let key = expand.key.clone();
    let state = state.clone();
    spawn_local(async move {
        let Err(error) = crate::send::send_frame_unreported(
            &host_id,
            stream,
            FrameKind::ProjectReadDiff,
            &payload,
        )
        .await
        else {
            return;
        };
        log::error!("failed to send full-context ProjectReadDiff: {error}");
        let is_current = state
            .diff_expand_request_ids
            .with_untracked(|requests| requests.get(&key) == Some(&request_id));
        if !is_current {
            return;
        }
        state.diff_expand_request_ids.update(|requests| {
            requests.remove(&key);
        });
        state.diff_expand_sources.update(|sources| {
            sources.insert(
                key.clone(),
                crate::state::DiffExpandSource {
                    pending: false,
                    error: Some(error.clone()),
                    files: Vec::new(),
                },
            );
        });
    });
}

/// Lines omitted immediately above `hunk`. Context is identical on both sides
/// of a diff, so the two sides always agree; taking the larger keeps the
/// answer right for a pure add or delete, where one side has no line numbers
/// at all.
fn gap_above_hunk(previous: Option<&ProjectGitDiffHunk>, hunk: &ProjectGitDiffHunk) -> usize {
    let side_gap = |start: u32, previous_end: Option<u32>| match previous_end {
        Some(end) => (start as usize).saturating_sub(end as usize),
        None => (start as usize).saturating_sub(1),
    };
    let old_gap = side_gap(
        hunk.old_start,
        previous.map(|hunk| hunk.old_start + hunk.old_count),
    );
    let new_gap = side_gap(
        hunk.new_start,
        previous.map(|hunk| hunk.new_start + hunk.new_count),
    );
    old_gap.max(new_gap)
}

fn fmt_line_range(start: u32, count: u32) -> String {
    if count == 0 {
        "—".to_string()
    } else if count == 1 {
        start.to_string()
    } else {
        format!("{}-{}", start, start + count - 1)
    }
}

fn hunk_header_label(hunk: &ProjectGitDiffHunk) -> String {
    let old = fmt_line_range(hunk.old_start, hunk.old_count);
    let new = fmt_line_range(hunk.new_start, hunk.new_count);
    format!("Lines {old} → {new}")
}

/// One file's expansion state, or `None` when this diff cannot reveal omitted
/// context at all.
fn file_expand_ui(ui: &DiffExpandUi, relative_path: &str) -> Option<FileExpandUi> {
    ui.per_file.with(|files| files.get(relative_path).cloned())
}

/// The controls rendered at one omitted-context boundary. `gap` is the index
/// of the rendered hunk *below* the boundary, so the boundary after the last
/// hunk is `hunks.len()` and `has_hunk_below` is false there.
///
/// Both directional controls fill the same gap — "up" reveals the lines just
/// above the hunk below the boundary, "down" the lines just below the hunk
/// above it — so a boundary between two hunks offers both, while the file's
/// first and last boundaries offer only the direction that exists.
fn gap_expander_view(
    relative_path: &str,
    gap: usize,
    omitted: usize,
    has_hunk_below: bool,
) -> Option<AnyView> {
    let ui = use_context::<DiffExpandUi>()?;
    if omitted == 0 {
        return None;
    }
    let path = relative_path.to_owned();
    let has_hunk_above = gap > 0;
    Some(
        view! {
            <span class="diff-expand-controls">
                {move || {
                    if !file_expand_ui(&ui, &path).is_some_and(|file| file.expandable) {
                        return None;
                    }
                    let step = EXPAND_STEP_LINES.min(omitted);
                    let act_up = ui.act.clone();
                    let act_down = ui.act.clone();
                    let act_all = ui.act.clone();
                    let path_up = path.clone();
                    let path_down = path.clone();
                    let path_all = path.clone();
                    let status = ui.status.get();
                    Some(view! {
                        <>
                            {has_hunk_below.then(|| view! {
                                <button
                                    class="diff-expand-btn"
                                    title=format!("Reveal {step} more lines above this hunk")
                                    data-test="diff-expand-up"
                                    on:click=move |ev: web_sys::MouseEvent| {
                                        ev.stop_propagation();
                                        act_up(ExpandAction::Gap {
                                            path: path_up.clone(),
                                            gap,
                                            dir: ExpandDir::Up,
                                        });
                                    }
                                >
                                    "\u{2191}"
                                </button>
                            })}
                            {has_hunk_above.then(|| view! {
                                <button
                                    class="diff-expand-btn"
                                    title=format!("Reveal {step} more lines below the previous hunk")
                                    data-test="diff-expand-down"
                                    on:click=move |ev: web_sys::MouseEvent| {
                                        ev.stop_propagation();
                                        act_down(ExpandAction::Gap {
                                            path: path_down.clone(),
                                            gap,
                                            dir: ExpandDir::Down,
                                        });
                                    }
                                >
                                    "\u{2193}"
                                </button>
                            })}
                            <button
                                class="diff-expand-btn diff-expand-btn-all"
                                title="Reveal every line hidden at this boundary"
                                data-test="diff-expand-gap-all"
                                on:click=move |ev: web_sys::MouseEvent| {
                                    ev.stop_propagation();
                                    act_all(ExpandAction::Gap {
                                        path: path_all.clone(),
                                        gap,
                                        dir: ExpandDir::All,
                                    });
                                }
                            >
                                {format!("Expand {omitted} lines")}
                            </button>
                            {match status {
                                DiffExpandStatus::Pending => Some(view! {
                                    <span class="diff-expand-note">"Loading context…"</span>
                                }.into_any()),
                                DiffExpandStatus::Failed(message) => Some(view! {
                                    <span
                                        class="diff-expand-note diff-expand-error"
                                        data-test="diff-expand-error"
                                    >
                                        {format!("Context unavailable: {message}")}
                                    </span>
                                }.into_any()),
                                _ => None,
                            }}
                        </>
                    })
                }}
            </span>
        }
        .into_any(),
    )
}

/// One `.diff-hunk-header` row: the line-range label, the expand controls for
/// the boundary above this hunk, and the stage button.
fn hunk_header_view(
    previous: Option<&ProjectGitDiffHunk>,
    hunk: &ProjectGitDiffHunk,
    hi: usize,
    root: &ProjectRootPath,
    relative_path: &str,
    show_stage: bool,
) -> AnyView {
    let header = hunk_header_label(hunk);
    let omitted = gap_above_hunk(previous, hunk);
    let expander = gap_expander_view(relative_path, hi, omitted, true);
    // A region that merged several hunks is no longer a hunk the server can
    // stage on its own, so it carries no hunk id and offers no stage button.
    let stage_btn = (show_stage && !hunk.hunk_id.is_empty()).then(|| {
        let root = root.clone();
        let path = relative_path.to_owned();
        let hunk_id = hunk.hunk_id.clone();
        view! {
            <button
                class="diff-hunk-stage-btn"
                title="Stage hunk"
                on:click=move |_| stage_hunk(root.clone(), path.clone(), hunk_id.clone())
            >
                "+"
            </button>
        }
    });
    view! {
        <div class="diff-hunk-header" data-test="diff-hunk-header">
            <span class="diff-hunk-range">{header}</span>
            {expander}
            {stage_btn}
        </div>
    }
    .into_any()
}

/// Whether a trailing boundary row belongs below this file's last hunk.
fn has_trailing_gap(relative_path: &str) -> bool {
    use_context::<DiffExpandUi>()
        .and_then(|ui| {
            ui.per_file
                .with_untracked(|files| files.get(relative_path).cloned())
        })
        .is_some_and(|file| file.expandable && file.trailing_gap.is_some_and(|gap| gap > 0))
}

/// The boundary row below the last hunk, offering the context between it and
/// the end of the file. Only rendered once the full-context read has landed —
/// until then the file's length is unknown, and an expander that might reveal
/// nothing is worse than none. The file-level "Expand all context" action
/// reaches that region in the meantime.
fn gap_footer_view(relative_path: &str, hunk_count: usize) -> Option<AnyView> {
    let ui = use_context::<DiffExpandUi>()?;
    let file = file_expand_ui(&ui, relative_path)?;
    if !file.expandable {
        return None;
    }
    let omitted = file.trailing_gap.filter(|gap| *gap > 0)?;
    let expander = gap_expander_view(relative_path, hunk_count, omitted, false)?;
    Some(
        view! {
            <div class="diff-hunk-header diff-hunk-footer" data-test="diff-expand-footer">
                {expander}
            </div>
        }
        .into_any(),
    )
}

/// The file-level "Expand all context" / "Collapse context" pair rendered in
/// the file header.
fn file_expand_actions_view(relative_path: &str) -> Option<AnyView> {
    let ui = use_context::<DiffExpandUi>()?;
    let path = relative_path.to_owned();
    Some(
        view! {
            <span class="diff-file-expand-actions">
                {move || {
                    let file = file_expand_ui(&ui, &path)?;
                    if !file.expandable {
                        return None;
                    }
                    let act_all = ui.act.clone();
                    let act_collapse = ui.act.clone();
                    let path_all = path.clone();
                    let path_collapse = path.clone();
                    Some(view! {
                        <>
                            <button
                                class="diff-expand-btn"
                                title="Reveal the whole file as context around these changes"
                                data-test="diff-expand-all"
                                on:click=move |ev: web_sys::MouseEvent| {
                                    ev.stop_propagation();
                                    act_all(ExpandAction::All { path: path_all.clone() });
                                }
                            >
                                "Expand all context"
                            </button>
                            {file.expanded.then(|| view! {
                                <button
                                    class="diff-expand-btn"
                                    title="Return to the hunks git produced"
                                    data-test="diff-collapse-context"
                                    on:click=move |ev: web_sys::MouseEvent| {
                                        ev.stop_propagation();
                                        act_collapse(ExpandAction::Collapse {
                                            path: path_collapse.clone(),
                                        });
                                    }
                                >
                                    "Collapse context"
                                </button>
                            })}
                        </>
                    })
                }}
            </span>
        }
        .into_any(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffFileKind {
    PureAdd,
    PureDelete,
    Mixed,
}

fn classify_diff_file(file: &ProjectGitDiffFile) -> DiffFileKind {
    let mut has_added = false;
    let mut has_removed = false;
    for hunk in &file.hunks {
        for line in &hunk.lines {
            match line.kind {
                ProjectGitDiffLineKind::Added => has_added = true,
                ProjectGitDiffLineKind::Removed => has_removed = true,
                ProjectGitDiffLineKind::Context => {}
            }
        }
    }
    match (has_added, has_removed) {
        (true, false) => DiffFileKind::PureAdd,
        (false, true) => DiffFileKind::PureDelete,
        _ => DiffFileKind::Mixed,
    }
}

fn line_class(kind: ProjectGitDiffLineKind) -> &'static str {
    match kind {
        ProjectGitDiffLineKind::Context => "diff-line diff-line-context",
        ProjectGitDiffLineKind::Added => "diff-line diff-line-added",
        ProjectGitDiffLineKind::Removed => "diff-line diff-line-removed",
    }
}

fn line_prefix(kind: ProjectGitDiffLineKind) -> &'static str {
    match kind {
        ProjectGitDiffLineKind::Context => " ",
        ProjectGitDiffLineKind::Added => "+",
        ProjectGitDiffLineKind::Removed => "-",
    }
}

#[component]
fn UnifiedHunk(
    hunk: ProjectGitDiffHunk,
    /// The hunk rendered directly above this one, so the header knows how
    /// much context is omitted between them.
    #[prop(optional_no_strip)]
    previous_hunk: Option<ProjectGitDiffHunk>,
    hi: usize,
    context_mode: DiffContextMode,
    line_offset: usize,
    scope: ProjectDiffScope,
    root: ProjectRootPath,
    relative_path: String,
    #[prop(optional)] decorations: DiffDecorations,
) -> impl IntoView {
    let find = use_context::<FindState>();
    let show_header = context_mode == DiffContextMode::Hunks;
    let show_stage = scope == ProjectDiffScope::Unstaged;
    let header_view = show_header.then(|| {
        hunk_header_view(
            previous_hunk.as_ref(),
            &hunk,
            hi,
            &root,
            &relative_path,
            show_stage,
        )
    });
    let token_lines: Vec<Option<LineTokens>> = match syntax_for_path(&relative_path) {
        Some(syn) => compute_hunk_tokens(&hunk, syn),
        None => vec![None; hunk.lines.len()],
    };

    view! {
        <div class="diff-hunk">
            {header_view}
            {hunk.lines.into_iter().zip(token_lines).enumerate().map(|(i, (line, tokens))| {
                let search_idx = line_offset + i;
                let base_class = line_class(line.kind);
                let prefix = line_prefix(line.kind);
                let old_str = line.old_line_number.map(|n| n.to_string()).unwrap_or_default();
                let new_str = line.new_line_number.map(|n| n.to_string()).unwrap_or_default();
                let text = line.text;
                let find_for_class = find.clone();
                let find_for_text = find.clone();
                let kind = line.kind;
                let (anchor_side, anchor_line_no) = match kind {
                    ProjectGitDiffLineKind::Removed => (ReviewDiffSide::Old, line.old_line_number),
                    ProjectGitDiffLineKind::Added | ProjectGitDiffLineKind::Context => (
                        ReviewDiffSide::New,
                        line.new_line_number.or(line.old_line_number),
                    ),
                };
                let pointer_down_cb = decorations.gutter_pointer_down.clone();
                let extra_class_cb = decorations.line_extra_class.clone();
                let (old, new) = (line.old_line_number, line.new_line_number);
                let line_decoration_cb = decorations.decoration_below_line.clone();
                let class_root = root.clone();
                let class_path = relative_path.clone();
                let decoration_root = root.clone();
                let decoration_path = relative_path.clone();
                let pdown_root_old = root.clone();
                let pdown_path_old = relative_path.clone();
                let pdown_root_new = root.clone();
                let pdown_path_new = relative_path.clone();
                let line_class_closure = move || {
                    let mut s = diff_line_class(base_class, search_idx, &find_for_class);
                    if let (Some(cb), Some(n)) = (extra_class_cb.as_ref(), anchor_line_no)
                        && let Some(extra) =
                            cb(class_root.clone(), class_path.clone(), anchor_side, n)
                    {
                        s.push(' ');
                        s.push_str(extra);
                    }
                    s
                };
                let anchor_side_str = match anchor_side {
                    ReviewDiffSide::Old => "old",
                    ReviewDiffSide::New => "new",
                };
                let anchor_line_attr = anchor_line_no.map(|n| n.to_string()).unwrap_or_default();
                let anchor_old_line_attr = line
                    .old_line_number
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let anchor_new_line_attr = line
                    .new_line_number
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let pointer_active = pointer_down_cb.is_some() && anchor_line_no.is_some();
                let old_clickable = pointer_active && anchor_side == ReviewDiffSide::Old;
                let new_clickable = pointer_active && anchor_side == ReviewDiffSide::New;
                let old_class = if old_clickable {
                    "diff-gutter diff-gutter-old diff-gutter-clickable"
                } else {
                    "diff-gutter diff-gutter-old"
                };
                let new_class = if new_clickable {
                    "diff-gutter diff-gutter-new diff-gutter-clickable"
                } else {
                    "diff-gutter diff-gutter-new"
                };
                let cb_for_old = pointer_down_cb.clone();
                let cb_for_new = pointer_down_cb;
                view! {
                    <div
                        class=line_class_closure
                        data-find-idx=search_idx
                        data-anchor-side=anchor_side_str
                        data-anchor-line=anchor_line_attr
                        data-anchor-old-line=anchor_old_line_attr
                        data-anchor-new-line=anchor_new_line_attr
                    >
                        <span
                            class=old_class
                            data-line-num=old_str
                            on:pointerdown=move |ev: web_sys::PointerEvent| {
                                if !old_clickable { return; }
                                let Some(cb) = cb_for_old.as_ref() else { return };
                                let Some(n) = anchor_line_no else { return };
                                ev.prevent_default();
                                cb(pdown_root_old.clone(), pdown_path_old.clone(), ReviewDiffSide::Old, n);
                            }
                        ></span>
                        <span
                            class=new_class
                            data-line-num=new_str
                            on:pointerdown=move |ev: web_sys::PointerEvent| {
                                if !new_clickable { return; }
                                let Some(cb) = cb_for_new.as_ref() else { return };
                                let Some(n) = anchor_line_no else { return };
                                ev.prevent_default();
                                cb(pdown_root_new.clone(), pdown_path_new.clone(), ReviewDiffSide::New, n);
                            }
                        ></span>
                        <span class="diff-prefix" data-prefix=prefix></span>
                        {move || {
                            let result: AnyView = render_diff_text(&text, tokens.as_ref(), search_idx, &find_for_text);
                            result
                        }}
                    </div>
                    {move || line_decoration_cb.as_ref().and_then(|cb| {
                        cb(decoration_root.clone(), decoration_path.clone(), old, new)
                    })}
                }
            }).collect::<Vec<_>>()}
        </div>
    }
}

/// A single paired row in the side-by-side layout. Either side may be empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideBySideRow {
    pub left: Option<SideBySideCell>,
    pub right: Option<SideBySideCell>,
}

#[derive(Clone, Debug)]
pub struct SideBySideCell {
    pub kind: ProjectGitDiffLineKind,
    pub line_number: Option<u32>,
    pub text: String,
    /// Static snapshot of the cell's syntax tokens. Populated by the
    /// test-facing pairing helpers so existing tests keep working with
    /// plain values. The runtime renderer prefers `tokens_signal` if
    /// present so it can react to async tokenization landing.
    pub tokens: Option<LineTokens>,
    /// Reactive token slot used by the live renderer. `None` means
    /// "use `tokens` directly". `Some(signal)` means the row should
    /// read from the signal each render so worker-streamed chunks
    /// update only the affected rows instead of forcing a re-render
    /// of the whole window via a shared signal.
    pub tokens_signal: Option<ArcRwSignal<Option<LineTokens>>>,
}

impl PartialEq for SideBySideCell {
    fn eq(&self, other: &Self) -> bool {
        // Compare on user-visible content. `tokens_signal` carries
        // identity, not value, and `tokens` is a render-time cache —
        // either may legitimately differ between two cells that the
        // pairing layer treats as equivalent.
        self.kind == other.kind
            && self.line_number == other.line_number
            && self.text == other.text
            && self.tokens == other.tokens
    }
}

impl Eq for SideBySideCell {}

/// Convenience wrapper used by tests; pairs lines with no syntax tokens.
pub fn pair_lines_side_by_side(lines: Vec<ProjectGitDiffLine>) -> Vec<SideBySideRow> {
    let n = lines.len();
    pair_lines_side_by_side_with_tokens(lines, vec![None; n], vec![None; n])
}

/// Pair the lines of a single hunk into side-by-side rows, attaching the
/// matching old-side / new-side syntax tokens to each cell.
///
/// `old_tokens[i]` and `new_tokens[i]` correspond to `lines[i]`. For Removed
/// lines only `old_tokens[i]` should be `Some`; for Added only `new_tokens[i]`;
/// Context lines may have both populated (with potentially different state).
///
/// Pairing algorithm: walk lines in order; collect consecutive Removed into a
/// left-run and Added into a right-run. On a Context line (or end of hunk),
/// flush the runs: zip their overlap into paired rows and emit the remainder
/// as half-empty rows. Context lines become rows with text on both sides.
pub fn pair_lines_side_by_side_with_tokens(
    lines: Vec<ProjectGitDiffLine>,
    old_tokens: Vec<Option<LineTokens>>,
    new_tokens: Vec<Option<LineTokens>>,
) -> Vec<SideBySideRow> {
    debug_assert_eq!(lines.len(), old_tokens.len());
    debug_assert_eq!(lines.len(), new_tokens.len());

    type Entry = (ProjectGitDiffLine, Option<LineTokens>, Option<LineTokens>);

    let mut rows: Vec<SideBySideRow> = Vec::new();
    let mut removed: Vec<Entry> = Vec::new();
    let mut added: Vec<Entry> = Vec::new();

    let flush =
        |removed: &mut Vec<Entry>, added: &mut Vec<Entry>, rows: &mut Vec<SideBySideRow>| {
            let pair_count = removed.len().min(added.len());
            let rem_iter = std::mem::take(removed);
            let add_iter = std::mem::take(added);
            let mut rem_it = rem_iter.into_iter();
            let mut add_it = add_iter.into_iter();
            for _ in 0..pair_count {
                let (r, r_old, _r_new) = rem_it.next().expect("removed run underflow");
                let (a, _a_old, a_new) = add_it.next().expect("added run underflow");
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: r.kind,
                        line_number: r.old_line_number,
                        text: r.text,
                        tokens: r_old,
                        tokens_signal: None,
                    }),
                    right: Some(SideBySideCell {
                        kind: a.kind,
                        line_number: a.new_line_number,
                        text: a.text,
                        tokens: a_new,
                        tokens_signal: None,
                    }),
                });
            }
            for (r, r_old, _) in rem_it {
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: r.kind,
                        line_number: r.old_line_number,
                        text: r.text,
                        tokens: r_old,
                        tokens_signal: None,
                    }),
                    right: None,
                });
            }
            for (a, _, a_new) in add_it {
                rows.push(SideBySideRow {
                    left: None,
                    right: Some(SideBySideCell {
                        kind: a.kind,
                        line_number: a.new_line_number,
                        text: a.text,
                        tokens: a_new,
                        tokens_signal: None,
                    }),
                });
            }
        };

    for ((line, old_tok), new_tok) in lines.into_iter().zip(old_tokens).zip(new_tokens) {
        match line.kind {
            ProjectGitDiffLineKind::Removed => removed.push((line, old_tok, new_tok)),
            ProjectGitDiffLineKind::Added => added.push((line, old_tok, new_tok)),
            ProjectGitDiffLineKind::Context => {
                flush(&mut removed, &mut added, &mut rows);
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: ProjectGitDiffLineKind::Context,
                        line_number: line.old_line_number,
                        text: line.text.clone(),
                        tokens: old_tok,
                        tokens_signal: None,
                    }),
                    right: Some(SideBySideCell {
                        kind: ProjectGitDiffLineKind::Context,
                        line_number: line.new_line_number,
                        text: line.text,
                        tokens: new_tok,
                        tokens_signal: None,
                    }),
                });
            }
        }
    }
    flush(&mut removed, &mut added, &mut rows);
    rows
}

/// Side selector used when shipping a hunk to the worker. Each side is
/// a separate `HighlightFile` request because the parser state across
/// removed/added boundaries diverges between the two streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectGitDiffSide {
    Old,
    New,
}

/// Like `pair_lines_side_by_side_with_tokens` but the per-cell `tokens`
/// field stays None and `tokens_signal` carries the per-line reactive
/// handle. The render layer reads the signal at row-render time so
/// worker-streamed chunks update only the affected rows.
fn pair_lines_side_by_side_with_token_signals(
    lines: Vec<ProjectGitDiffLine>,
    old_signals: &[Option<ArcRwSignal<Option<LineTokens>>>],
    new_signals: &[Option<ArcRwSignal<Option<LineTokens>>>],
) -> Vec<SideBySideRow> {
    debug_assert_eq!(lines.len(), old_signals.len());
    debug_assert_eq!(lines.len(), new_signals.len());

    type Entry = (
        ProjectGitDiffLine,
        Option<ArcRwSignal<Option<LineTokens>>>,
        Option<ArcRwSignal<Option<LineTokens>>>,
    );

    let mut rows: Vec<SideBySideRow> = Vec::new();
    let mut removed: Vec<Entry> = Vec::new();
    let mut added: Vec<Entry> = Vec::new();

    let flush =
        |removed: &mut Vec<Entry>, added: &mut Vec<Entry>, rows: &mut Vec<SideBySideRow>| {
            let pair_count = removed.len().min(added.len());
            let rem_iter = std::mem::take(removed);
            let add_iter = std::mem::take(added);
            let mut rem_it = rem_iter.into_iter();
            let mut add_it = add_iter.into_iter();
            for _ in 0..pair_count {
                let (r, r_old, _r_new) = rem_it.next().expect("removed run underflow");
                let (a, _a_old, a_new) = add_it.next().expect("added run underflow");
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: r.kind,
                        line_number: r.old_line_number,
                        text: r.text,
                        tokens: None,
                        tokens_signal: r_old,
                    }),
                    right: Some(SideBySideCell {
                        kind: a.kind,
                        line_number: a.new_line_number,
                        text: a.text,
                        tokens: None,
                        tokens_signal: a_new,
                    }),
                });
            }
            for (r, r_old, _) in rem_it {
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: r.kind,
                        line_number: r.old_line_number,
                        text: r.text,
                        tokens: None,
                        tokens_signal: r_old,
                    }),
                    right: None,
                });
            }
            for (a, _, a_new) in add_it {
                rows.push(SideBySideRow {
                    left: None,
                    right: Some(SideBySideCell {
                        kind: a.kind,
                        line_number: a.new_line_number,
                        text: a.text,
                        tokens: None,
                        tokens_signal: a_new,
                    }),
                });
            }
        };

    for ((line, old_sig), new_sig) in lines
        .into_iter()
        .zip(old_signals.iter().cloned())
        .zip(new_signals.iter().cloned())
    {
        match line.kind {
            ProjectGitDiffLineKind::Removed => removed.push((line, old_sig, new_sig)),
            ProjectGitDiffLineKind::Added => added.push((line, old_sig, new_sig)),
            ProjectGitDiffLineKind::Context => {
                flush(&mut removed, &mut added, &mut rows);
                rows.push(SideBySideRow {
                    left: Some(SideBySideCell {
                        kind: ProjectGitDiffLineKind::Context,
                        line_number: line.old_line_number,
                        text: line.text.clone(),
                        tokens: None,
                        tokens_signal: old_sig,
                    }),
                    right: Some(SideBySideCell {
                        kind: ProjectGitDiffLineKind::Context,
                        line_number: line.new_line_number,
                        text: line.text,
                        tokens: None,
                        tokens_signal: new_sig,
                    }),
                });
            }
        }
    }
    flush(&mut removed, &mut added, &mut rows);
    rows
}

/// Ship one side of an ENTIRE FILE (all hunks at once) to the highlight
/// worker. The worker only tracks one active task — calling it per-hunk
/// would cancel earlier hunks before they emit chunks, leaving most of
/// the file uncolored. So we concatenate every included line into one
/// stream and ship a single request per side.
///
/// `hunk_signals[hi]` is the per-line signal slice for hunk `hi`; the
/// worker returns chunks indexed by stream-position, which we map back
/// to (hunk_idx, line_idx) via the parallel `stream_to_pos` table.
fn spawn_sbs_side_highlight(
    relative_path: String,
    hunks: &[ProjectGitDiffHunk],
    side: ProjectGitDiffSide,
    hunk_signals: &[Vec<Option<ArcRwSignal<Option<LineTokens>>>>],
    perf_key: String,
) {
    debug_assert_eq!(hunks.len(), hunk_signals.len());
    let mut stream_lines: Vec<String> = Vec::new();
    // Each entry: (hunk_idx, line_idx_within_hunk).
    let mut stream_to_pos: Vec<(usize, usize)> = Vec::new();
    for (hi, hunk) in hunks.iter().enumerate() {
        for (li, line) in hunk.lines.iter().enumerate() {
            let included = matches!(
                (side, line.kind),
                (ProjectGitDiffSide::Old, ProjectGitDiffLineKind::Removed)
                    | (ProjectGitDiffSide::Old, ProjectGitDiffLineKind::Context)
                    | (ProjectGitDiffSide::New, ProjectGitDiffLineKind::Added)
                    | (ProjectGitDiffSide::New, ProjectGitDiffLineKind::Context)
            );
            if included {
                stream_lines.push(line.text.clone());
                stream_to_pos.push((hi, li));
            }
        }
    }
    if stream_lines.is_empty() {
        return;
    }

    let key = perf_key;
    let task_t0 = crate::perf::now_ms();
    let side_tag = match side {
        ProjectGitDiffSide::Old => "old",
        ProjectGitDiffSide::New => "new",
    };
    let key_for_first = key.clone();
    let key_for_done = key.clone();
    let first_logged = std::rc::Rc::new(std::cell::Cell::new(false));
    let first_for_cb = first_logged.clone();
    let total_for_done = stream_lines.len();

    // Clone the nested signal vec once so the callback owns it.
    let signals_for_cb: Vec<Vec<Option<ArcRwSignal<Option<LineTokens>>>>> = hunk_signals.to_vec();
    let stream_to_pos_for_cb = stream_to_pos;

    if let Some(client) = crate::highlight_worker::shared() {
        let on_chunk = Box::new(move |start: usize, tokens: Vec<LineTokens>| {
            if !first_for_cb.get() {
                first_for_cb.set(true);
                let dt = crate::perf::now_ms() - task_t0;
                crate::perf::log_phase(
                    "diff_open",
                    "sbs_hl_first_chunk",
                    &key_for_first,
                    &format!(
                        " side={side_tag} through={} took={dt:.1}ms",
                        start + tokens.len()
                    ),
                );
            }
            for (offset, toks) in tokens.into_iter().enumerate() {
                let stream_idx = start + offset;
                let Some(&(hi, li)) = stream_to_pos_for_cb.get(stream_idx) else {
                    continue;
                };
                if let Some(Some(sig)) = signals_for_cb.get(hi).and_then(|h| h.get(li)) {
                    sig.set(Some(toks));
                }
            }
        });
        let on_done = Box::new(move || {
            let dt = crate::perf::now_ms() - task_t0;
            crate::perf::log_phase(
                "diff_open",
                "sbs_hl_finished",
                &key_for_done,
                &format!(" side={side_tag} lines={total_for_done} took={dt:.1}ms via=worker"),
            );
        });
        let syntax_name = syntax_token_for_path(&relative_path)
            .unwrap_or("")
            .to_owned();
        let theme_name = expect_context::<AppState>().syntax_theme.get_untracked();
        // Old and New are independent tasks for this file. The cleanup
        // below cancels only this side's task, so other mounted diff
        // files keep their highlighting work.
        let task_id = client.highlight_file_concurrent(
            if syntax_name.is_empty() {
                relative_path
            } else {
                syntax_name
            },
            theme_name,
            stream_lines,
            on_chunk,
            on_done,
        );
        on_cleanup(move || {
            if let Some(client) = crate::highlight_worker::shared() {
                client.cancel_task(task_id);
            }
        });
    } else {
        // No-worker fallback: tokenize on the main thread but yielding
        // between 50-line chunks so the UI doesn't lock up.
        let Some(syn) = syntax_for_path(&relative_path) else {
            return;
        };
        spawn_local(async move {
            next_macrotask().await;
            let mut hl = LineHighlighter::new(syn);
            const CHUNK: usize = 50;
            let mut i = 0usize;
            while i < stream_lines.len() {
                let end = (i + CHUNK).min(stream_lines.len());
                for (j, line) in stream_lines.iter().enumerate().take(end).skip(i) {
                    let toks = hl.highlight_one(line);
                    if let Some(&(hi, li)) = stream_to_pos_for_cb.get(j)
                        && let Some(Some(sig)) = signals_for_cb.get(hi).and_then(|h| h.get(li))
                    {
                        sig.set(Some(toks));
                    }
                }
                if !first_for_cb.get() {
                    first_for_cb.set(true);
                    let dt = crate::perf::now_ms() - task_t0;
                    crate::perf::log_phase(
                        "diff_open",
                        "sbs_hl_first_chunk",
                        &key_for_first,
                        &format!(" side={side_tag} through={end} took={dt:.1}ms via=fallback"),
                    );
                }
                i = end;
                next_macrotask().await;
            }
            let dt = crate::perf::now_ms() - task_t0;
            crate::perf::log_phase(
                "diff_open",
                "sbs_hl_finished",
                &key_for_done,
                &format!(" side={side_tag} lines={total_for_done} took={dt:.1}ms via=fallback"),
            );
        });
    }
}

/// Compute search indices for each cell in the paired side-by-side rows.
///
/// Returns `Vec<(Option<usize>, Option<usize>)>` — one entry per row,
/// giving the flat search index of the left and right cell respectively.
fn sbs_search_indices(
    lines: &[ProjectGitDiffLine],
    line_offset: usize,
) -> Vec<(Option<usize>, Option<usize>)> {
    // Partition original line indices by kind.
    let mut removed_idx: Vec<usize> = Vec::new();
    let mut added_idx: Vec<usize> = Vec::new();
    let mut context_idx: Vec<usize> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        match line.kind {
            ProjectGitDiffLineKind::Removed => removed_idx.push(line_offset + i),
            ProjectGitDiffLineKind::Added => added_idx.push(line_offset + i),
            ProjectGitDiffLineKind::Context => context_idx.push(line_offset + i),
        }
    }

    // Replay the same pairing logic to assign indices to rows.
    let rows = pair_lines_side_by_side(lines.to_vec());
    let mut ri = 0usize;
    let mut ai = 0usize;
    let mut ci = 0usize;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let is_context = row
            .left
            .as_ref()
            .is_some_and(|c| c.kind == ProjectGitDiffLineKind::Context);
        if is_context {
            let idx = context_idx.get(ci).copied();
            ci += 1;
            out.push((idx, idx));
        } else {
            let li = row.left.as_ref().and_then(|c| {
                if c.kind == ProjectGitDiffLineKind::Removed {
                    let idx = removed_idx.get(ri).copied();
                    ri += 1;
                    idx
                } else {
                    None
                }
            });
            let r_idx = row.right.as_ref().and_then(|c| {
                if c.kind == ProjectGitDiffLineKind::Added {
                    let idx = added_idx.get(ai).copied();
                    ai += 1;
                    idx
                } else {
                    None
                }
            });
            out.push((li, r_idx));
        }
    }
    out
}

/// Render one SBS row (a paired left+right line) for one pane.
///
/// Why this is a single helper instead of "render the cell, then attach
/// decorations later":
/// - Drag-to-select needs `data-anchor-side` and per-side line numbers
///   on the same `.diff-line` the user's pointer can land on, so the
///   window-level `pointermove` listener can identify which side+line
///   the cursor is over even when it's on a Removed-only or Added-only
///   row.
/// - Inline review threads (composer / comment cards / suggestion
///   cards) render *below* the line they're anchored to. The decoration
///   slot has to sit next to the row that just rendered so virtualized
///   mount/unmount keeps it co-located with its anchor row.
///
/// The `pane_side` argument disambiguates the visible cell from the
/// invisible counterpart: for the left pane we read `row.left` for
/// gutter/text and use `Old` as the anchor side; for the right pane
/// we read `row.right` and use `New`. Per-side line attrs always come
/// from the *full* paired row so a drag started on the right pane that
/// passes over a Removed-only row (whose right cell is empty) still
/// degrades cleanly — the listener sees no `data-anchor-new-line` and
/// just leaves the selection range unchanged for that row.
#[allow(clippy::too_many_arguments)]
fn render_sbs_paired_row(
    row: SideBySideRow,
    pane_side: SbsSide,
    left_idx: Option<usize>,
    right_idx: Option<usize>,
    find: Option<FindState>,
    root: &ProjectRootPath,
    relative_path: &str,
    decorations: &DiffDecorations,
) -> AnyView {
    let (cell, search_idx) = match pane_side {
        SbsSide::Left => (row.left.clone(), left_idx),
        SbsSide::Right => (row.right.clone(), right_idx),
    };

    let Some(c) = cell else {
        return view! { <div class="diff-line diff-line-empty"></div> }.into_any();
    };

    let base_class = line_class(c.kind);
    let prefix = line_prefix(c.kind);
    let num = c.line_number.map(|n| n.to_string()).unwrap_or_default();
    let text = c.text;
    let static_tokens = c.tokens;
    let token_signal = c.tokens_signal;
    let find_for_class = find.clone();
    let find_for_text = find;
    let idx_str = search_idx.map(|i| i.to_string()).unwrap_or_default();

    let anchor_side = match pane_side {
        SbsSide::Left => ReviewDiffSide::Old,
        SbsSide::Right => ReviewDiffSide::New,
    };
    let anchor_side_str = match anchor_side {
        ReviewDiffSide::Old => "old",
        ReviewDiffSide::New => "new",
    };
    let anchor_line_no: Option<u32> = c.line_number;
    let anchor_line_attr = anchor_line_no.map(|n| n.to_string()).unwrap_or_default();
    let paired_old_line = row
        .left
        .as_ref()
        .and_then(|c| c.line_number)
        .map(|n| n.to_string())
        .unwrap_or_default();
    let paired_new_line = row
        .right
        .as_ref()
        .and_then(|c| c.line_number)
        .map(|n| n.to_string())
        .unwrap_or_default();

    let pointer_down_cb = decorations.gutter_pointer_down.clone();
    let extra_class_cb = decorations.line_extra_class.clone();
    let line_decoration_cb = decorations.decoration_below_line.clone();
    let pointer_active = pointer_down_cb.is_some() && anchor_line_no.is_some();

    let class_root = root.clone();
    let class_path = relative_path.to_owned();
    let line_class_closure = move || {
        let mut s = if let (Some(idx), Some(find)) = (search_idx, &find_for_class) {
            diff_line_class(base_class, idx, &Some(find.clone()))
        } else {
            base_class.to_string()
        };
        if let (Some(cb), Some(n)) = (extra_class_cb.as_ref(), anchor_line_no)
            && let Some(extra) = cb(class_root.clone(), class_path.clone(), anchor_side, n)
        {
            s.push(' ');
            s.push_str(extra);
        }
        s
    };

    let gutter_class = if pointer_active {
        "diff-gutter diff-gutter-clickable"
    } else {
        "diff-gutter"
    };
    let pdown_root = root.clone();
    let pdown_path = relative_path.to_owned();
    let pdown_cb = pointer_down_cb;
    let on_pointer_down = move |ev: web_sys::PointerEvent| {
        if !pointer_active {
            return;
        }
        let Some(cb) = pdown_cb.as_ref() else { return };
        let Some(n) = anchor_line_no else { return };
        ev.prevent_default();
        cb(pdown_root.clone(), pdown_path.clone(), anchor_side, n);
    };

    let decoration_root = root.clone();
    let decoration_path = relative_path.to_owned();

    view! {
        <>
            <div
                class=line_class_closure
                data-find-idx=idx_str
                data-anchor-side=anchor_side_str
                data-anchor-line=anchor_line_attr
                data-anchor-old-line=paired_old_line
                data-anchor-new-line=paired_new_line
            >
                <span
                    class=gutter_class
                    data-line-num=num
                    title=if pointer_active { "Click or drag to comment" } else { "" }
                    on:pointerdown=on_pointer_down
                ></span>
                <span class="diff-prefix" data-prefix=prefix></span>
                {move || {
                    // Reactive read: if the cell carries a token signal
                    // (live SBS path), pull the current value each render
                    // so chunks landing from the worker fill in colour
                    // without remounting the row. Otherwise fall back to
                    // the static snapshot the test API attaches.
                    let live_tokens = token_signal
                        .as_ref()
                        .map(|s| s.get())
                        .unwrap_or_else(|| static_tokens.clone());
                    let result: AnyView = match search_idx {
                        Some(idx) => render_diff_text(&text, live_tokens.as_ref(), idx, &find_for_text),
                        None => render_diff_text_plain(&text, live_tokens.as_ref()),
                    };
                    result
                }}
            </div>
            {move || line_decoration_cb.as_ref().and_then(|cb| {
                let (old, new) = match anchor_side {
                    ReviewDiffSide::Old => (anchor_line_no, None),
                    ReviewDiffSide::New => (None, anchor_line_no),
                };
                cb(decoration_root.clone(), decoration_path.clone(), old, new)
            })}
        </>
    }
    .into_any()
}

// ── Search-aware rendering helpers ──────────────────────────────────────

fn diff_line_class(base: &'static str, search_idx: usize, find: &Option<FindState>) -> String {
    let Some(find) = find else {
        return base.to_string();
    };
    let results = find.results.get();
    if !results.match_set.contains(&search_idx) {
        return base.to_string();
    }
    let active = find.active_index.get();
    if active >= 0 && results.match_lines.get(active as usize) == Some(&search_idx) {
        format!("{base} find-hit-active")
    } else {
        format!("{base} find-hit")
    }
}

fn render_diff_text(
    text: &str,
    tokens: Option<&LineTokens>,
    search_idx: usize,
    find: &Option<FindState>,
) -> AnyView {
    let find_ranges: Option<Vec<(usize, usize)>> = find.as_ref().and_then(|f| {
        let results = f.results.get();
        results.ranges_by_line.get(&search_idx).cloned()
    });
    match (tokens, find_ranges) {
        (None, None) => view! { <span class="diff-text">{text.to_owned()}</span> }.into_any(),
        (None, Some(ranges)) => render_text_with_highlights(text, &ranges).into_any(),
        (Some(toks), None) => render_tokens(toks).into_any(),
        (Some(toks), Some(ranges)) => render_tokens_with_find(text, toks, &ranges).into_any(),
    }
}

fn render_diff_text_plain(text: &str, tokens: Option<&LineTokens>) -> AnyView {
    match tokens {
        Some(toks) => render_tokens(toks).into_any(),
        None => view! { <span class="diff-text">{text.to_owned()}</span> }.into_any(),
    }
}

/// Render syntax tokens as colored `<span>` children inside a `.diff-text`
/// wrapper. Uses inline `style="color:#…"` so we don't have to ship a syntect
/// theme stylesheet — we keep one bundled theme in `syntax_highlight::THEME`.
fn render_tokens(tokens: &LineTokens) -> impl IntoView + use<> {
    let spans: Vec<AnyView> = tokens
        .iter()
        .map(|t| {
            let style = format!("color:{}", color_to_css(t.fg));
            let txt = t.text.clone();
            view! { <span style=style>{txt}</span> }.into_any()
        })
        .collect();
    view! { <span class="diff-text">{spans}</span> }
}

/// Render syntax tokens AND inline find-bar match highlighting on the same
/// line. Walks tokens by byte offset; for each token, splits any overlapping
/// find ranges into nested `<span class="find-inline-match">` siblings while
/// keeping the token's color. Find ranges are pre-clipped to the line in
/// `find_bar`; byte offsets correspond to the concatenated text of all
/// `tokens[i].text` (which equals `text`).
///
fn render_tokens_with_find(
    text: &str,
    tokens: &LineTokens,
    find_ranges: &[(usize, usize)],
) -> impl IntoView + use<> {
    let mut fragments: Vec<AnyView> = Vec::new();
    let mut byte_pos: usize = 0;
    for tok in tokens {
        let tok_start = byte_pos;
        let tok_end = byte_pos + tok.text.len();
        let style = format!("color:{}", color_to_css(tok.fg));

        let mut sub: Vec<AnyView> = Vec::new();
        let mut p = tok_start;
        for &(rs, re) in find_ranges {
            // Clamp to current cursor (`p`) so overlapping ranges don't
            // duplicate bytes, and to the token bounds.
            let s = rs.max(p);
            let e = re.min(tok_end);
            if s >= e {
                continue;
            }
            if s > p {
                let slice = text[p..s].to_owned();
                sub.push(view! { <>{slice}</> }.into_any());
            }
            let slice = text[s..e].to_owned();
            sub.push(view! { <span class="find-inline-match">{slice}</span> }.into_any());
            p = e;
        }
        if p < tok_end {
            let slice = text[p..tok_end].to_owned();
            sub.push(view! { <>{slice}</> }.into_any());
        }
        fragments.push(view! { <span style=style>{sub}</span> }.into_any());
        byte_pos = tok_end;
    }
    view! { <span class="diff-text">{fragments}</span> }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::DiffViewState;
    use crate::syntax_highlight::{compute_hunk_tokens, syntax_for_path};
    use crate::wasm_test_support::mount_to;
    use crate::wasm_test_support::{Mounted, ScopedRoot};
    use protocol::ProjectGitDiffHunk;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    /// Production stylesheet — needed so the scroll container has a real
    /// computed height, otherwise virtualization's viewport math collapses
    /// to zero and every row would render.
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

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 800px; height: 600px; \
                 display: flex; flex-direction: column;",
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

    /// Build a synthetic diff with one file containing a single hunk of
    /// `n` Added lines. Used by the virtualization regression test.
    fn synth_added_diff(n: usize, root: ProjectRootPath) -> DiffViewState {
        let lines: Vec<ProjectGitDiffLine> = (0..n)
            .map(|i| ProjectGitDiffLine {
                kind: ProjectGitDiffLineKind::Added,
                text: format!("line {i}"),
                old_line_number: None,
                new_line_number: Some((i + 1) as u32),
            })
            .collect();
        let hunk = ProjectGitDiffHunk {
            old_start: 0,
            old_count: 0,
            new_start: 1,
            new_count: n as u32,
            hunk_id: "h1".to_owned(),
            lines,
        };
        let file = ProjectGitDiffFile {
            relative_path: "big.rs".to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![hunk],
        };
        DiffViewState {
            root,
            scope: ProjectDiffScope::Unstaged,
            path: None,
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![file],
        }
    }

    /// A line of Rust source rendered by the diff view's per-line render path
    /// must produce DOM children with inline `style="color:#…"` so users
    /// actually see syntax colors. Asserting at the rendered-output level
    /// (rather than on internal class names) keeps the test resilient to
    /// future refactors of `render_tokens`.
    #[wasm_bindgen_test]
    async fn rust_line_renders_colored_spans() {
        let syntax = syntax_for_path("foo.rs").expect("rust syntax bundled");
        let hunk = ProjectGitDiffHunk {
            old_start: 1,
            old_count: 0,
            new_start: 1,
            new_count: 1,
            hunk_id: "h1".to_owned(),
            lines: vec![ProjectGitDiffLine {
                kind: ProjectGitDiffLineKind::Added,
                text: "fn main() {}".to_owned(),
                old_line_number: None,
                new_line_number: Some(1),
            }],
        };
        let tokens = compute_hunk_tokens(&hunk, syntax);
        let toks = tokens[0].clone().expect("rust line tokenizes");

        let container = make_container();
        let container_for_mount = container.clone();
        let _handle = mount_to(container_for_mount, move || render_tokens(&toks));
        next_tick().await;

        let nodes = container.query_selector_all("span[style]").unwrap();
        assert!(
            nodes.length() > 0,
            "expected at least one styled span in rendered output"
        );
        let mut found_color = false;
        for i in 0..nodes.length() {
            if let Some(node) = nodes.item(i) {
                let el: web_sys::Element = node.dyn_into().unwrap();
                let style = el.get_attribute("style").unwrap_or_default();
                if style.contains("color:") {
                    found_color = true;
                    break;
                }
            }
        }
        assert!(
            found_color,
            "expected at least one span to have a color: in its style attribute"
        );

        // Concatenated text content of the rendered output must match the
        // original line — rendering must not corrupt or duplicate source.
        let rendered_text = container.text_content().unwrap_or_default();
        assert_eq!(rendered_text, "fn main() {}");
    }

    /// Copying diff rows must yield only source code. WKWebView copies the
    /// text content of `user-select: none` spans inside a selection, so the
    /// +/- marker has to be visible without being document text — in both
    /// the unified and side-by-side layouts.
    #[wasm_bindgen_test]
    async fn diff_rows_show_markers_without_copying_them() {
        ensure_styles_loaded();
        let root = ProjectRootPath("test-root".to_owned());
        let scope = ProjectDiffScope::Unstaged;
        let path = "copy.rs".to_owned();
        let removed = "    let old = 1;";
        let added = "    let new = 2; // é🙂 abcdefgh";
        let file = ProjectGitDiffFile {
            relative_path: path.clone(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![ProjectGitDiffHunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
                hunk_id: "h1".to_owned(),
                lines: vec![
                    ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Removed,
                        text: removed.to_owned(),
                        old_line_number: Some(1),
                        new_line_number: None,
                    },
                    ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Added,
                        text: added.to_owned(),
                        old_line_number: None,
                        new_line_number: Some(1),
                    },
                ],
            }],
        };
        let diff = DiffViewState {
            root: root.clone(),
            scope,
            path: Some(path.clone()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![file],
        };

        for mode in [DiffViewMode::Unified, DiffViewMode::SideBySide] {
            let container = make_container();
            let mount_root = root.clone();
            let mount_path = path.clone();
            let mount_diff = diff.clone();
            let contents = StoredValue::new(None);
            let handle = mount_to(container.clone(), move || {
                let state = AppState::new();
                contents.set_value(Some(state.diff_contents));
                state.find_bar_open.set(true);
                state.diff_view_mode.set(mode);
                state.diff_contents.update(|d| {
                    d.insert(
                        crate::state::DiffKey::new(
                            "h",
                            protocol::ProjectId("p".to_owned()),
                            mount_root.clone(),
                            scope,
                            mount_path.clone(),
                        ),
                        mount_diff.clone(),
                    );
                });
                provide_context(state);
                view! {
                    <DiffView
                        host_id="h".to_owned()
                        project_id=protocol::ProjectId("p".to_owned())
                        root=mount_root.clone()
                        scope=scope
                        path=mount_path.clone()
                    />
                }
            });
            next_tick().await;
            next_tick().await;

            for (selector, source, marker) in [
                (".diff-line-removed", removed, "\"-\""),
                (".diff-line-added", added, "\"+\""),
            ] {
                let row = container
                    .query_selector(selector)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{mode:?}: {selector} row rendered"));
                assert_eq!(
                    row.text_content().unwrap_or_default(),
                    source,
                    "{mode:?}: copied row text must be exactly the source line",
                );
                let prefix = row
                    .query_selector(".diff-prefix")
                    .unwrap()
                    .unwrap_or_else(|| panic!("{mode:?}: {selector} marker rendered"));
                let content = web_sys::window()
                    .unwrap()
                    .get_computed_style_with_pseudo_elt(&prefix, "::before")
                    .unwrap()
                    .unwrap()
                    .get_property_value("content")
                    .unwrap();
                assert_eq!(content, marker, "{mode:?}: {selector} marker is visible");
            }

            click_in(&container, "[aria-label='Regex']");
            let input = container
                .query_selector("[aria-label='Find']")
                .unwrap()
                .unwrap()
                .dyn_into::<web_sys::HtmlInputElement>()
                .unwrap();
            for query in ["(", "(?:é🙂|def)"] {
                input.set_value(query);
                input
                    .dispatch_event(&web_sys::Event::new("input").unwrap())
                    .unwrap();
                next_tick().await;
                assert_eq!(
                    input.get_attribute("aria-invalid").as_deref(),
                    Some(if query == "(" { "true" } else { "false" })
                );
            }
            let highlights: String = query_all(&container, ".find-inline-match")
                .into_iter()
                .filter_map(|el| el.text_content())
                .collect();
            assert_eq!(highlights, "é🙂def");
            assert_eq!(
                container
                    .query_selector(".diff-line-added")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .unwrap(),
                added
            );
            contents.get_value().unwrap().update(|diffs| {
                let file = &mut diffs.values_mut().next().unwrap().files[0];
                file.hunks[0].lines[1].text = "updated // def".to_owned();
            });
            next_tick().await;
            let highlights: String = query_all(&container, ".find-inline-match")
                .into_iter()
                .filter_map(|el| el.text_content())
                .collect();
            assert_eq!(
                highlights, "def",
                "a refresh re-runs the current regex against the new diff"
            );
            drop(handle);
            container.remove();
        }
    }

    // ── Revealing the context git omitted around a hunk ─────────────────────

    /// The file behind the expansion fixture: 60 lines, with line 10 and line
    /// 40 rewritten. Hunk mode (`-U3`) shows two small islands; everything
    /// else is context git never sent.
    const EXPAND_FILE_LINES: u32 = 60;
    const EXPAND_CHANGED_LINES: [u32; 2] = [10, 40];
    const EXPAND_PATH: &str = "src/lib.rs";

    fn expand_context_line(number: u32) -> ProjectGitDiffLine {
        ProjectGitDiffLine {
            kind: ProjectGitDiffLineKind::Context,
            text: format!("line {number}"),
            old_line_number: Some(number),
            new_line_number: Some(number),
        }
    }

    /// Every line of the diff at full context, exactly as `-U9999999` would
    /// report it: one Removed/Added pair per changed line, context everywhere
    /// else, line numbers aligned because each change is a 1:1 rewrite.
    fn expand_full_lines() -> Vec<ProjectGitDiffLine> {
        expand_full_lines_for(EXPAND_FILE_LINES, &EXPAND_CHANGED_LINES)
    }

    /// The same file at an arbitrary length, with an arbitrary set of 1:1
    /// rewritten lines.
    fn expand_full_lines_for(total: u32, changed: &[u32]) -> Vec<ProjectGitDiffLine> {
        let mut lines = Vec::new();
        for number in 1..=total {
            if changed.contains(&number) {
                lines.push(ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Removed,
                    text: format!("line {number}"),
                    old_line_number: Some(number),
                    new_line_number: None,
                });
                lines.push(ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Added,
                    text: format!("line {number} changed"),
                    old_line_number: None,
                    new_line_number: Some(number),
                });
            } else {
                lines.push(expand_context_line(number));
            }
        }
        lines
    }

    /// The `-U3` view of the same change: two hunks with three lines of
    /// context each, separated by 23 omitted lines.
    fn expand_base_file() -> ProjectGitDiffFile {
        expand_base_file_for(EXPAND_FILE_LINES, &EXPAND_CHANGED_LINES)
    }

    fn expand_base_file_for(total: u32, changed: &[u32]) -> ProjectGitDiffFile {
        let full = expand_full_lines_for(total, changed);
        let hunks = changed
            .iter()
            .enumerate()
            .map(|(index, &changed)| {
                let lines: Vec<ProjectGitDiffLine> = full
                    .iter()
                    .filter(|line| {
                        let number = line.new_line_number.or(line.old_line_number).unwrap_or(0);
                        number + 3 >= changed && number <= changed + 3
                    })
                    .cloned()
                    .collect();
                ProjectGitDiffHunk {
                    hunk_id: format!("{EXPAND_PATH}::{index}"),
                    old_start: changed - 3,
                    old_count: 7,
                    new_start: changed - 3,
                    new_count: 7,
                    lines,
                }
            })
            .collect();
        ProjectGitDiffFile {
            relative_path: EXPAND_PATH.to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks,
        }
    }

    fn expand_full_file() -> ProjectGitDiffFile {
        expand_full_file_for(EXPAND_FILE_LINES, &EXPAND_CHANGED_LINES)
    }

    fn expand_full_file_for(total: u32, changed: &[u32]) -> ProjectGitDiffFile {
        ProjectGitDiffFile {
            relative_path: EXPAND_PATH.to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![ProjectGitDiffHunk {
                hunk_id: format!("{EXPAND_PATH}::0"),
                old_start: 1,
                old_count: total,
                new_start: 1,
                new_count: total,
                lines: expand_full_lines_for(total, changed),
            }],
        }
    }

    fn expand_root() -> ProjectRootPath {
        ProjectRootPath("expand-root".to_owned())
    }

    fn expand_diff_key() -> crate::state::DiffKey {
        crate::state::DiffKey::new(
            "h",
            ProjectId("p".to_owned()),
            expand_root(),
            ProjectDiffScope::Unstaged,
            EXPAND_PATH,
        )
    }

    /// Mount the hunk-mode diff with the full-context read already cached, so
    /// the test drives the expansion controls rather than the network.
    fn mount_expandable_diff(container: HtmlElement, mode: DiffViewMode) -> impl Sized {
        mount_expandable_diff_with(
            container,
            mode,
            AppState::new(),
            expand_base_file(),
            Some(vec![expand_full_file()]),
        )
    }

    /// Mount the hunk-mode diff against a caller-owned state, with whatever
    /// the payload and the full-context read are for this test. `source: None`
    /// leaves the read unfetched, which is the state every diff starts in:
    /// the first click on an expander has to ask for it.
    fn mount_expandable_diff_with(
        container: HtmlElement,
        mode: DiffViewMode,
        state: AppState,
        base_file: ProjectGitDiffFile,
        source: Option<Vec<ProjectGitDiffFile>>,
    ) -> impl Sized {
        let base = DiffViewState {
            root: expand_root(),
            scope: ProjectDiffScope::Unstaged,
            path: Some(EXPAND_PATH.to_owned()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![base_file],
        };
        mount_to(container, move || {
            state.diff_view_mode.set(mode);
            state.diff_context_mode.set(DiffContextMode::Hunks);
            state.diff_contents.update(|diffs| {
                diffs.insert(expand_diff_key(), base.clone());
            });
            if let Some(files) = source.clone() {
                state.diff_expand_sources.update(|sources| {
                    sources.insert(
                        expand_diff_key(),
                        crate::state::DiffExpandSource {
                            pending: false,
                            error: None,
                            files,
                        },
                    );
                });
            }
            provide_context(state.clone());
            view! {
                <DiffView
                    host_id="h".to_owned()
                    project_id=ProjectId("p".to_owned())
                    root=expand_root()
                    scope=ProjectDiffScope::Unstaged
                    path=EXPAND_PATH.to_owned()
                />
            }
        })
    }

    /// The server's answer to the full-context read `request_id`, as it
    /// arrives on the project stream.
    fn expand_source_envelope(
        request_id: &str,
        files: Vec<ProjectGitDiffFile>,
    ) -> protocol::Envelope {
        protocol::Envelope::from_payload(
            StreamPath("/project/p".to_owned()),
            FrameKind::ProjectGitDiff,
            0,
            &ProjectGitDiffPayload {
                request_id: Some(request_id.to_owned()),
                root: expand_root(),
                scope: ProjectDiffScope::Unstaged,
                revision: ProjectDiffRevision::WorkingTree,
                path: Some(EXPAND_PATH.to_owned()),
                context_mode: DiffContextMode::FullFile,
                files,
            },
        )
        .expect("full-context diff envelope")
    }

    /// The one full-context read the diff put on the wire.
    fn sole_expand_request() -> ProjectReadDiffPayload {
        let frames = captured_frames("project_read_diff");
        assert_eq!(
            frames.len(),
            1,
            "one read backs every pending expansion, got {frames:?}"
        );
        serde_json::from_str(&frames[0]).expect("project_read_diff payload")
    }

    async fn next_frame() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .request_animation_frame(&resolve)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn query_all(container: &HtmlElement, selector: &str) -> Vec<web_sys::Element> {
        let nodes = container.query_selector_all(selector).unwrap();
        (0..nodes.length())
            .filter_map(|index| nodes.item(index))
            .filter_map(|node| node.dyn_into::<web_sys::Element>().ok())
            .collect()
    }

    /// Every line of source text the diff is currently showing, in order.
    fn visible_diff_lines(container: &HtmlElement) -> Vec<String> {
        query_all(container, ".diff-text")
            .into_iter()
            .map(|el| el.text_content().unwrap_or_default())
            .collect()
    }

    fn diff_scrollport(container: &HtmlElement) -> HtmlElement {
        container
            .query_selector(".diff-content")
            .unwrap()
            .expect("diff scrollport")
            .dyn_into::<HtmlElement>()
            .unwrap()
    }

    /// The row the reader's eye is on — the first one at or below the top of
    /// the scrollport — as its new-side line number and its offset from the
    /// top of the viewport.
    fn first_visible_new_line(container: &HtmlElement, scrollport: &HtmlElement) -> (u32, f64) {
        let viewport_top = scrollport.get_bounding_client_rect().top();
        for row in query_all(container, ".diff-line[data-anchor-side=\"new\"]") {
            let rect = row.get_bounding_client_rect();
            if rect.bottom() <= viewport_top {
                continue;
            }
            let Some(number) = row
                .get_attribute("data-anchor-new-line")
                .filter(|number| !number.is_empty())
                .and_then(|number| number.parse::<u32>().ok())
            else {
                continue;
            };
            return (number, rect.top() - viewport_top);
        }
        panic!("no diff row is visible in the scrollport");
    }

    /// The row rendering new-side line `number`, in the first pane that has
    /// one. Side-by-side renders the same row in both panes.
    fn new_side_row(container: &HtmlElement, number: u32) -> Option<web_sys::Element> {
        query_all(
            container,
            &format!("[data-anchor-side=\"new\"][data-anchor-new-line=\"{number}\"]"),
        )
        .into_iter()
        .next()
    }

    fn click_in(parent: &web_sys::Element, selector: &str) {
        parent
            .query_selector(selector)
            .unwrap()
            .unwrap_or_else(|| panic!("expected control {selector}"))
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
    }

    #[wasm_bindgen_test]
    async fn sent_review_links_reveal_the_reviewed_source_and_surface_failures() {
        use crate::components::file_view::FileView;
        use crate::components::header::{Header, reset_user_notice_for_tests};
        use crate::components::review_view::sent_review;
        use crate::state::{ActiveAgentRef, FileResourceKey, OpenFile, TabContent};
        use protocol::{ReviewFeedbackComment, ReviewTarget};

        ensure_styles_loaded();
        let _guard = crate::wasm_test_support::TauriBridgeGuard::install();
        install_send_stub();
        reset_user_notice_for_tests();
        crate::dispatch::reset_inbound_state_for_host("h");
        let container = make_container();
        let state = AppState::new();
        let mounted = state.clone();
        let mut file = expand_full_file_for(1000, &[]);
        let hunk = &mut file.hunks[0];
        hunk.new_start = 0;
        hunk.new_count = 0;
        for line in &mut hunk.lines {
            line.kind = ProjectGitDiffLineKind::Removed;
            line.new_line_number = None;
        }
        let mut draft = draft_review_for("draft", "p", "guide.md", 750, "Current thread");
        draft.comments[0].location.root = expand_root();
        let markdown = draft.comments[0].location.clone();
        state.review_summaries.update(|summaries| {
            summaries.insert(draft.project_id.clone(), vec![summary_for(&draft)]);
        });
        state.reviews.update(|reviews| {
            reviews.insert(draft.id.clone(), draft);
        });
        let mut removed = markdown.clone();
        removed.relative_path = EXPAND_PATH.to_owned();
        removed.anchor = protocol::ReviewAnchor::LineRange {
            side: ReviewDiffSide::Old,
            start_line: 750,
            end_line: 750,
        };
        let mut regular = markdown.clone();
        regular.relative_path = "notes.txt".to_owned();
        regular.target = ReviewTarget::RegularFile {
            revision: "submitted".to_owned(),
        };
        let path = protocol::ProjectPath {
            root: expand_root(),
            relative_path: regular.relative_path.clone(),
        };
        state.open_files.update(|files| {
            files.insert(
                FileResourceKey {
                    host_id: "h".to_owned(),
                    project_id: ProjectId("p".to_owned()),
                    path: path.clone(),
                },
                OpenFile {
                    path,
                    version: protocol::ProjectFileVersion(2),
                    contents: Some("Shortened file".to_owned()),
                    is_binary: false,
                    missing: false,
                },
            );
        });
        let mut full = expand_full_file_for(1000, &[4]);
        full.relative_path = markdown.relative_path.clone();
        let excerpt = full.hunks[0]
            .lines
            .iter()
            .find(|line| line.new_line_number == Some(750))
            .unwrap();
        let feedback = protocol::ReviewFeedback {
            project_id: ProjectId("p".to_owned()),
            backend_kind: protocol::BackendKind::Codex,
            instructions: None,
            comments: vec![
                ReviewFeedbackComment {
                    body: "Keep this line.".to_owned(),
                    location: removed,
                    excerpt: vec![hunk.lines[749].clone()],
                },
                ReviewFeedbackComment {
                    body: "Clarify the guide.".to_owned(),
                    location: markdown,
                    excerpt: vec![excerpt.clone()],
                },
                ReviewFeedbackComment {
                    body: "Update these notes.".to_owned(),
                    location: regular,
                    excerpt: vec![excerpt.clone()],
                },
            ],
        };
        let handle = mount_to(container.clone(), move || {
            let zone = mounted.center_zone;
            mounted.diff_view_mode.set(DiffViewMode::Unified);
            mounted.diff_context_mode.set(DiffContextMode::Hunks);
            provide_context(mounted);
            let owner = RwSignal::new(Some(ActiveAgentRef {
                host_id: "h".to_owned(),
                agent_id: protocol::AgentId("author".to_owned()),
            }));
            view! {
                <Header />
                {sent_review(feedback, owner.into())}
                {move || {
                    let tab = zone.with(|zone| zone.active_tab().cloned())?;
                    match tab.content {
                        TabContent::Diff { host_id, project_id, root, scope, revision, path } =>
                            Some(view! { <ReviewableDiffView tab_id=tab.id host_id=host_id project_id=project_id
                                root=root scope=scope revision=revision path=path /> }.into_any()),
                        TabContent::File { key } => Some(view! { <FileView tab_id=tab.id key=key /> }.into_any()),
                        _ => None,
                    }
                }}
            }
        });
        next_tick().await;
        let open = || {
            click_in(
                &container,
                "button[aria-label^='Open '][aria-label*='old L750']",
            )
        };
        open();
        next_tick().await;
        let answer = |seq, request_id, context_mode, file: ProjectGitDiffFile| {
            let payload = ProjectGitDiffPayload {
                request_id,
                root: expand_root(),
                scope: ProjectDiffScope::Unstaged,
                revision: ProjectDiffRevision::WorkingTree,
                path: Some(file.relative_path.clone()),
                context_mode,
                files: vec![file],
            };
            let envelope = protocol::Envelope::from_payload(
                StreamPath("/project/p".to_owned()),
                FrameKind::ProjectGitDiff,
                seq,
                &payload,
            )
            .unwrap();
            crate::dispatch::dispatch_envelope(&state, "h", envelope);
        };
        let hunks = DiffContextMode::Hunks;
        answer(0, sole_expand_request().request_id, hunks, file.clone());
        next_tick().await;
        let port = diff_scrollport(&container);
        let viewport = port.get_bounding_client_rect();
        let linked = container
            .query_selector("[data-anchor-old-line='750']")
            .unwrap()
            .expect("reviewed deletion mounted in the virtual window")
            .get_bounding_client_rect();
        assert!(linked.top() >= viewport.top() && linked.bottom() <= viewport.bottom());
        port.set_scroll_top(0);
        port.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        answer(1, None, hunks, file);
        next_tick().await;
        assert_eq!(
            diff_scrollport(&container).scroll_top(),
            0,
            "refresh must not jump back"
        );

        install_send_stub();
        open();
        next_tick().await;
        let request = sole_expand_request();
        js_sys::eval(
            r#"(() => {
                const invoke = window.__TAURI__.core.invoke;
                window.__TAURI__.core.invoke = (cmd, args) => {
                    if (cmd === "send_host_line" && JSON.parse(args.line).payload.out_of_band) {
                        return new Promise((_, reject) => window.__TAURI__.rejectContext = reject);
                    }
                    return invoke(cmd, args);
                };
            })()"#,
        )
        .unwrap();
        answer(
            2,
            request.request_id,
            hunks,
            expand_base_file_for(1000, &[4]),
        );
        next_tick().await;
        js_sys::eval("window.__TAURI__.rejectContext('Context read failed')")
            .expect("out-of-band context read requested");
        next_tick().await;
        wasm_bindgen_test::console_log!(
            "Review link after context failure: pending={}, outstanding reads={}, failed reads={}",
            state.pending_diff_line.get_untracked().is_some(),
            state
                .diff_expand_request_ids
                .with_untracked(|ids| ids.len()),
            state.diff_expand_sources.with_untracked(|sources| sources
                .values()
                .filter(|source| source.error.is_some())
                .count())
        );
        let notice = || {
            container
                .query_selector("[role=alert]")
                .unwrap()
                .expect("visible navigation error")
                .dyn_into::<HtmlElement>()
                .unwrap()
                .inner_text()
        };
        let error = notice();
        assert!(
            error.contains("Context read failed"),
            "context error not reported; missing-line notice={}, length={}",
            error.contains("not available"),
            error.len()
        );
        click_in(&container, "[aria-label='Dismiss notice']");
        install_send_stub();
        click_in(&container, "button[aria-label^='Open guide.md']");
        next_tick().await;
        let mut base = expand_base_file_for(1000, &[4]);
        base.relative_path = full.relative_path.clone();
        let read = sole_expand_request();
        install_send_stub();
        answer(3, read.request_id, hunks, base);
        next_tick().await;
        assert!(container.query_selector("[role=alert]").unwrap().is_none());
        let context = sole_expand_request();
        assert!(context.out_of_band && context.context_mode == DiffContextMode::FullFile);
        answer(4, context.request_id, context.context_mode, full);
        next_tick().await;
        let viewport = diff_scrollport(&container).get_bounding_client_rect();
        let linked = new_side_row(&container, 750)
            .unwrap()
            .get_bounding_client_rect();
        assert!(linked.top() >= viewport.top() && linked.bottom() <= viewport.bottom());
        assert!(container.inner_text().contains("Current thread"));

        click_in(&container, "button[aria-label^='Open notes.txt']");
        next_tick().await;
        assert!(container.inner_text().contains("Shortened file"));
        assert!(notice().contains("Line 750 is not available"));
        drop(handle);
        container.remove();
        reset_user_notice_for_tests();
    }

    /// Full expansion flow over a diff with two separated hunks: reveal a
    /// fixed step downward, close the remaining gap so the two hunks merge
    /// into one, reach the start of the file, expand the whole file, and
    /// collapse back to the hunks git produced.
    #[wasm_bindgen_test]
    async fn expanding_context_reveals_lines_and_merges_hunks() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_expandable_diff(container.clone(), DiffViewMode::Unified);
        next_tick().await;
        next_tick().await;

        // Hunk mode shows only the two islands git sent.
        let lines = visible_diff_lines(&container);
        assert_eq!(
            lines.len(),
            16,
            "two -U3 hunks render eight rows each: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line == "line 20"),
            "omitted context must not be rendered before it is revealed: {lines:?}",
        );

        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        assert_eq!(headers.len(), 2, "one separator above each hunk");
        assert_eq!(
            headers[1]
                .query_selector("[data-test=\"diff-expand-gap-all\"]")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default(),
            "Expand 23 lines",
            "the boundary states exactly how much is hidden there",
        );
        assert_eq!(
            query_all(&container, "[data-test=\"diff-expand-footer\"]").len(),
            1,
            "the region between the last hunk and end of file is reachable too",
        );

        // Reveal one step downward from the hunk above the boundary.
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        let lines = visible_diff_lines(&container);
        assert_eq!(lines.len(), 36, "one step reveals 20 lines: {lines:?}");
        assert!(
            lines.iter().any(|line| line == "line 14")
                && lines.iter().any(|line| line == "line 33"),
            "the step reveals the lines directly below the previous hunk: {lines:?}",
        );
        assert!(
            !lines.iter().any(|line| line == "line 34"),
            "and stops there: {lines:?}",
        );

        // Revealed lines read as ordinary unchanged context, not as a change.
        let window = web_sys::window().unwrap();
        let background = |element: &web_sys::Element| {
            window
                .get_computed_style(element)
                .unwrap()
                .unwrap()
                .get_property_value("background-color")
                .unwrap()
        };
        let revealed = new_side_row(&container, 20).expect("revealed row");
        let untouched_context = new_side_row(&container, 9).expect("original context row");
        let changed = new_side_row(&container, 10).expect("added row");
        assert_eq!(
            background(&revealed),
            background(&untouched_context),
            "a revealed line is drawn exactly like the context around the hunk",
        );
        assert_ne!(
            background(&revealed),
            background(&changed),
            "and is still distinguishable from a changed line",
        );

        // Close the remaining gap: the two hunks become one and the separator
        // between them goes away.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        assert_eq!(headers.len(), 2, "still two hunks before the merge");
        assert_eq!(
            headers[1]
                .query_selector("[data-test=\"diff-expand-gap-all\"]")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default(),
            "Expand 3 lines",
            "the boundary now reports only what is left",
        );
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;

        let lines = visible_diff_lines(&container);
        assert_eq!(
            query_all(&container, "[data-test=\"diff-hunk-header\"]").len(),
            1,
            "merged hunks leave a single boundary, above the first line shown",
        );
        for number in [33_u32, 37] {
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| *line == &format!("line {number}"))
                    .count(),
                1,
                "merging must not duplicate a line: {lines:?}",
            );
        }
        // Line numbering runs unbroken through the seam, and no separator is
        // left taking up vertical space inside the merged hunk.
        let rows = query_all(&container, "[data-anchor-side]");
        assert_eq!(
            rows.len(),
            39,
            "the merged hunk spans lines 7-43 plus both rewritten lines' old rows",
        );
        let new_side_numbers: Vec<String> = rows
            .iter()
            .filter(|row| row.get_attribute("data-anchor-side").as_deref() == Some("new"))
            .filter_map(|row| row.get_attribute("data-anchor-new-line"))
            .collect();
        assert_eq!(
            new_side_numbers,
            (7..=43_u32).map(|n| n.to_string()).collect::<Vec<_>>(),
            "new-side numbering must run unbroken through the seam",
        );
        let mut previous = rows[0].get_bounding_client_rect();
        assert!(
            previous.height() > 0.0,
            "the first merged row must be visible"
        );
        for row in rows.iter().skip(1) {
            let rect = row.get_bounding_client_rect();
            assert!(
                (rect.top() - previous.bottom()).abs() < 1.0,
                "rows must sit directly on top of each other with no separator \
                 between them (top {}, previous bottom {})",
                rect.top(),
                previous.bottom(),
            );
            assert!(rect.height() > 0.0, "every merged row must be visible");
            previous = rect;
        }

        // Reach the start of the file from the remaining boundary.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[0], "[data-test=\"diff-expand-up\"]");
        next_tick().await;
        let lines = visible_diff_lines(&container);
        assert!(
            lines.first().is_some_and(|line| line == "line 1"),
            "expanding up past the sixth line reaches the start of the file: {lines:?}",
        );
        assert!(
            query_all(&container, "[data-test=\"diff-hunk-header\"]")[0]
                .query_selector("[data-test=\"diff-expand-up\"]")
                .unwrap()
                .is_none(),
            "no control is offered at a boundary with nothing left behind it",
        );

        // File-level expand, then collapse back to the original hunks.
        click_in(&container, "[data-test=\"diff-expand-all\"]");
        next_tick().await;
        let lines = visible_diff_lines(&container);
        assert_eq!(
            lines.len(),
            EXPAND_FILE_LINES as usize + EXPAND_CHANGED_LINES.len(),
            "expand all renders every line of the file once: {lines:?}",
        );
        assert!(lines.iter().any(|line| line == "line 60"));
        assert_eq!(
            query_all(&container, "[data-test=\"diff-expand-footer\"]").len(),
            0,
            "nothing is omitted after the last hunk any more",
        );

        click_in(&container, "[data-test=\"diff-collapse-context\"]");
        next_tick().await;
        let lines = visible_diff_lines(&container);
        assert_eq!(lines.len(), 16, "collapse restores the hunks: {lines:?}");
        assert!(!lines.iter().any(|line| line == "line 20"));
        assert_eq!(
            query_all(&container, "[data-test=\"diff-hunk-header\"]").len(),
            2,
            "and brings the separator between them back",
        );

        drop(handle);
        container.remove();
    }

    /// Lines revealed above the viewport must not slide the code the user is
    /// reading down the screen.
    #[wasm_bindgen_test]
    async fn expanding_context_above_the_viewport_holds_scroll_position() {
        ensure_styles_loaded();
        // A short viewport so the boundary being expanded is scrolled off the
        // top — the only case where holding the scroll position is visible.
        let container = make_container();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 800px; height: 200px; \
                 display: flex; flex-direction: column;",
            )
            .unwrap();
        let handle = mount_expandable_diff(container.clone(), DiffViewMode::Unified);
        next_tick().await;
        next_tick().await;

        let scrollport = container
            .query_selector(".diff-content")
            .unwrap()
            .expect("diff scrollport")
            .dyn_into::<HtmlElement>()
            .unwrap();
        scrollport.set_scroll_top(scrollport.scroll_height());
        next_tick().await;
        assert!(
            scrollport.scroll_top() > 0,
            "the fixture must actually scroll for this test to mean anything",
        );

        let viewport_top = || scrollport.get_bounding_client_rect().top();
        let offset_of = |number: u32| {
            new_side_row(&container, number)
                .unwrap_or_else(|| panic!("line {number} is rendered"))
                .get_bounding_client_rect()
                .top()
                - viewport_top()
        };
        let before = offset_of(41);
        assert!(
            (0.0..200.0).contains(&before),
            "the anchor row must start inside the viewport (offset {before})",
        );

        // Reveal the whole 23-line gap, which sits above the viewport.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;
        next_frame().await;
        next_frame().await;

        assert!(
            new_side_row(&container, 25).is_some(),
            "the gap really was filled in above the viewport",
        );
        let after = offset_of(41);
        assert!(
            (after - before).abs() < 2.0,
            "the rows on screen must stay put (was {before}, now {after})",
        );

        drop(handle);
        container.remove();
    }

    /// Side-by-side has the same boundaries, and both panes must keep
    /// rendering the same rows at the same heights through an expansion.
    #[wasm_bindgen_test]
    async fn expanding_context_side_by_side_keeps_panes_aligned() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_expandable_diff(container.clone(), DiffViewMode::SideBySide);
        next_tick().await;
        next_tick().await;

        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        assert_eq!(
            headers.len(),
            4,
            "both panes render both boundaries so their rows stay aligned",
        );
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;

        assert_eq!(
            query_all(&container, "[data-test=\"diff-hunk-header\"]").len(),
            2,
            "the merged hunks leave one boundary per pane",
        );
        let rows = query_all(&container, "[data-anchor-new-line=\"25\"]");
        assert_eq!(rows.len(), 2, "a revealed line renders in both panes");
        assert_eq!(
            rows[0].text_content().unwrap_or_default().trim(),
            "line 25",
            "and shows the same source text",
        );
        let left = rows[0].get_bounding_client_rect();
        let right = rows[1].get_bounding_client_rect();
        assert!(
            (left.top() - right.top()).abs() < 1.0 && (left.height() - right.height()).abs() < 1.0,
            "panes must stay row-aligned after expansion ({left:?} vs {right:?})",
        );

        drop(handle);
        container.remove();
    }

    /// The full-context read is a *second* read of a file that can change in
    /// between. A read whose hunks still line up but that carries a change the
    /// payload on screen knows nothing about is a read of a different file:
    /// expanding from it would render a change the diff never reported, under
    /// a hunk whose stage button addresses the server's hunk by position — and
    /// the server has renumbered them. Refuse the read instead.
    #[wasm_bindgen_test]
    async fn a_snapshot_that_moved_on_withdraws_the_expand_controls() {
        ensure_styles_loaded();
        let container = make_container();
        // On screen: one hunk, at line 40, staged as `src/lib.rs::0`. Since
        // then line 20 was rewritten too — a 1:1 rewrite, so every line number
        // the rendered hunk depends on still lines up and the hunk itself
        // still matches the newer read exactly.
        let handle = mount_expandable_diff_with(
            container.clone(),
            DiffViewMode::Unified,
            AppState::new(),
            expand_base_file_for(EXPAND_FILE_LINES, &[40]),
            Some(vec![expand_full_file_for(EXPAND_FILE_LINES, &[20, 40])]),
        );
        next_tick().await;
        next_tick().await;

        let lines = visible_diff_lines(&container);
        assert_eq!(
            lines.len(),
            8,
            "the hunk the payload reported is still exactly what is shown: {lines:?}",
        );
        assert!(
            !lines.iter().any(|line| line == "line 20 changed"),
            "a change the diff never reported must not appear: {lines:?}",
        );
        for control in [
            "diff-expand-all",
            "diff-expand-gap-all",
            "diff-expand-up",
            "diff-expand-down",
            "diff-expand-footer",
        ] {
            assert!(
                query_all(&container, &format!("[data-test=\"{control}\"]")).is_empty(),
                "{control} must be withdrawn once the read no longer matches the diff",
            );
        }
        // Withdrawing the expander is only half of it. The hunk on screen is
        // still labelled `src/lib.rs::0`, but the server has renumbered around
        // the change at line 20, so staging by that id would stage the change
        // the user cannot even see.
        assert!(
            container
                .query_selector(".diff-hunk-stage-btn")
                .unwrap()
                .is_none(),
            "staging must be withdrawn too: the hunk id no longer names the \
             change this row displays",
        );

        drop(handle);
        container.remove();
    }

    /// A directional step reveals its own gap and stops there. It is offered
    /// as "reveal N more lines" of the boundary it sits on, so it must never
    /// run past the hunk on the other side into context nobody asked for —
    /// which is also more than the "Expand N lines" button beside it offers.
    #[wasm_bindgen_test]
    async fn a_downward_step_stops_at_the_neighbouring_hunk() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_expandable_diff(container.clone(), DiffViewMode::Unified);
        next_tick().await;
        next_tick().await;

        // One step leaves three of the 23 omitted lines.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        assert_eq!(
            headers[1]
                .query_selector("[data-test=\"diff-expand-gap-all\"]")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default(),
            "Expand 3 lines",
            "the boundary reports only what is left behind it",
        );

        // A second step must reveal those three and nothing else.
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        let lines = visible_diff_lines(&container);
        assert!(
            lines.iter().any(|line| line == "line 36"),
            "the step closes the gap it was offered for: {lines:?}",
        );
        assert!(
            !lines.iter().any(|line| line == "line 44"),
            "and stops at the hunk below it instead of running past: {lines:?}",
        );
        assert_eq!(
            query_all(&container, "[data-test=\"diff-hunk-header\"]").len(),
            1,
            "the two hunks now touch, so they render as one",
        );

        drop(handle);
        container.remove();
    }

    /// Nothing can be revealed until the full-context read lands, and the
    /// controls stay live while it is in flight. Every click made in that
    /// window is a click the user made: one read serves all of them, and all
    /// of them take effect when it arrives.
    #[wasm_bindgen_test]
    async fn every_click_during_the_context_read_takes_effect() {
        ensure_styles_loaded();
        install_send_stub();
        crate::dispatch::reset_inbound_state_for_host("h");
        let state = AppState::new();
        let container = make_container();
        let handle = mount_expandable_diff_with(
            container.clone(),
            DiffViewMode::Unified,
            state.clone(),
            expand_base_file(),
            None,
        );
        next_tick().await;
        next_tick().await;

        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        // Two steps close this 23-line gap, so the third lands on a boundary
        // that will not exist any more by the time it is replayed.
        click_in(&headers[1], "[data-test=\"diff-expand-down\"]");
        next_tick().await;
        assert_eq!(
            visible_diff_lines(&container).len(),
            16,
            "nothing is revealed before the lines to reveal have arrived",
        );

        let request = sole_expand_request();
        assert_eq!(
            request.context_mode,
            DiffContextMode::FullFile,
            "expansion is sourced from a full-context read of the same diff",
        );
        assert!(
            request.out_of_band,
            "and must not take over what this connection's diff refreshes deliver",
        );

        crate::dispatch::dispatch_envelope(
            &state,
            "h",
            expand_source_envelope(
                request.request_id.as_deref().expect("read carries its id"),
                vec![expand_full_file()],
            ),
        );
        next_tick().await;
        next_tick().await;

        let lines = visible_diff_lines(&container);
        assert!(
            lines.iter().any(|line| line == "line 36"),
            "every click is applied, not just the last one: {lines:?}",
        );
        assert!(
            !lines.iter().any(|line| line == "line 44"),
            "and none of them runs past the hunk below: {lines:?}",
        );
        // The third click is the one that catches a boundary named by its
        // rendered position: the second click closed this gap, so the two
        // hunks are now one region and every ordinal below it has shifted. A
        // click still aimed at "the gap above the second hunk" has nothing
        // left to reveal; it must not fall through to the region below and
        // start unrolling the rest of the file.
        assert!(
            !lines.iter().any(|line| line == "line 60"),
            "a click on a gap that is already closed must not reveal the end \
             of the file instead: {lines:?}",
        );

        drop(handle);
        container.remove();
    }

    /// The rows the user is reading must not slide when the read lands
    /// either. On the first expansion of a diff nothing moves at click time —
    /// the lines only appear once the fetch answers, which is the moment the
    /// viewport needs holding.
    #[wasm_bindgen_test]
    async fn expanding_before_the_context_read_lands_holds_scroll_position() {
        ensure_styles_loaded();
        install_send_stub();
        crate::dispatch::reset_inbound_state_for_host("h");
        let state = AppState::new();
        let container = make_container();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 800px; height: 200px; \
                 display: flex; flex-direction: column;",
            )
            .unwrap();
        let handle = mount_expandable_diff_with(
            container.clone(),
            DiffViewMode::Unified,
            state.clone(),
            expand_base_file(),
            None,
        );
        next_tick().await;
        next_tick().await;

        let scrollport = diff_scrollport(&container);
        scrollport.set_scroll_top(scrollport.scroll_height());
        next_tick().await;
        assert!(
            scrollport.scroll_top() > 0,
            "the fixture must actually scroll for this test to mean anything",
        );
        let viewport_top = || scrollport.get_bounding_client_rect().top();
        let offset_of = |number: u32| {
            new_side_row(&container, number)
                .unwrap_or_else(|| panic!("line {number} is rendered"))
                .get_bounding_client_rect()
                .top()
                - viewport_top()
        };
        let before = offset_of(41);
        assert!(
            (0.0..200.0).contains(&before),
            "the anchor row must start inside the viewport (offset {before})",
        );

        // Reveal the whole gap above the viewport, before anything to reveal
        // it from has arrived.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;
        next_frame().await;

        let request = sole_expand_request();
        crate::dispatch::dispatch_envelope(
            &state,
            "h",
            expand_source_envelope(
                request.request_id.as_deref().expect("read carries its id"),
                vec![expand_full_file()],
            ),
        );
        next_tick().await;
        next_frame().await;
        next_frame().await;

        assert!(
            new_side_row(&container, 25).is_some(),
            "the gap really was filled in above the viewport",
        );
        let after = offset_of(41);
        assert!(
            (after - before).abs() < 2.0,
            "the rows on screen must stay put (was {before}, now {after})",
        );

        drop(handle);
        container.remove();
    }

    /// Two clicks on the same boundary, both made before the read lands. The
    /// first closes that gap and merges the hunks either side of it, so by the
    /// time the second is replayed the boundary it named is gone. It has
    /// nothing left to reveal — and must not quietly reveal the boundary the
    /// merged region now starts at, which is the top of the file.
    #[wasm_bindgen_test]
    async fn a_queued_click_on_a_boundary_that_closes_reveals_nothing_else() {
        ensure_styles_loaded();
        install_send_stub();
        crate::dispatch::reset_inbound_state_for_host("h");
        let state = AppState::new();
        let container = make_container();
        let handle = mount_expandable_diff_with(
            container.clone(),
            DiffViewMode::Unified,
            state.clone(),
            expand_base_file(),
            None,
        );
        next_tick().await;
        next_tick().await;

        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;

        let request = sole_expand_request();
        crate::dispatch::dispatch_envelope(
            &state,
            "h",
            expand_source_envelope(
                request.request_id.as_deref().expect("read carries its id"),
                vec![expand_full_file()],
            ),
        );
        next_tick().await;
        next_tick().await;

        let lines = visible_diff_lines(&container);
        assert!(
            lines.iter().any(|line| line == "line 25"),
            "the gap both clicks were aimed at is revealed: {lines:?}",
        );
        assert!(
            !lines.iter().any(|line| line == "line 1"),
            "and the second click reveals nothing beyond it — the start of the \
             file is a boundary nobody clicked on: {lines:?}",
        );

        drop(handle);
        container.remove();
    }

    /// The read takes as long as it takes, and the user keeps reading while it
    /// is in flight. Whatever they are looking at when the lines arrive is
    /// what has to stay put — restoring where they were standing when they
    /// clicked would undo the scrolling they did in between.
    #[wasm_bindgen_test]
    async fn scrolling_while_the_context_read_is_pending_is_not_undone() {
        ensure_styles_loaded();
        install_send_stub();
        crate::dispatch::reset_inbound_state_for_host("h");
        let state = AppState::new();
        let container = make_container();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 800px; height: 200px; \
                 display: flex; flex-direction: column;",
            )
            .unwrap();
        let handle = mount_expandable_diff_with(
            container.clone(),
            DiffViewMode::Unified,
            state.clone(),
            expand_base_file(),
            None,
        );
        next_tick().await;
        next_tick().await;

        let scrollport = diff_scrollport(&container);
        scrollport.set_scroll_top(scrollport.scroll_height());
        next_tick().await;
        let (at_click, _) = first_visible_new_line(&container, &scrollport);

        // Ask for the gap above the second hunk, then keep reading while
        // "Loading context…" is on screen.
        let headers = query_all(&container, "[data-test=\"diff-hunk-header\"]");
        click_in(&headers[1], "[data-test=\"diff-expand-gap-all\"]");
        next_tick().await;
        next_frame().await;
        scrollport.set_scroll_top(scrollport.scroll_top() - 40);
        next_tick().await;

        let (reading, before) = first_visible_new_line(&container, &scrollport);
        assert_ne!(
            reading, at_click,
            "the scroll must actually move the user off the row they clicked \
             from for this test to mean anything",
        );

        let request = sole_expand_request();
        crate::dispatch::dispatch_envelope(
            &state,
            "h",
            expand_source_envelope(
                request.request_id.as_deref().expect("read carries its id"),
                vec![expand_full_file()],
            ),
        );
        next_tick().await;
        next_frame().await;
        next_frame().await;

        assert!(
            new_side_row(&container, 25).is_some(),
            "the gap really was filled in above the viewport",
        );
        let row = new_side_row(&container, reading)
            .unwrap_or_else(|| panic!("the row the user scrolled to (line {reading}) is rendered"));
        let after =
            row.get_bounding_client_rect().top() - scrollport.get_bounding_client_rect().top();
        assert!(
            (after - before).abs() < 2.0,
            "the row the user scrolled to must stay put, not the one they \
             clicked from (was {before}, now {after})",
        );

        drop(handle);
        container.remove();
    }

    /// Revealing a large gap pushes the file past the point where it is
    /// rendered row by row: only a window around the scroll position stays in
    /// the document. The row the user was reading is then nowhere to measure,
    /// and holding the viewport still has to come from the row model instead.
    #[wasm_bindgen_test]
    async fn expanding_past_the_virtualization_threshold_holds_scroll_position() {
        ensure_styles_loaded();
        const LONG_FILE_LINES: u32 = 1200;
        for second_change in [600, 1190] {
            let changes = [10, second_change];
            let full = expand_full_file_for(LONG_FILE_LINES, &changes);
            let mut base = expand_base_file_for(LONG_FILE_LINES, &changes);
            if second_change == 1190 {
                // Keep this eager viewport deep enough that a clamped correction
                // cannot accidentally leave the EOF anchor inside the overscan.
                base.hunks[0].old_start = 1;
                base.hunks[0].new_start = 1;
                base.hunks[0].old_count = 150;
                base.hunks[0].new_count = 150;
                base.hunks[0].lines = full.hunks[0]
                    .lines
                    .iter()
                    .filter(|line| line.new_line_number.or(line.old_line_number).unwrap() <= 150)
                    .cloned()
                    .collect();
            }
            let container = make_container();
            container
                .set_attribute(
                    "style",
                    "position: absolute; top: 0; left: 0; width: 800px; height: 120px; \
                 display: flex; flex-direction: column;",
                )
                .unwrap();
            let handle = mount_expandable_diff_with(
                container.clone(),
                DiffViewMode::Unified,
                AppState::new(),
                base,
                Some(vec![full]),
            );
            next_tick().await;
            next_tick().await;

            let scrollport = diff_scrollport(&container);
            scrollport.set_scroll_top(scrollport.scroll_height());
            next_tick().await;
            let (reading, before) = first_visible_new_line(&container, &scrollport);
            assert!(
                reading >= second_change - 3,
                "the viewport must start inside the second hunk for this test to \
             mean anything (line {reading})",
            );

            // Reveal context above the viewport across the virtualization boundary.
            click_in(&container, "[data-test=\"diff-expand-all\"]");
            next_tick().await;
            next_frame().await;
            next_frame().await;
            next_frame().await;

            let row = new_side_row(&container, reading).unwrap_or_else(|| {
                panic!("the row the user was reading (line {reading}) must still be on screen")
            });
            let after =
                row.get_bounding_client_rect().top() - scrollport.get_bounding_client_rect().top();
            assert!(
                (after - before).abs() < 2.0,
                "the row the user was reading must stay put (was {before}, now {after})",
            );
            assert!(
                new_side_row(&container, 1).is_none(),
                "and the start of the file, hundreds of lines above, must not be \
             rendered into the window",
            );

            drop(handle);
            container.remove();
        }
    }

    // ── Code intelligence over the diff ────────────────────────────────────

    const CODE_INTEL_HOST: &str = "h";
    const CODE_INTEL_PROJECT: &str = "p";

    fn code_intel_root() -> ProjectRootPath {
        ProjectRootPath("test-root".to_owned())
    }

    fn code_intel_key(relative_path: &str) -> FileResourceKey {
        FileResourceKey {
            host_id: CODE_INTEL_HOST.to_owned(),
            project_id: ProjectId(CODE_INTEL_PROJECT.to_owned()),
            path: ProjectPath {
                root: code_intel_root(),
                relative_path: relative_path.to_owned(),
            },
        }
    }

    /// Install a JS stub capturing outbound `send_host_line` invokes so a test
    /// can inspect the frames actually put on the wire.
    fn install_send_stub() {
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
    }

    /// Every captured frame of `kind`, as JSON strings of its payload.
    fn captured_frames(kind: &str) -> Vec<String> {
        let script = format!(
            r#"
            (function() {{
                const out = [];
                for (const [cmd, args] of (window.__test_send_calls || [])) {{
                    if (cmd !== "send_host_line") continue;
                    const env = JSON.parse(JSON.parse(args).line);
                    if (env.kind === "{kind}") out.push(JSON.stringify(env.payload));
                }}
                return out.join("\n");
            }})()
            "#
        );
        let joined = js_sys::eval(&script)
            .expect("probe send calls")
            .as_string()
            .unwrap_or_default();
        if joined.is_empty() {
            Vec::new()
        } else {
            joined.lines().map(|line| line.to_owned()).collect()
        }
    }

    /// A one-file unstaged diff: one Context row then one Added row, plus a
    /// Removed row so the old side is represented too.
    fn code_intel_diff(relative_path: &str, added_line: &str) -> DiffViewState {
        let hunk = ProjectGitDiffHunk {
            old_start: 1,
            old_count: 2,
            new_start: 1,
            new_count: 2,
            hunk_id: "h1".to_owned(),
            lines: vec![
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Context,
                    text: "fn main() {".to_owned(),
                    old_line_number: Some(1),
                    new_line_number: Some(1),
                },
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Removed,
                    text: "    let removed = 1;".to_owned(),
                    old_line_number: Some(2),
                    new_line_number: None,
                },
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Added,
                    text: added_line.to_owned(),
                    old_line_number: None,
                    new_line_number: Some(2),
                },
            ],
        };
        DiffViewState {
            root: code_intel_root(),
            scope: ProjectDiffScope::Unstaged,
            path: Some(relative_path.to_owned()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![ProjectGitDiffFile {
                relative_path: relative_path.to_owned(),
                change_kind: None,
                is_binary: false,
                unmerged: false,
                hunks: vec![hunk],
            }],
        }
    }

    /// Mount a live unstaged diff tab with `on_disk` cached as the file's
    /// contents and the diff tab already holding its code intel.
    ///
    /// `on_disk` is passed separately from the diff on purpose: a test can make
    /// them disagree to exercise the staleness guard.
    /// What to seed alongside a mounted diff. Defaults are "nothing held, no
    /// pushed model, no modifier" — the cold state a diff tab opens in.
    #[derive(Clone, Copy, Default)]
    struct MountOpts {
        /// The diff tab already holds the file's contents + subscription, as it
        /// would after the pointer has settled over one of its rows.
        held: bool,
        /// Seed a resolved definition for the identifier at the start of the
        /// added row, so `navigable_range_at` answers.
        with_model: bool,
        /// The Cmd/Ctrl modifier is down.
        cmd_held: bool,
    }

    fn mount_code_intel_diff(
        container: HtmlElement,
        relative_path: &'static str,
        on_disk: &'static str,
        held: bool,
    ) -> MountedDiff {
        mount_code_intel_diff_with(
            container,
            relative_path,
            on_disk,
            "    let 名前 = 2;",
            MountOpts {
                held,
                ..Default::default()
            },
        )
    }

    /// A mounted diff plus the handles a test needs to drive it: the app state
    /// it was given, and the id of the real diff tab it renders into.
    struct MountedDiff {
        _handle: Box<dyn std::any::Any>,
        state: AppState,
        tab: TabId,
    }

    /// Mount a live unstaged diff of `relative_path` whose added row shows
    /// `added_line`, over a file whose on-disk contents are `on_disk`.
    ///
    /// `on_disk` is passed separately from the diff on purpose: a test can make
    /// them disagree to exercise the staleness guard.
    ///
    /// A real `TabContent::Diff` tab is opened in the center zone rather than a
    /// bare id being invented, because every code-intel request is gated on
    /// `file_occurrence_is_current`, which looks the tab up there. Inventing an
    /// id would make requests silently drop for a reason unrelated to what a
    /// test is asserting.
    fn mount_code_intel_diff_with(
        container: HtmlElement,
        relative_path: &'static str,
        on_disk: &'static str,
        added_line: &'static str,
        opts: MountOpts,
    ) -> MountedDiff {
        let shared: std::rc::Rc<RefCell<Option<(AppState, TabId)>>> =
            std::rc::Rc::new(RefCell::new(None));
        let shared_for_mount = shared.clone();
        let diff = code_intel_diff(relative_path, added_line);
        let handle = mount_to(container, move || {
            let state = AppState::new();
            let key = code_intel_key(relative_path);
            state.diff_contents.update(|diffs| {
                diffs.insert(
                    crate::state::DiffKey::new(
                        CODE_INTEL_HOST,
                        ProjectId(CODE_INTEL_PROJECT.to_owned()),
                        code_intel_root(),
                        ProjectDiffScope::Unstaged,
                        relative_path.to_owned(),
                    ),
                    diff.clone(),
                );
            });
            state.open_files.update(|files| {
                files.insert(
                    key.clone(),
                    crate::state::OpenFile {
                        path: key.path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(on_disk.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let tab = state
                .open_tab_in(
                    crate::state::PaneId::Primary,
                    crate::state::TabContent::Diff {
                        host_id: CODE_INTEL_HOST.to_owned(),
                        project_id: ProjectId(CODE_INTEL_PROJECT.to_owned()),
                        root: code_intel_root(),
                        scope: ProjectDiffScope::Unstaged,
                        revision: ProjectDiffRevision::WorkingTree,
                        path: relative_path.to_owned(),
                    },
                    "diff".to_owned(),
                    true,
                )
                .expect("diff tab opens");
            if opts.held {
                state.hold_diff_code_intel(tab, &key);
            }
            if opts.with_model {
                // The identifier occupying the first three bytes of file line 2
                // (which starts at byte 12), with a definition elsewhere.
                let model = protocol::CodeIntelFileModelPayload {
                    path: key.path.clone(),
                    version: ProjectFileVersion(1),
                    provider: protocol::CodeIntelProviderId("rust-analyzer".to_owned()),
                    language: protocol::CodeIntelLanguageId("rust".to_owned()),
                    model_range: protocol::CodeIntelModelRange::FullFile,
                    completeness: protocol::CodeIntelCompleteness::Complete,
                    occurrences: vec![protocol::CodeIntelOccurrence {
                        range: protocol::ByteRange { start: 12, end: 15 },
                        role: protocol::CodeIntelRole::Reference,
                        display: "let".to_owned(),
                        definition: vec![protocol::CodeIntelLocation {
                            path: key.path.clone(),
                            range: protocol::ByteRange { start: 0, end: 2 },
                        }],
                    }],
                };
                state.code_intel.update(|map| {
                    let file = map
                        .entry(crate::state::CodeIntelKey::from(&key))
                        .or_default();
                    file.set_rendered_version(ProjectFileVersion(1));
                    file.merge_versioned(ProjectFileVersion(1), |data| data.merge_model(model));
                });
            }
            state.cmd_held.set(opts.cmd_held);
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: CODE_INTEL_HOST.to_owned(),
                    project_id: ProjectId(CODE_INTEL_PROJECT.to_owned()),
                }));
            shared_for_mount.borrow_mut().replace((state.clone(), tab));
            provide_context(state);
            view! {
                <DiffView
                    tab_id=tab
                    host_id=CODE_INTEL_HOST.to_owned()
                    project_id=ProjectId(CODE_INTEL_PROJECT.to_owned())
                    root=code_intel_root()
                    scope=ProjectDiffScope::Unstaged
                    path=relative_path.to_owned()
                />
            }
        });
        let (state, tab) = shared.borrow().clone().expect("mount body ran");
        MountedDiff {
            _handle: Box::new(handle),
            state,
            tab,
        }
    }

    /// The `.diff-text` element of the row whose `data-anchor-side` is `side`
    /// and whose own line number is `line_number`.
    fn row_code_element(
        container: &HtmlElement,
        side: &str,
        line_number: u32,
    ) -> Option<web_sys::Element> {
        let selector = format!(
            ".diff-line[data-anchor-side=\"{side}\"][data-anchor-{side}-line=\"{line_number}\"] \
             .diff-text"
        );
        container.query_selector(&selector).unwrap()
    }

    /// A container for the pointer-driven code-intel tests.
    ///
    /// These tests resolve a position with `caretPositionFromPoint`, which
    /// answers by *viewport coordinate*, so unlike the render-only tests they
    /// are sensitive to the container's viewport position. A fixed box avoids
    /// page scroll moving the row off-screen; its scope owns its teardown.
    fn make_code_intel_container() -> ScopedRoot {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        container.set_id("code-intel-test-container");
        container
            .set_attribute(
                "style",
                "position: fixed; top: 0; left: 0; width: 800px; height: 600px; \
                 z-index: 99999; background: #fff; display: flex; flex-direction: column;",
            )
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        ScopedRoot::new(
            container.dyn_into::<HtmlElement>().unwrap(),
            "diff-code-intel",
        )
    }

    /// Viewport coordinates just inside `element`'s left edge.
    ///
    /// Asserts the point is on-screen first. An off-screen point makes
    /// `caretPositionFromPoint` return `None`, which would turn every "did this
    /// send a request?" assertion into a false negative that passes for the
    /// wrong reason.
    fn point_in(element: &web_sys::Element) -> (f64, f64) {
        let rect = element.get_bounding_client_rect();
        assert!(
            rect.width() > 0.0 && rect.height() > 0.0,
            "row has no layout box ({}x{}); it cannot be pointed at",
            rect.width(),
            rect.height()
        );
        let x = rect.left() + 1.0;
        let y = rect.top() + rect.height() / 2.0;
        assert!(
            x >= 0.0 && y >= 0.0,
            "row is off-screen at ({x}, {y}); caretPositionFromPoint would answer None \
             and the test would pass for the wrong reason"
        );
        // The point must actually hit-test into this row. Containers from
        // earlier tests share the page, and if one covers these coordinates the
        // caret API resolves inside *it* instead — the handler then correctly
        // declines, and the assertion downstream fails as "no frames sent",
        // which reads like a product bug rather than a test-environment one.
        // Checking here turns that into a failure that names the real cause.
        let document = web_sys::window().unwrap().document().unwrap();
        let hit = document.element_from_point(x as f32, y as f32);
        let landed_in_row = hit.as_ref().is_some_and(|hit| {
            element.contains(Some(hit.unchecked_ref()))
                || hit.contains(Some(element.unchecked_ref()))
        });
        assert!(
            landed_in_row,
            "point ({x}, {y}) hit-tests to {} which is outside the intended row; \
             something is covering the diff",
            hit.map(|hit| {
                let rect = hit.get_bounding_client_rect();
                format!(
                    "<{} id={:?} class={:?} at ({:.0},{:.0}) {:.0}x{:.0}>",
                    hit.tag_name(),
                    hit.id(),
                    hit.class_name(),
                    rect.left(),
                    rect.top(),
                    rect.width(),
                    rect.height(),
                )
            })
            .unwrap_or_else(|| "nothing".into())
        );
        (x, y)
    }

    /// Dispatch a synthesized mouse event positioned over `element`.
    ///
    /// The event is dispatched on the **scroll container**, not on `element`
    /// itself. Syntax tokens arrive asynchronously from the highlight worker and
    /// re-render each row's `.diff-text`, so a row's code node can be replaced
    /// between being looked up and being clicked — and an event dispatched on a
    /// detached node never reaches the handler, which listens on the container.
    /// The handler resolves the position by viewport coordinate, so dispatching
    /// on the (stable) container is equivalent and not timing-dependent.
    fn dispatch_over(container: &HtmlElement, element: &web_sys::Element, kind: &str, cmd: bool) {
        let (x, y) = point_in(element);
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_client_x(x as i32);
        init.set_client_y(y as i32);
        if cmd {
            init.set_ctrl_key(true);
            init.set_meta_key(true);
        }
        let event = web_sys::MouseEvent::new_with_mouse_event_init_dict(kind, &init).unwrap();
        container
            .query_selector(".diff-content")
            .unwrap()
            .expect("diff scroll container present")
            .dispatch_event(&event)
            .unwrap();
    }

    fn cmd_click(container: &HtmlElement, element: &web_sys::Element) {
        dispatch_over(container, element, "click", true);
    }

    fn mouse_move(container: &HtmlElement, element: &web_sys::Element) {
        dispatch_over(container, element, "mousemove", false);
    }

    /// Cmd/Ctrl+click on an **added** row resolves the position to an absolute
    /// byte offset **into the file on disk** — not into the diff — and asks the
    /// server about it.
    ///
    /// The file's first line is 12 bytes (`fn main() {` + `\n`), so the added
    /// row's line 2 starts at byte 12; four spaces of indent put `let` at byte
    /// 16. Getting this wrong by even one line is the whole risk of hanging code
    /// intel off a diff, so the test pins the exact number.
    #[wasm_bindgen_test]
    async fn cmd_click_on_added_row_navigates_at_the_file_byte_offset() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, true);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        // 4 px in from the left edge of the code lands inside the leading
        // indent; +1 char widths are unreliable, so click the row start and
        // assert the offset is the line start.
        cmd_click(&container, &code);
        for _ in 0..10 {
            next_tick().await;
        }

        let frames = captured_frames("code_intel_navigate");
        assert_eq!(
            frames.len(),
            1,
            "expected exactly one code_intel_navigate, got {frames:?}"
        );
        let payload: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(
            payload["path"]["relative_path"], "main.rs",
            "navigate must address the file the row belongs to"
        );
        assert_eq!(
            payload["offset"], 12,
            "line 2 of the file starts at byte 12 (line 1 is `fn main() {{` + newline); \
             got {payload:?}"
        );
    }

    /// A **removed** row has no counterpart on disk, so there is no honest
    /// position to resolve. Cmd/Ctrl+click over it must stay inert rather than
    /// answer against the line number of some other row.
    #[wasm_bindgen_test]
    async fn cmd_click_on_removed_row_sends_nothing() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, true);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "old", 2).expect("removed row rendered");
        cmd_click(&container, &code);
        for _ in 0..10 {
            next_tick().await;
        }

        assert!(
            captured_frames("code_intel_navigate").is_empty(),
            "the old side of a diff does not exist on disk; it must not be queried"
        );
    }

    /// The diff payload is a snapshot. If the file was rewritten since it was
    /// fetched, the row's line number now addresses different text — answering
    /// would silently resolve a symbol other than the one under the cursor. The
    /// row-text equality check must decline instead.
    #[wasm_bindgen_test]
    async fn cmd_click_declines_when_the_file_no_longer_matches_the_row() {
        ensure_styles_loaded();
        install_send_stub();

        // Same line 1, but line 2 has been rewritten out from under the diff.
        let on_disk = "fn main() {\n    let something_else = 9;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, true);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        cmd_click(&container, &code);
        for _ in 0..10 {
            next_tick().await;
        }

        assert!(
            captured_frames("code_intel_navigate").is_empty(),
            "a row whose text no longer matches the file must not be resolved against it"
        );

        // The unchanged context row still matches the file, so it stays usable —
        // staleness is judged per row, not by disabling the whole file.
        let context_row = row_code_element(&container, "new", 1).expect("context row rendered");
        cmd_click(&container, &context_row);
        for _ in 0..10 {
            next_tick().await;
        }
        let frames = captured_frames("code_intel_navigate");
        assert_eq!(
            frames.len(),
            1,
            "the still-matching context row should resolve, got {frames:?}"
        );
        let payload: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(payload["offset"], 0, "line 1 of the file starts at byte 0");
    }

    /// Without the diff tab's hold, the file's contents in `open_files` belong
    /// to someone else and there may be no subscription — a request would be
    /// dropped on arrival. Declining keeps a pointless round trip off the wire.
    #[wasm_bindgen_test]
    async fn cmd_click_sends_nothing_before_the_file_is_held() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, false);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        cmd_click(&container, &code);
        for _ in 0..10 {
            next_tick().await;
        }

        assert!(captured_frames("code_intel_navigate").is_empty());
    }

    /// Hovering the new side pulls the file's contents + subscription exactly
    /// once, however many events the pointer generates. Lazy, per-file
    /// subscription is what keeps a whole-root diff from `didOpen`-ing every
    /// file it lists in the language server.
    #[wasm_bindgen_test]
    async fn hovering_subscribes_the_file_once() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        // Not pre-held: the hover itself is what must acquire the hold.
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, false);
        next_tick().await;
        next_tick().await;

        // Re-query each pass: the row's code node is replaced when syntax
        // tokens land, and a stale handle would be measuring a detached node.
        for _ in 0..3 {
            let code = row_code_element(&container, "new", 2).expect("added row rendered");
            mouse_move(&container, &code);
            next_tick().await;
        }
        for _ in 0..10 {
            next_tick().await;
        }

        let subscribes = captured_frames("code_intel_subscribe_file");
        assert_eq!(
            subscribes.len(),
            1,
            "three mousemoves over one file must produce one subscription, got {subscribes:?}"
        );
        let payload: serde_json::Value = serde_json::from_str(&subscribes[0]).unwrap();
        assert_eq!(payload["path"]["relative_path"], "main.rs");
        assert_eq!(
            captured_frames("project_read_file").len(),
            1,
            "the contents read is paired with the subscription"
        );
    }

    /// Hovering the **old** side subscribes nothing: there is no on-disk file
    /// position behind a removed line to ask about.
    #[wasm_bindgen_test]
    async fn hovering_the_old_side_subscribes_nothing() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, false);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "old", 2).expect("removed row rendered");
        mouse_move(&container, &code);
        for _ in 0..10 {
            next_tick().await;
        }

        assert!(captured_frames("code_intel_subscribe_file").is_empty());
    }

    // ── Code-intel affordances: link cue, explanations, menu ───────────────

    /// A file whose second line starts with an identifier at byte 12, matching
    /// the occurrence `MountOpts::with_model` seeds.
    const LINK_ON_DISK: &str = "fn main() {\nlet total = 2;\n}\n";
    const LINK_ADDED_LINE: &str = "let total = 2;";

    fn query_test(container: &HtmlElement, id: &str) -> Option<web_sys::Element> {
        container
            .query_selector(&format!("[data-test=\"{id}\"]"))
            .unwrap()
    }

    /// Menus render at the document root (they are fixed-position overlays), so
    /// they are not inside the mount container.
    fn query_document(selector: &str) -> Option<web_sys::Element> {
        web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .query_selector(selector)
            .unwrap()
    }

    fn context_click(container: &HtmlElement, element: &web_sys::Element) {
        let (x, y) = point_in(element);
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_client_x(x as i32);
        init.set_client_y(y as i32);
        let event =
            web_sys::MouseEvent::new_with_mouse_event_init_dict("contextmenu", &init).unwrap();
        container
            .query_selector(".diff-content")
            .unwrap()
            .expect("diff scroll container present")
            .dispatch_event(&event)
            .unwrap();
    }

    /// Holding Cmd/Ctrl over a navigable identifier marks it as clickable, and
    /// the mark covers *the identifier*, not the whole line — otherwise it would
    /// say nothing about where to click.
    #[wasm_bindgen_test]
    async fn cmd_held_marks_the_navigable_symbol_as_clickable() {
        ensure_styles_loaded();
        install_send_stub();

        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff_with(
            container.clone(),
            "main.rs",
            LINK_ON_DISK,
            LINK_ADDED_LINE,
            MountOpts {
                held: true,
                with_model: true,
                cmd_held: true,
            },
        );
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        mouse_move(&container, &code);
        for _ in 0..4 {
            next_tick().await;
        }

        let link = query_test(&container, "diff-cmd-link")
            .expect("holding the modifier over a navigable identifier should mark it clickable");
        let link_rect = link.get_bounding_client_rect();
        let code_rect = code.get_bounding_client_rect();
        assert!(
            link_rect.width() > 0.0,
            "the mark must have width to be visible"
        );
        assert!(
            link_rect.width() < code_rect.width(),
            "the mark covers the identifier ({}px), so it must be narrower than the whole \
             rendered line ({}px)",
            link_rect.width(),
            code_rect.width()
        );
        assert!(
            link_rect.left() >= code_rect.left() - 1.0,
            "the mark must sit within the rendered line, not left of it"
        );
    }

    /// The mark is an affordance for a held modifier: releasing it takes the
    /// mark away, so it never claims a plain click will navigate.
    #[wasm_bindgen_test]
    async fn releasing_the_modifier_removes_the_clickable_mark() {
        ensure_styles_loaded();
        install_send_stub();

        let container = make_code_intel_container();
        let mounted = mount_code_intel_diff_with(
            container.clone(),
            "main.rs",
            LINK_ON_DISK,
            LINK_ADDED_LINE,
            MountOpts {
                held: true,
                with_model: true,
                cmd_held: true,
            },
        );
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        mouse_move(&container, &code);
        for _ in 0..4 {
            next_tick().await;
        }
        assert!(query_test(&container, "diff-cmd-link").is_some());

        // Release the modifier the way the app-level key handler does.
        mounted.state.cmd_held.set(false);
        for _ in 0..4 {
            next_tick().await;
        }
        assert!(
            query_test(&container, "diff-cmd-link").is_none(),
            "the clickable mark must not outlive the modifier"
        );
    }

    /// Cmd/Ctrl+clicking a removed line cannot resolve anything, and saying so
    /// is the difference between "not supported here" and "this feature is
    /// broken".
    #[wasm_bindgen_test]
    async fn cmd_click_on_a_removed_row_explains_itself() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, true);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "old", 2).expect("removed row rendered");
        cmd_click(&container, &code);
        for _ in 0..4 {
            next_tick().await;
        }

        let notice = query_test(&container, "diff-code-intel-notice")
            .expect("an unanswerable explicit action must explain itself");
        let text = notice.text_content().unwrap_or_default();
        assert!(
            text.contains("Removed lines"),
            "notice should name the reason, got {text:?}"
        );
        assert!(
            captured_frames("code_intel_navigate").is_empty(),
            "explaining must not also send a request"
        );
    }

    /// Right-clicking a resolvable row offers Show References, and choosing it
    /// asks the server — find-references works from a diff, not just a file.
    #[wasm_bindgen_test]
    async fn show_references_from_a_diff_row_queries_the_server() {
        ensure_styles_loaded();
        install_send_stub();

        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff_with(
            container.clone(),
            "main.rs",
            LINK_ON_DISK,
            LINK_ADDED_LINE,
            MountOpts {
                held: true,
                with_model: true,
                cmd_held: false,
            },
        );
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "new", 2).expect("added row rendered");
        context_click(&container, &code);
        for _ in 0..4 {
            next_tick().await;
        }

        let menu = query_document(".context-menu").expect("right-click opens the code-intel menu");
        let buttons = menu.query_selector_all("button").unwrap();
        assert_eq!(buttons.length(), 2, "Go to Definition and Show References");
        let references: web_sys::HtmlElement = buttons
            .item(1)
            .unwrap()
            .dyn_into()
            .expect("second action is an element");
        assert!(
            references
                .text_content()
                .unwrap_or_default()
                .contains("References"),
            "second action should be Show References"
        );
        references.click();
        for _ in 0..10 {
            next_tick().await;
        }

        let frames = captured_frames("code_intel_find_references");
        assert_eq!(
            frames.len(),
            1,
            "Show References should query the server once, got {frames:?}"
        );
        let payload: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(payload["path"]["relative_path"], "main.rs");
        assert_eq!(
            payload["offset"], 12,
            "the query addresses the identifier at the start of file line 2"
        );
    }

    /// Right-clicking a row that cannot be resolved still opens the menu, with
    /// the actions disabled and the reason shown — the same contract the file
    /// viewer has, so a diff never presents an action that would do nothing.
    #[wasm_bindgen_test]
    async fn right_click_on_a_removed_row_disables_the_actions_and_says_why() {
        ensure_styles_loaded();
        install_send_stub();

        let on_disk = "fn main() {\n    let 名前 = 2;\n}\n";
        let container = make_code_intel_container();
        let _mounted = mount_code_intel_diff(container.clone(), "main.rs", on_disk, true);
        next_tick().await;
        next_tick().await;

        let code = row_code_element(&container, "old", 2).expect("removed row rendered");
        context_click(&container, &code);
        for _ in 0..4 {
            next_tick().await;
        }

        let menu = query_document(".context-menu").expect("right-click opens the menu");
        let buttons = menu.query_selector_all("button").unwrap();
        assert_eq!(buttons.length(), 2);
        for i in 0..buttons.length() {
            let button: web_sys::HtmlButtonElement =
                buttons.item(i).unwrap().dyn_into().expect("action button");
            assert!(
                button.disabled(),
                "a removed line has no position, so its actions must be disabled"
            );
        }
        let hint = menu
            .query_selector(".context-menu-hint")
            .unwrap()
            .expect("a disabled menu must carry its reason");
        let text = hint.text_content().unwrap_or_default();
        assert!(
            text.contains("Removed lines"),
            "hint should name the reason, got {text:?}"
        );
    }

    fn diff_publication(container: &HtmlElement) -> Vec<(String, f64, f64)> {
        query_all(container, ".diff-line")
            .into_iter()
            .filter(|row| row.get_bounding_client_rect().width() > 0.0)
            .map(|row| {
                let rect = row.get_bounding_client_rect();
                (row.text_content().unwrap(), rect.top(), rect.bottom())
            })
            .collect()
    }

    fn assert_populated_diff(container: &HtmlElement, total: usize) {
        let scrollport = diff_scrollport(container);
        let viewport = scrollport.get_bounding_client_rect();
        let mut panes = query_all(container, ".diff-pane");
        if panes.is_empty() {
            panes = query_all(container, ".diff-hunks");
        }
        let mut paired_tops = std::collections::BTreeMap::new();
        for pane in panes {
            if pane.get_bounding_client_rect().width() == 0.0 {
                continue;
            }
            let nodes = pane.query_selector_all(".diff-line").unwrap();
            let mut previous: Option<(usize, f64)> = None;
            let mut first = None;
            let mut last = None;
            // The retained Chrome failure has 20.390625px hunk chrome and 20px
            // code rows. An origin inferred from an EOF spacer is not the
            // document's origin. Check perceived row spacing and pane alignment.
            for i in 0..nodes.length() {
                let row = nodes
                    .item(i)
                    .unwrap()
                    .dyn_into::<web_sys::Element>()
                    .unwrap();
                let rect = row.get_bounding_client_rect();
                let number: usize = row
                    .get_attribute("data-anchor-new-line")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(
                    row.query_selector(".diff-text")
                        .unwrap()
                        .unwrap()
                        .text_content()
                        .unwrap(),
                    format!("line {}", number - 1)
                );
                assert_eq!(rect.height(), 20.0, "diff row height changed");
                if let Some((before, bottom)) = previous {
                    assert_eq!(number, before + 1, "a code line was skipped");
                    assert_eq!(rect.top(), bottom, "gap between code rows");
                }
                if let Some(top) = paired_tops.insert(number, rect.top()) {
                    assert_eq!(rect.top(), top, "side-by-side lines lost alignment");
                }
                first.get_or_insert((number, rect.top()));
                last = Some((number, rect.bottom()));
                previous = Some((number, rect.bottom()));
            }
            let (first_number, first_top) = first.unwrap();
            let chrome = if first_number == 1 {
                container
                    .query_selector(".diff-file-header")
                    .unwrap()
                    .unwrap()
                    .get_bounding_client_rect()
                    .height()
                    + pane
                        .query_selector(".diff-hunk-header")
                        .unwrap()
                        .map_or(0.0, |header| header.get_bounding_client_rect().height())
            } else {
                0.0
            };
            assert!(
                first_top <= viewport.top() + chrome,
                "blank top of diff viewport"
            );
            let (last_number, last_bottom) = last.unwrap();
            if last_number < total {
                assert!(
                    last_bottom >= viewport.bottom(),
                    "blank bottom of diff viewport"
                );
            } else {
                let footer = pane
                    .query_selector(".diff-hunk-footer")
                    .unwrap()
                    .map_or(0.0, |footer| footer.get_bounding_client_rect().height());
                assert_eq!(
                    last_bottom + footer,
                    pane.get_bounding_client_rect().bottom(),
                    "code EOF is separated from the end of the content"
                );
                if scrollport.scroll_top()
                    == scrollport.scroll_height() - scrollport.client_height()
                {
                    // scrollHeight/scrollTop are integer pixels; DOMRects retain fractions.
                    assert!(
                        (last_bottom + footer - viewport.bottom()).abs() < 1.0,
                        "the native EOF extent lost the last visible code row"
                    );
                }
            }
        }
    }

    #[wasm_bindgen_test]
    async fn large_diff_only_renders_visible_window() {
        ensure_styles_loaded();
        for mode in [DiffViewMode::Unified, DiffViewMode::SideBySide] {
            for context_mode in [DiffContextMode::Hunks, DiffContextMode::FullFile] {
                for total_lines in [20usize, 2000] {
                    let root = ProjectRootPath("test-root".to_owned());
                    let scope = ProjectDiffScope::Unstaged;
                    let mut diff = synth_added_diff(total_lines, root.clone());
                    diff.context_mode = context_mode;
                    diff.files[0].relative_path = "big.txt".to_owned();
                    for line in &mut diff.files[0].hunks[0].lines {
                        line.kind = ProjectGitDiffLineKind::Context;
                        line.old_line_number = line.new_line_number;
                    }
                    let container = make_container();
                    let find_open = StoredValue::new(None);
                    let handle = mount_to(container.clone(), move || {
                        let state = AppState::new();
                        state.find_bar_open.set(total_lines == 20);
                        find_open.set_value(Some(state.find_bar_open));
                        state.save_tab_scroll_state(
                            TabId(90_001),
                            TabScrollState {
                                scroll_top: if total_lines == 20 { 0 } else { 39_800 },
                            },
                        );
                        state.diff_view_mode.set(mode);
                        state.diff_context_mode.set(context_mode);
                        state.diff_contents.update(|d| {
                            d.insert(
                                crate::state::DiffKey::new(
                                    "h",
                                    ProjectId("p".to_owned()),
                                    root.clone(),
                                    scope,
                                    "big.txt".to_owned(),
                                ),
                                diff.clone(),
                            );
                        });
                        provide_context(state);
                        view! {
                            <DiffView tab_id=TabId(90_001) host_id="h".to_owned() project_id=ProjectId("p".to_owned())
                                root=root.clone() scope=scope path="big.txt".to_owned() />
                        }
                    });
                    next_tick().await;
                    next_frame().await;
                    next_tick().await;
                    let scrollport = diff_scrollport(&container);
                    if total_lines == 20 {
                        assert!(container.query_selector(".find-bar").unwrap().is_some());
                        assert_eq!(
                            scrollport.scroll_height(),
                            scrollport.client_height(),
                            "Find introduced scrolling into a short diff"
                        );
                        let published = diff_publication(&container);
                        scrollport.set_scroll_top(20);
                        assert_eq!(scrollport.scroll_top(), 0);
                        assert_eq!(diff_publication(&container), published);
                        drop(handle);
                        container.remove();
                        continue;
                    }
                    assert_eq!(
                        scrollport.scroll_top(),
                        39_800.min(scrollport.scroll_height() - scrollport.client_height()),
                        "saved EOF scroll was not restored"
                    );
                    let extent = scrollport.scroll_height();
                    assert!(extent > 40_000, "offscreen rows lost their extent");
                    assert!(query_all(&container, ".diff-line").len() < total_lines / 2);
                    assert_populated_diff(&container, total_lines);
                    for target in [12_000, 4_000, 36_000, 0, 20_000] {
                        let published = diff_publication(&container);
                        scrollport.set_scroll_top(target);
                        assert_eq!(
                            diff_publication(&container),
                            published,
                            "native scrolling discarded the complete diff publication",
                        );
                        scrollport
                            .dispatch_event(&web_sys::Event::new("scroll").unwrap())
                            .unwrap();
                        next_tick().await;
                        assert_populated_diff(&container, total_lines);
                        assert_eq!(scrollport.scroll_height(), extent);
                    }
                    find_open.get_value().unwrap().set(true);
                    next_tick().await;
                    next_frame().await;
                    next_tick().await;
                    assert_populated_diff(&container, total_lines);
                    let find_top = container
                        .query_selector(".find-bar")
                        .unwrap()
                        .unwrap()
                        .get_bounding_client_rect()
                        .top();
                    let published = diff_publication(&container);
                    scrollport.set_scroll_top(20_020);
                    assert_eq!(diff_publication(&container), published);
                    scrollport
                        .dispatch_event(&web_sys::Event::new("scroll").unwrap())
                        .unwrap();
                    next_tick().await;
                    assert_populated_diff(&container, total_lines);
                    assert_eq!(
                        container
                            .query_selector(".find-bar")
                            .unwrap()
                            .unwrap()
                            .get_bounding_client_rect()
                            .top(),
                        find_top
                    );
                    scrollport.set_scroll_top(20_000);
                    scrollport
                        .dispatch_event(&web_sys::Event::new("scroll").unwrap())
                        .unwrap();
                    next_tick().await;

                    container.style().set_property("height", "2600px").unwrap();
                    next_frame().await;
                    next_tick().await;
                    assert_populated_diff(&container, total_lines);
                    assert!(query_all(&container, ".diff-line").len() < total_lines / 2);

                    let row = new_side_row(&container, 1001).unwrap();
                    let selected_top = row.get_bounding_client_rect().top();
                    let text = row.query_selector(".diff-text").unwrap().unwrap();
                    let range = web_sys::window()
                        .unwrap()
                        .document()
                        .unwrap()
                        .create_range()
                        .unwrap();
                    range.select_node_contents(&text).unwrap();
                    let selection = web_sys::window().unwrap().get_selection().unwrap().unwrap();
                    selection.remove_all_ranges().unwrap();
                    selection.add_range(&range).unwrap();
                    scrollport.set_scroll_top(scrollport.scroll_top() + 20);
                    scrollport
                        .dispatch_event(&web_sys::Event::new("scroll").unwrap())
                        .unwrap();
                    next_tick().await;
                    assert_eq!(selection.to_string().as_string().unwrap(), "line 1000");
                    assert_eq!(
                        new_side_row(&container, 1001)
                            .unwrap()
                            .get_bounding_client_rect()
                            .top(),
                        selected_top - 20.0,
                        "retained selection moved by the wrong scroll distance"
                    );
                    selection.remove_all_ranges().unwrap();
                    let input = container
                        .query_selector("[aria-label='Find']")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<web_sys::HtmlInputElement>()
                        .unwrap();
                    input.set_value("line 1777");
                    input
                        .dispatch_event(&web_sys::Event::new("input").unwrap())
                        .unwrap();
                    next_tick().await;
                    let matched = new_side_row(&container, 1778)
                        .unwrap()
                        .get_bounding_client_rect();
                    let viewport = scrollport.get_bounding_client_rect();
                    assert!(
                        matched.top() >= viewport.top() && matched.bottom() <= viewport.bottom()
                    );
                    drop(handle);
                    container.remove();
                }
            }
        }
    }

    /// CRITICAL: Virtualization must stay engaged when the host passes
    /// review-mode decoration callbacks. Regression we're guarding against:
    /// a previous refactor disabled virt whenever any decoration was set,
    /// blowing up the DOM for 1500-line files in review mode and making
    /// them feel sluggish to open. The decoration callback is responsible
    /// for returning `None` when there's nothing to show — that keeps lines
    /// uniform-height and the row-count math correct.
    #[wasm_bindgen_test]
    async fn large_diff_with_decorations_still_virtualizes() {
        ensure_styles_loaded();
        let root = ProjectRootPath("test-root".to_owned());
        let scope = ProjectDiffScope::Unstaged;
        let total_lines = 1500usize;
        let mut diff = synth_added_diff(total_lines, root.clone());
        diff.files
            .extend((0..100).map(|i| binary_diff(&format!("asset-{i}.bin")).files.remove(0)));
        let mut last = synth_added_diff(1800, root.clone()).files.remove(0);
        last.relative_path = "last.txt".to_owned();
        diff.files.push(last);

        let line_decoration: super::DecorationLineFn = std::sync::Arc::new(|_, path, _, line| {
            (path == "big.rs" && line == Some(10)).then(|| {
                view! { <div style="grid-column: 1/-1; height: 120px">"Review comment"</div> }
                    .into_any()
            })
        });
        // Pointer-down callback stand-in: the real review surface uses
        // this to start a drag selection. For virtualization purposes
        // any non-None callback exercises the same code path.
        let pointer_down: super::GutterPointerDownFn = std::sync::Arc::new(|_, _, _, _| {});

        let container = make_container();
        let mount_root = root.clone();
        let mount_path = String::new();
        let contents = StoredValue::new(None);
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.find_bar_open.set(true);
            contents.set_value(Some(state.diff_contents));
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h",
                        protocol::ProjectId("p".to_owned()),
                        mount_root.clone(),
                        scope,
                        mount_path.clone(),
                    ),
                    DiffViewState::for_request(
                        None,
                        mount_root.clone(),
                        scope,
                        None,
                        DiffContextMode::Hunks,
                    ),
                );
            });
            provide_context(state);
            view! {
                <DiffView
                    host_id="h".to_owned()
                    project_id=protocol::ProjectId("p".to_owned())
                    root=mount_root.clone()
                    scope=scope
                    path=mount_path.clone()
                    decorations=Signal::stored(DiffDecorations {
                        gutter_pointer_down: Some(pointer_down.clone()),
                        decoration_below_line: Some(line_decoration.clone()),
                        ..Default::default()
                    })
                />
            }
        });
        next_tick().await;
        assert!(container.inner_text().contains("Loading diff"));

        let input = container
            .query_selector("[aria-label='Find']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlInputElement>()
            .unwrap();
        input.set_value("line 1777");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        contents.get_value().unwrap().update(|diffs| {
            *diffs.values_mut().next().unwrap() = diff;
        });
        next_tick().await;
        next_frame().await;
        next_tick().await;

        let rendered = container.query_selector_all(".diff-line").unwrap().length() as usize;
        assert!(
            rendered > 0 && rendered < 250,
            "decorations must not disable virtualization: rendered {rendered} of \
             {total_lines} lines (expected < 250)"
        );

        // None-returning decoration callbacks must not leave empty
        // `.review-thread-region` boxes in the DOM (looks like a
        // dropzone, confuses users).
        let empty_threads = container
            .query_selector_all(".review-thread-region:empty")
            .unwrap()
            .length();
        assert_eq!(
            empty_threads, 0,
            "empty thread-region elements should not be emitted"
        );

        // Each rendered diff line must expose its anchor side+line as
        // data attributes — the drag-selection hit-test depends on this.
        let line: HtmlElement = container
            .query_selector(".diff-line")
            .unwrap()
            .expect("at least one diff-line rendered")
            .dyn_into()
            .unwrap();
        assert!(
            line.get_attribute("data-anchor-side").is_some(),
            "diff-line must expose data-anchor-side for drag hit-testing"
        );
        assert!(
            line.get_attribute("data-anchor-line").is_some(),
            "diff-line must expose data-anchor-line for drag hit-testing"
        );

        // The canonical gutter must carry the clickable class so its
        // cursor reads as :pointer for the click+drag affordance.
        let canonical_gutter = line
            .query_selector(".diff-gutter-clickable")
            .unwrap()
            .expect("canonical gutter should be clickable when callback set");
        let _ = canonical_gutter;

        let hit = container
            .query_selector(".find-hit-active")
            .unwrap()
            .unwrap();
        assert_eq!(hit.text_content().unwrap(), "line 1777");
        let matched = hit.get_bounding_client_rect();
        let viewport = diff_scrollport(&container).get_bounding_client_rect();
        assert!(matched.top() >= viewport.top() && matched.bottom() <= viewport.bottom());

        input.set_value("line 9");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        next_frame().await;
        next_tick().await;
        assert!(container.inner_text().contains("Review comment"));
        let port = diff_scrollport(&container);
        port.set_scroll_top(16_000);
        port.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        next_frame().await;
        next_frame().await;
        next_tick().await;
        assert!(!container.inner_text().contains("Review comment"));
        let manual = new_side_row(&container, 810)
            .expect("manual scroll retained")
            .get_bounding_client_rect();
        assert!(manual.top() >= viewport.top() && manual.bottom() <= viewport.bottom());
    }

    /// In SBS mode, consecutive `.diff-hunk` siblings inside a `.diff-pane`
    /// (a `display: grid` container) must pack tightly with no extra space
    /// between them. Regression: without `align-content: start` Chrome
    /// stretches auto-sized grid rows to fill the pane's flex height,
    /// inflating each `.diff-hunk` track and leaving a visible empty
    /// region inside each hunk that reads as a gap before the next hunk
    /// header.
    #[wasm_bindgen_test]
    async fn sbs_hunks_pack_with_no_inter_hunk_gap() {
        ensure_styles_loaded();
        let root = ProjectRootPath("test-root".to_owned());
        let scope = ProjectDiffScope::Unstaged;
        let path = "multi.rs".to_owned();

        let mk_hunk = |old_start: u32, new_start: u32, hunk_id: &str| ProjectGitDiffHunk {
            old_start,
            old_count: 2,
            new_start,
            new_count: 2,
            hunk_id: hunk_id.to_owned(),
            lines: vec![
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Context,
                    text: format!("ctx line {old_start}"),
                    old_line_number: Some(old_start),
                    new_line_number: Some(new_start),
                },
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Context,
                    text: format!("ctx line {}", old_start + 1),
                    old_line_number: Some(old_start + 1),
                    new_line_number: Some(new_start + 1),
                },
            ],
        };
        let file = ProjectGitDiffFile {
            relative_path: path.clone(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![mk_hunk(431, 431, "h1"), mk_hunk(459, 458, "h2")],
        };
        let diff = DiffViewState {
            root: root.clone(),
            scope,
            path: Some(path.clone()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![file],
        };

        let container = make_container();
        let mount_root = root.clone();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.diff_view_mode.set(DiffViewMode::SideBySide);
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h",
                        protocol::ProjectId("p".to_owned()),
                        mount_root.clone(),
                        scope,
                        mount_path.clone(),
                    ),
                    diff.clone(),
                );
            });
            provide_context(state);
            view! {
                <DiffView
                    host_id="h".to_owned()
                    project_id=protocol::ProjectId("p".to_owned())
                    root=mount_root.clone()
                    scope=scope
                    path=mount_path.clone()
                />
            }
        });
        next_tick().await;
        next_tick().await;

        let left_pane = container
            .query_selector(".diff-pane-left")
            .unwrap()
            .expect("left SBS pane present")
            .dyn_into::<HtmlElement>()
            .unwrap();
        let hunks = left_pane.query_selector_all(".diff-hunk").unwrap();
        assert_eq!(hunks.length(), 2, "expected two hunks in left pane");

        let h0 = hunks
            .item(0)
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .get_bounding_client_rect();
        let h1 = hunks
            .item(1)
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .get_bounding_client_rect();
        let gap = h1.top() - h0.bottom();
        assert!(
            gap.abs() < 1.0,
            "expected hunks to pack tightly, got {gap}px between them \
             (hunk0 bottom={}, hunk1 top={})",
            h0.bottom(),
            h1.top(),
        );

        // Each hunk should hug its content (header ~22px + 2 ctx lines × 20px
        // = ~62px). Without `align-content: start` Chrome inflates each hunk
        // to roughly half the pane height, which would be > 200px each.
        assert!(
            h0.height() < 120.0,
            "first hunk inflated to {}px (content should be ~62px); \
             grid rows are stretching when they shouldn't",
            h0.height(),
        );
    }

    // ── Review-integrated normal diff tab + binary placeholder ──────────

    fn review_root() -> ProjectRootPath {
        ProjectRootPath("/repo".to_owned())
    }

    fn small_foo_diff() -> DiffViewState {
        let hunk = ProjectGitDiffHunk {
            old_start: 1,
            old_count: 1,
            new_start: 1,
            new_count: 3,
            hunk_id: "src/foo.rs:1".to_owned(),
            lines: vec![
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Context,
                    text: "fn handle()".to_owned(),
                    old_line_number: Some(1),
                    new_line_number: Some(1),
                },
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Added,
                    text: "    let x = 1;".to_owned(),
                    old_line_number: None,
                    new_line_number: Some(2),
                },
                ProjectGitDiffLine {
                    kind: ProjectGitDiffLineKind::Added,
                    text: "    let y = 2;".to_owned(),
                    old_line_number: None,
                    new_line_number: Some(3),
                },
            ],
        };
        DiffViewState {
            root: review_root(),
            // The canonical review surface is the whole-root unstaged diff;
            // review affordances only bind on this scope.
            scope: ProjectDiffScope::Unstaged,
            path: Some("src/foo.rs".to_owned()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![ProjectGitDiffFile {
                relative_path: "src/foo.rs".to_owned(),
                change_kind: None,
                is_binary: false,
                unmerged: false,
                hunks: vec![hunk],
            }],
        }
    }

    fn binary_diff(path: &str) -> DiffViewState {
        DiffViewState {
            root: review_root(),
            scope: ProjectDiffScope::Unstaged,
            path: Some(path.to_owned()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![ProjectGitDiffFile {
                relative_path: path.to_owned(),
                change_kind: None,
                is_binary: true,
                unmerged: false,
                hunks: vec![],
            }],
        }
    }

    fn unmerged_diff(path: &str) -> DiffViewState {
        DiffViewState {
            root: review_root(),
            scope: ProjectDiffScope::Unstaged,
            path: Some(path.to_owned()),
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![ProjectGitDiffFile {
                relative_path: path.to_owned(),
                change_kind: None,
                is_binary: false,
                unmerged: true,
                hunks: vec![],
            }],
        }
    }

    fn one_added_line_file(path: &str, text: &str) -> ProjectGitDiffFile {
        ProjectGitDiffFile {
            relative_path: path.to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![ProjectGitDiffHunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 2,
                hunk_id: format!("{path}:1"),
                lines: vec![
                    ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Context,
                        text: "fn x()".to_owned(),
                        old_line_number: Some(1),
                        new_line_number: Some(1),
                    },
                    ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Added,
                        text: text.to_owned(),
                        old_line_number: None,
                        new_line_number: Some(2),
                    },
                ],
            }],
        }
    }

    /// The whole-root review surface: empty `path` (all unstaged files in
    /// the root) with two changed files.
    fn all_files_diff() -> DiffViewState {
        DiffViewState {
            root: review_root(),
            scope: ProjectDiffScope::Unstaged,
            path: None,
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![
                one_added_line_file("src/foo.rs", "    let a = 1;"),
                one_added_line_file("src/bar.rs", "    let b = 2;"),
            ],
        }
    }

    fn draft_review(path: &str, line: u32, body: &str) -> protocol::Review {
        use protocol::*;
        Review {
            id: ReviewId("rev-1".to_owned()),
            project_id: ProjectId("proj-1".to_owned()),
            origin_agent_id: AgentId("project-review:rev-1".to_owned()),
            origin_session_id: SessionId("s".to_owned()),
            selection: ReviewDiffSelection::AllUncommitted,
            status: ReviewStatus::Draft,
            diffs: vec![],
            file_snapshots: Vec::new(),
            comments: vec![ReviewComment {
                id: ReviewCommentId("c1".to_owned()),
                location: ReviewLocation {
                    root: review_root(),
                    relative_path: path.to_owned(),
                    target: protocol::ReviewTarget::UnstagedDiff,
                    anchor: ReviewAnchor::LineRange {
                        side: ReviewDiffSide::New,
                        start_line: line,
                        end_line: line,
                    },
                },
                anchor_status: ReviewAnchorStatus::Current,
                body: body.to_owned(),
                source: ReviewCommentSource::User,
                created_at_ms: 1,
                updated_at_ms: 1,
            }],
            suggestions: vec![],
            ai_reviewer: ReviewAiReviewerState {
                rounds: Vec::new(),
                status: ReviewAiReviewerStatus::Idle,
                agent_id: None,
                error: None,
                scope: Default::default(),
            },
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn draft_review_for(
        id: &str,
        project: &str,
        path: &str,
        line: u32,
        body: &str,
    ) -> protocol::Review {
        use protocol::*;
        let mut r = draft_review(path, line, body);
        r.id = ReviewId(id.to_owned());
        r.project_id = ProjectId(project.to_owned());
        if let Some(c) = r.comments.first_mut() {
            c.id = ReviewCommentId(format!("c-{id}"));
        }
        r
    }

    fn summary_for(review: &protocol::Review) -> protocol::ReviewSummary {
        protocol::ReviewSummary {
            id: review.id.clone(),
            scope: protocol::ReviewSummaryScope::Workspace,
            status: review.status.clone(),
            origin_session_id: review.origin_session_id.clone(),
            origin_agent_id: review.origin_agent_id.clone(),
            created_at_ms: 0,
            updated_at_ms: 1,
            user_comment_count: review.comments.len() as u32,
            pending_suggestion_count: 0,
            file_comment_counts: vec![],
        }
    }

    fn project_info(host: &str, project: &str, root: &str) -> crate::state::ProjectInfo {
        crate::state::ProjectInfo {
            host_id: host.to_owned(),
            project: protocol::Project {
                id: protocol::ProjectId(project.to_owned()),
                name: project.to_owned(),
                source: protocol::ProjectSource::Standalone {
                    roots: vec![protocol::ProjectRootPath(root.to_owned())],
                },
                sort_order: 0,
            },
        }
    }

    fn mount_reviewable(
        container: HtmlElement,
        diff: DiffViewState,
        review: Option<protocol::Review>,
    ) -> Mounted<AppState> {
        mount_reviewable_with_mode(container, diff, review, DiffViewMode::Unified)
    }

    fn mount_reviewable_with_mode(
        container: HtmlElement,
        diff: DiffViewState,
        review: Option<protocol::Review>,
        view_mode: DiffViewMode,
    ) -> Mounted<AppState> {
        let scope = diff.scope;
        let path = diff.path.clone().unwrap_or_default();
        let root = diff.root.clone();
        let captured = std::rc::Rc::new(RefCell::new(None));
        let for_mount = captured.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.diff_view_mode.set(view_mode);
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: protocol::ProjectId("proj-1".to_owned()),
                }));
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h1",
                        protocol::ProjectId("proj-1".to_owned()),
                        root.clone(),
                        scope,
                        path.clone(),
                    ),
                    diff.clone(),
                );
            });
            if let Some(review) = review.clone() {
                state.review_summaries.update(|m| {
                    m.insert(
                        protocol::ProjectId("proj-1".to_owned()),
                        vec![protocol::ReviewSummary {
                            id: review.id.clone(),
                            scope: protocol::ReviewSummaryScope::Workspace,
                            status: review.status.clone(),
                            origin_session_id: review.origin_session_id.clone(),
                            origin_agent_id: review.origin_agent_id.clone(),
                            created_at_ms: 0,
                            updated_at_ms: 0,
                            user_comment_count: review.comments.len() as u32,
                            pending_suggestion_count: 0,
                            file_comment_counts: vec![],
                        }],
                    );
                });
                state.reviews.update(|m| {
                    m.insert(review.id.clone(), review.clone());
                });
            }
            let tab = state
                .open_tab(
                    crate::state::TabContent::Diff {
                        host_id: "h1".to_owned(),
                        project_id: ProjectId("proj-1".into()),
                        root: root.clone(),
                        scope,
                        revision: ProjectDiffRevision::WorkingTree,
                        path: path.clone(),
                    },
                    "Diff".into(),
                    true,
                )
                .unwrap();
            *for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! {
                <ReviewableDiffView
                    tab_id=tab
                    host_id="h1".to_owned()
                    project_id=protocol::ProjectId("proj-1".to_owned())
                    root=root.clone()
                    scope=scope
                    path=path.clone()
                />
            }
        });
        Mounted::new(handle, captured.take().unwrap())
    }

    #[wasm_bindgen_test]
    async fn rendered_markdown_reviews_reference_edits_and_unchanged_code_in_source() {
        use protocol::{ReviewActionPayload, ReviewAnchor, ReviewEventPayload, ReviewTarget};
        ensure_styles_loaded();
        let _guard = crate::wasm_test_support::TauriBridgeGuard::install();
        install_send_stub();
        crate::dispatch::reset_inbound_state_for_host("h1");
        let container = ScopedRoot::new(make_container(), "markdown-diff");
        let path = "docs/Proposal.MD";
        let mut full = expand_full_file_for(23, &[12, 20]);
        full.relative_path = path.into();
        let text = [
            "# Proposal",
            "",
            "```rust",
            "let n = 3;",
            "update(n);",
            "```",
            "",
            "| Plan |",
            "| --- |",
            "| **First** [docs][d] |",
            "",
            "[d]: https://old.example",
            "[d]: https://new.example",
            "",
            "<script>unsafe()</script>",
            "",
            "Details",
            "",
            "See [plan][e].",
            "",
            "[e]: https://old.example/plan",
            "[e]: https://new.example/plan",
            "",
            "Finish.",
            "",
        ];
        for (line, text) in full.hunks[0].lines.iter_mut().zip(text) {
            line.text = text.into();
        }
        let mut hunk = expand_base_file_for(23, &[12, 20]);
        hunk.relative_path = path.into();
        hunk.hunks[0].lines = full.hunks[0].lines[8..16].to_vec();
        hunk.hunks[1].lines = full.hunks[0].lines[17..].to_vec();
        let mut diff = small_foo_diff();
        diff.path = Some(path.into());
        diff.files = vec![hunk.clone()];
        let mut review = draft_review(path, 10, "table note");
        let state = mount_reviewable(container.clone(), diff, Some(review.clone()));
        next_tick().await;
        let request = sole_expand_request();
        assert!(request.out_of_band && request.context_mode == DiffContextMode::FullFile);
        assert!(
            container
                .query_selector("h1, pre, table")
                .unwrap()
                .is_none()
        );
        let reply = |seq, request_id, context_mode, file| {
            crate::dispatch::dispatch_envelope(
                &state,
                "h1",
                protocol::Envelope::from_payload(
                    StreamPath("/project/proj-1".into()),
                    FrameKind::ProjectGitDiff,
                    seq,
                    &ProjectGitDiffPayload {
                        request_id,
                        root: request.root.clone(),
                        scope: request.scope,
                        revision: request.revision.clone(),
                        path: request.path.clone(),
                        context_mode,
                        files: vec![file],
                    },
                )
                .unwrap(),
            )
        };
        reply(0, request.request_id, request.context_mode, full.clone());
        next_tick().await;
        let element = |selector: &str| {
            container
                .query_selector(selector)
                .unwrap()
                .expect("rendered content")
        };
        let visible = |selector: &str| element(selector).get_bounding_client_rect().height() > 0.0;
        let toggle = || {
            click_in(
                &container,
                "[aria-label='Markdown view'] [aria-pressed=false]",
            )
        };
        assert!(visible("h1") && visible("td strong"));
        assert!(container.inner_text().contains("table note"));
        assert!(container.query_selector("script").unwrap().is_none());
        assert_eq!(
            element("pre code").text_content().unwrap(),
            "let n = 3;\nupdate(n);"
        );

        assert!(container.inner_text().contains("[d]: https://old.example"));
        assert!(container.inner_text().contains("[d]: https://new.example"));
        assert_eq!(
            element("td a").get_attribute("href").as_deref(),
            Some("https://new.example")
        );
        state.find_bar_open.set(true);
        next_tick().await;
        let find = element("[aria-label='Find']")
            .dyn_into::<web_sys::HtmlInputElement>()
            .unwrap();
        find.set_value("Proposal");
        find.dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(
            element(".find-inline-match").text_content().unwrap(),
            "Proposal"
        );
        let active_context = "[aria-label='Context'] [aria-pressed=true]";
        assert!(visible(active_context));
        assert_eq!(element(active_context).text_content().unwrap(), "Hunks");
        toggle();
        next_tick().await;
        click_in(&container, "[aria-label='Comment on old line 12']");
        next_tick().await;
        assert!(container.inner_text().contains("Comment on old line 12"));
        click_in(&container, ".review-composer-cancel");
        next_tick().await;
        click_in(&container, "pre [aria-label='Comment on line 5']");
        next_tick().await;
        assert!(container.inner_text().contains("Comment on line 5"));
        click_in(&container, ".review-composer-cancel");
        next_tick().await;

        let selection = web_sys::window().unwrap().get_selection().unwrap().unwrap();
        container.style().set_property("height", "160px").unwrap();
        let port = diff_scrollport(&container);
        let viewport = port.get_bounding_client_rect();
        let code_bottom = element("pre code").get_bounding_client_rect().bottom();
        port.set_scroll_top(port.scroll_top() + (code_bottom - viewport.bottom()).ceil() as i32);
        let endpoint = element("pre code").get_bounding_client_rect().bottom();
        assert!(
            (endpoint - viewport.bottom()).abs() <= 1.0,
            "selection ends at the lower edge"
        );
        let range = web_sys::Range::new().unwrap();
        range.select_node_contents(&element("pre code")).unwrap();
        selection.remove_all_ranges().unwrap();
        selection.add_range(&range).unwrap();
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        element("pre code")
            .dispatch_event(
                &web_sys::MouseEvent::new_with_mouse_event_init_dict("mouseup", &init).unwrap(),
            )
            .unwrap();
        next_tick().await;
        let button = element(".md-selection-comment").get_bounding_client_rect();
        let header = element(".diff-file-header").get_bounding_client_rect();
        assert!(button.bottom() <= viewport.bottom() && button.top() >= header.bottom());
        click_in(&container, ".md-selection-comment");
        container.style().set_property("height", "600px").unwrap();
        next_tick().await;
        assert!(container.inner_text().contains("Comment on lines 4–5"));
        let textarea = || {
            element(".review-composer textarea")
                .dyn_into::<web_sys::HtmlTextAreaElement>()
                .unwrap()
        };
        textarea().set_value("Check this");
        let input = web_sys::EventInit::new();
        input.set_bubbles(true);
        textarea()
            .dispatch_event(&web_sys::Event::new_with_event_init_dict("input", &input).unwrap())
            .unwrap();
        toggle();
        next_tick().await;
        assert!(visible(".diff-line"));
        assert_eq!(textarea().value(), "Check this");
        click_in(&container, ".review-composer-save");
        next_tick().await;
        let ReviewActionPayload::AddComment { location, body } =
            serde_json::from_str(&captured_frames("review_action")[0]).unwrap()
        else {
            panic!("expected review add");
        };
        assert_eq!(location.relative_path, path);
        assert_eq!(location.target, ReviewTarget::UnstagedDiff);
        assert_eq!(
            location.anchor,
            ReviewAnchor::LineRange {
                side: ReviewDiffSide::New,
                start_line: 4,
                end_line: 5
            }
        );
        assert!(body.contains("> let n = 3;\n> update(n);") && body.ends_with("Check this"));
        let mut comment = review.comments.remove(0);
        comment.id = protocol::ReviewCommentId("code-note".into());
        comment.location = location;
        comment.body = body;
        crate::dispatch::dispatch_envelope(
            &state,
            "h1",
            protocol::Envelope::from_payload(
                StreamPath("/review/rev-1".into()),
                FrameKind::ReviewEvent,
                0,
                &ReviewEventPayload::CommentUpsert { comment },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(container.query_selector("textarea").unwrap().is_none());
        toggle();
        next_tick().await;
        assert!(visible("pre code"));
        assert_eq!(
            element("blockquote code").text_content().unwrap(),
            "let n = 3;\nupdate(n);"
        );
        assert_eq!(container.inner_text().matches("Check this").count(), 1);

        toggle();
        next_tick().await;
        let stages = query_all(&container, "[title='Stage hunk']");
        assert_eq!(stages.len(), 2);
        for button in stages {
            button.dyn_into::<HtmlElement>().unwrap().click();
        }
        next_tick().await;
        let sent = captured_frames("project_stage_hunk");
        assert_eq!(sent.len(), 2);
        for (frame, original) in sent.iter().zip(&hunk.hunks) {
            let stage: ProjectStageHunkPayload = serde_json::from_str(frame).unwrap();
            assert_eq!(stage.path.relative_path, path);
            assert_eq!(stage.hunk_id, original.hunk_id);
        }

        // A mismatched refresh cannot silently hide the off-hunk comment
        // or place it against a different revision.
        reply(1, None, DiffContextMode::Hunks, hunk);
        next_tick().await;
        let reads = captured_frames("project_read_diff");
        assert_eq!(reads.len(), 2);
        let refresh: ProjectReadDiffPayload = serde_json::from_str(&reads[1]).unwrap();
        full.hunks[0].lines[9].text = "Changed after refresh".into();
        reply(2, refresh.request_id, refresh.context_mode, full);
        next_tick().await;
        assert!(
            element("[role=alert]")
                .text_content()
                .unwrap()
                .contains("file changed")
        );
    }

    /// A normal diff tab whose project has a Draft review renders that
    /// review's comments inline — without ever mounting the standalone
    /// `ReviewView` workbench. This is the core of the integration: review
    /// happens on the ordinary diff surface.
    #[wasm_bindgen_test]
    async fn reviewable_diff_renders_draft_comment_without_review_view() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_reviewable(
            container.clone(),
            small_foo_diff(),
            Some(draft_review("src/foo.rs", 2, "please fix this")),
        );
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("please fix this"),
            "expected the draft review comment to render on the normal diff tab; got: {text}"
        );
        // No standalone review workbench is mounted on this surface.
        assert!(
            container.query_selector(".review-view").unwrap().is_none(),
            "ReviewView workbench must not be mounted by the normal diff tab"
        );
        // The create-review banner is hidden once a draft exists.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "the start-a-review banner must be hidden when a draft already exists"
        );
        // The line-level comment affordance exists (gutter is clickable).
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_some(),
            "expected clickable comment gutters on a reviewable diff"
        );
    }

    #[wasm_bindgen_test]
    async fn reviewable_diff_clicking_added_line_opens_composer() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_reviewable(
            container.clone(),
            small_foo_diff(),
            Some(draft_review("src/foo.rs", 2, "please fix this")),
        );
        next_tick().await;
        next_tick().await;

        let gutter = container
            .query_selector(".diff-gutter-new.diff-gutter-clickable[data-line-num=\"2\"]")
            .unwrap()
            .expect("new-side added-line gutter");
        gutter
            .dispatch_event(&web_sys::PointerEvent::new("pointerdown").unwrap())
            .unwrap();
        web_sys::window()
            .unwrap()
            .dispatch_event(&web_sys::PointerEvent::new("pointerup").unwrap())
            .unwrap();
        next_tick().await;

        assert!(
            container
                .query_selector(".review-composer")
                .unwrap()
                .is_some(),
            "clicking an added-line gutter should open an inline composer"
        );
    }

    #[wasm_bindgen_test]
    async fn reviewable_sbs_pure_add_clicking_added_line_opens_composer() {
        ensure_styles_loaded();
        let container = make_container();
        let mut diff = small_foo_diff();
        diff.files[0].hunks[0].lines = diff.files[0].hunks[0].lines[1..].to_vec();
        diff.files[0].hunks[0].old_count = 0;
        let _mounted = mount_reviewable_with_mode(
            container.clone(),
            diff,
            Some(draft_review("src/foo.rs", 2, "please fix this")),
            DiffViewMode::SideBySide,
        );
        next_tick().await;
        next_tick().await;

        let gutter = container
            .query_selector(
                ".diff-pane-right .diff-gutter.diff-gutter-clickable[data-line-num=\"2\"]",
            )
            .unwrap()
            .expect("right-pane added-line gutter");
        gutter
            .dispatch_event(&web_sys::PointerEvent::new("pointerdown").unwrap())
            .unwrap();
        web_sys::window()
            .unwrap()
            .dispatch_event(&web_sys::PointerEvent::new("pointerup").unwrap())
            .unwrap();
        next_tick().await;

        assert!(
            container
                .query_selector(".review-composer")
                .unwrap()
                .is_some(),
            "clicking a pure-add side-by-side gutter should open an inline composer"
        );
    }

    /// With no Draft review the diff renders as a plain diff — no start-review
    /// banner (reviews are always-on server-side), no comment gutters.
    #[wasm_bindgen_test]
    async fn reviewable_diff_no_banner_without_draft() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_reviewable(container.clone(), small_foo_diff(), None);
        next_tick().await;
        next_tick().await;

        // No start-a-review banner in the always-on model.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "no start-a-review banner must show (reviews are always-on)"
        );
        // No comment composer gutters when there's no review to comment on.
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_none(),
            "comment gutters must not appear without a draft review"
        );
    }

    /// An `Unstaged` diff tab now IS a valid review surface (reviews track
    /// unstaged diffs). Verify comments and gutters appear.
    #[wasm_bindgen_test]
    async fn unstaged_scope_shows_review_overlay() {
        ensure_styles_loaded();
        let container = make_container();
        let mut diff = small_foo_diff();
        diff.scope = ProjectDiffScope::Unstaged;
        let _mounted = mount_reviewable(
            container.clone(),
            diff,
            Some(draft_review("src/foo.rs", 2, "please fix this")),
        );
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "the diff itself should still render; got: {text}"
        );
        // Unstaged scope gets review overlay (reviews track unstaged).
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_some(),
            "Unstaged scope must get comment gutters (reviews track unstaged diffs)"
        );
        assert!(
            text.contains("please fix this"),
            "review comments must overlay Unstaged diff; got: {text}"
        );
        // Never a start-a-review banner in the always-on model.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "no start-a-review banner (always-on model)"
        );
    }

    /// Staged tabs are first-class review surfaces, but only staged-targeted
    /// comments render on them.
    #[wasm_bindgen_test]
    async fn staged_scope_shows_only_staged_review_overlay() {
        ensure_styles_loaded();
        let container = make_container();
        let mut diff = small_foo_diff();
        diff.scope = ProjectDiffScope::Staged;
        let mut review = draft_review("src/foo.rs", 2, "please fix staged");
        review.comments[0].location.target = protocol::ReviewTarget::StagedDiff;
        let mut unstaged_comment = review.comments[0].clone();
        unstaged_comment.id = protocol::ReviewCommentId("unstaged-comment".to_owned());
        unstaged_comment.body = "unstaged must stay hidden".to_owned();
        unstaged_comment.location.target = protocol::ReviewTarget::UnstagedDiff;
        review.comments.push(unstaged_comment);
        let _mounted = mount_reviewable(container.clone(), diff, Some(review));
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "the diff itself should still render; got: {text}"
        );
        // Staged scope gets its own overlay and comment gutters.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "no banner on a staged diff tab"
        );
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_some(),
            "staged diff tab must expose comment gutters"
        );
        assert!(
            text.contains("please fix staged"),
            "staged comments must overlay a staged diff; got: {text}"
        );
        assert!(
            !text.contains("unstaged must stay hidden"),
            "unstaged comments must not leak onto staged diffs; got: {text}"
        );
    }

    /// An `Uncommitted` (HEAD↔worktree) diff tab gets NO review overlay even
    /// when a draft exists. Active reviews are anchored to `Unstaged`
    /// (index↔worktree); once staged changes exist the two scopes' line
    /// numbers diverge, so overlaying a draft's comments here would
    /// mis-anchor them. Regression for the old model that decorated
    /// `Uncommitted` surfaces.
    #[wasm_bindgen_test]
    async fn uncommitted_scope_has_no_review_overlay() {
        ensure_styles_loaded();
        let container = make_container();
        let mut diff = small_foo_diff();
        diff.scope = ProjectDiffScope::Uncommitted;
        let _mounted = mount_reviewable(
            container.clone(),
            diff,
            Some(draft_review("src/foo.rs", 2, "please fix this")),
        );
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "the diff itself should still render; got: {text}"
        );
        // Uncommitted scope: no overlay, no banner, no comment gutters.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "no banner on an uncommitted diff tab"
        );
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_none(),
            "no comment gutters on an uncommitted diff tab"
        );
        assert!(
            !text.contains("please fix this"),
            "review comments must not overlay an uncommitted diff; got: {text}"
        );
    }

    /// The review overlay binds to the project that owns the tab's root, not
    /// the globally active project. With proj-2 active but the tab rooted in
    /// proj-1's `/repo`, proj-1's review must decorate the diff — proj-2's
    /// review must never leak onto it (or comments would route to the wrong
    /// review).
    #[wasm_bindgen_test]
    async fn overlay_binds_to_root_project_not_active_project() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            // Active project is the OTHER project on purpose.
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: protocol::ProjectId("proj-2".to_owned()),
                }));
            state.projects.update(|p| {
                p.push(project_info("h1", "proj-1", "/repo"));
                p.push(project_info("h1", "proj-2", "/other"));
            });
            let diff = small_foo_diff();
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h1",
                        protocol::ProjectId("proj-1".to_owned()),
                        diff.root.clone(),
                        diff.scope,
                        "src/foo.rs",
                    ),
                    diff,
                );
            });
            let r1 = draft_review_for("rev-1", "proj-1", "src/foo.rs", 2, "from project one");
            let r2 = draft_review_for("rev-2", "proj-2", "src/foo.rs", 2, "from project two");
            state.review_summaries.update(|m| {
                m.insert(
                    protocol::ProjectId("proj-1".to_owned()),
                    vec![summary_for(&r1)],
                );
                m.insert(
                    protocol::ProjectId("proj-2".to_owned()),
                    vec![summary_for(&r2)],
                );
            });
            state.reviews.update(|m| {
                m.insert(r1.id.clone(), r1.clone());
                m.insert(r2.id.clone(), r2.clone());
            });
            provide_context(state);
            // Tab is explicitly for proj-1, even though proj-2 is active.
            view! {
                <ReviewableDiffView
                    tab_id=crate::state::TabId(1)
                    host_id="h1".to_owned()
                    project_id=protocol::ProjectId("proj-1".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Unstaged
                    path="src/foo.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("from project one"),
            "overlay must show the tab's project review; got: {text}"
        );
        assert!(
            !text.contains("from project two"),
            "overlay must NOT show the active (different) project's review; got: {text}"
        );
    }

    /// Two projects that share the same root path string must each bind to
    /// their OWN review — the diff tab carries explicit project identity, so
    /// the overlay can't be confused by a duplicate root.
    #[wasm_bindgen_test]
    async fn duplicate_root_binds_to_explicit_project() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            // Both projects use the SAME root string "/repo".
            state.projects.update(|p| {
                p.push(project_info("h1", "proj-1", "/repo"));
                p.push(project_info("h2", "proj-2", "/repo"));
            });
            let diff = small_foo_diff();
            // The diff body belongs to proj-2 (the tab's project), keyed by
            // its explicit identity even though proj-1 shares the same root.
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h2",
                        protocol::ProjectId("proj-2".to_owned()),
                        diff.root.clone(),
                        diff.scope,
                        "src/foo.rs",
                    ),
                    diff,
                );
            });
            let r1 = draft_review_for("rev-1", "proj-1", "src/foo.rs", 2, "review for project one");
            let r2 = draft_review_for("rev-2", "proj-2", "src/foo.rs", 2, "review for project two");
            state.review_summaries.update(|m| {
                m.insert(
                    protocol::ProjectId("proj-1".to_owned()),
                    vec![summary_for(&r1)],
                );
                m.insert(
                    protocol::ProjectId("proj-2".to_owned()),
                    vec![summary_for(&r2)],
                );
            });
            state.reviews.update(|m| {
                m.insert(r1.id.clone(), r1.clone());
                m.insert(r2.id.clone(), r2.clone());
            });
            provide_context(state);
            // This tab is for proj-2 (host h2), same root as proj-1.
            view! {
                <ReviewableDiffView
                    tab_id=crate::state::TabId(1)
                    host_id="h2".to_owned()
                    project_id=protocol::ProjectId("proj-2".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Unstaged
                    path="src/foo.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("review for project two"),
            "overlay must bind to the tab's explicit project (proj-2); got: {text}"
        );
        assert!(
            !text.contains("review for project one"),
            "overlay must NOT bind to the other same-root project (proj-1); got: {text}"
        );
    }

    /// The integrated review surface is the whole-root unstaged diff (empty
    /// path), so every changed file renders and a comment on a non-first
    /// file shows — not just the first changed file.
    #[wasm_bindgen_test]
    async fn all_files_surface_shows_comment_on_non_first_file() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_reviewable(
            container.clone(),
            all_files_diff(),
            // Comment anchored to the SECOND file (src/bar.rs), new line 2.
            Some(draft_review("src/bar.rs", 2, "comment on the second file")),
        );
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        // Both files render on the all-files surface...
        assert!(
            text.contains("src/foo.rs") && text.contains("src/bar.rs"),
            "both changed files must render on the whole-root unstaged surface; got: {text}"
        );
        // ...and the comment on the non-first file is visible.
        assert!(
            text.contains("comment on the second file"),
            "a comment on a non-first changed file must render; got: {text}"
        );
        // The comment thread renders under bar.rs's region, not foo.rs's.
        let bar_region = container
            .query_selector("[data-rel-path=\"src/bar.rs\"]")
            .unwrap();
        assert!(
            bar_region.is_some(),
            "the second file's thread region must be present"
        );
    }

    /// A stale Draft *summary* must not keep the overlay alive once the full
    /// record has gone non-Draft (a live `StatusChanged` updates `reviews`
    /// before `review_summaries` refreshes). With a Draft summary but a
    /// Submitted full record, the integrated diff drops its comments/affordances
    /// and shows the start-a-review banner.
    #[wasm_bindgen_test]
    async fn submitted_record_with_stale_draft_summary_drops_overlay() {
        ensure_styles_loaded();
        let container = make_container();
        let reviews = StoredValue::new(None);
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.find_bar_open.set(true);
            reviews.set_value(Some(state.reviews));
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: protocol::ProjectId("proj-1".to_owned()),
                }));
            let diff = small_foo_diff();
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "h1",
                        protocol::ProjectId("proj-1".to_owned()),
                        diff.root.clone(),
                        diff.scope,
                        "src/foo.rs",
                    ),
                    diff,
                );
            });
            // Stale Draft summary built while the review is still Draft...
            let review = draft_review("src/foo.rs", 2, "should be hidden");
            state.review_summaries.update(|m| {
                m.insert(
                    protocol::ProjectId("proj-1".to_owned()),
                    vec![summary_for(&review)],
                );
            });
            state.reviews.update(|m| {
                m.insert(review.id.clone(), review);
            });
            provide_context(state);
            view! {
                <ReviewableDiffView
                    tab_id=crate::state::TabId(1)
                    host_id="h1".to_owned()
                    project_id=protocol::ProjectId("proj-1".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Unstaged
                    path="src/foo.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        assert!(
            container
                .text_content()
                .unwrap()
                .contains("should be hidden")
        );
        click_in(&container, "[aria-label='Regex']");
        let input = container
            .query_selector("[aria-label='Find']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlInputElement>()
            .unwrap();
        input.set_value("let . =");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        click_in(&container, "[aria-label='Next match']");
        input.focus().unwrap();
        input.set_selection_range(4, 5).unwrap();
        reviews.get_value().unwrap().update(|live| {
            live.values_mut().next().unwrap().status =
                protocol::ReviewStatus::Submitted { submitted_at_ms: 1 };
        });
        next_tick().await;
        assert!(input.matches(":focus").unwrap());
        assert_eq!(input.value(), "let . =");
        assert_eq!(input.selection_start().unwrap(), Some(4));
        assert_eq!(input.selection_end().unwrap(), Some(5));
        assert_eq!(
            container
                .query_selector(".find-count")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap(),
            "2/2"
        );
        let text = container.text_content().unwrap_or_default();
        assert!(
            !text.contains("should be hidden"),
            "a submitted (live) review must not overlay comments; got: {text}"
        );
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_none(),
            "no comment gutters once the live review is non-draft"
        );
        // No start-a-review banner in the always-on model, even when non-draft.
        assert!(
            container
                .query_selector("[data-test=\"reviewable-diff-banner\"]")
                .unwrap()
                .is_none(),
            "no start-a-review banner (always-on model, even after non-draft transition)"
        );
    }

    /// Binary (and no-hunk) files render a clear placeholder, no diff lines,
    /// and — when a draft review exists — still expose the file-level
    /// comment affordance so a file-scoped comment can be left.
    #[wasm_bindgen_test]
    async fn binary_file_renders_placeholder_with_file_comment_affordance() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_reviewable(
            container.clone(),
            binary_diff("assets/logo.png"),
            Some(draft_review("assets/logo.png", 1, "file note")),
        );
        next_tick().await;
        next_tick().await;

        let placeholder = container
            .query_selector("[data-test=\"diff-binary-placeholder\"]")
            .unwrap();
        assert!(placeholder.is_some(), "expected a binary-file placeholder");
        assert_eq!(
            placeholder.unwrap().text_content().unwrap_or_default(),
            "Binary file changed",
            "placeholder should name the binary change"
        );
        // No line rows for a binary file.
        assert_eq!(
            container.query_selector_all(".diff-line").unwrap().length(),
            0,
            "binary files must not render diff lines"
        );
        // File-level comment affordance is still present.
        assert!(
            container
                .query_selector(".review-file-comment-btn")
                .unwrap()
                .is_some(),
            "expected a file-level comment affordance on the binary file header"
        );
    }

    #[wasm_bindgen_test]
    async fn unmerged_file_renders_conflict_placeholder_without_hunk_actions() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted =
            mount_reviewable(container.clone(), unmerged_diff("src/conflicted.rs"), None);
        next_tick().await;
        next_tick().await;

        let placeholder = container
            .query_selector("[data-test=\"diff-unmerged-placeholder\"]")
            .unwrap()
            .expect("expected an unmerged-file placeholder");
        assert_eq!(
            placeholder.text_content().unwrap_or_default(),
            "Unmerged file — resolve conflicts in the file, then stage it"
        );
        assert!(
            container
                .query_selector("[data-test=\"diff-binary-placeholder\"]")
                .unwrap()
                .is_none(),
            "unmerged state must take precedence over the no-hunk placeholder"
        );
        assert_eq!(
            container.query_selector_all(".diff-line").unwrap().length(),
            0
        );
        assert!(
            container
                .query_selector(".diff-hunk-stage-btn")
                .unwrap()
                .is_none(),
            "unmerged files must not expose ordinary hunk staging"
        );
    }

    fn diff_state_with_file(file_name: &str) -> DiffViewState {
        DiffViewState {
            root: review_root(),
            scope: ProjectDiffScope::Uncommitted,
            path: None,
            context_mode: DiffContextMode::Hunks,
            pending: false,
            files: vec![one_added_line_file(file_name, "    let z = 0;")],
        }
    }

    #[wasm_bindgen_test]
    async fn committed_diff_shows_revision_in_visible_badge() {
        ensure_styles_loaded();
        let container = make_container();
        let revision = ProjectDiffRevision::CommittedRange {
            base_oid: "1111111111111111111111111111111111111111".to_owned(),
            tip_oid: "2222222222222222222222222222222222222222".to_owned(),
        };
        let revision_for_mount = revision.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.diff_contents.update(|diffs| {
                diffs.insert(
                    crate::state::DiffKey::with_revision(
                        "hostA",
                        protocol::ProjectId("projA".to_owned()),
                        review_root(),
                        ProjectDiffScope::Uncommitted,
                        revision_for_mount.clone(),
                        "src/committed.rs",
                    ),
                    diff_state_with_file("src/committed.rs"),
                );
            });
            provide_context(state);
            view! {
                <DiffView
                    host_id="hostA".to_owned()
                    project_id=protocol::ProjectId("projA".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Uncommitted
                    revision=revision_for_mount.clone()
                    path="src/committed.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("committed 11111111…22222222"),
            "historical diffs must visibly identify their pinned revision; got: {text}"
        );
        assert!(
            !text.contains("uncommitted"),
            "a historical diff must never be labeled as an uncommitted change; got: {text}"
        );
    }

    /// Two projects/hosts that share the same root path string must keep
    /// separate diff bodies — keying `diff_contents` by explicit identity
    /// means one's response can't overwrite the other's tab.
    #[wasm_bindgen_test]
    async fn same_root_two_projects_render_distinct_diffs() {
        ensure_styles_loaded();
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            // Same root "/repo", different (host, project), different files.
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "hostA",
                        protocol::ProjectId("projA".to_owned()),
                        review_root(),
                        ProjectDiffScope::Uncommitted,
                        "",
                    ),
                    diff_state_with_file("alpha.rs"),
                );
                d.insert(
                    crate::state::DiffKey::new(
                        "hostB",
                        protocol::ProjectId("projB".to_owned()),
                        review_root(),
                        ProjectDiffScope::Uncommitted,
                        "",
                    ),
                    diff_state_with_file("beta.rs"),
                );
            });
            provide_context(state);
            view! {
                <div>
                    <DiffView
                        host_id="hostA".to_owned()
                        project_id=protocol::ProjectId("projA".to_owned())
                        root=review_root()
                        scope=ProjectDiffScope::Uncommitted
                        path=String::new()
                    />
                    <DiffView
                        host_id="hostB".to_owned()
                        project_id=protocol::ProjectId("projB".to_owned())
                        root=review_root()
                        scope=ProjectDiffScope::Uncommitted
                        path=String::new()
                    />
                </div>
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("alpha.rs"),
            "project A's diff must render its own file; got: {text}"
        );
        assert!(
            text.contains("beta.rs"),
            "project B's diff must render its own file (not overwritten); got: {text}"
        );
    }

    fn recorded_sends() -> String {
        js_sys::eval("(window.__sends || []).join('\\n')")
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default()
    }

    /// A context-mode refetch must address the *tab's* project/host, not the
    /// globally active project — even after the user switches the active
    /// project to a different one.
    #[wasm_bindgen_test]
    async fn context_mode_refetch_uses_tabs_project_not_active() {
        // Recording bridge: capture every send's args.
        let _ = js_sys::eval(
            "(function(){ \
               window.__sends = []; \
               window.__TAURI__ = window.__TAURI__ || {}; \
               window.__TAURI__.core = window.__TAURI__.core || {}; \
               window.__TAURI__.core.invoke = function(cmd, args){ \
                 window.__sends.push(JSON.stringify(args || {})); return Promise.resolve(); }; \
               window.__TAURI__.event = window.__TAURI__.event || {}; \
               window.__TAURI__.event.listen = function(){ return Promise.resolve(function(){}); }; \
             })();",
        );
        let container = make_container();
        let holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            // Tab belongs to projA on hostA.
            state.diff_context_mode.set(DiffContextMode::Hunks);
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::new(
                        "hostA",
                        protocol::ProjectId("projA".to_owned()),
                        review_root(),
                        ProjectDiffScope::Unstaged,
                        "foo.rs",
                    ),
                    DiffViewState {
                        root: review_root(),
                        scope: ProjectDiffScope::Unstaged,
                        path: Some("foo.rs".to_owned()),
                        context_mode: DiffContextMode::Hunks,
                        pending: false,
                        files: vec![one_added_line_file("foo.rs", "    let q = 1;")],
                    },
                );
            });
            // ...but the ACTIVE project is a different one (projB on hostB).
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "hostB".to_owned(),
                    project_id: protocol::ProjectId("projB".to_owned()),
                }));
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! {
                <DiffView
                    host_id="hostA".to_owned()
                    project_id=protocol::ProjectId("projA".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Unstaged
                    path="foo.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;

        // Toggle the context mode ⇒ refetch.
        let state = holder.borrow().clone().unwrap();
        state.diff_context_mode.set(DiffContextMode::FullFile);
        next_tick().await;
        next_tick().await;

        let sends = recorded_sends();
        assert!(
            sends.contains("/project/projA"),
            "refetch must target the tab's project (projA); sends: {sends}"
        );
        assert!(
            !sends.contains("/project/projB"),
            "refetch must NOT target the active project (projB); sends: {sends}"
        );
        assert!(
            sends.contains("hostA"),
            "refetch must go to the tab's host (hostA); sends: {sends}"
        );
    }

    /// A committed-range diff tab is reviewed inside the project's one
    /// workspace draft: its committed comments render inline, and the
    /// working-tree comment on the same path stays off this surface.
    #[wasm_bindgen_test]
    async fn committed_diff_binds_to_workspace_draft() {
        ensure_styles_loaded();
        let container = make_container();
        let revision = ProjectDiffRevision::CommittedRange {
            base_oid: "1111111111111111111111111111111111111111".to_owned(),
            tip_oid: "2222222222222222222222222222222222222222".to_owned(),
        };
        let mut review = draft_review("src/foo.rs", 2, "working tree only");
        let mut committed = review.comments[0].clone();
        committed.id = protocol::ReviewCommentId("c-committed".to_owned());
        committed.location.target = protocol::ReviewTarget::CommittedDiff {
            base_oid: "1111111111111111111111111111111111111111".to_owned(),
            tip_oid: "2222222222222222222222222222222222222222".to_owned(),
        };
        committed.body = "committed comment".to_owned();
        review.comments.push(committed);
        let mut diff = small_foo_diff();
        diff.scope = ProjectDiffScope::Uncommitted;
        let revision_for_mount = revision.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: protocol::ProjectId("proj-1".to_owned()),
                }));
            state.diff_contents.update(|d| {
                d.insert(
                    crate::state::DiffKey::with_revision(
                        "h1",
                        protocol::ProjectId("proj-1".to_owned()),
                        review_root(),
                        ProjectDiffScope::Uncommitted,
                        revision_for_mount.clone(),
                        "src/foo.rs",
                    ),
                    diff.clone(),
                );
            });
            state.review_summaries.update(|m| {
                m.insert(
                    protocol::ProjectId("proj-1".to_owned()),
                    vec![summary_for(&review)],
                );
            });
            state.reviews.update(|m| {
                m.insert(review.id.clone(), review.clone());
            });
            provide_context(state);
            view! {
                <ReviewableDiffView
                    tab_id=crate::state::TabId(1)
                    host_id="h1".to_owned()
                    project_id=protocol::ProjectId("proj-1".to_owned())
                    root=review_root()
                    scope=ProjectDiffScope::Uncommitted
                    revision=revision_for_mount.clone()
                    path="src/foo.rs".to_owned()
                />
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("committed comment"),
            "the workspace draft's committed comment renders on the committed diff; got: {text}"
        );
        assert!(
            !text.contains("working tree only"),
            "a working-tree comment must not leak onto the committed diff; got: {text}"
        );
        assert!(
            container
                .query_selector(".diff-gutter-clickable")
                .unwrap()
                .is_some(),
            "a committed diff is commentable inside the workspace draft"
        );
    }
}
