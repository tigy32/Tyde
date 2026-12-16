//! Reusable inline-review presentational components, extracted from
//! `review_view` so they can be mounted on any diff surface (the
//! standalone review workbench today; a generic uncommitted-diff view
//! later). These are protocol-shape-independent building blocks: they
//! render comments / AI suggestions and dispatch the stable review
//! actions (AddComment / UpdateComment / DeleteComment / AcceptSuggestion
//! / RejectSuggestion). Submit / Clear / target selection deliberately
//! stay in `review_view` so this module never references the
//! still-settling submit-target / clear payload shapes.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use protocol::{
    ProjectRootPath, ReviewActionPayload, ReviewAnchor, ReviewAnchorStatus, ReviewComment,
    ReviewCommentId, ReviewCommentSource, ReviewSuggestedComment, ReviewSuggestionState,
    ReviewTarget,
};

use crate::components::review_view::{
    ComposerState, autosize_textarea, format_relative_time, send_review_action_with_failure_clear,
    try_claim_review_action,
};
use crate::state::{AppState, ReviewActionTarget};

fn same_comment_location(
    left: &protocol::ReviewLocation,
    right: &protocol::ReviewLocation,
) -> bool {
    left.root == right.root
        && left.relative_path == right.relative_path
        && left.target.same_surface(&right.target)
        && left.anchor == right.anchor
}

fn target_matches(left: &ReviewTarget, right: &ReviewTarget, strict: bool) -> bool {
    if strict {
        left == right
    } else {
        left.same_surface(right)
    }
}

pub(crate) fn line_label(anchor: &ReviewAnchor) -> Option<String> {
    let ReviewAnchor::LineRange {
        side,
        start_line,
        end_line,
    } = anchor
    else {
        return None;
    };
    let side = if *side == protocol::ReviewDiffSide::Old {
        "old "
    } else {
        ""
    };
    Some(if start_line == end_line {
        format!("{side}line {start_line}")
    } else {
        format!("{side}lines {start_line}–{end_line}")
    })
}

fn anchor_label(anchor: &ReviewAnchor) -> Option<impl IntoView + use<>> {
    line_label(anchor).map(|label| view! { <span class="review-md-anchor">{label}</span> })
}

/// Generic thread region. Renders all comments + pending suggestions (and
/// the inline composer when its location matches) whose `(root,
/// relative_path)` matches and whose anchor satisfies the matcher.
#[component]
pub(crate) fn ThreadRegionFiltered(
    review_id: protocol::ReviewId,
    root: ProjectRootPath,
    relative_path: String,
    target: ReviewTarget,
    host_id: String,
    composer: RwSignal<Option<ComposerState>>,
    matcher: std::sync::Arc<dyn Fn(&ReviewAnchor) -> bool + Send + Sync>,
    is_draft: Memo<bool>,
    #[prop(default = false)] strict_target: bool,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let comments_review_id = review_id.clone();
    let cm_root = root.clone();
    let cm_path = relative_path.clone();
    let cm_matcher = matcher.clone();
    let cm_target = target.clone();
    let comments: Memo<Vec<ReviewComment>> = Memo::new(move |_| {
        state.reviews.with(|map| {
            let Some(review) = map.get(&comments_review_id) else {
                return Vec::new();
            };
            review
                .comments
                .iter()
                .filter(|c| {
                    c.location.root == cm_root
                        && c.location.relative_path == cm_path
                        && target_matches(&c.location.target, &cm_target, strict_target)
                        && cm_matcher(&c.location.anchor)
                })
                .cloned()
                .collect()
        })
    });

    let suggestions_review_id = review_id.clone();
    let sg_root = root.clone();
    let sg_path = relative_path.clone();
    let sg_matcher = matcher.clone();
    let sg_target = target.clone();
    let suggestions: Memo<Vec<ReviewSuggestedComment>> = Memo::new(move |_| {
        state.reviews.with(|map| {
            let Some(review) = map.get(&suggestions_review_id) else {
                return Vec::new();
            };
            review
                .suggestions
                .iter()
                .filter(|s| {
                    s.location.root == sg_root
                        && s.location.relative_path == sg_path
                        && target_matches(&s.location.target, &sg_target, strict_target)
                        && sg_matcher(&s.location.anchor)
                })
                .cloned()
                .collect()
        })
    });

    // Composer matcher: open ⇒ render here if the composer's location
    // (root + relative_path + anchor) matches this thread region.
    let composer_matcher = matcher.clone();
    let composer_root = root.clone();
    let composer_path = relative_path.clone();
    let composer_target = target.clone();
    let composer_visible = move || -> bool {
        let Some(c) = composer.get() else {
            return false;
        };
        c.location.root == composer_root
            && c.location.relative_path == composer_path
            && target_matches(&c.location.target, &composer_target, strict_target)
            && composer_matcher(&c.location.anchor)
    };

    let composer_host = host_id.clone();
    let composer_review = review_id.clone();

    let comment_card_review_id = review_id.clone();
    let comment_card_host = host_id.clone();
    let suggestion_card_review_id = review_id.clone();
    let suggestion_card_host = host_id.clone();

    // Rejected-suggestions toggle for this region.
    let rejected_open: RwSignal<bool> = RwSignal::new(false);
    let sg_rejected_review_id = review_id.clone();
    let sg_rejected_root = root.clone();
    let sg_rejected_path = relative_path.clone();
    let sg_rejected_target = target.clone();
    let sg_rejected_matcher = matcher.clone();
    let rejected_suggestions: Memo<Vec<ReviewSuggestedComment>> = Memo::new(move |_| {
        state.reviews.with(|map| {
            let Some(review) = map.get(&sg_rejected_review_id) else {
                return Vec::new();
            };
            review
                .suggestions
                .iter()
                .filter(|s| {
                    matches!(s.state, ReviewSuggestionState::Rejected)
                        && s.location.root == sg_rejected_root
                        && s.location.relative_path == sg_rejected_path
                        && target_matches(&s.location.target, &sg_rejected_target, strict_target)
                        && sg_rejected_matcher(&s.location.anchor)
                })
                .cloned()
                .collect()
        })
    });

    view! {
        <div class="review-thread-region" data-rel-path={relative_path.clone()}>
            {move || {
                let card_review = comment_card_review_id.clone();
                let card_host = comment_card_host.clone();
                comments.get().into_iter().map(|c| {
                    view! {
                        <CommentCard
                            comment=c
                            host_id=card_host.clone()
                            review_id=card_review.clone()
                            is_draft=is_draft
                        />
                    }
                }).collect::<Vec<_>>()
            }}
            {move || {
                let sg_review = suggestion_card_review_id.clone();
                let sg_host = suggestion_card_host.clone();
                suggestions.get().into_iter()
                    .filter(|s| matches!(s.state, ReviewSuggestionState::Pending))
                    .map(|s| {
                        view! {
                            <SuggestionCard
                                suggestion=s
                                host_id=sg_host.clone()
                                review_id=sg_review.clone()
                                is_draft=is_draft
                            />
                        }
                    }).collect::<Vec<_>>()
            }}
            {move || {
                let rejected = rejected_suggestions.get();
                if rejected.is_empty() {
                    return None;
                }
                let count = rejected.len();
                let open = rejected_open.get();
                let toggle_label = if open {
                    format!("Hide {count} rejected")
                } else {
                    format!("{count} rejected")
                };
                let rejected_clone = rejected.clone();
                Some(view! {
                    <div class="review-rejected-region">
                        <button
                            class="review-rejected-toggle"
                            on:click=move |_| rejected_open.update(|v| *v = !*v)
                        >
                            {toggle_label}
                        </button>
                        {open.then(|| view! {
                            <div class="review-rejected-list">
                                {rejected_clone.into_iter().map(|s| view! {
                                    <RejectedSuggestionCard suggestion=s />
                                }).collect::<Vec<_>>()}
                            </div>
                        })}
                    </div>
                })
            }}
            {move || {
                if !composer_visible() {
                    return None;
                }
                let composer_state = composer.get()?;
                let composer_host = composer_host.clone();
                let composer_review = composer_review.clone();
                Some(view! {
                    <Composer
                        composer=composer
                        composer_state=composer_state
                        host_id=composer_host
                        review_id=composer_review
                        is_draft=is_draft
                    />
                })
            }}
        </div>
    }
}

