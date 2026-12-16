//! Draft review decorations shared by source rows and rendered Markdown
//! in the desktop diff and file tabs.

use std::sync::Arc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::components::diff_view::{
    DecorationFileHeaderFn, DecorationLineFn, GutterActionFileHeaderFn, GutterPointerDownFn,
    LineExtraClassFn,
};
use crate::components::inline_review::ThreadRegionFiltered;
use crate::state::AppState;

use protocol::{
    ProjectRootPath, ReviewAnchor, ReviewCommentId, ReviewDiffSide, ReviewLocation, ReviewTarget,
};

/// Inline composer state. `Some` ⇒ the composer is open pinned to the
/// given location; `None` ⇒ closed. Body text is local UI state — the
/// committed comment is server state created via `AddComment`.
///
/// Storing the full `ReviewLocation` (root + relative_path + anchor)
/// rather than only an anchor means switching files while the composer
/// is open does not move the comment to the wrong file: render and
/// save are gated on the location matching the currently rendered
/// thread region.
#[derive(Clone, Debug)]
pub(crate) struct ComposerState {
    pub(crate) location: ReviewLocation,
    pub(crate) passage: Option<String>,
    /// `Arc` signals: the state is created inside the gutter/header click
    /// handlers, whose reactive owner is the rendered header row. A header
    /// re-render while the composer stays open (review reset, refreshed
    /// diff) would dispose arena signals and the next Save would abort the
    /// wasm instance.
    pub(crate) body: ArcRwSignal<String>,
    /// Snapshot of the User-comment ids already at `location` captured the
    /// moment a save is dispatched. `None` until the first save.
    ///
    /// Close is *level-triggered* off this snapshot: once a save is in
    /// flight, the composer closes as soon as a User comment at `location`
    /// appears whose id is not in the snapshot. This marker lives on the
    /// persistent `ComposerState` (not on Composer-local signals) so the
    /// confirmation survives a remount — a remount triggered by the same
    /// `CommentUpsert` that clears the pending gate would otherwise miss the
    /// gate's falling edge and leave the composer stuck open with its body
    /// text intact.
    pub(crate) submitted_baseline: ArcRwSignal<Option<Vec<ReviewCommentId>>>,
}

impl ComposerState {
    pub(crate) fn open(
        slot: RwSignal<Option<Self>>,
        location: ReviewLocation,
        passage: Option<String>,
    ) {
        Self::replace(
            slot,
            Some(Self {
                location,
                passage,
                body: ArcRwSignal::new(String::new()),
                submitted_baseline: ArcRwSignal::new(None),
            }),
        );
    }

    // Opening a different passage discards a draft just as Cancel does.
    pub(crate) fn replace(slot: RwSignal<Option<Self>>, next: Option<Self>) {
        let Some(current) = slot.get_untracked() else {
            slot.set(next);
            return;
        };
        let text = current.body.get_untracked();
        if text.trim().is_empty() {
            slot.set(next);
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            if crate::bridge::confirm_dialog(
                "Discard comment",
                "You have unsaved text. Discard it?",
            )
            .await
                && let Some(Some(active)) = slot.try_get_untracked()
                && active.location == current.location
                && active.body.get_untracked() == text
            {
                slot.set(next);
            }
        });
    }
}

/// Live state of an in-progress click+drag line-range selection on the
/// diff gutter. Pure UI state — never sent on the wire. Anchored to a
/// specific (root, file, side) so a drag that wanders onto another file
/// or the opposite side stays clamped to the start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DragSelection {
    root: ProjectRootPath,
    relative_path: String,
    target: ReviewTarget,
    side: ReviewDiffSide,
    /// Where the user pressed the pointer down. Stays fixed.
    start_line: u32,
    /// Latest line the cursor is over. Updated on pointermove. The
    /// rendered selection range is `min(start,end) ..= max(start,end)`.
    end_line: u32,
    /// Mouse still down. Cleared on pointerup or Escape so a stale
    /// selection doesn't keep highlighting after the gesture ends.
    is_active: bool,
}

