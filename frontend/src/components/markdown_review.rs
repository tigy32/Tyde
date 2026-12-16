//! A document is parsed once per side. Source coordinates come from the parser,
//! not a search for the selected text (which may occur many times).
use std::sync::Arc;

use leptos::prelude::*;
use protocol::{
    ProjectGitDiffFile, ProjectGitDiffLine, ProjectGitDiffLineKind as Kind, ProjectPath,
    ReviewAnchor, ReviewDiffSide as Side, ReviewLocation,
};
use wasm_bindgen::JsCast;

use super::review_layer::{ComposerState, ReviewSurface};
use crate::markdown::{MarkdownOrigin, review_blocks};

#[derive(Clone, Copy)]
struct Lines {
    side: Side,
    start: u32,
    end: u32,
}

impl Lines {
    fn anchor(self) -> ReviewAnchor {
        ReviewAnchor::LineRange {
            side: self.side,
            start_line: self.start,
            end_line: self.end,
        }
    }

    fn label(self) -> String {
        let label = super::inline_review::line_label(&self.anchor()).expect("line range");
        format!("Comment on {label}")
    }
}

struct Block {
    lines: Lines,
    // An unchanged block appears only once but can carry threads from
    // either side of a split source diff.
    old_context: Vec<u32>,
    change: Kind,
    html: String,
}

pub(crate) fn file_document(
    source: &str,
    path: ProjectPath,
    review: Option<ReviewSurface>,
) -> AnyView {
    let blocks = review_blocks(source, MarkdownOrigin::File)
        .into_iter()
        .map(|block| Block {
            lines: Lines {
                side: Side::New,
                start: block.start,
                end: block.end,
            },
            old_context: Vec::new(),
            change: Kind::Context,
            html: block.html,
        })
        .collect();
    document(blocks, path, review)
}

pub(crate) fn diff_document(
    file: &ProjectGitDiffFile,
    path: ProjectPath,
    review: Option<ReviewSurface>,
) -> AnyView {
    let mut blocks = Vec::new();
    let mut shown_old = std::collections::HashSet::new();
    for side in [Side::Old, Side::New] {
        let mut source = String::new();
        let mut rows: Vec<(usize, &ProjectGitDiffLine)> = Vec::new();
        for (index, line) in file.hunks.iter().flat_map(|h| &h.lines).enumerate() {
            let number = match side {
                Side::Old => line.old_line_number,
                Side::New => line.new_line_number,
            };
            let Some(number) = number else { continue };
            if number as usize != rows.len() + 1 {
                return view! { <div role="alert" data-diff-body="" class="diff-binary-placeholder">
                    "Cannot render Markdown with missing source lines."
                </div> }.into_any();
            }
            source.push_str(&line.text);
            source.push('\n');
            rows.push((index, line));
        }
        if rows.is_empty()
            || (side == Side::Old && !rows.iter().any(|(_, l)| l.kind == Kind::Removed))
        {
            continue;
        }
        // Only mixed documents need inline tint in addition to the gutter.
        let edits: Vec<bool> = if rows.iter().any(|(_, line)| line.kind == Kind::Context) {
            rows.iter()
                .map(|(_, line)| line.kind != Kind::Context)
                .collect()
        } else {
            Vec::new()
        };
        // Never parse a patch as Markdown: a deleted fence must not consume
        // the following prose, and a table needs its original header.
        for block in review_blocks(
            &source,
            MarkdownOrigin::Diff {
                side,
                edits: &edits,
            },
        ) {
            let slice = &rows[block.start as usize - 1..block.end as usize];
            let changed = slice.iter().any(|(_, line)| line.kind != Kind::Context);
            let mut old_context = Vec::new();
            let change = match side {
                Side::Old if !changed => continue,
                Side::Old => {
                    shown_old.extend(block.start..=block.end);
                    Kind::Removed
                }
                Side::New => {
                    old_context.extend(
                        slice
                            .iter()
                            .filter_map(|(_, line)| line.old_line_number)
                            .filter(|n| !shown_old.contains(n)),
                    );
                    if changed { Kind::Added } else { Kind::Context }
                }
            };
            blocks.push((
                slice[0].0,
                Block {
                    lines: Lines {
                        side,
                        start: block.start,
                        end: block.end,
                    },
                    old_context,
                    change,
                    html: block.html,
                },
            ));
        }
    }
    blocks.sort_by_key(|(index, _)| *index);
    document(
        blocks.into_iter().map(|(_, block)| block).collect(),
        path,
        review,
    )
}