/// Stale-anchor marker for a review thread. Mirrors the mobile stale pill:
/// when the anchored diff range no longer matches the current diff, the
/// server flags the anchor `Stale { reason }` and we surface it so the user
/// knows the comment may be pointing at moved/changed code.
fn stale_pill(status: &ReviewAnchorStatus) -> Option<impl IntoView + use<>> {
    match status {
        ReviewAnchorStatus::Current => None,
        ReviewAnchorStatus::Stale { reason } => {
            let reason = reason.clone();
            Some(view! {
                <span
                    class="review-stale-pill"
                    title={reason.clone()}
                    data-test="review-anchor-stale"
                >
                    {format!("stale \u{b7} {reason}")}
                </span>
            })
        }
    }
}

#[component]
pub(crate) fn CommentCard(
    comment: ReviewComment,
    host_id: String,
    review_id: protocol::ReviewId,
    is_draft: Memo<bool>,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let pill = match &comment.source {
        ReviewCommentSource::User => view! {
            <span class="review-source-pill user">"You"</span>
        }
        .into_any(),
        ReviewCommentSource::AiSuggestion { edited, .. } => {
            let label = if *edited { "AI (edited)" } else { "AI" };
            view! { <span class="review-source-pill ai">{label}</span> }.into_any()
        }
    };
    let body_for_view = comment.body.clone();
    let comment_id = comment.id.clone();
    let comment_created_at = comment.created_at_ms;
    let comment_updated_at = comment.updated_at_ms;

    let is_user = matches!(comment.source, ReviewCommentSource::User);

    let edit_open = RwSignal::new(false);
    let edit_value = RwSignal::new(comment.body.clone());

    // Reactive pending flags for the per-row gates.
    let update_pending = {
        let rid = review_id.clone();
        let cid = comment_id.clone();
        let s = state.clone();
        move || {
            s.review_action_target_pending.with(|set| {
                set.contains(&(rid.clone(), ReviewActionTarget::UpdateComment(cid.clone())))
            })
        }
    };
    let delete_pending = {
        let rid = review_id.clone();
        let cid = comment_id.clone();
        let s = state.clone();
        move || {
            s.review_action_target_pending.with(|set| {
                set.contains(&(rid.clone(), ReviewActionTarget::DeleteComment(cid.clone())))
            })
        }
    };

    // Effect: close the edit form when an UpdateComment echo lands —
    // i.e. when the comment's body matches the edited value AND the
    // gate has dropped (was set, now not). Simplest reliable detection:
    // when the gate transitions from set → unset, snap the form shut
    // unless body still doesn't match (Error path keeps form open).
    {
        let rid = review_id.clone();
        let cid = comment_id.clone();
        let s = state.clone();
        let was_pending = RwSignal::new(false);
        Effect::new(move |_| {
            let pending_now = s.review_action_target_pending.with(|set| {
                set.contains(&(rid.clone(), ReviewActionTarget::UpdateComment(cid.clone())))
            });
            let prev = was_pending.get_untracked();
            was_pending.set(pending_now);
            if prev && !pending_now {
                // Gate cleared. Determine whether the server accepted
                // the edit by comparing the typed value to the live
                // comment body. On accept they match; on error the
                // live body is unchanged and the typed value still
                // differs.
                let typed = edit_value.get_untracked();
                let live_body = s.reviews.with_untracked(|map| {
                    map.get(&rid).and_then(|r| {
                        r.comments
                            .iter()
                            .find(|c| c.id == cid)
                            .map(|c| c.body.clone())
                    })
                });
                if live_body.as_deref() == Some(typed.as_str()) {
                    edit_open.set(false);
                }
            }
        });
    }

    let comment_id_for_save = comment_id.clone();
    let host_id_for_save = host_id.clone();
    let review_id_for_save = review_id.clone();
    let state_for_save = state.clone();
    let do_save_edit: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        let body = edit_value.get_untracked().trim().to_owned();
        if body.is_empty() {
            return;
        }
        let rid = review_id_for_save.clone();
        let cid = comment_id_for_save.clone();
        if !try_claim_review_action(
            &state_for_save,
            &rid,
            &ReviewActionTarget::UpdateComment(cid.clone()),
        ) {
            return;
        }
        let host = host_id_for_save.clone();
        let target_state = state_for_save.clone();
        let target_rid = rid.clone();
        let target_cid = cid.clone();
        spawn_local(async move {
            send_review_action_with_failure_clear(
                target_state,
                &host,
                target_rid,
                ReviewActionPayload::UpdateComment {
                    comment_id: target_cid.clone(),
                    body,
                },
                ReviewActionTarget::UpdateComment(target_cid),
            )
            .await;
        });
    });

    let host_id_for_delete = host_id.clone();
    let review_id_for_delete = review_id.clone();
    let state_for_delete = state.clone();
    let comment_id_for_del = comment_id.clone();
    let comment_body_for_del = comment.body.clone();
    let on_delete = move |_| {
        let rid = review_id_for_delete.clone();
        let cid = comment_id_for_del.clone();
        let host = host_id_for_delete.clone();
        let target_state = state_for_delete.clone();
        let body_preview = {
            let trimmed = comment_body_for_del.trim();
            if let Some((end, _)) = trimmed.char_indices().nth(80) {
                format!("{}\u{2026}", &trimmed[..end])
            } else {
                trimmed.to_owned()
            }
        };
        spawn_local(async move {
            let message = if body_preview.is_empty() {
                "Delete this comment?".to_owned()
            } else {
                format!("Delete this comment?\n\n\u{201c}{body_preview}\u{201d}")
            };
            if !crate::bridge::confirm_dialog("Delete comment", &message).await {
                return;
            }
            if !try_claim_review_action(
                &target_state,
                &rid,
                &ReviewActionTarget::DeleteComment(cid.clone()),
            ) {
                return;
            }
            let target_rid = rid.clone();
            let target_cid = cid.clone();
            send_review_action_with_failure_clear(
                target_state,
                &host,
                target_rid,
                ReviewActionPayload::DeleteComment {
                    comment_id: target_cid.clone(),
                },
                ReviewActionTarget::DeleteComment(target_cid),
            )
            .await;
        });
    };

    let do_save_edit_for_btn = do_save_edit.clone();
    let on_delete_for_btn = on_delete.clone();
    let comment_body_for_edit_open = comment.body.clone();
    // Wrap in Rc so independent view closures can each hold their own
    // cloneable handle without moving ownership.
    let edit_disabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync> = std::sync::Arc::new({
        let update_pending = update_pending.clone();
        move || !is_draft.get() || update_pending()
    });
    let delete_disabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync> = std::sync::Arc::new({
        let delete_pending = delete_pending.clone();
        move || !is_draft.get() || delete_pending()
    });

    let edit_disabled_for_edit_block = edit_disabled.clone();
    let edit_disabled_for_actions = edit_disabled.clone();
    let delete_disabled_for_actions = delete_disabled.clone();

    view! {
        <div class="review-comment-card" data-comment-id={comment.id.0.clone()}
             data-source={match &comment.source {
                 ReviewCommentSource::User => "user",
                 ReviewCommentSource::AiSuggestion { .. } => "ai",
             }}>
            <div class="review-comment-header">
                {pill}
                {anchor_label(&comment.location.anchor)}
                {stale_pill(&comment.anchor_status)}
                {(comment_created_at > 0).then(|| {
                    let edited = comment_updated_at > comment_created_at;
                    let title = if edited {
                        format!(
                            "Created {}, edited {}",
                            format_relative_time(comment_created_at),
                            format_relative_time(comment_updated_at)
                        )
                    } else {
                        format!("Created {}", format_relative_time(comment_created_at))
                    };
                    let stamp = format_relative_time(
                        if edited { comment_updated_at } else { comment_created_at }
                    );
                    let label = if edited { format!("{stamp} (edited)") } else { stamp };
                    view! {
                        <span class="review-comment-time" title={title}>{label}</span>
                    }
                })}
            </div>
            {move || {
                if edit_open.get() {
                    let save_disabled = edit_disabled_for_edit_block.clone();
                    let save_disabled_for_keydown = save_disabled.clone();
                    let do_save = do_save_edit_for_btn.clone();
                    let do_save_for_keydown = do_save.clone();
                    let edit_textarea_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
                    Effect::new(move |_| {
                        if let Some(el) = edit_textarea_ref.get() {
                            let _ = el.focus();
                            // Caret to end so the user can keep typing
                            // without having to navigate manually.
                            let len = el.value().len() as u32;
                            let _ = el.set_selection_range(len, len);
                        }
                    });
                    autosize_textarea(edit_textarea_ref, edit_value);
                    view! {
                        <div class="review-comment-edit">
                            <textarea
                                node_ref=edit_textarea_ref
                                class="review-textarea"
                                prop:value=move || edit_value.get()
                                on:input=move |ev| edit_value.set(event_target_value(&ev))
                                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                    if ev.key() == "Escape" {
                                        ev.prevent_default();
                                        edit_open.set(false);
                                        return;
                                    }
                                    if ev.key() == "Enter" && (ev.meta_key() || ev.ctrl_key())
                                        && !save_disabled_for_keydown()
                                    {
                                        ev.prevent_default();
                                        do_save_for_keydown();
                                    }
                                }
                            />
                            <div class="review-comment-actions">
                                <button class="review-btn primary review-comment-edit-save"
                                        disabled=move || save_disabled()
                                        on:click=move |_| do_save()>
                                    "Save"
                                </button>
                                <button
                                    class="review-btn"
                                    on:click={
                                        let original = body_for_view.clone();
                                        move |_| {
                                            let typed = edit_value.get_untracked();
                                            if typed == original {
                                                edit_open.set(false);
                                                return;
                                            }
                                            spawn_local(async move {
                                                if crate::bridge::confirm_dialog(
                                                    "Discard edit",
                                                    "You have unsaved changes. Discard them?",
                                                ).await {
                                                    edit_open.set(false);
                                                }
                                            });
                                        }
                                    }
                                >
                                    "Cancel"
                                </button>
                            </div>
                        </div>
                    }.into_any()
                } else {
                    let body_html = body_for_view.clone();
                    view! {
                        <div class="review-comment-body"
                             inner_html=crate::markdown::render_markdown(&body_html)>
                        </div>
                    }.into_any()
                }
            }}
            {is_user.then(|| {
                let on_delete = on_delete_for_btn.clone();
                let edit_disabled = edit_disabled_for_actions.clone();
                let delete_disabled = delete_disabled_for_actions.clone();
                view! {
                    <div class="review-comment-actions">
                        <button class="review-btn review-edit-btn"
                                disabled=move || edit_disabled()
                                on:click=move |_| {
                                    edit_value.set(comment_body_for_edit_open.clone());
                                    edit_open.set(true);
                                }>"Edit"</button>
                        <button class="review-btn destructive review-delete-btn"
                                disabled=move || delete_disabled()
                                on:click=on_delete>"Delete"</button>
                    </div>
                }
            })}
        </div>
    }
}