/// Review hooks shared by file and diff views.
#[derive(Clone)]
pub(crate) struct ReviewDecorationFns {
    pub(crate) surface: ReviewSurface,
    pub(crate) gutter_pointer_down: GutterPointerDownFn,
    pub(crate) line_extra_class: LineExtraClassFn,
    pub(crate) gutter_action_for_file_header: GutterActionFileHeaderFn,
    pub(crate) decoration_below_line: DecorationLineFn,
    pub(crate) decoration_below_file_header: DecorationFileHeaderFn,
}

/// Build all five decoration callbacks for a given draft review. The
/// caller owns the `composer` / `drag_selection` signals (so the workbench
/// can decorate its file-list rows from the same composer signal) and is
/// responsible for calling [`install_drag_listeners`] once on mount.
pub(crate) fn build_review_decorations(
    composer: RwSignal<Option<ComposerState>>,
    drag_selection: RwSignal<Option<DragSelection>>,
    review_id: protocol::ReviewId,
    host_id: String,
    is_draft: Memo<bool>,
    target: ReviewTarget,
) -> ReviewDecorationFns {
    let surface = ReviewSurface {
        composer,
        review_id,
        host_id,
        is_draft,
        target: target.clone(),
    };
    let rows = surface.clone();
    let header = surface.clone();
    ReviewDecorationFns {
        surface,
        gutter_pointer_down: make_gutter_pointer_down(drag_selection, is_draft, target.clone()),
        line_extra_class: make_line_extra_class(drag_selection),
        gutter_action_for_file_header: make_gutter_action_for_file_header(
            composer, is_draft, target,
        ),
        decoration_below_line: Arc::new(move |root, path, old, new| {
            rows.thread(
                root,
                path,
                Arc::new(move |a| match a {
                    ReviewAnchor::LineRange { side, end_line, .. } => {
                        let number = match side {
                            ReviewDiffSide::Old => old,
                            ReviewDiffSide::New => new,
                        };
                        number == Some(*end_line)
                    }
                    _ => false,
                }),
            )
        }),
        decoration_below_file_header: Arc::new(move |root, path| {
            header.thread(root, path, Arc::new(|a| matches!(a, ReviewAnchor::File)))
        }),
    }
}

/// All presentations of the same document share a draft, target and composer.
#[derive(Clone)]
pub(crate) struct ReviewSurface {
    pub(crate) composer: RwSignal<Option<ComposerState>>,
    pub(crate) review_id: protocol::ReviewId,
    pub(crate) host_id: String,
    pub(crate) is_draft: Memo<bool>,
    pub(crate) target: ReviewTarget,
}

impl ReviewSurface {
    pub(crate) fn thread(
        &self,
        root: ProjectRootPath,
        path: String,
        matcher: Arc<dyn Fn(&ReviewAnchor) -> bool + Send + Sync>,
    ) -> Option<AnyView> {
        if !self.has_thread(&root, &path, &*matcher) {
            return None;
        }
        Some(
            view! {
                <ThreadRegionFiltered
                    review_id=self.review_id.clone()
                    root=root
                    relative_path=path
                    target=self.target.clone()
                    host_id=self.host_id.clone()
                    composer=self.composer
                    matcher=matcher
                    is_draft=self.is_draft
                />
            }
            .into_any(),
        )
    }

    pub(crate) fn has_thread(
        &self,
        root: &ProjectRootPath,
        path: &str,
        matcher: &dyn Fn(&ReviewAnchor) -> bool,
    ) -> bool {
        let applies = |location: &ReviewLocation| {
            location.root == *root
                && location.relative_path == path
                && location.target.same_surface(&self.target)
                && matcher(&location.anchor)
        };
        let state = expect_context::<AppState>();
        state.reviews.with(|map| {
            map.get(&self.review_id).is_some_and(|review| {
                review.comments.iter().any(|c| applies(&c.location))
                    || review.suggestions.iter().any(|s| applies(&s.location))
            })
        }) || self
            .composer
            .with(|c| c.as_ref().is_some_and(|c| applies(&c.location)))
    }
}