struct DocumentReview {
    path: ProjectPath,
    surface: ReviewSurface,
}

impl DocumentReview {
    fn comment(&self, lines: Lines, passage: Option<String>) {
        if !self.surface.is_draft.get_untracked() {
            return;
        }
        ComposerState::open(
            self.surface.composer,
            ReviewLocation {
                root: self.path.root.clone(),
                relative_path: self.path.relative_path.clone(),
                target: self.surface.target.clone(),
                anchor: lines.anchor(),
            },
            passage,
        );
    }
}

#[derive(Clone)]
struct Passage {
    lines: Lines,
    quote: String,
    x: f64,
    y: f64,
    above: bool,
}

fn selected_passage(root: &web_sys::Element) -> Option<Passage> {
    let selection = root.owner_document()?.get_selection().ok()??;
    if selection.is_collapsed() || selection.range_count() != 1 {
        return None;
    }
    let range = selection.get_range_at(0).ok()?;
    if !root.contains(Some(&range.start_container().ok()?))
        || !root.contains(Some(&range.end_container().ok()?))
    {
        return None;
    }
    let quote = String::from(selection.to_string());
    if quote.trim().is_empty() {
        return None;
    }
    let mut lines: Option<Lines> = None;
    let nodes = root
        .query_selector_all(".md-reading [data-md-start], .review-thread-region")
        .ok()?;
    for i in 0..nodes.length() {
        let node = nodes.item(i)?;
        if !range.intersects_node(&node).ok()? {
            continue;
        }
        let el: web_sys::Element = node.unchecked_into();
        let side = match el
            .closest(".md-reading")
            .ok()??
            .get_attribute("data-side")?
            .as_str()
        {
            "old" => Side::Old,
            "new" => Side::New,
            _ => return None,
        };
        let start = el.get_attribute("data-md-start")?.parse().ok()?;
        let end = el.get_attribute("data-md-end")?.parse().ok()?;
        match &mut lines {
            None => lines = Some(Lines { side, start, end }),
            Some(current) if current.side == side => current.end = end,
            // A single review location cannot span revisions.
            Some(_) => return None,
        }
    }
    // Follow the moving end of the selection, including an upward drag
    // across multiple screens. Open towards the middle of the scrollport.
    let backwards = selection.focus_node()? == range.start_container().ok()?
        && selection.focus_offset() == range.start_offset().ok()?;
    let rects = range.get_client_rects()?;
    let rect = rects.item(if backwards {
        0
    } else {
        rects.length().checked_sub(1)?
    })?;
    let port = root
        .closest(".diff-content, .file-view-markdown")
        .ok()??
        .get_bounding_client_rect();
    let mut top = port.top();
    if let Some(file) = root.closest(".diff-file").ok()? {
        let header = file.query_selector(".diff-file-header").ok()??;
        top = top.max(header.get_bounding_client_rect().bottom());
    }
    if top >= port.bottom() {
        return None;
    }
    let mid = (top + port.bottom()) / 2.0;
    let above = rect.top() + rect.height() / 2.0 > mid;
    let y = if above {
        rect.top().clamp(mid, port.bottom()) - 4.0
    } else {
        rect.bottom().clamp(top, mid) + 4.0
    };
    let doc = root.get_bounding_client_rect();
    Some(Passage {
        lines: lines?,
        quote,
        x: rect.left() - doc.left(),
        y: y - doc.top(),
        above,
    })
}