#[component]
pub(crate) fn SuggestionCard(
    suggestion: ReviewSuggestedComment,
    host_id: String,
    review_id: protocol::ReviewId,
    is_draft: Memo<bool>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let edit_open = RwSignal::new(false);
    let edit_value = RwSignal::new(suggestion.body.clone());
    let body_for_view = suggestion.body.clone();
    let suggestion_id = suggestion.id.clone();

    let accept_pending = {
        let rid = review_id.clone();
        let sid = suggestion_id.clone();
        let s = state.clone();
        move || {
            s.review_action_target_pending.with(|set| {
                set.contains(&(
                    rid.clone(),
                    ReviewActionTarget::AcceptSuggestion(sid.clone()),
                ))
            })
        }
    };
    let reject_pending = {
        let rid = review_id.clone();
        let sid = suggestion_id.clone();
        let s = state.clone();
        move || {
            s.review_action_target_pending.with(|set| {
                set.contains(&(
                    rid.clone(),
                    ReviewActionTarget::RejectSuggestion(sid.clone()),
                ))
            })
        }
    };

    // Effect: close the edit form once AcceptSuggestion gate clears AND
    // the suggestion has transitioned to Accepted (success path). On
    // error the suggestion stays Pending, leaving the form open.
    {
        let rid = review_id.clone();
        let sid = suggestion_id.clone();
        let s = state.clone();
        let was_pending = RwSignal::new(false);
        Effect::new(move |_| {
            let pending_now = s.review_action_target_pending.with(|set| {
                set.contains(&(
                    rid.clone(),
                    ReviewActionTarget::AcceptSuggestion(sid.clone()),
                ))
            });
            let prev = was_pending.get_untracked();
            was_pending.set(pending_now);
            if prev && !pending_now {
                let accepted = s.reviews.with_untracked(|map| {
                    map.get(&rid)
                        .and_then(|r| r.suggestions.iter().find(|sg| sg.id == sid))
                        .map(|sg| matches!(sg.state, ReviewSuggestionState::Accepted { .. }))
                        .unwrap_or(false)
                });
                if accepted {
                    edit_open.set(false);
                }
            }
        });
    }

    let host_for_accept = host_id.clone();
    let review_for_accept = review_id.clone();
    let suggestion_for_accept = suggestion_id.clone();
    let state_for_accept = state.clone();
    let on_accept = move |_| {
        let rid = review_for_accept.clone();
        let sid = suggestion_for_accept.clone();
        if !try_claim_review_action(
            &state_for_accept,
            &rid,
            &ReviewActionTarget::AcceptSuggestion(sid.clone()),
        ) {
            return;
        }
        let host = host_for_accept.clone();
        let target_state = state_for_accept.clone();
        let target_rid = rid.clone();
        let target_sid = sid.clone();
        spawn_local(async move {
            send_review_action_with_failure_clear(
                target_state,
                &host,
                target_rid,
                ReviewActionPayload::AcceptSuggestion {
                    suggestion_id: target_sid.clone(),
                    edit: None,
                },
                ReviewActionTarget::AcceptSuggestion(target_sid),
            )
            .await;
        });
    };

    let host_for_edit_accept = host_id.clone();
    let review_for_edit_accept = review_id.clone();
    let suggestion_for_edit_accept = suggestion_id.clone();
    let state_for_edit_accept = state.clone();
    let do_edit_accept: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        let body = edit_value.get_untracked().trim().to_owned();
        if body.is_empty() {
            return;
        }
        let rid = review_for_edit_accept.clone();
        let sid = suggestion_for_edit_accept.clone();
        if !try_claim_review_action(
            &state_for_edit_accept,
            &rid,
            &ReviewActionTarget::AcceptSuggestion(sid.clone()),
        ) {
            return;
        }
        let host = host_for_edit_accept.clone();
        let target_state = state_for_edit_accept.clone();
        let target_rid = rid.clone();
        let target_sid = sid.clone();
        spawn_local(async move {
            send_review_action_with_failure_clear(
                target_state,
                &host,
                target_rid,
                ReviewActionPayload::AcceptSuggestion {
                    suggestion_id: target_sid.clone(),
                    edit: Some(body),
                },
                ReviewActionTarget::AcceptSuggestion(target_sid),
            )
            .await;
        });
    });

    let host_for_reject = host_id.clone();
    let review_for_reject = review_id.clone();
    let suggestion_for_reject = suggestion_id.clone();
    let state_for_reject = state.clone();
    let on_reject = move |_| {
        let rid = review_for_reject.clone();
        let sid = suggestion_for_reject.clone();
        if !try_claim_review_action(
            &state_for_reject,
            &rid,
            &ReviewActionTarget::RejectSuggestion(sid.clone()),
        ) {
            return;
        }
        let host = host_for_reject.clone();
        let target_state = state_for_reject.clone();
        let target_rid = rid.clone();
        let target_sid = sid.clone();
        spawn_local(async move {
            send_review_action_with_failure_clear(
                target_state,
                &host,
                target_rid,
                ReviewActionPayload::RejectSuggestion {
                    suggestion_id: target_sid.clone(),
                },
                ReviewActionTarget::RejectSuggestion(target_sid),
            )
            .await;
        });
    };

    let severity_class = match suggestion.severity {
        protocol::ReviewSeverity::Info => "review-severity info",
        protocol::ReviewSeverity::Warn => "review-severity warn",
        protocol::ReviewSeverity::Bug => "review-severity bug",
    };

    let accept_disabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync> = std::sync::Arc::new({
        let accept_pending = accept_pending.clone();
        move || !is_draft.get() || accept_pending()
    });
    let reject_disabled: std::sync::Arc<dyn Fn() -> bool + Send + Sync> = std::sync::Arc::new({
        let reject_pending = reject_pending.clone();
        move || !is_draft.get() || reject_pending()
    });
    let edit_accept_save_disabled = accept_disabled.clone();

    view! {
        <div class="review-suggestion-card pending"
             data-suggestion-id={suggestion.id.0.clone()}
             data-state="pending">
            <div class="review-comment-header">
                <span class="review-source-pill ai-pending">"AI suggestion"</span>
                <span class={severity_class}>{format!("{:?}", suggestion.severity)}</span>
                {anchor_label(&suggestion.location.anchor)}
                {stale_pill(&suggestion.anchor_status)}
            </div>
            {move || {
                if edit_open.get() {
                    let do_save = do_edit_accept.clone();
                    let do_save_for_keydown = do_save.clone();
                    let save_disabled = edit_accept_save_disabled.clone();
                    let save_disabled_for_keydown = save_disabled.clone();
                    let edit_textarea_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
                    Effect::new(move |_| {
                        if let Some(el) = edit_textarea_ref.get() {
                            let _ = el.focus();
                            let len = el.value().len() as u32;
                            let _ = el.set_selection_range(len, len);
                        }
                    });
                    autosize_textarea(edit_textarea_ref, edit_value);
                    view! {
                        <div class="review-comment-edit">
                            <textarea
                                node_ref=edit_textarea_ref
                                class="review-textarea"
                                prop:value=move || edit_value.get()
                                on:input=move |ev| edit_value.set(event_target_value(&ev))
                                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                    if ev.key() == "Escape" {
                                        ev.prevent_default();
                                        edit_open.set(false);
                                        return;
                                    }
                                    if ev.key() == "Enter" && (ev.meta_key() || ev.ctrl_key())
                                        && !save_disabled_for_keydown()
                                    {
                                        ev.prevent_default();
                                        do_save_for_keydown();
                                    }
                                }
                            />
                            <div class="review-comment-actions">
                                <button class="review-btn primary review-edit-accept-save"
                                        disabled=move || save_disabled()
                                        on:click=move |_| do_save()>
                                    "Save & Accept"
                                </button>
                                <button class="review-btn" on:click={
                                    let original = body_for_view.clone();
                                    move |_| {
                                        let typed = edit_value.get_untracked();
                                        if typed == original {
                                            edit_open.set(false);
                                            return;
                                        }
                                        spawn_local(async move {
                                            if crate::bridge::confirm_dialog(
                                                "Discard edit",
                                                "You have unsaved changes. Discard them?",
                                            ).await {
                                                edit_open.set(false);
                                            }
                                        });
                                    }
                                }>
                                    "Cancel"
                                </button>
                            </div>
                        </div>
                    }.into_any()
                } else {
                    let body_html = body_for_view.clone();
                    view! {
                        <div class="review-comment-body"
                             inner_html=crate::markdown::render_markdown(&body_html)>
                        </div>
                    }.into_any()
                }
            }}
            {move || {
                if edit_open.get() {
                    view! { <span></span> }.into_any()
                } else {
                    let on_accept = on_accept.clone();
                    let on_reject = on_reject.clone();
                    let accept_disabled = accept_disabled.clone();
                    let reject_disabled = reject_disabled.clone();
                    view! {
                        <div class="review-comment-actions">
                            <button class="review-btn primary review-accept-btn"
                                    disabled=move || accept_disabled()
                                    on:click=on_accept>
                                "Accept"
                            </button>
                            <button class="review-btn review-edit-accept-btn"
                                    disabled=move || !is_draft.get()
                                    on:click=move |_| edit_open.set(true)>
                                "Edit & Accept"
                            </button>
                            <button class="review-btn destructive review-reject-btn"
                                    disabled=move || reject_disabled()
                                    on:click=on_reject>
                                "Reject"
                            </button>
                        </div>
                    }.into_any()
                }
            }}
        </div>
    }
}