/// Pointer-down handler attached to the canonical line-number gutter
/// (`.diff-gutter-new` for Added/Context, `.diff-gutter-old` for Removed).
/// Starts a drag selection anchored at the clicked line. The diff
/// renderer has already called `prevent_default()` on the event so the
/// browser's native text selection doesn't fight us.
///
/// Disabled-while-not-draft is enforced here, not in CSS — a no-op
/// callback in non-Draft state matches the behavior the old `+` button
/// had (the button was rendered but disabled).
pub(crate) fn make_gutter_pointer_down(
    drag_selection: RwSignal<Option<DragSelection>>,
    is_draft: Memo<bool>,
    target: ReviewTarget,
) -> GutterPointerDownFn {
    Arc::new(
        move |root: ProjectRootPath, path: String, side: ReviewDiffSide, line: u32| {
            if !is_draft.get_untracked() {
                return;
            }
            drag_selection.set(Some(DragSelection {
                root,
                relative_path: path,
                target: target.clone(),
                side,
                start_line: line,
                end_line: line,
                is_active: true,
            }));
        },
    )
}

/// Reactive class hook: returns `Some("diff-line-selected")` when the
/// `(file, side, line)` falls within the current drag selection range.
/// The diff renderer reads this inside the row's reactive class
/// closure, so updates to `drag_selection` flow to the DOM each time
/// the cursor moves.
pub(crate) fn make_line_extra_class(
    drag_selection: RwSignal<Option<DragSelection>>,
) -> LineExtraClassFn {
    Arc::new(
        move |root: ProjectRootPath, path: String, side: ReviewDiffSide, line: u32| {
            drag_selection.with(|sel| {
                let sel = sel.as_ref()?;
                if sel.root != root || sel.relative_path != path || sel.side != side {
                    return None;
                }
                let (lo, hi) = if sel.start_line <= sel.end_line {
                    (sel.start_line, sel.end_line)
                } else {
                    (sel.end_line, sel.start_line)
                };
                if line >= lo && line <= hi {
                    Some("diff-line-selected")
                } else {
                    None
                }
            })
        },
    )
}

/// Install window-level pointer + keyboard listeners that drive the
/// active drag selection. Attaches once when the review surface mounts and
/// removes them on cleanup so the listeners don't outlive it.
///
/// Why window-level (not on `.diff-content`): rows mount/unmount under
/// virtualization while the user is mid-drag. Listening on the diff
/// container would lose events when the originating row scrolls out of
/// view. Window listeners survive that.
pub(crate) fn install_drag_listeners(
    drag_selection: RwSignal<Option<DragSelection>>,
    composer: RwSignal<Option<ComposerState>>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };

    let pm_window = window.clone();
    let pointermove =
        Closure::<dyn Fn(web_sys::PointerEvent)>::new(move |ev: web_sys::PointerEvent| {
            let Some(current) = drag_selection.get_untracked() else {
                return;
            };
            if !current.is_active {
                return;
            }
            let Some(document) = pm_window.document() else {
                return;
            };
            let Some(target) =
                document.element_from_point(ev.client_x() as f32, ev.client_y() as f32)
            else {
                return;
            };
            let line_el: web_sys::Element = match target.closest(".diff-line") {
                Ok(Some(el)) => el,
                _ => return,
            };
            // Look up the line number on the SIDE the drag started on.
            // Each `.diff-line` exposes `data-anchor-old-line` and
            // `data-anchor-new-line` (each empty if that row has no
            // counterpart on that side), so dragging from a +new gutter
            // through a Removed line (which lacks a new-side number) is
            // a no-op rather than the gesture freezing entirely.
            let attr_name = match current.side {
                ReviewDiffSide::Old => "data-anchor-old-line",
                ReviewDiffSide::New => "data-anchor-new-line",
            };
            let Some(line_attr) = line_el.get_attribute(attr_name) else {
                return;
            };
            if line_attr.is_empty() {
                // Row exists but has no counterpart on the drag side
                // (e.g. dragging on +new through a Removed row). Keep
                // the current selection range; don't bail the gesture.
                return;
            }
            let Ok(line_no) = line_attr.parse::<u32>() else {
                return;
            };
            if line_no != current.end_line {
                drag_selection.update(|slot| {
                    if let Some(s) = slot.as_mut() {
                        s.end_line = line_no;
                    }
                });
            }
        });

    let pointerup =
        Closure::<dyn Fn(web_sys::PointerEvent)>::new(move |_ev: web_sys::PointerEvent| {
            let Some(current) = drag_selection.get_untracked() else {
                return;
            };
            if !current.is_active {
                return;
            }
            let (start, end) = if current.start_line <= current.end_line {
                (current.start_line, current.end_line)
            } else {
                (current.end_line, current.start_line)
            };
            ComposerState::open(
                composer,
                ReviewLocation {
                    root: current.root.clone(),
                    relative_path: current.relative_path.clone(),
                    target: current.target.clone(),
                    anchor: ReviewAnchor::LineRange {
                        side: current.side,
                        start_line: start,
                        end_line: end,
                    },
                },
                None,
            );
            drag_selection.set(None);
        });

    let keydown =
        Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            if ev.key() != "Escape" {
                return;
            }
            if drag_selection.get_untracked().is_some() {
                drag_selection.set(None);
            }
        });

    let pointercancel =
        Closure::<dyn Fn(web_sys::PointerEvent)>::new(move |_ev: web_sys::PointerEvent| {
            if drag_selection.get_untracked().is_some() {
                drag_selection.set(None);
            }
        });

    let _ = window
        .add_event_listener_with_callback("pointermove", pointermove.as_ref().unchecked_ref());
    let _ =
        window.add_event_listener_with_callback("pointerup", pointerup.as_ref().unchecked_ref());
    let _ = window
        .add_event_listener_with_callback("pointercancel", pointercancel.as_ref().unchecked_ref());
    let _ = window.add_event_listener_with_callback("keydown", keydown.as_ref().unchecked_ref());

    // The listeners hold !Send/!Sync web_sys handles; park them in a
    // thread-local `StoredValue::new_local` so the cleanup closure can
    // be `Send + Sync` (Leptos requires it on `on_cleanup`).
    let slot: StoredValue<Option<DragListeners>, LocalStorage> =
        StoredValue::new_local(Some(DragListeners {
            window,
            pointermove,
            pointerup,
            pointercancel,
            keydown,
        }));

    on_cleanup(move || {
        slot.update_value(|s| {
            if let Some(h) = s.take() {
                h.remove();
            }
        });
    });
}