fn document(blocks: Vec<Block>, path: ProjectPath, review: Option<ReviewSurface>) -> AnyView {
    let review = review.map(|surface| Arc::new(DocumentReview { path, surface }));
    let root = NodeRef::<leptos::html::Div>::new();
    let selected = RwSignal::new(None::<Passage>);
    let capture = move || {
        if let Some(root) = root.get_untracked() {
            selected.set(selected_passage(&root));
        }
    };
    let can_review = review.as_ref().map(|r| r.surface.is_draft);
    let for_selection = review.clone();
    view! {
        <div class="md-review-doc" data-diff-body="" node_ref=root
             class:md-reviewable=move || can_review.is_some_and(|active| active.get())
             on:mouseup=move |_| if can_review.is_some() { capture(); }
             on:keyup=move |ev: web_sys::KeyboardEvent| {
                 if can_review.is_some() && ev.shift_key() { capture(); }
             }>
            {blocks.into_iter().map(|block| render_block(block, review.clone())).collect::<Vec<_>>()}
            {move || {
                let review = for_selection.clone()?;
                let passage = selected.get()?;
                let outside = window_event_listener(leptos::ev::pointerdown, move |_| {
                    selected.try_set(None);
                });
                let escape = window_event_listener(leptos::ev::keydown, move |ev| {
                    if ev.key() == "Escape" { selected.try_set(None); }
                });
                on_cleanup(move || {
                    outside.remove();
                    escape.remove();
                });
                Some(view! {
                    <button type="button" class="md-selection-comment"
                        style:left=format!("clamp(0px, {}px, 100% - 7rem)", passage.x)
                        style:top=format!("{}px", passage.y)
                        class:md-selection-above=passage.above
                        title=passage.lines.label()
                        on:pointerdown=|ev| { ev.stop_propagation(); ev.prevent_default(); }
                        on:mouseup=|ev| ev.stop_propagation()
                        on:click=move |_| {
                            review.comment(passage.lines, Some(passage.quote.clone()));
                            selected.set(None);
                        }>"Comment"</button>
                })
            }}
        </div>
    }.into_any()
}

fn render_block(block: Block, review: Option<Arc<DocumentReview>>) -> AnyView {
    let lines = block.lines;
    let change = match block.change {
        Kind::Context => "",
        Kind::Added => "+",
        Kind::Removed => "−",
    };
    let side = match lines.side {
        Side::Old => "old",
        Side::New => "new",
    };
    let for_code = review.clone();
    let for_thread = review.clone();
    let old_context = block.old_context;
    let matches = Arc::new(move |anchor: &ReviewAnchor| {
        let ReviewAnchor::LineRange { side, end_line, .. } = anchor else {
            return false;
        };
        (*side == lines.side && (lines.start..=lines.end).contains(end_line))
            || (*side == Side::Old && old_context.binary_search(end_line).is_ok())
    });
    let blank = block.html.is_empty();
    view! {
        <div class="md-review-block" data-change=change class:md-gap=blank>
            <div class="md-review-gutter" data-line=lines.start data-change=change>
                {review.map(|review| view! {
                    <button type="button" class="md-block-comment"
                        title=lines.label() aria-label=lines.label()
                        on:click=move |_| review.comment(lines, None)></button>
                })}
            </div>
            <div class="md-reading chat-card-body" data-side=side
                 on:click=move |ev: web_sys::MouseEvent| {
                     let Some(review) = &for_code else { return };
                     let Some(button) = ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else { return };
                     if button.class_name() == "md-code-comment"
                        && let Some(n) = button.parent_element().and_then(|el| el.get_attribute("data-md-start"))
                            .and_then(|n| n.parse().ok()) {
                         review.comment(Lines { side: lines.side, start: n, end: n }, None);
                     }
                 }
                 inner_html=block.html></div>
            {move || {
                let review = for_thread.as_ref()?;
                review.surface.thread(review.path.root.clone(), review.path.relative_path.clone(), matches.clone())
            }}
        </div>
    }.into_any()
}