/// Read-only card for rejected AI suggestions, displayed under the
/// "show N rejected" toggle. No accept/reject buttons — the suggestion
/// is already terminal.
#[component]
pub(crate) fn RejectedSuggestionCard(suggestion: ReviewSuggestedComment) -> impl IntoView {
    let body = suggestion.body.clone();
    let severity_class = match suggestion.severity {
        protocol::ReviewSeverity::Info => "review-severity info",
        protocol::ReviewSeverity::Warn => "review-severity warn",
        protocol::ReviewSeverity::Bug => "review-severity bug",
    };
    view! {
        <div class="review-suggestion-card rejected"
             data-suggestion-id={suggestion.id.0.clone()}
             data-state="rejected">
            <div class="review-comment-header">
                <span class="review-source-pill ai-rejected">"AI (rejected)"</span>
                <span class={severity_class}>{format!("{:?}", suggestion.severity)}</span>
                {anchor_label(&suggestion.location.anchor)}
            </div>
            <div class="review-comment-body"
                 inner_html=crate::markdown::render_markdown(&body)>
            </div>
        </div>
    }
}

#[component]
pub(crate) fn Composer(
    composer: RwSignal<Option<ComposerState>>,
    composer_state: ComposerState,
    host_id: String,
    review_id: protocol::ReviewId,
    is_draft: Memo<bool>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let body = composer_state.body.clone();
    let submitted_baseline = composer_state.submitted_baseline.clone();
    let location = composer_state.location.clone();
    let passage = composer_state.passage.clone();
    let host_for_send = host_id.clone();
    let review_for_send = review_id.clone();
    let location_for_send = location.clone();
    let state_for_send = state.clone();

    // Reactive pending flag. While set, Save button is disabled and
    // composer stays open.
    let rid_for_pending = review_id.clone();
    let pending_state = state.clone();
    let pending = move || {
        pending_state
            .review_action_target_pending
            .with(|set| set.contains(&(rid_for_pending.clone(), ReviewActionTarget::AddComment)))
    };

    // Level-triggered close. Once a save is dispatched, `do_save` records a
    // snapshot of the User-comment ids already at this location in the
    // persistent `submitted_baseline`. This effect closes the composer the
    // instant a User comment at the location appears whose id is *not* in
    // that snapshot — i.e. the AddComment echo landed.
    //
    // It tracks both `submitted_baseline` and `reviews`, so it re-evaluates
    // on the `CommentUpsert` that adds the comment regardless of ordering,
    // and it is purely level-based: a Composer that remounts mid-flight (the
    // same upsert can re-render the surrounding thread region) re-reads the
    // persistent baseline and the live comment and still closes. The old
    // edge-triggered approach watched a Composer-local pending flag and a
    // remount could miss the gate's falling edge, leaving the composer stuck
    // open with its body text intact. On error the gate clears but no new
    // comment lands ⇒ the snapshot stays unmatched and the composer stays
    // open with its body intact.
    {
        let rid = review_id.clone();
        let s = state.clone();
        let target_location = location.clone();
        let submitted_baseline = submitted_baseline.clone();
        Effect::new(move |_| {
            let Some(baseline) = submitted_baseline.get() else {
                return;
            };
            let confirmed = s.reviews.with(|map| {
                map.get(&rid)
                    .map(|r| {
                        r.comments.iter().any(|c| {
                            matches!(c.source, ReviewCommentSource::User)
                                && same_comment_location(&c.location, &target_location)
                                && !baseline.contains(&c.id)
                        })
                    })
                    .unwrap_or(false)
            });
            if confirmed {
                composer.set(None);
            }
        });
    }

    let do_save: std::sync::Arc<dyn Fn() + Send + Sync> = {
        let host_for_send = host_for_send.clone();
        let review_for_send = review_for_send.clone();
        let location_for_send = location_for_send.clone();
        let state_for_send = state_for_send.clone();
        let body_for_save = body.clone();
        std::sync::Arc::new(move || {
            let body_text = body_for_save.get_untracked().trim().to_owned();
            if body_text.is_empty() {
                return;
            }
            // Keep the exact selected words in the feedback, even for a
            // one-line paragraph. Treat the selection as quoted data, never
            // as Markdown authored by the reviewer.
            let body_text = if let Some(text) = &passage {
                let width = text
                    .lines()
                    .map(|line| line.trim_start().bytes().take_while(|&b| b == b'`').count() + 1)
                    .fold(3, usize::max);
                let fence = "`".repeat(width);
                let quoted = text.replace('\n', "\n> ");
                format!("> {fence}text\n> {quoted}\n> {fence}\n\n{body_text}")
            } else {
                body_text
            };
            let rid = review_for_send.clone();
            if !try_claim_review_action(&state_for_send, &rid, &ReviewActionTarget::AddComment) {
                return;
            }
            state_for_send.review_add_comment_errors.update(|errors| {
                errors.remove(&rid);
            });
            // Snapshot the User comments already at this location so the
            // level-triggered close effect can recognize the newly added
            // one. Set on the persistent ComposerState so a mid-flight
            // remount preserves it.
            let baseline: Vec<ReviewCommentId> = state_for_send.reviews.with_untracked(|map| {
                map.get(&rid)
                    .map(|r| {
                        r.comments
                            .iter()
                            .filter(|c| {
                                matches!(c.source, ReviewCommentSource::User)
                                    && same_comment_location(&c.location, &location_for_send)
                            })
                            .map(|c| c.id.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            });
            submitted_baseline.set(Some(baseline));
            let host = host_for_send.clone();
            let location = location_for_send.clone();
            let target_state = state_for_send.clone();
            let target_rid = rid.clone();
            spawn_local(async move {
                send_review_action_with_failure_clear(
                    target_state,
                    &host,
                    target_rid,
                    ReviewActionPayload::AddComment {
                        location,
                        body: body_text,
                    },
                    ReviewActionTarget::AddComment,
                )
                .await;
            });
        })
    };
    let do_save_for_btn = do_save.clone();
    let do_save_for_keydown = do_save.clone();

    let save_disabled = {
        let pending = pending.clone();
        move || !is_draft.get() || pending()
    };
    let save_disabled_for_keydown = save_disabled.clone();

    let textarea_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
    Effect::new(move |_| {
        if let Some(el) = textarea_ref.get() {
            let _ = el.focus();
            if let Ok(Some(editor)) = el.closest(".md-review-doc .review-composer")
                && let Ok(Some(port)) = el.closest(".diff-content, .file-view-markdown")
            {
                let bounds = editor.get_bounding_client_rect();
                let viewport = port.get_bounding_client_rect();
                if bounds.bottom() > viewport.bottom() || bounds.top() < viewport.top() {
                    editor.scroll_into_view_with_bool(false);
                }
            }
        }
    });
    autosize_textarea(textarea_ref, body.clone());

    let save_error = {
        let rid = review_id.clone();
        let s = state.clone();
        Memo::new(move |_| {
            s.review_add_comment_errors
                .with(|errors| errors.get(&rid).cloned())
        })
    };

    let body_for_value = body.clone();
    let body_for_input = body.clone();
    view! {
        <div class="review-composer">
            {line_label(&location.anchor).map(|label| view! {
                <span class="review-md-anchor">{format!("Comment on {label}")}</span>
            })}
            {composer_state.passage.map(|passage| view! {
                <div class="review-md-passage">
                    <span>{passage}</span>
                    <button type="button" aria-label="Remove quote" on:click=move |_| {
                        composer.update(|slot| {
                            if let Some(c) = slot { c.passage = None; }
                        });
                    }>"×"</button>
                </div>
            })}
            <textarea
                node_ref=textarea_ref
                class="review-textarea"
                placeholder="Comment\u{2026} (\u{2318}/Ctrl+Enter to save, Esc to cancel)"
                prop:value=move || body_for_value.get()
                on:input=move |ev| body_for_input.set(event_target_value(&ev))
                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                    if ev.key() == "Escape" {
                        ev.prevent_default();
                        composer.set(None);
                        return;
                    }
                    if ev.key() == "Enter" && (ev.meta_key() || ev.ctrl_key()) {
                        ev.prevent_default();
                        if !save_disabled_for_keydown() {
                            do_save_for_keydown();
                        }
                    }
                }
            />
            {move || save_error.get().map(|message| view! {
                <div class="review-composer-error" role="alert" data-test="review-composer-error">
                    {format!("Comment not saved: {message}")}
                </div>
            })}
            <div class="review-composer-actions">
                <button class="review-btn primary review-composer-save"
                        disabled=save_disabled
                        on:click=move |_| do_save_for_btn()>
                    "Save"
                </button>
                <button class="review-btn review-composer-cancel"
                        on:click=move |_| ComposerState::replace(composer, None)>
                    "Cancel"
                </button>
            </div>
        </div>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::wasm_test_support::mount_to;
    use crate::wasm_test_support::{Mounted, TauriBridgeGuard};
    use protocol::{
        AgentId, ProjectId, Review, ReviewAiReviewerState, ReviewAiReviewerStatus, ReviewComment,
        ReviewCommentId, ReviewDiffSelection, ReviewDiffSide, ReviewId, ReviewLocation,
        ReviewSeverity, ReviewStatus, ReviewSuggestedComment, ReviewSuggestionId,
        ReviewSuggestionState, SessionId,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        wasm_bindgen::JsCast::dyn_into::<HtmlElement>(container).unwrap()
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

    fn location() -> ReviewLocation {
        ReviewLocation {
            root: ProjectRootPath("/repo".to_owned()),
            relative_path: "src/foo.rs".to_owned(),
            target: protocol::ReviewTarget::UnstagedDiff,
            anchor: ReviewAnchor::LineRange {
                side: ReviewDiffSide::New,
                start_line: 2,
                end_line: 2,
            },
        }
    }

    fn user_comment(id: &str) -> ReviewComment {
        ReviewComment {
            id: ReviewCommentId(id.to_owned()),
            location: location(),
            anchor_status: ReviewAnchorStatus::Current,
            body: "echoed".to_owned(),
            source: ReviewCommentSource::User,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn review_with(comments: Vec<ReviewComment>) -> Review {
        Review {
            id: ReviewId("rev-1".to_owned()),
            project_id: ProjectId("proj-1".to_owned()),
            origin_agent_id: AgentId("agent-1".to_owned()),
            origin_session_id: SessionId("sess-1".to_owned()),
            selection: ReviewDiffSelection::AllUncommitted,
            status: ReviewStatus::Draft,
            diffs: vec![],
            file_snapshots: Vec::new(),
            comments,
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

    /// Mount a `Composer` whose `submitted_baseline` is already set (a save
    /// was dispatched), with `seed_comments` pre-loaded into the review.
    /// Returns the parent `composer` signal so the test can observe close.
    fn mount_composer_post_save(
        container: HtmlElement,
        seed_comments: Vec<ReviewComment>,
        baseline: Vec<ReviewCommentId>,
    ) -> Mounted<RwSignal<Option<ComposerState>>> {
        mount_composer_post_save_at(container, location(), seed_comments, baseline)
    }

    fn mount_composer_post_save_at(
        container: HtmlElement,
        composer_location: ReviewLocation,
        seed_comments: Vec<ReviewComment>,
        baseline: Vec<ReviewCommentId>,
    ) -> Mounted<RwSignal<Option<ComposerState>>> {
        let review = review_with(seed_comments);
        let rid = review.id.clone();
        let composer: RwSignal<Option<ComposerState>> = RwSignal::new(None);
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.reviews.update(|m| {
                m.insert(rid.clone(), review.clone());
            });
            provide_context(state.clone());
            let composer_state = ComposerState {
                passage: None,
                location: composer_location.clone(),
                body: ArcRwSignal::new("draft text".to_owned()),
                submitted_baseline: ArcRwSignal::new(Some(baseline.clone())),
            };
            composer.set(Some(composer_state.clone()));
            let is_draft = Memo::new(move |_| true);
            view! {
                <Composer
                    composer=composer
                    composer_state=composer_state
                    host_id="h1".to_owned()
                    review_id=rid.clone()
                    is_draft=is_draft
                />
            }
        });
        Mounted::new(handle, composer)
    }

    /// Regression: the close is level-triggered, not edge-triggered. When the
    /// confirming `CommentUpsert` has *already* landed before the composer's
    /// effect first runs — exactly what a mid-flight remount produces, since
    /// the same upsert that clears the pending gate also re-renders the
    /// thread region — the composer must still close. The old edge-triggered
    /// code watched a Composer-local pending flag and missed this transition,
    /// leaving the composer stuck open with its body text.
    #[wasm_bindgen_test]
    async fn composer_closes_when_echo_already_present_on_mount() {
        let container = make_container();
        // The new User comment at our location is already in the review, and
        // it is not in the save-time baseline.
        let composer = mount_composer_post_save(container, vec![user_comment("new")], Vec::new());

        next_tick().await;
        next_tick().await;

        assert!(
            composer.get_untracked().is_none(),
            "composer must close once its comment is confirmed, even if the \
             echo landed before the effect first ran (remount-safe)"
        );
    }

    /// The confirmed-echo gate is preserved: if the pending action clears
    /// without a *new* comment at the location (the AddComment failed), the
    /// composer stays open with its body intact. Here a comment matching the
    /// baseline already exists, but no comment outside the baseline appears.
    /// A server rejection of the save (e.g. `GitFailed` because the diff
    /// refresh could not read the working tree) must be visible on the
    /// composer, not just logged: the composer stays open with its body,
    /// shows the server's message, and drops it once a comment lands.
    #[wasm_bindgen_test]
    async fn composer_shows_server_rejection_until_a_comment_lands() {
        let container = make_container();
        let review = review_with(Vec::new());
        let rid = review.id.clone();
        let state = AppState::new();
        state.reviews.update(|m| {
            m.insert(rid.clone(), review);
        });
        let composer: RwSignal<Option<ComposerState>> = RwSignal::new(None);
        let mounted_state = state.clone();
        let rid_for_mount = rid.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted_state.clone());
            let composer_state = ComposerState {
                passage: None,
                location: location(),
                body: ArcRwSignal::new("draft text".to_owned()),
                submitted_baseline: ArcRwSignal::new(Some(Vec::new())),
            };
            composer.set(Some(composer_state.clone()));
            let is_draft = Memo::new(move |_| true);
            view! {
                <Composer
                    composer=composer
                    composer_state=composer_state
                    host_id="h1".to_owned()
                    review_id=rid_for_mount.clone()
                    is_draft=is_draft
                />
            }
        });
        let _mounted = Mounted::new(handle, composer);
        next_tick().await;
        assert!(
            container.query_selector("[role=alert]").unwrap().is_none(),
            "no rejection is shown before the server rejects anything"
        );

        state.review_add_comment_errors.update(|errors| {
            errors.insert(
                rid.clone(),
                "Failed to read untracked file 'nested/': Is a directory".to_owned(),
            );
        });
        next_tick().await;

        let alert = container
            .query_selector("[role=alert]")
            .unwrap()
            .expect("the rejection is rendered on the composer");
        let alert_text = alert.text_content().unwrap_or_default();
        assert!(
            alert_text.contains("Failed to read untracked file 'nested/'"),
            "the server's message is shown verbatim, got {alert_text:?}"
        );
        assert!(
            composer.get_untracked().is_some(),
            "the composer stays open"
        );
        let textarea = container
            .query_selector("textarea")
            .unwrap()
            .expect("composer textarea")
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        assert_eq!(textarea.value(), "draft text", "the draft body is kept");

        state.reviews.update(|m| {
            if let Some(review) = m.get_mut(&rid) {
                review.comments.push(user_comment("landed"));
            }
        });
        state.review_add_comment_errors.update(|errors| {
            errors.remove(&rid);
        });
        next_tick().await;
        next_tick().await;
        assert!(
            container.query_selector("[role=alert]").unwrap().is_none(),
            "the rejection clears once a comment lands"
        );
        assert!(
            composer.get_untracked().is_none(),
            "the composer closes on the confirming comment"
        );
    }

    #[wasm_bindgen_test]
    async fn composer_stays_open_without_new_comment() {
        let container = make_container();
        // The only comment at the location is the baseline one (it existed
        // before the save), so nothing new was confirmed.
        let composer = mount_composer_post_save(
            container,
            vec![user_comment("pre-existing")],
            vec![ReviewCommentId("pre-existing".to_owned())],
        );

        next_tick().await;
        next_tick().await;

        assert!(
            composer.get_untracked().is_some(),
            "composer must stay open when no comment outside the baseline \
             appears (e.g. the AddComment failed)"
        );
    }

    fn click_selector(container: &HtmlElement, selector: &str) {
        container
            .query_selector(selector)
            .unwrap()
            .unwrap_or_else(|| panic!("no element matches {selector}"))
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
    }

    fn composer_textarea(container: &HtmlElement) -> web_sys::HtmlTextAreaElement {
        container
            .query_selector(".review-textarea")
            .unwrap()
            .expect("composer textarea")
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap()
    }

    /// The file header's `+` button creates the composer state inside its
    /// click handler, so the state's signals were owned by that header
    /// render. A header re-render while the composer stayed open (a review
    /// reset re-rendering the diff, a refreshed diff payload) disposed them
    /// and the next Save read a disposed signal, aborting the whole wasm
    /// instance. The composer must keep its draft and still save afterwards.
    #[wasm_bindgen_test]
    async fn composer_survives_file_header_rerender_before_save() {
        let _bridge = TauriBridgeGuard::install();
        let container = make_container();
        let review = review_with(Vec::new());
        let rid = review.id.clone();
        let state = AppState::new();
        state.reviews.update(|reviews| {
            reviews.insert(rid.clone(), review);
        });
        let composer: RwSignal<Option<ComposerState>> = RwSignal::new(None);
        let header_generation = RwSignal::new(0u32);
        let mounted_state = state.clone();
        let rid_for_mount = rid.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted_state.clone());
            let is_draft = Memo::new(move |_| true);
            let header_action = crate::components::review_layer::make_gutter_action_for_file_header(
                composer,
                is_draft,
                protocol::ReviewTarget::UnstagedDiff,
            );
            let rid_for_composer = rid_for_mount.clone();
            view! {
                <div class="test-file-header">
                    {move || {
                        header_generation.get();
                        header_action(ProjectRootPath("/repo".to_owned()), "src/foo.rs".to_owned())
                    }}
                </div>
                {move || {
                    let composer_state = composer.get()?;
                    let review_id = rid_for_composer.clone();
                    Some(view! {
                        <Composer
                            composer=composer
                            composer_state=composer_state
                            host_id="h1".to_owned()
                            review_id=review_id
                            is_draft=is_draft
                        />
                    })
                }}
            }
        });
        let _mounted = Mounted::new(handle, composer);
        next_tick().await;

        click_selector(&container, ".review-file-comment-btn");
        next_tick().await;
        let textarea = composer_textarea(&container);
        textarea.set_value("outlives the header");
        textarea
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;

        header_generation.update(|generation| *generation += 1);
        next_tick().await;
        assert_eq!(
            composer_textarea(&container).value(),
            "outlives the header",
            "the draft must survive the header that opened it re-rendering"
        );

        click_selector(&container, ".review-composer-save");
        assert!(
            state
                .review_action_target_pending
                .with_untracked(|pending| {
                    pending.contains(&(rid.clone(), ReviewActionTarget::AddComment))
                }),
            "save must dispatch from the surviving composer body"
        );
        assert!(
            composer.get_untracked().is_some(),
            "composer stays open until the server echoes the comment"
        );
    }

    #[wasm_bindgen_test]
    async fn regular_file_composer_closes_on_server_revision_echo() {
        let _bridge = TauriBridgeGuard::install();
        let container = make_container();
        let mut requested = location();
        requested.target = protocol::ReviewTarget::RegularFile {
            revision: String::new(),
        };
        let review = review_with(Vec::new());
        let rid = review.id.clone();
        let composer: RwSignal<Option<ComposerState>> = RwSignal::new(None);
        let state_holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = state_holder.clone();
        let requested_for_mount = requested.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.reviews.update(|reviews| {
                reviews.insert(rid.clone(), review.clone());
            });
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            let composer_state = ComposerState {
                passage: None,
                location: requested_for_mount.clone(),
                body: ArcRwSignal::new("regular draft".to_owned()),
                submitted_baseline: ArcRwSignal::new(None),
            };
            composer.set(Some(composer_state.clone()));
            let is_draft = Memo::new(move |_| true);
            view! {
                <Composer
                    composer=composer
                    composer_state=composer_state
                    host_id="h1".to_owned()
                    review_id=rid.clone()
                    is_draft=is_draft
                />
            }
        });

        next_tick().await;
        container
            .query_selector(".review-composer-save")
            .unwrap()
            .expect("save button")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            composer.get_untracked().is_some(),
            "saving must wait for the server-authored comment echo"
        );

        let state = state_holder.borrow().clone().unwrap();
        let mut echoed = user_comment("regular-echo");
        echoed.location.target = protocol::ReviewTarget::RegularFile {
            revision: "server-sha256".to_owned(),
        };
        state.reviews.update(|reviews| {
            reviews
                .get_mut(&ReviewId("rev-1".to_owned()))
                .expect("review remains mounted")
                .comments
                .push(echoed);
        });
        next_tick().await;

        assert!(
            composer.get_untracked().is_none(),
            "server-owned regular-file revision must confirm the matching path/anchor composer"
        );
    }

    #[wasm_bindgen_test]
    async fn deleting_a_unicode_comment_previews_whole_characters_before_confirmation() {
        let _bridge = TauriBridgeGuard::install();
        let preview = js_sys::eval(
            r#"new Promise(resolve => {
                window.__TAURI__.core.invoke = (command, args) => {
                    if (command === 'plugin:dialog|message') resolve(args.message);
                    return Promise.resolve('Cancel');
                };
            })"#,
        )
        .unwrap()
        .dyn_into::<js_sys::Promise>()
        .unwrap();
        let container = make_container();
        let _handle = mount_to(container.clone(), move || {
            provide_context(AppState::new());
            let mut comment = user_comment("preview");
            comment.body = format!("{}🙂more", "a".repeat(79));
            view! {
                <CommentCard
                    comment=comment
                    host_id="h1".to_owned()
                    review_id=ReviewId("rev-1".to_owned())
                    is_draft=Memo::new(move |_| true)
                />
            }
        });
        next_tick().await;
        click_selector(&container, ".review-delete-btn");
        let message = wasm_bindgen_futures::JsFuture::from(preview).await.unwrap();
        assert!(message.as_string().unwrap().ends_with("🙂…”"));
    }

    #[wasm_bindgen_test]
    async fn rejected_suggestions_stay_on_their_diff_surface() {
        let container = make_container();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let mut review = review_with(Vec::new());
            for (id, target, body) in [
                (
                    "unstaged-rejected",
                    protocol::ReviewTarget::UnstagedDiff,
                    "unstaged rejected body",
                ),
                (
                    "staged-rejected",
                    protocol::ReviewTarget::StagedDiff,
                    "staged rejected body",
                ),
            ] {
                let mut target_location = location();
                target_location.target = target;
                review.suggestions.push(ReviewSuggestedComment {
                    execution_id: None,
                    audit: Vec::new(),
                    id: ReviewSuggestionId(id.to_owned()),
                    location: target_location,
                    anchor_status: ReviewAnchorStatus::Current,
                    body: body.to_owned(),
                    rationale: None,
                    severity: ReviewSeverity::Info,
                    state: ReviewSuggestionState::Rejected,
                    reviewer_agent_id: AgentId("reviewer".to_owned()),
                    created_at_ms: 1,
                });
            }
            let rid = review.id.clone();
            state.reviews.update(|reviews| {
                reviews.insert(rid.clone(), review);
            });
            provide_context(state);
            let composer = RwSignal::new(None);
            let matcher: std::sync::Arc<dyn Fn(&ReviewAnchor) -> bool + Send + Sync> =
                std::sync::Arc::new(|anchor| anchor == &location().anchor);
            let is_draft = Memo::new(move |_| true);
            view! {
                <ThreadRegionFiltered
                    review_id=rid
                    root=ProjectRootPath("/repo".to_owned())
                    relative_path="src/foo.rs".to_owned()
                    target=protocol::ReviewTarget::UnstagedDiff
                    host_id="h1".to_owned()
                    composer=composer
                    matcher=matcher
                    is_draft=is_draft
                />
            }
        });
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("1 rejected"),
            "only one source-matching rejection: {text}"
        );
        assert!(
            !text.contains("2 rejected"),
            "staged rejection must not leak into unstaged thread: {text}"
        );
    }
}