struct DragListeners {
    window: web_sys::Window,
    pointermove: Closure<dyn Fn(web_sys::PointerEvent)>,
    pointerup: Closure<dyn Fn(web_sys::PointerEvent)>,
    pointercancel: Closure<dyn Fn(web_sys::PointerEvent)>,
    keydown: Closure<dyn Fn(web_sys::KeyboardEvent)>,
}

impl DragListeners {
    fn remove(self) {
        let _ = self.window.remove_event_listener_with_callback(
            "pointermove",
            self.pointermove.as_ref().unchecked_ref(),
        );
        let _ = self.window.remove_event_listener_with_callback(
            "pointerup",
            self.pointerup.as_ref().unchecked_ref(),
        );
        let _ = self.window.remove_event_listener_with_callback(
            "pointercancel",
            self.pointercancel.as_ref().unchecked_ref(),
        );
        let _ = self
            .window
            .remove_event_listener_with_callback("keydown", self.keydown.as_ref().unchecked_ref());
    }
}

/// Inline `+` button rendered into the file header. The `.review-file-comment-btn`
/// class is what the wasm tests look up to find this affordance.
pub(crate) fn make_gutter_action_for_file_header(
    composer: RwSignal<Option<ComposerState>>,
    is_draft: Memo<bool>,
    target: ReviewTarget,
) -> GutterActionFileHeaderFn {
    Arc::new(move |root: ProjectRootPath, path: String| {
        let click_root = root.clone();
        let click_path = path.clone();
        let click_target = target.clone();
        view! {
            <button
                class="review-add-comment-btn review-file-comment-btn"
                aria-label="Comment on file"
                disabled=move || !is_draft.get()
                on:click=move |_| {
                    ComposerState::open(
                        composer,
                        ReviewLocation {
                            root: click_root.clone(),
                            relative_path: click_path.clone(),
                            target: click_target.clone(),
                            anchor: ReviewAnchor::File,
                        },
                        None,
                    );
                }
            >
                "+"
            </button>
        }
        .into_any()
    })
}
