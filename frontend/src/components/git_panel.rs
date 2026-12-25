use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};
use wasm_bindgen_futures::spawn_local;

use crate::send::send_frame;
use crate::state::{
    ActiveProjectRef, AppState, DiffKey, DiffViewState, next_client_request_id, root_display_name,
};

use protocol::{
    FrameKind, ProjectDiffRevision, ProjectDiffScope, ProjectDiscardFilePayload,
    ProjectGitChangeKind, ProjectGitCommitPayload, ProjectGitCommitSummary, ProjectGitFileStatus,
    ProjectPath, ProjectReadDiffPayload, ProjectRootGitStatus, ProjectRootPath,
    ProjectStageFilePayload, ProjectUnstageFilesPayload, ReviewId, StreamPath, visible_file_path,
};

const HISTORY_PAGE_SIZE: usize = 20;

/// File rows kept constructed beyond the scroller on each side, in viewports.
const FILE_ROW_OVERSCAN_VIEWPORTS: f64 = 1.0;
/// Row pitch until a rendered row is measured; matches `.gp-file-row`.
const FILE_ROW_PX_ESTIMATE: f64 = 28.0;
/// Rows a list constructs before its first geometry measurement.
const FILE_ROWS_BEFORE_MEASUREMENT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoricalSelection {
    host_id: String,
    project_id: protocol::ProjectId,
    root: ProjectRootPath,
    base_oid: String,
    tip_oid: String,
    commit_count: u32,
    anchor_oid: String,
    selected_oids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HistoryScope {
    host_id: String,
    project_id: protocol::ProjectId,
    root: ProjectRootPath,
}

impl HistoryScope {
    fn owns(&self, selection: &HistoricalSelection) -> bool {
        selection.host_id == self.host_id
            && selection.project_id == self.project_id
            && selection.root == self.root
    }
}

struct HistoricalCommitSource<'a> {
    host_id: &'a str,
    project_id: &'a protocol::ProjectId,
    root: &'a ProjectRootPath,
    empty_tree_oid: Option<&'a str>,
    commits: &'a [ProjectGitCommitSummary],
}

#[derive(Clone, PartialEq)]
struct HistoricalCommitList {
    scope: HistoryScope,
    empty_tree_oid: Option<String>,
    commits: Vec<ProjectGitCommitSummary>,
}

impl HistoricalCommitList {
    fn source(&self) -> HistoricalCommitSource<'_> {
        HistoricalCommitSource {
            host_id: &self.scope.host_id,
            project_id: &self.scope.project_id,
            root: &self.scope.root,
            empty_tree_oid: self.empty_tree_oid.as_deref(),
            commits: &self.commits,
        }
    }
}

impl HistoricalSelection {
    fn revision(&self) -> ProjectDiffRevision {
        ProjectDiffRevision::CommittedRange {
            base_oid: self.base_oid.clone(),
            tip_oid: self.tip_oid.clone(),
        }
    }
}

/// Panel-wide interaction state shared by every root section. Keyed by
/// `HistoryScope` so a status refresh, which rebuilds the root sections from
/// new `ProjectRootGitStatus` values, never loses what the user opened.
#[derive(Clone, Copy)]
struct PanelSignals {
    historical_selection: RwSignal<Option<HistoricalSelection>>,
    history_visible_limits: RwSignal<HashMap<HistoryScope, usize>>,
    history_roots: RwSignal<HashSet<HistoryScope>>,
    root_expansion: RwSignal<HashMap<HistoryScope, bool>>,
}

/// The one scroller every working-tree file list is windowed against, so
/// rows outside it are never constructed.
#[derive(Clone, Copy)]
struct FileListViewport {
    scroller: NodeRef<leptos::html::Div>,
    /// Scrolling, or a resize of the scroller or its content, moves lists
    /// relative to it; each list then re-derives its window from geometry.
    geometry: Trigger,
}

impl FileListViewport {
    fn new() -> Self {
        Self {
            scroller: NodeRef::new(),
            geometry: Trigger::new(),
        }
    }
}

/// Rows `[start, end)` of a `total`-row list within one viewport of the
/// scroller, where `view_top` is the scroller's top in list coordinates.
fn file_row_window(total: usize, row_px: f64, view_top: f64, view_height: f64) -> (usize, usize) {
    let margin = view_height * FILE_ROW_OVERSCAN_VIEWPORTS;
    let clamp = |rows: f64| (rows.max(0.0) as usize).min(total);
    let start = clamp(((view_top - margin) / row_px).floor());
    let end = clamp(((view_top + view_height + margin) / row_px).ceil());
    (start, end.max(start))
}

#[component]
pub fn GitPanel(#[prop(default = Signal::derive(|| true))] visible: Signal<bool>) -> impl IntoView {
    let state = expect_context::<AppState>();
    let signals = PanelSignals {
        historical_selection: RwSignal::new(None),
        history_visible_limits: RwSignal::new(HashMap::new()),
        history_roots: RwSignal::new(HashSet::new()),
        root_expansion: RwSignal::new(HashMap::new()),
    };

    let git_roots = Memo::new(move |_| {
        let project = state.active_project.get()?;
        let map = state.git_status.get();
        map.get(&project.project_id)
            .cloned()
            .map(|roots| (project, roots))
    });
    let has_status = Memo::new(move |_| git_roots.with(Option::is_some));
    let root_scopes = Memo::new(move |_| {
        git_roots.with(|status| {
            status
                .iter()
                .flat_map(|(project, roots)| {
                    roots.iter().map(|root| HistoryScope {
                        host_id: project.host_id.clone(),
                        project_id: project.project_id.clone(),
                        root: root.root.clone(),
                    })
                })
                .collect::<Vec<_>>()
        })
    });
    let multi_root = Memo::new(move |_| root_scopes.with(|scopes| scopes.len() > 1));

    let viewport = FileListViewport::new();
    let body = NodeRef::<leptos::html::Div>::new();
    type SizeObserver = Option<(web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>)>;
    let size_observer: StoredValue<SizeObserver, LocalStorage> = StoredValue::new_local(None);
    Effect::new(move |_| {
        let (Some(scroller), Some(body)) = (viewport.scroller.get(), body.get()) else {
            return;
        };
        let geometry = viewport.geometry;
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |_| geometry.notify());
        match web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(scroller.unchecked_ref());
                observer.observe(body.unchecked_ref());
                size_observer.update_value(|slot| {
                    if let Some((previous, _)) = slot.replace((observer, callback)) {
                        previous.disconnect();
                    }
                });
            }
            Err(error) => crate::components::header::report_user_error(format!(
                "Cannot observe Git panel size: {error:?}"
            )),
        }
    });
    on_cleanup(move || {
        size_observer.update_value(|slot| {
            if let Some((observer, _)) = slot.take() {
                observer.disconnect();
            }
        });
    });

    view! {
        <div class="git-panel">
            <div class="gp-notices">
                <crate::notices::InlineNotices scopes=Signal::derive(move || state.active_project.get()
                    .map(|project| vec![crate::notices::NoticeScope::Git(project.host_id, project.project_id)])
                    .unwrap_or_default()) />
            </div>
            <div
                class="gp-content"
                node_ref=viewport.scroller
                on:scroll=move |_| viewport.geometry.notify()
            >
                <div node_ref=body>
                    <ReviewCard />
                    <Show
                        when=move || has_status.get()
                        fallback=|| view! { <div class="panel-empty">"No git status"</div> }
                    >
                        // Keyed by host, project and root, so a status refresh
                        // updates each root's section in place and keeps what
                        // the user is editing there.
                        <For
                            each=move || root_scopes.get()
                            key=|scope| scope.clone()
                            children=move |scope| {
                                let status = root_status(git_roots, scope.clone());
                                view! {
                                    <GitRootSection
                                        scope=scope
                                        status=status
                                        multi_root=multi_root
                                        signals=signals
                                        visible=visible
                                        viewport=viewport
                                    />
                                }
                            }
                        />
                    </Show>
                </div>
            </div>
        </div>
    }
}

/// The live status of the root `scope` names within the panel's project.
fn root_status(
    git_roots: Memo<Option<(ActiveProjectRef, Vec<ProjectRootGitStatus>)>>,
    scope: HistoryScope,
) -> Memo<ProjectRootGitStatus> {
    Memo::new(move |previous: Option<&ProjectRootGitStatus>| {
        git_roots
            .with(|status| {
                status
                    .as_ref()
                    .filter(|(project, _)| {
                        project.host_id == scope.host_id && project.project_id == scope.project_id
                    })
                    .and_then(|(_, roots)| {
                        roots.iter().find(|root| root.root == scope.root).cloned()
                    })
            })
            // Only while the keyed list drops a section whose root has left
            // the status, in the same flush.
            .or_else(|| previous.cloned())
            .expect("a Git root section is built from its root's status")
    })
}

/// Hidden while there is nothing to review and nothing reviewed, so a clean
/// project pays no vertical cost.
#[component]
fn ReviewCard() -> impl IntoView {
    let state = expect_context::<AppState>();

    let target_state = state.clone();
    let target: Memo<Option<(String, ReviewId)>> = Memo::new(move |_| {
        let ap = target_state.active_project.get()?;
        target_state.review_summaries.with(|map| {
            map.get(&ap.project_id).and_then(|summaries| {
                crate::components::review_view::pick_workspace_draft(summaries)
                    .map(|summary| (ap.host_id.clone(), summary.id.clone()))
            })
        })
    });
    crate::components::review_view::subscribe_review_reactive(&state, target);

    let counts_state = state.clone();
    let counts: Memo<Option<(u32, u32, protocol::ReviewAiReviewerStatus)>> = Memo::new(move |_| {
        let (_, rid) = target.get()?;
        let from_record = counts_state.reviews.with(|map| {
            map.get(&rid).map(|review| {
                (
                    review.comments.len() as u32,
                    review
                        .suggestions
                        .iter()
                        .filter(|s| matches!(s.state, protocol::ReviewSuggestionState::Pending))
                        .count() as u32,
                    review.ai_reviewer.status,
                )
            })
        });
        if from_record.is_some() {
            return from_record;
        }
        counts_state.review_summaries.with(|map| {
            map.values().find_map(|summaries| {
                summaries
                    .iter()
                    .find(|summary| summary.id == rid)
                    .map(|summary| {
                        (
                            summary.user_comment_count,
                            summary.pending_suggestion_count,
                            protocol::ReviewAiReviewerStatus::Idle,
                        )
                    })
            })
        })
    });

    let dirty_state = state.clone();
    let has_dirty_root = Memo::new(move |_| {
        let Some(ap) = dirty_state.active_project.get() else {
            return false;
        };
        dirty_state.git_status.with(|map| {
            map.get(&ap.project_id)
                .is_some_and(|roots| roots.iter().any(|root| !root.clean))
        })
    });
    let visible = Memo::new(move |_| {
        counts.get().is_some_and(|(comments, suggestions, status)| {
            comments > 0
                || suggestions > 0
                || status != protocol::ReviewAiReviewerStatus::Idle
                || has_dirty_root.get()
        })
    });

    let open_state = state.clone();
    let on_open = move |_| {
        let Some((host, _)) = target.get_untracked() else {
            return;
        };
        let Some(ap) = open_state.active_project.get_untracked() else {
            return;
        };
        crate::components::review_view::open_comments_for_project(
            &open_state,
            &host,
            &ap.project_id,
        );
    };

    let send_state = state.clone();
    let send_target = Memo::new(move |_| {
        let (host, review_id) = target.get()?;
        let project = send_state.active_project.get()?;
        (project.host_id == host).then_some((host, review_id, project.project_id))
    });

    view! {
        <Show when=move || visible.get()>
            <div class="gp-review-card" data-test="gp-review-card">
                <div class="gp-review-status" data-test="gp-review-status">
                    <span class="gp-review-status-title">"Review"</span>
                    <span class="gp-review-counts" data-test="gp-review-counts">
                        {move || {
                            counts
                                .get()
                                .map(|(comments, suggestions, _)| {
                                    format!(
                                        "{comments} comment{} \u{00b7} {suggestions} AI",
                                        if comments == 1 { "" } else { "s" },
                                    )
                                })
                                .unwrap_or_default()
                        }}
                    </span>
                    {move || {
                        counts.get().filter(|(_, _, status)| *status != protocol::ReviewAiReviewerStatus::Idle).map(|(_, _, status)| view! {
                            <span
                                class="gp-review-ai"
                                data-test="gp-review-ai"
                                title="Review status"
                            >
                                {match status {
                                    protocol::ReviewAiReviewerStatus::Running => "Reviewing…",
                                    protocol::ReviewAiReviewerStatus::Completed => "Completed",
                                    protocol::ReviewAiReviewerStatus::Failed => "Incomplete",
                                    protocol::ReviewAiReviewerStatus::Idle => "Idle",
                                }}
                            </span>
                        })
                    }}
                    <button
                        class="gp-review-open-btn"
                        data-test="gp-review-open"
                        title="Open review findings and actions in the main workspace"
                        on:click=on_open.clone()
                    >
                        "Open review"
                    </button>
                </div>
                {move || send_target.get().map(|(host_id, review_id, project_id)| view! {
                    <crate::components::review_view::ReviewSendControl
                        host_id
                        review_id
                        project_id
                        compact=true
                    />
                })}
            </div>
        </Show>
    }
}

/// Ask the AI reviewer to read one committed range. Its suggestions land in
/// the project's single workspace review like any other feedback.
#[component]
fn CommittedAiReviewButton(selection: HistoricalSelection) -> impl IntoView {
    let state = expect_context::<AppState>();
    let target_state = state.clone();
    let target_project = selection.project_id.clone();
    let target_host = selection.host_id.clone();
    let target: Memo<Option<(String, ReviewId)>> = Memo::new(move |_| {
        target_state.review_summaries.with(|map| {
            map.get(&target_project)
                .and_then(|summaries| {
                    crate::components::review_view::pick_workspace_draft(summaries)
                })
                .map(|summary| (target_host.clone(), summary.id.clone()))
        })
    });
    let backend_state = state.clone();
    let backend_host = selection.host_id.clone();
    let settings_ready = Memo::new(move |_| {
        backend_state
            .host_settings_by_host
            .with(|map| map.contains_key(&backend_host))
    });
    let running_state = state.clone();
    let running = Memo::new(move |_| {
        let Some((_, rid)) = target.get() else {
            return false;
        };
        running_state.reviews.with(|map| {
            map.get(&rid).is_some_and(|review| {
                matches!(
                    review.ai_reviewer.status,
                    protocol::ReviewAiReviewerStatus::Running
                )
            })
        })
    });
    let pending_state = state.clone();
    let pending = Memo::new(move |_| {
        let Some((_, rid)) = target.get() else {
            return false;
        };
        pending_state
            .review_action_pending
            .with(|map| map.get(&rid).is_some_and(|gate| gate.start_ai))
    });
    let reason = move || -> &'static str {
        if target.get().is_none() {
            "No review is open for this project"
        } else if !settings_ready.get() {
            "Waiting for review settings"
        } else if pending.get() {
            "AI reviewer starting\u{2026}"
        } else if running.get() {
            "AI reviewer is already running"
        } else {
            ""
        }
    };
    let scope = protocol::ReviewAiScope::CommittedRange {
        root: selection.root.clone(),
        base_oid: selection.base_oid.clone(),
        tip_oid: selection.tip_oid.clone(),
    };
    let dialog_open = RwSignal::new(false);
    let click_state = state.clone();
    let on_click = move |plan: protocol::ReviewPlan| {
        if !reason().is_empty() {
            return;
        }
        let Some((host, rid)) = target.get_untracked() else {
            return;
        };
        let mut claimed = false;
        click_state.review_action_pending.update(|map| {
            let gate = map.entry(rid.clone()).or_default();
            if !gate.start_ai {
                gate.start_ai = true;
                claimed = true;
            }
        });
        if !claimed {
            return;
        }
        let payload = protocol::ReviewActionPayload::StartAiReview {
            author_agent_id: plan.author_agent_id.clone(),
            expected_plan: Some(Box::new(plan.clone())),
            mode: Some(plan.mode),
            backend_kind: None,
            cost_hint: None,
            instructions: None,
            scope: scope.clone(),
        };
        let failure_state = click_state.clone();
        spawn_local(async move {
            if let Err(error) = crate::components::review_view::send_review_action_inner(
                &host,
                rid.clone(),
                payload,
            )
            .await
            {
                log::error!("review.start_ai.send_err review={rid} error={error}");
                failure_state.review_action_pending.update(|map| {
                    if let Some(gate) = map.get_mut(&rid) {
                        gate.start_ai = false;
                        if gate.is_idle() {
                            map.remove(&rid);
                        }
                    }
                });
            }
        });
    };
    let start = Callback::new(on_click);
    view! {
        {move || dialog_open.get().then(|| target.get()).flatten().map(|(host_id, review_id)| view! {
            <crate::components::review_view::ReviewDialog host_id review_id on_start=start on_close=Callback::new(move |()| dialog_open.set(false)) />
        })}
        <button
            class="gp-review-open-btn gp-commit-ai-review"
            data-test="gp-commit-ai-review"
            disabled=move || !reason().is_empty()
            title=move || {
                let reason = reason();
                if reason.is_empty() {
                    "Ask the AI reviewer to read these committed changes"
                } else {
                    reason
                }
            }
            on:click=move |_| dialog_open.set(true)
        >
            "AI review"
        </button>
    }
}

#[component]
fn RecentCommits(
    list: StoredValue<HistoricalCommitList>,
    history_has_more: bool,
    signals: PanelSignals,
) -> impl IntoView {
    let (scope, root_label, history_len, row_commits) = list.with_value(|list| {
        (
            list.scope.clone(),
            list.scope.root.0.clone(),
            list.commits.len(),
            list.commits.clone(),
        )
    });
    let limit_scope = scope.clone();
    let visible_limit = Memo::new(move |_| {
        signals.history_visible_limits.with(|limits| {
            limits
                .get(&limit_scope)
                .copied()
                .unwrap_or(HISTORY_PAGE_SIZE)
                .min(history_len)
        })
    });
    let selection_scope = scope.clone();
    let selection: Memo<Option<HistoricalSelection>> = Memo::new(move |_| {
        signals
            .historical_selection
            .get()
            .filter(|selected| selection_scope.owns(selected))
    });
    let load_scope = StoredValue::new(scope);
    let historical_selection = signals.historical_selection;

    view! {
        <div
            class="gp-history"
            role="listbox"
            aria-label=format!("Recent commits for {root_label}")
            aria-multiselectable="true"
            data-test="gp-history"
        >
            {(history_len == 0).then(|| view! {
                <div class="gp-history-note" role="status">"No commits yet"</div>
            })}
            {row_commits.into_iter().enumerate().map(|(index, commit)| {
                let oid = commit.oid.clone();
                let oid_for_anchor = commit.oid.clone();
                let selected = Memo::new(move |_| {
                    selection.get().is_some_and(|selected| selected.selected_oids.contains(&oid))
                });
                let is_anchor = Memo::new(move |_| {
                    selection.get().is_some_and(|selected| {
                        selected.selected_oids.last() == Some(&oid_for_anchor)
                    })
                });
                let aria_label = commit_aria_label(&commit);
                let age = commit_age(commit.authored_at_seconds);
                let age_title = format!("{} · {}", commit.author, short_oid(&commit.oid));
                view! {
                    <button
                        style=move || if index < visible_limit.get() { "" } else { "display: none;" }
                        tabindex=move || if index < visible_limit.get() { "0" } else { "-1" }
                        class=move || {
                            if selected.get() { "gp-commit-row selected" } else { "gp-commit-row" }
                        }
                        role="option"
                        aria-selected=move || selected.get().to_string()
                        aria-label=aria_label
                        data-test="gp-commit-row"
                        on:click=move |event| {
                            list.with_value(|list| {
                                select_commit_range(
                                    historical_selection,
                                    list.source(),
                                    index,
                                    event.shift_key(),
                                );
                            });
                        }
                        on:keydown=move |event| {
                            match event.key().as_str() {
                                "Enter" | " " => {
                                    event.prevent_default();
                                    list.with_value(|list| {
                                        select_commit_range(
                                            historical_selection,
                                            list.source(),
                                            index,
                                            event.shift_key(),
                                        );
                                    });
                                }
                                "Escape" => {
                                    event.prevent_default();
                                    historical_selection.set(None);
                                }
                                "ArrowUp" | "ArrowDown" => {
                                    event.prevent_default();
                                    let offset = if event.key() == "ArrowUp" { -1 } else { 1 };
                                    focus_history_option(&event, offset);
                                    if event.shift_key() {
                                        list.with_value(|list| {
                                            let target = if offset < 0 {
                                                index.saturating_sub(1)
                                            } else {
                                                (index + 1).min(list.commits.len().saturating_sub(1))
                                            };
                                            select_commit_range(
                                                historical_selection,
                                                list.source(),
                                                target,
                                                true,
                                            );
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    >
                        <span class="gp-commit-subject">{commit.subject.clone()}</span>
                        {commit.is_merge.then(|| view! {
                            <span class="gp-merge-badge">"merge"</span>
                        })}
                        <span class="gp-commit-age" title=age_title>{age}</span>
                    </button>
                    <Show when=move || is_anchor.get()>
                        <CommitDetail selection=selection list=list />
                    </Show>
                }
            }).collect::<Vec<_>>()}
            <Show when=move || visible_limit.get() < history_len>
                <button
                    class="gp-history-older"
                    on:click=move |_| signals.history_visible_limits.update(|limits| {
                        let limit = limits
                            .entry(load_scope.get_value())
                            .or_insert(HISTORY_PAGE_SIZE);
                        *limit = (*limit + HISTORY_PAGE_SIZE).min(history_len);
                    })
                >
                    "Older\u{2026}"
                </button>
            </Show>
            <Show when=move || { history_has_more && visible_limit.get() >= history_len }>
                <div class="gp-history-note">"Older history is not loaded"</div>
            </Show>
        </div>
    }
}

/// The accordion body under the selected commit (or the oldest commit of a
/// selected range): identity line, review affordance, and the range's
/// changed files. Rendered adjacent to the row that produced it so the cause
/// and its effect never drift apart.
#[component]
fn CommitDetail(
    selection: Memo<Option<HistoricalSelection>>,
    list: StoredValue<HistoricalCommitList>,
) -> impl IntoView {
    // Badges for the range's files count only feedback anchored to this exact
    // range; the same path's working-tree comments stay on the working tree.
    let counts_state = expect_context::<AppState>();
    let file_counts: Memo<HashMap<String, u32>> = Memo::new(move |_| {
        let Some(selected) = selection.get() else {
            return HashMap::new();
        };
        let target = protocol::ReviewTarget::CommittedDiff {
            base_oid: selected.base_oid.clone(),
            tip_oid: selected.tip_oid.clone(),
        };
        let summary = counts_state.review_summaries.with(|map| {
            map.get(&selected.project_id).and_then(|summaries| {
                crate::components::review_view::pick_workspace_draft(summaries)
                    .map(|s| (s.id.clone(), s.file_comment_counts.clone()))
            })
        });
        let Some((rid, file_comment_counts)) = summary else {
            return HashMap::new();
        };
        let from_summary: HashMap<String, u32> = file_comment_counts
            .iter()
            .filter(|f| f.root == selected.root && f.target == target)
            .map(|f| (f.relative_path.clone(), f.total_count()))
            .collect();
        if !from_summary.is_empty() {
            return from_summary;
        }
        counts_state.reviews.with(|map| {
            map.get(&rid)
                .map(|review| {
                    per_file_comment_counts(review, &selected.root, |candidate| {
                        *candidate == target
                    })
                })
                .unwrap_or_default()
        })
    });
    view! {
        <div class="gp-commit-detail" data-test="gp-commit-detail">
            {move || selection.get().map(|selected| {
                let single = selected.commit_count == 1;
                let sha = if single {
                    short_oid(&selected.tip_oid)
                } else {
                    format!("{}\u{2026}{}", short_oid(&selected.base_oid), short_oid(&selected.tip_oid))
                };
                let author = single.then(|| list.with_value(|list| {
                    list.commits
                        .iter()
                        .find(|commit| commit.oid == selected.tip_oid)
                        .map(|commit| commit.author.clone())
                })).flatten();
                let count = format!(
                    "{} commit{}",
                    selected.commit_count,
                    if single { "" } else { "s" },
                );
                view! {
                    <div class="gp-commit-meta" data-test="gp-commit-meta">
                        <span class="gp-commit-sha" title=selected.tip_oid.clone()>{sha}</span>
                        {author.map(|author| view! {
                            <span class="gp-commit-author">{author}</span>
                        })}
                        <span class="gp-commit-count">{count}</span>
                        <CommittedAiReviewButton selection=selected />
                    </div>
                }
            })}
            <HistoricalChangedFiles
                selection=selection
                commits=list.with_value(|list| list.commits.clone())
                file_counts=file_counts
            />
        </div>
    }
}

fn select_commit_range(
    selection: RwSignal<Option<HistoricalSelection>>,
    source: HistoricalCommitSource<'_>,
    clicked_index: usize,
    extend: bool,
) {
    if source.commits.get(clicked_index).is_none() {
        return;
    }
    let anchor_index = if extend {
        selection
            .get_untracked()
            .filter(|selected| {
                selected.host_id == source.host_id
                    && selected.project_id == *source.project_id
                    && selected.root == *source.root
            })
            .and_then(|selected| {
                source
                    .commits
                    .iter()
                    .position(|commit| commit.oid == selected.anchor_oid)
            })
            .unwrap_or(clicked_index)
    } else {
        clicked_index
    };
    let start_index = anchor_index.min(clicked_index);
    let end_index = anchor_index.max(clicked_index);
    let selected_oids = source.commits[start_index..=end_index]
        .iter()
        .map(|commit| commit.oid.clone())
        .collect::<Vec<_>>();
    let newest = &source.commits[start_index];
    let oldest = &source.commits[end_index];
    let Some(base_oid) = oldest
        .first_parent_oid
        .clone()
        .or_else(|| source.empty_tree_oid.map(str::to_owned))
    else {
        return;
    };
    let selected = HistoricalSelection {
        host_id: source.host_id.to_owned(),
        project_id: source.project_id.clone(),
        root: source.root.clone(),
        base_oid,
        tip_oid: newest.oid.clone(),
        commit_count: selected_oids.len() as u32,
        anchor_oid: source.commits[anchor_index].oid.clone(),
        selected_oids,
    };
    selection.set(Some(selected.clone()));
    request_historical_diff(selected, String::new(), false);
}

fn focus_history_option(event: &web_sys::KeyboardEvent, offset: i32) {
    let Some(target) = event
        .current_target()
        .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
    else {
        return;
    };
    let Some(list) = target.parent_element() else {
        return;
    };
    let Ok(options) = list.query_selector_all("[role=option]:not([tabindex='-1'])") else {
        return;
    };
    let current = (0..options.length()).find(|index| {
        options
            .item(*index)
            .is_some_and(|node| node.is_same_node(Some(&target)))
    });
    let Some(current) = current else {
        return;
    };
    let next = (current as i32 + offset).clamp(0, options.length().saturating_sub(1) as i32);
    if let Some(node) = options.item(next as u32)
        && let Ok(element) = node.dyn_into::<web_sys::HtmlElement>()
    {
        let _ = element.focus();
    }
}

pub(crate) fn short_oid(oid: &str) -> String {
    oid.chars().take(8).collect()
}

fn commit_age(authored_at_seconds: i64) -> String {
    if authored_at_seconds <= 0 {
        return "time unknown".to_owned();
    }
    let elapsed = ((js_sys::Date::now() / 1000.0) as i64 - authored_at_seconds).max(0);
    if elapsed < 60 {
        "now".to_owned()
    } else if elapsed < 3_600 {
        format!("{}m", elapsed / 60)
    } else if elapsed < 86_400 {
        format!("{}h", elapsed / 3_600)
    } else {
        format!("{}d", elapsed / 86_400)
    }
}

fn commit_aria_label(commit: &ProjectGitCommitSummary) -> String {
    format!(
        "{} {}, by {}, {}{}",
        short_oid(&commit.oid),
        commit.subject,
        commit.author,
        commit_age(commit.authored_at_seconds),
        if commit.is_merge {
            ", merge commit"
        } else {
            ""
        },
    )
}

#[component]
fn GitRootSection(
    scope: HistoryScope,
    status: Memo<ProjectRootGitStatus>,
    multi_root: Memo<bool>,
    signals: PanelSignals,
    visible: Signal<bool>,
    viewport: FileListViewport,
) -> impl IntoView {
    let files_where = move |keep: fn(&ProjectGitFileStatus) -> bool| {
        Memo::new(move |_| {
            status.with(|root| {
                root.files
                    .iter()
                    .filter(|file| keep(file))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    };
    let conflicts = files_where(is_conflicted);
    let staged = files_where(|f| f.staged.is_some() && !is_conflicted(f));
    let unstaged = files_where(|f| f.unstaged.is_some() && !is_conflicted(f) && !f.untracked);
    let untracked = files_where(|f| f.untracked);
    let history_list_scope = scope.clone();
    let history = Memo::new(move |_| {
        status.with(|root| {
            let list = HistoricalCommitList {
                scope: history_list_scope.clone(),
                empty_tree_oid: root.empty_tree_oid.clone(),
                commits: root.recent_commits.clone(),
            };
            (list, root.history_has_more)
        })
    });
    let root_handle = StoredValue::new(scope.root.clone());
    let conflicts_expanded = RwSignal::new(true);
    let staged_expanded = RwSignal::new(true);
    let unstaged_expanded = RwSignal::new(true);
    let untracked_expanded = RwSignal::new(true);

    let has_conflicts = move || !conflicts.with(Vec::is_empty);
    let has_staged = move || !staged.with(Vec::is_empty);
    let has_unstaged = move || !unstaged.with(Vec::is_empty);
    let has_untracked = move || !untracked.with(Vec::is_empty);
    let clean = Memo::new(move |_| status.with(|root| root.clean));

    let root_label = root_display_name(&scope.root);
    let root_title = scope.root.0.clone();
    let branch_label = Memo::new(move |_| {
        status.with(|root| root.branch.clone().unwrap_or_else(|| "--".to_owned()))
    });

    let ahead_behind = Memo::new(move |_| {
        status.with(|root| {
            if root.ahead == 0 && root.behind == 0 {
                return None;
            }
            let mut parts = Vec::new();
            let mut spelled = Vec::new();
            if root.ahead > 0 {
                parts.push(format!("\u{2191}{}", root.ahead));
                spelled.push(format!("{} ahead", root.ahead));
            }
            if root.behind > 0 {
                parts.push(format!("\u{2193}{}", root.behind));
                spelled.push(format!("{} behind", root.behind));
            }
            Some((parts.join(" "), spelled.join(", ")))
        })
    });
    // The row reserves more width for its labels when it carries counts, and
    // that has to be stated here: inferring it in the stylesheet would rest the
    // root name's floor on a selector the webview might not support.
    let toggle_class = move || {
        if ahead_behind.with(Option::is_some) {
            "gp-root-toggle gp-root-toggle-counted"
        } else {
            "gp-root-toggle"
        }
    };

    // A lone root is always open. With several, dirty roots open and clean
    // ones collapse to their header line, so a project with many clean
    // roots stays one line per root. An explicit toggle wins over the
    // default and survives status refreshes.
    let expansion_scope = scope.clone();
    let expanded = Memo::new(move |_| {
        signals
            .root_expansion
            .with(|map| map.get(&expansion_scope).copied())
            .unwrap_or_else(|| !multi_root.get() || !clean.get())
    });
    let history_scope = scope.clone();
    let history_on = Memo::new(move |_| {
        signals
            .history_roots
            .with(|roots| roots.contains(&history_scope))
    });
    let toggle_scope = scope.clone();
    let on_toggle = move |_| {
        let next = !expanded.get_untracked();
        signals.root_expansion.update(|map| {
            map.insert(toggle_scope.clone(), next);
        });
    };
    let history_toggle_scope = scope.clone();
    let on_toggle_history = move |_| {
        let turning_on = !history_on.get_untracked();
        signals.history_roots.update(|roots| {
            if turning_on {
                roots.insert(history_toggle_scope.clone());
            } else {
                roots.remove(&history_toggle_scope);
            }
        });
        if turning_on {
            signals.root_expansion.update(|map| {
                map.insert(history_toggle_scope.clone(), true);
            });
        } else if signals
            .historical_selection
            .get_untracked()
            .is_some_and(|selected| history_toggle_scope.owns(&selected))
        {
            signals.historical_selection.set(None);
        }
    };

    let state = expect_context::<AppState>();
    let forms = state.git_commit_forms;
    let project = StoredValue::new(ActiveProjectRef {
        host_id: scope.host_id.clone(),
        project_id: scope.project_id.clone(),
    });
    let commit_open = Memo::new(move |_| {
        forms.with(|forms| {
            forms
                .get(&project.get_value())
                .is_some_and(|form| form.open.contains(&root_handle.get_value()))
        })
    });
    let toggle_commit = Callback::new(move |()| {
        forms.update(|forms| {
            let form = forms.entry(project.get_value()).or_default();
            let root = root_handle.get_value();
            if !form.open.remove(&root) {
                form.open.insert(root);
            }
        });
    });
    let commit_message = Memo::new(move |_| {
        forms.with(|forms| {
            forms
                .get(&project.get_value())
                .and_then(|form| form.messages.get(&root_handle.get_value()))
                .cloned()
                .unwrap_or_default()
        })
    });
    let pending = Memo::new(move |_| {
        forms.with(|forms| {
            forms
                .get(&project.get_value())
                .is_some_and(|form| form.pending.is_some())
        })
    });

    // Per-file review-comment badges for this root, sourced from the project's
    // single workspace draft review. Prefers the server-computed per-file
    // counts on the workspace `ReviewSummary` (available without a full review
    // subscribe), narrowed to this root via `ReviewFileCommentCount.root`;
    // falls back to computing from the loaded `Review` (also root-filtered)
    // when the summary carries no per-file counts yet.
    let counts_state = state.clone();
    let counts_root = scope.root.clone();
    let file_counts: Memo<HashMap<String, u32>> = Memo::new(move |_| {
        let Some(ap) = counts_state.active_project.get() else {
            return HashMap::new();
        };
        let summary = counts_state.review_summaries.with(|map| {
            map.get(&ap.project_id).and_then(|summaries| {
                crate::components::review_view::pick_workspace_draft(summaries)
                    .map(|s| (s.id.clone(), s.file_comment_counts.clone()))
            })
        });
        let Some((rid, file_comment_counts)) = summary else {
            return HashMap::new();
        };
        let this_root: Vec<_> = file_comment_counts
            .iter()
            .filter(|f| {
                f.root == counts_root
                    && !matches!(f.target, protocol::ReviewTarget::CommittedDiff { .. })
            })
            .collect();
        if !this_root.is_empty() {
            return this_root
                .iter()
                .map(|f| (f.relative_path.clone(), f.total_count()))
                .collect();
        }
        counts_state.reviews.with(|m| {
            m.get(&rid)
                .map(|r| {
                    per_file_comment_counts(r, &counts_root, |target| {
                        !matches!(target, protocol::ReviewTarget::CommittedDiff { .. })
                    })
                })
                .unwrap_or_default()
        })
    });

    let state_label = Memo::new(move |_| {
        let changed_count = status.with(|root| root.files.len());
        let conflicts_count = conflicts.with(Vec::len);
        if clean.get() {
            (
                "gp-root-state clean",
                "\u{2713}".to_owned(),
                "Working tree clean".to_owned(),
            )
        } else if conflicts_count != 0 {
            (
                "gp-root-state conflicts",
                format!(
                    "{conflicts_count} conflict{}",
                    if conflicts_count == 1 { "" } else { "s" }
                ),
                format!("{changed_count} changed files, {conflicts_count} unmerged"),
            )
        } else {
            (
                "gp-root-state",
                changed_count.to_string(),
                format!(
                    "{changed_count} changed file{}",
                    if changed_count == 1 { "" } else { "s" }
                ),
            )
        }
    });

    view! {
        <section class="gp-root" data-test="gp-root" data-root=root_title.clone()>
            <div class="gp-root-header" title=root_title.clone()>
                <button
                    class=toggle_class
                    data-test="gp-root-toggle"
                    aria-expanded=move || expanded.get().to_string()
                    on:click=on_toggle
                >
                    <span class="fe-chevron">
                        {move || if expanded.get() { "\u{25be}" } else { "\u{25b8}" }}
                    </span>
                    <span class="gp-root-name" title=root_title.clone()>{root_label}</span>
                    <span class="gp-root-branch" title=move || branch_label.get()>
                        {move || branch_label.get()}
                    </span>
                    {move || ahead_behind.get().map(|(ab, ab_title)| view! {
                        <span class="gp-root-ahead-behind" title=ab_title>{ab}</span>
                    })}
                </button>
                <div class="gp-root-meta">
                    <span
                        class=move || state_label.with(|label| label.0)
                        data-test="gp-root-state"
                        title=move || state_label.with(|label| label.2.clone())
                    >
                        {move || state_label.with(|label| label.1.clone())}
                    </span>
                    <button
                        class="gp-root-history-toggle"
                        data-test="gp-root-history-toggle"
                        aria-pressed=move || history_on.get().to_string()
                        aria-label="View Git history"
                        title=move || if history_on.get() { "Back to the working tree" } else { "View Git history" }
                        on:click=on_toggle_history
                    >
                        <span>"History"</span>
                        <svg width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                            <path d=move || if history_on.get() { "m4 10 4-4 4 4" } else { "m4 6 4 4 4-4" } />
                        </svg>
                    </button>
                </div>
            </div>
            <Show when=move || expanded.get()>
                <Show
                    when=move || history_on.get()
                    fallback=move || view! {
                            <Show when=move || clean.get()>
                                <div class="gp-clean">"\u{2713} Working tree clean"</div>
                            </Show>
                            <Show when=has_conflicts>
                                <GitFileSection
                                    title="Conflicts"
                                    files=conflicts
                                    expanded=conflicts_expanded
                                    scope=ProjectDiffScope::Unstaged
                                    root_path=root_handle.get_value()
                                    show_stage_btn=true
                                    show_unstage_btn=false
                                    show_discard_btn=false
                                    file_counts=file_counts
                                    visible=visible
                                    viewport=viewport
                                />
                            </Show>
                            <Show when=has_staged>
                                <GitFileSection
                                    title="Staged"
                                    files=staged
                                    expanded=staged_expanded
                                    scope=ProjectDiffScope::Staged
                                    root_path=root_handle.get_value()
                                    show_stage_btn=false
                                    show_unstage_btn=true
                                    show_discard_btn=false
                                    file_counts=file_counts
                                    visible=visible
                                    viewport=viewport
                                    commit_toggle=(commit_open, toggle_commit)
                                />
                                <Show when=move || commit_open.get()>
                                    <div class="gp-commit-area" data-test="gp-commit-area">
                                        <textarea
                                            class="gp-commit-input"
                                            placeholder="Commit message"
                                            rows="3"
                                            prop:value=move || commit_message.get()
                                            on:input=move |ev| {
                                                forms.update(|forms| {
                                                    forms.entry(project.get_value()).or_default()
                                                        .messages.insert(root_handle.get_value(), event_target_value(&ev));
                                                });
                                            }
                                        />
                                        <button
                                            class="gp-commit-btn"
                                            disabled=move || pending.get() || commit_message.get().trim().is_empty()
                                            on:click=move |_| send_commit(project.get_value(), root_handle.get_value())
                                        >
                                            "Commit"
                                        </button>
                                    </div>
                                </Show>
                            </Show>
                            <Show when=has_unstaged>
                                <GitFileSection
                                    title="Changes"
                                    files=unstaged
                                    expanded=unstaged_expanded
                                    scope=ProjectDiffScope::Unstaged
                                    root_path=root_handle.get_value()
                                    show_stage_btn=true
                                    show_unstage_btn=false
                                    show_discard_btn=true
                                    file_counts=file_counts
                                    visible=visible
                                    viewport=viewport
                                />
                            </Show>
                            <Show when=has_untracked>
                                <GitFileSection
                                    title="Untracked"
                                    files=untracked
                                    expanded=untracked_expanded
                                    scope=ProjectDiffScope::Unstaged
                                    root_path=root_handle.get_value()
                                    show_stage_btn=true
                                    show_unstage_btn=false
                                    show_discard_btn=true
                                    file_counts=file_counts
                                    visible=visible
                                    viewport=viewport
                                />
                            </Show>
                    }
                >
                    {move || {
                        let (list, history_has_more) = history.get();
                        view! {
                            <RecentCommits
                                list=StoredValue::new(list)
                                history_has_more=history_has_more
                                signals=signals
                            />
                        }
                    }}
                </Show>
            </Show>
        </section>
    }
}

fn is_conflicted(file: &ProjectGitFileStatus) -> bool {
    file.staged == Some(ProjectGitChangeKind::Unmerged)
        || file.unstaged == Some(ProjectGitChangeKind::Unmerged)
}

#[component]
fn HistoricalChangedFiles(
    selection: Memo<Option<HistoricalSelection>>,
    commits: Vec<ProjectGitCommitSummary>,
    file_counts: Memo<HashMap<String, u32>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let diff_state = state.clone();
    let diff = Signal::derive(move || {
        let selected = selection.get()?;
        let key = DiffKey::with_revision(
            selected.host_id.clone(),
            selected.project_id.clone(),
            selected.root.clone(),
            ProjectDiffScope::Uncommitted,
            selected.revision(),
            "",
        );
        diff_state
            .diff_contents
            .with(|diffs| diffs.get(&key).cloned())
    });
    let error_state = state.clone();
    let diff_error = Signal::derive(move || {
        let selected = selection.get()?;
        let key = DiffKey::with_revision(
            selected.host_id.clone(),
            selected.project_id.clone(),
            selected.root.clone(),
            ProjectDiffScope::Uncommitted,
            selected.revision(),
            "",
        );
        error_state
            .diff_request_errors
            .with(|errors| errors.get(&key).cloned())
    });
    let available = Memo::new(move |_| {
        selection.get().is_some_and(|selected| {
            selected
                .selected_oids
                .iter()
                .all(|oid| commits.iter().any(|commit| &commit.oid == oid))
        })
    });

    view! {
        <div class="gp-historical-files" data-test="gp-historical-files">
            {move || {
                let Some(selected) = selection.get() else {
                    return view! { <div></div> }.into_any();
                };
                if !available.get() {
                    return view! {
                        <div class="gp-range-state error" role="status">
                            "This committed range is no longer in the current first-parent history. The pinned range was not retargeted."
                        </div>
                    }.into_any();
                }
                if let Some(message) = diff_error.get() {
                    let retry_selection = selected.clone();
                    return view! {
                        <div class="gp-range-state error" role="alert" data-test="gp-historical-diff-error">
                            <span>{format!("Could not load this committed range: {message}")}</span>
                            <button on:click=move |_| {
                                request_historical_diff(retry_selection.clone(), String::new(), false);
                            }>
                                "Retry"
                            </button>
                        </div>
                    }.into_any();
                }
                match diff.get() {
                    Some(diff) if diff.pending => view! {
                        <div class="gp-range-state" role="status">"Loading committed changes…"</div>
                    }.into_any(),
                    Some(diff) if diff.files.is_empty() => view! {
                        <div class="gp-section historical">
                            <div class="gp-section-header-row">
                                <div class="gp-section-header static">
                                    <span class="gp-section-title">"Changed files"</span>
                                    <span class="gp-section-count">"0"</span>
                                </div>
                            </div>
                            <div class="gp-range-state" role="status">"No net file changes in this range"</div>
                        </div>
                    }.into_any(),
                    Some(diff) => {
                        let count = diff.files.len();
                        view! {
                            <div class="gp-section historical">
                                <div class="gp-section-header-row">
                                    <div class="gp-section-header static">
                                        <span class="gp-section-title">"Changed files"</span>
                                        <span class="gp-section-count">{count}</span>
                                    </div>
                                </div>
                                <div class="gp-section-files">
                                    {diff.files.into_iter().map(|file| {
                                        let path = file.relative_path.clone();
                                        let display_path = visible_file_path(&path);
                                        let (dir, name) = match display_path.rsplit_once('/') {
                                            Some((directory, name)) => {
                                                (Some(directory.to_owned()), name.to_owned())
                                            }
                                            None => (None, display_path.clone()),
                                        };
                                        let kind = file
                                            .change_kind
                                            .unwrap_or_else(|| historical_change_kind(&file));
                                        let icon = change_kind_icon(Some(kind));
                                        let icon_class = change_kind_class(Some(kind));
                                        let selected_for_click = selected.clone();
                                        let title = format!("Open committed diff for {display_path}");
                                        let path_for_badge = path.clone();
                                        view! {
                                            <div class="gp-file-row readonly">
                                                <button
                                                    class="gp-file-btn"
                                                    title=title
                                                    aria-keyshortcuts="Enter"
                                                    on:click=move |_| {
                                                        request_historical_diff(
                                                            selected_for_click.clone(),
                                                            path.clone(),
                                                            true,
                                                        );
                                                    }
                                                >
                                                    <span class=icon_class>{icon}</span>
                                                    <span class="gp-file-path">
                                                        <span class="gp-file-name">{name}</span>
                                                        {dir.map(|directory| view! {
                                                            <span class="gp-file-dir">{directory}</span>
                                                        })}
                                                    </span>
                                                    {move || {
                                                        let n = file_counts
                                                            .get()
                                                            .get(&path_for_badge)
                                                            .copied()
                                                            .unwrap_or(0);
                                                        (n > 0).then(|| view! {
                                                            <span
                                                                class="gp-file-comment-count"
                                                                data-test="gp-file-comment-count"
                                                                title="Review comments"
                                                            >
                                                                {format!("({n})")}
                                                            </span>
                                                        })
                                                    }}
                                                </button>
                                            </div>
                                        }
                                    }).collect::<Vec<_>>()}
                                </div>
                            </div>
                        }.into_any()
                    }
                    None => view! {
                        <div class="gp-range-state" role="status">"Loading committed changes…"</div>
                    }.into_any(),
                }
            }}
        </div>
    }
}

fn historical_change_kind(file: &protocol::ProjectGitDiffFile) -> ProjectGitChangeKind {
    let mut added = false;
    let mut removed = false;
    for line in file.hunks.iter().flat_map(|hunk| hunk.lines.iter()) {
        match line.kind {
            protocol::ProjectGitDiffLineKind::Added => added = true,
            protocol::ProjectGitDiffLineKind::Removed => removed = true,
            protocol::ProjectGitDiffLineKind::Context => {}
        }
    }
    match (added, removed) {
        (true, false) => ProjectGitChangeKind::Added,
        (false, true) => ProjectGitChangeKind::Deleted,
        _ => ProjectGitChangeKind::Modified,
    }
}

fn request_historical_diff(selection: HistoricalSelection, path: String, open: bool) {
    let state = expect_context::<AppState>();
    let key = DiffKey::with_revision(
        selection.host_id.clone(),
        selection.project_id.clone(),
        selection.root.clone(),
        ProjectDiffScope::Uncommitted,
        selection.revision(),
        path,
    );
    if open {
        let label = diff_label(&key.root, &key.path, &key.revision);
        state.open_tab(
            crate::state::TabContent::Diff {
                host_id: key.host_id.clone(),
                project_id: key.project_id.clone(),
                root: key.root.clone(),
                scope: key.scope,
                revision: key.revision.clone(),
                path: key.path.clone(),
            },
            label,
            true,
        );
    }
    request_diff(&state, key);
}

pub(crate) fn diff_label(
    root: &ProjectRootPath,
    path: &str,
    revision: &ProjectDiffRevision,
) -> String {
    let kind = if matches!(revision, ProjectDiffRevision::CommittedRange { .. }) {
        "Committed "
    } else {
        ""
    };
    let root = root_display_name(root);
    let path = visible_file_path(path);
    let mut label = if path.ends_with('/') {
        format!("Diff: {kind}{path} · {root}")
    } else {
        let name = path.rsplit('/').next().unwrap_or(&path);
        format!("Diff: {kind}{root}/{name}")
    };
    if let ProjectDiffRevision::CommittedRange { base_oid, tip_oid } = revision {
        label.push_str(&format!(
            " · {}…{}",
            short_oid(base_oid),
            short_oid(tip_oid)
        ));
    }
    label
}

#[component]
fn GitFileSection(
    title: &'static str,
    files: Memo<Vec<ProjectGitFileStatus>>,
    expanded: RwSignal<bool>,
    scope: ProjectDiffScope,
    root_path: ProjectRootPath,
    show_stage_btn: bool,
    show_unstage_btn: bool,
    show_discard_btn: bool,
    file_counts: Memo<HashMap<String, u32>>,
    visible: Signal<bool>,
    viewport: FileListViewport,
    /// When present, the header offers a "Commit…" action that toggles the
    /// signal; the owner renders the commit form wherever it belongs.
    #[prop(optional)]
    commit_toggle: Option<(Memo<bool>, Callback<()>)>,
) -> impl IntoView {
    let toggle = move |_| expanded.update(|v| *v = !*v);

    let root_path = StoredValue::new(root_path);
    // Bulk actions act on the files the latest status lists.
    let paths = move || {
        files.with_untracked(|files| {
            files
                .iter()
                .map(|f| f.relative_path.clone())
                .collect::<Vec<_>>()
        })
    };

    // Only rows near the scroller are constructed; padding stands in for the
    // rest so the list keeps its full height and every row its position.
    let total = Memo::new(move |_| files.with(Vec::len));
    let shown = move || visible.get() && expanded.get();
    let window = RwSignal::new((0, total.get_untracked().min(FILE_ROWS_BEFORE_MEASUREMENT)));
    // A refresh can shorten the list before its window is re-derived.
    let rows = move || {
        let (start, end) = window.get();
        let total = total.get();
        (start.min(total), end.min(total))
    };
    let row_px = RwSignal::new(FILE_ROW_PX_ESTIMATE);
    let list_ref = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        viewport.geometry.track();
        let total = total.get();
        if !shown() {
            return;
        }
        let (Some(list), Some(scroller)) = (list_ref.get(), viewport.scroller.get_untracked())
        else {
            return;
        };
        let mut pitch = row_px.get_untracked();
        if let Some(row) = list.first_element_child() {
            let measured = row.get_bounding_client_rect().height();
            if measured > 0.0 && measured != pitch {
                pitch = measured;
                row_px.set(measured);
            }
        }
        let view_top = scroller.get_bounding_client_rect().top() + f64::from(scroller.client_top())
            - list.get_bounding_client_rect().top();
        let next = file_row_window(total, pitch, view_top, f64::from(scroller.client_height()));
        if window.get_untracked() != next {
            window.set(next);
        }
    });

    view! {
        <div class="gp-section">
            <div class="gp-section-header-row">
                <button class="gp-section-header" on:click=toggle>
                    <span class="fe-chevron">{move || if expanded.get() { "\u{25be}" } else { "\u{25b8}" }}</span>
                    <span class="gp-section-title">{title}</span>
                    <span class="gp-section-count">{move || total.get()}</span>
                </button>
                <div class="gp-section-actions">
                    {commit_toggle.map(|(open, toggle)| view! {
                        <button
                            class="gp-section-action gp-commit-toggle"
                            data-test="gp-commit-toggle"
                            aria-expanded=move || open.get().to_string()
                            title="Write a commit message for the staged files"
                            on:click=move |_| toggle.run(())
                        >
                            "Commit\u{2026}"
                        </button>
                    })}
                    {show_stage_btn.then(|| view! {
                        <button
                            class="gp-section-action"
                            title="Stage all"
                            on:click=move |_| {
                                for path in paths() {
                                    stage_file(root_path.get_value(), path);
                                }
                            }
                        >
                            "++"
                        </button>
                    })}
                    {show_unstage_btn.then(|| view! {
                        <button
                            class="gp-section-action"
                            title="Unstage all"
                            on:click=move |_| unstage_files(root_path.get_value(), paths())
                        >
                            "\u{2212}\u{2212}"
                        </button>
                    })}
                </div>
            </div>
            // Keep panel controls and drafts alive, not thousands of hidden rows.
            <Show when=shown>
                <div
                    class="gp-section-files"
                    node_ref=list_ref
                    style:padding-top=move || {
                        format!("{}px", rows().0 as f64 * row_px.get())
                    }
                    style:padding-bottom=move || {
                        format!("{}px", (total.get() - rows().1) as f64 * row_px.get())
                    }
                >
                    // A row shows its file's whole status, so a changed status
                    // rebuilds that row and leaves the others in place.
                    <For
                        each=move || {
                            let (start, end) = rows();
                            files.with(|files| files[start..end].to_vec())
                        }
                        key=|file| {
                            (
                                file.relative_path.clone(),
                                file.staged.as_ref().map(std::mem::discriminant),
                                file.unstaged.as_ref().map(std::mem::discriminant),
                                file.untracked,
                            )
                        }
                        children=move |file| view! {
                            <GitFileRow
                                file=file
                                scope=scope
                                root_path=root_path.get_value()
                                show_stage_btn=show_stage_btn
                                show_unstage_btn=show_unstage_btn
                                show_discard_btn=show_discard_btn
                                file_counts=file_counts
                            />
                        }
                    />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn GitFileRow(
    file: ProjectGitFileStatus,
    scope: ProjectDiffScope,
    root_path: ProjectRootPath,
    show_stage_btn: bool,
    show_unstage_btn: bool,
    show_discard_btn: bool,
    file_counts: Memo<HashMap<String, u32>>,
) -> impl IntoView {
    let path = file.relative_path.clone();
    let change_kind = match scope {
        ProjectDiffScope::Staged => file.staged,
        ProjectDiffScope::Unstaged => file.unstaged,
        // Git panel only opens diffs in Staged/Unstaged scopes;
        // Uncommitted is reserved for review snapshots.
        ProjectDiffScope::Uncommitted => file.unstaged.or(file.staged),
    };
    let is_untracked = file.untracked && scope == ProjectDiffScope::Unstaged;
    let icon = if is_untracked {
        "?"
    } else {
        change_kind_icon(change_kind)
    };
    let icon_class = if is_untracked {
        "gp-status-icon untracked"
    } else {
        change_kind_class(change_kind)
    };

    // Filename leads the row; the parent directory renders
    // dimmed after it so long paths truncate from the
    // directory, never the filename.
    let display_path = visible_file_path(&path);
    let (dir, name) = match display_path.trim_end_matches('/').rsplit_once('/') {
        Some((d, _)) => (Some(d.to_owned()), display_path[d.len() + 1..].to_owned()),
        None => (None, display_path.clone()),
    };

    let root_for_click = root_path.clone();
    let path_for_click = path.clone();
    let path_for_badge = path.clone();
    let root_for_stage = root_path.clone();
    let path_for_stage = path.clone();
    let root_for_unstage = root_path.clone();
    let path_for_unstage = path.clone();
    let root_for_discard = root_path.clone();
    let path_for_discard = path.clone();
    view! {
        <div class="gp-file-row">
            <button
                class="gp-file-btn"
                title=display_path.clone()
                aria-keyshortcuts="Enter"
                on:click=move |_| {
                    view_diff(root_for_click.clone(), scope, path_for_click.clone());
                }
            >
                <span class=icon_class>{icon}</span>
                <span class="gp-file-path">
                    <span class="gp-file-name">{name}</span>
                    {dir.map(|d| view! {
                        <span class="gp-file-dir">{d}</span>
                    })}
                </span>
                {move || {
                    let n = file_counts
                        .get()
                        .get(&path_for_badge)
                        .copied()
                        .unwrap_or(0);
                    (n > 0).then(|| view! {
                        <span
                            class="gp-file-comment-count"
                            data-test="gp-file-comment-count"
                            title="Review comments"
                        >
                            {format!("({n})")}
                        </span>
                    })
                }}
            </button>
            <div class="gp-file-actions">
                {show_discard_btn.then(|| {
                    let root = root_for_discard.clone();
                    let path = path_for_discard.clone();
                    view! {
                        <button
                            class="gp-discard-btn"
                            title="Discard changes"
                            aria-label=format!("Discard changes to {display_path}")
                            on:click=move |_| {
                                discard_file(root.clone(), path.clone(), is_untracked);
                            }
                        >
                            "\u{2715}"
                        </button>
                    }
                })}
                {show_stage_btn.then(|| {
                    let root = root_for_stage.clone();
                    let path = path_for_stage.clone();
                    view! {
                        <button
                            class="gp-stage-btn"
                            title="Stage file"
                            aria-label=format!("Stage {display_path}")
                            on:click=move |_| {
                                stage_file(root.clone(), path.clone());
                            }
                        >
                            "+"
                        </button>
                    }
                })}
                {show_unstage_btn.then(|| {
                    let root = root_for_unstage.clone();
                    let path = path_for_unstage.clone();
                    view! {
                        <button
                            class="gp-unstage-btn"
                            title="Unstage file"
                            aria-label=format!("Unstage {display_path}")
                            on:click=move |_| {
                                unstage_files(root.clone(), vec![path.clone()]);
                            }
                        >
                            "\u{2212}"
                        </button>
                    }
                })}
            </div>
        </div>
    }
}

/// Per-file review-comment counts for one root, keyed by `relative_path`.
/// Counts every comment (human comments and accepted AI suggestions, which
/// the server promotes into `comments`) plus pending AI suggestions whose
/// location is in `root`. Rejected suggestions are excluded — they are
/// neither `Pending` nor promoted to a comment.
///
/// The workspace review spans every root, so locations are filtered by
/// `ReviewLocation.root` to keep each root's badges separate. Computed from
/// the loaded `Review` as a fallback until `ReviewSummary` carries per-file
/// counts directly.
fn per_file_comment_counts(
    review: &protocol::Review,
    root: &ProjectRootPath,
    include: impl Fn(&protocol::ReviewTarget) -> bool,
) -> HashMap<String, u32> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for c in &review.comments {
        if c.location.root == *root && include(&c.location.target) {
            *counts.entry(c.location.relative_path.clone()).or_insert(0) += 1;
        }
    }
    for s in &review.suggestions {
        if matches!(s.state, protocol::ReviewSuggestionState::Pending)
            && s.location.root == *root
            && include(&s.location.target)
        {
            *counts.entry(s.location.relative_path.clone()).or_insert(0) += 1;
        }
    }
    counts
}

fn change_kind_icon(kind: Option<ProjectGitChangeKind>) -> &'static str {
    match kind {
        Some(ProjectGitChangeKind::Added) => "A",
        Some(ProjectGitChangeKind::Modified) => "M",
        Some(ProjectGitChangeKind::Deleted) => "D",
        Some(ProjectGitChangeKind::Renamed) => "R",
        Some(ProjectGitChangeKind::Copied) => "C",
        Some(ProjectGitChangeKind::TypeChanged) => "T",
        Some(ProjectGitChangeKind::Unmerged) => "U",
        None => " ",
    }
}

fn change_kind_class(kind: Option<ProjectGitChangeKind>) -> &'static str {
    match kind {
        Some(ProjectGitChangeKind::Added) => "gp-status-icon added",
        Some(ProjectGitChangeKind::Modified) => "gp-status-icon modified",
        Some(ProjectGitChangeKind::Deleted) => "gp-status-icon deleted",
        Some(ProjectGitChangeKind::Renamed) => "gp-status-icon renamed",
        Some(ProjectGitChangeKind::Copied) => "gp-status-icon renamed",
        Some(ProjectGitChangeKind::TypeChanged) => "gp-status-icon modified",
        Some(ProjectGitChangeKind::Unmerged) => "gp-status-icon unmerged",
        None => "gp-status-icon",
    }
}

fn view_diff(root: ProjectRootPath, scope: ProjectDiffScope, path: String) {
    let state = expect_context::<AppState>();
    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let key = DiffKey::new(
        active_project.host_id,
        active_project.project_id,
        root,
        scope,
        path,
    );
    let label = diff_label(&key.root, &key.path, &key.revision);
    state.open_tab(
        crate::state::TabContent::Diff {
            host_id: key.host_id.clone(),
            project_id: key.project_id.clone(),
            root: key.root.clone(),
            scope: key.scope,
            revision: key.revision.clone(),
            path: key.path.clone(),
        },
        label,
        true,
    );
    request_diff(&state, key);
}

pub(crate) fn request_diff(state: &AppState, key: DiffKey) {
    let perf_key = format!("diff:{}:{}", key.root.0, key.path);
    crate::perf::mark_start(&perf_key);
    crate::perf::log_phase("diff_open", "click", &perf_key, "");
    let stream = StreamPath(format!("/project/{}", key.project_id.0));
    let context_mode = state.diff_context_mode.get_untracked();
    let request_id = next_client_request_id("project-diff");
    state.diff_request_ids.update(|requests| {
        requests.insert(key.clone(), request_id.clone());
    });
    state.diff_request_errors.update(|errors| {
        errors.remove(&key);
    });
    state.command_errors_by_request.update(|errors| {
        errors.remove(&request_id);
    });

    // Insert a pending DiffViewState BEFORE dispatching. This is the source of
    // truth for "what was most recently requested" — the reactive re-request
    // effect compares the signal against this entry's `context_mode`, and the
    // dispatch reducer rejects responses that don't match it. Without this,
    // a context-mode flip before the first response arrives would leave the
    // view empty with nothing to re-dispatch against.
    state.diff_contents.update(|diffs| {
        let previous = diffs.get(&key);
        let next = DiffViewState::for_request(
            previous,
            key.root.clone(),
            key.scope,
            Some(key.path.clone()),
            context_mode,
        );
        diffs.insert(key.clone(), next);
    });

    let host_id = key.host_id.clone();
    let failure_state = state.clone();
    let failure_key = key.clone();
    let failure_request_id = request_id.clone();
    spawn_local(async move {
        let path = (!key.path.is_empty()).then_some(key.path);
        let payload = ProjectReadDiffPayload {
            request_id: Some(request_id),
            root: key.root,
            scope: key.scope,
            revision: key.revision,
            path,
            context_mode,
            out_of_band: false,
        };
        if let Err(e) = crate::send::send_frame_unreported(
            &host_id,
            stream,
            FrameKind::ProjectReadDiff,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectReadDiff: {e}");
            let is_current = failure_state
                .diff_request_ids
                .with_untracked(|requests| requests.get(&failure_key) == Some(&failure_request_id));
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
}

fn stage_file(root: ProjectRootPath, path: String) {
    let state = expect_context::<AppState>();

    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let project_id = active_project.project_id.clone();
    let stream = StreamPath(format!("/project/{}", project_id.0));

    spawn_local(async move {
        let payload = ProjectStageFilePayload {
            path: ProjectPath {
                root,
                relative_path: path,
            },
        };
        if let Err(e) = send_frame(
            &active_project.host_id,
            stream,
            FrameKind::ProjectStageFile,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectStageFile: {e}");
        }
    });
}

fn unstage_files(root: ProjectRootPath, relative_paths: Vec<String>) {
    if relative_paths.is_empty() {
        return;
    }
    let state = expect_context::<AppState>();
    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let project_id = active_project.project_id.clone();
    let stream = StreamPath(format!("/project/{}", project_id.0));
    spawn_local(async move {
        let payload = ProjectUnstageFilesPayload {
            root,
            relative_paths,
        };
        if let Err(e) = send_frame(
            &active_project.host_id,
            stream,
            FrameKind::ProjectUnstageFiles,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectUnstageFiles: {e}");
        }
    });
}

fn discard_file(root: ProjectRootPath, path: String, untracked: bool) {
    let message = format!(
        "Discard changes to \"{}\"? This cannot be undone.",
        visible_file_path(&path)
    );

    let state = expect_context::<AppState>();
    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let project_id = active_project.project_id.clone();
    let stream = StreamPath(format!("/project/{}", project_id.0));
    spawn_local(async move {
        if !crate::bridge::confirm_dialog("Discard changes", &message).await {
            return;
        }
        let payload = ProjectDiscardFilePayload {
            untracked,
            path: ProjectPath {
                root,
                relative_path: path,
            },
        };
        if let Err(e) = send_frame(
            &active_project.host_id,
            stream,
            FrameKind::ProjectDiscardFile,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectDiscardFile: {e}");
        }
    });
}

fn send_commit(project: ActiveProjectRef, root: ProjectRootPath) {
    let state = expect_context::<AppState>();
    let Some(payload) = state
        .git_commit_forms
        .try_update(|forms| {
            let form = forms.get_mut(&project)?;
            let message = form.messages.get(&root)?;
            if form.pending.is_some() || message.trim().is_empty() {
                return None;
            }
            let payload = ProjectGitCommitPayload {
                root,
                message: message.clone(),
            };
            form.pending = Some(payload.clone());
            Some(payload)
        })
        .flatten()
    else {
        return;
    };
    let stream = StreamPath(format!("/project/{}", project.project_id.0));
    spawn_local(async move {
        if let Err(e) = send_frame(
            &project.host_id,
            stream,
            FrameKind::ProjectGitCommit,
            &payload,
        )
        .await
        {
            state.release_pending_commit(&project);
            log::error!("failed to send ProjectGitCommit: {e}");
        }
    });
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::components::center_zone::CenterWorkspaceWidth;
    use crate::state::{ActiveProjectRef, CenterZoneState, PaneId, TabContent, TabId};
    use crate::wasm_test_support::Mounted;
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentId, CommandErrorCode, CommandErrorPayload, Envelope, FrameKind, Project,
        ProjectBootstrapPayload, ProjectEventPayload, ProjectFileListPayload, ProjectGitChangeKind,
        ProjectGitDiffFile, ProjectGitDiffPayload, ProjectGitFileStatus, ProjectGitStatusPayload,
        ProjectId, ProjectRootGitStatus, ProjectRootPath, ProjectSource, ReviewId, ReviewStatus,
        ReviewSummary, ReviewSummaryScope, SessionId,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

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

    /// Let a layout change reach its browser frame, where resize observers
    /// deliver, then let the reactive work they start finish.
    async fn next_frame() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .request_animation_frame(&resolve)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        next_tick().await;
    }

    /// Scroll the Git panel and wait for the browser's own scroll event.
    async fn scroll_git_to(container: &HtmlElement, top: i32) {
        let scroller = query(container, ".gp-content").unwrap();
        let target = top.min(scroller.scroll_height() - scroller.client_height());
        assert_ne!(
            scroller.scroll_top(),
            target,
            "scrolling the Git panel to {top} would not move it, so no scroll event would come"
        );
        let mut listener = None;
        let scrolled = js_sys::Promise::new(&mut |resolve, _reject| {
            scroller
                .add_event_listener_with_callback("scroll", &resolve)
                .unwrap();
            listener = Some(resolve);
        });
        scroller.set_scroll_top(top);
        let _ = wasm_bindgen_futures::JsFuture::from(scrolled).await;
        scroller
            .remove_event_listener_with_callback("scroll", &listener.unwrap())
            .unwrap();
        next_tick().await;
    }

    /// Root-level and nested paths alternate across scripts whose fallback
    /// faces bring their own metrics: no name or directory label may change
    /// a row's height or paint outside it, or windowed rows land at the
    /// wrong offsets.
    fn changed_path(index: usize) -> String {
        match index % 6 {
            0 => format!("changed-{index}.rs"),
            1 => format!("src/changed-{index}.rs"),
            2 => format!("Ångström/Ünïcödé/ŶÅÉgjpqy-{index}.rs"),
            3 => format!("文書/日本語ディレクトリ/設定ファイル-{index}.rs"),
            4 => format!("مجلد/عربي/changed-{index}.rs"),
            _ => format!("दस्तावेज़/เอกสาร/✨🚀/changed-{index}.rs"),
        }
    }

    /// Real monospace and script faces bundled as subsets, so the font
    /// metrics under test are the same on every host.
    const TEST_FONTS: [(&str, &[u8]); 7] = [
        (
            "Tyde Test DejaVu Sans Mono",
            include_bytes!("../../test-fonts/dejavu-sans-mono.ttf"),
        ),
        (
            "Tyde Test Noto Sans Mono",
            include_bytes!("../../test-fonts/noto-sans-mono.ttf"),
        ),
        (
            "Tyde Test Noto Sans CJK JP",
            include_bytes!("../../test-fonts/noto-sans-cjk-jp.otf"),
        ),
        (
            "Tyde Test Noto Sans Arabic",
            include_bytes!("../../test-fonts/noto-sans-arabic.ttf"),
        ),
        (
            "Tyde Test Noto Sans Devanagari",
            include_bytes!("../../test-fonts/noto-sans-devanagari.ttf"),
        ),
        (
            "Tyde Test Noto Sans Thai",
            include_bytes!("../../test-fonts/noto-sans-thai.ttf"),
        ),
        (
            "Tyde Test Noto Color Emoji",
            include_bytes!("../../test-fonts/noto-color-emoji.ttf"),
        ),
    ];

    /// Every character a row can show must have a glyph in each bundled
    /// monospace face or in one of the script faces; the browser would
    /// otherwise draw it from a host font.
    fn assert_test_fonts_cover_rows() {
        let faces = TEST_FONTS.map(|(family, bytes)| {
            let face = ttf_parser::Face::parse(bytes, 0)
                .unwrap_or_else(|error| panic!("test font {family} does not parse: {error}"));
            (family, face)
        });
        let shown = (0..6)
            .flat_map(|kind| changed_path(kind).chars().collect::<Vec<_>>())
            .chain(' '..='~')
            .chain(['…']);
        for c in shown {
            for (mono, face) in &faces[..2] {
                assert!(
                    std::iter::once(face)
                        .chain(faces[2..].iter().map(|(_, face)| face))
                        .any(|face| face.glyph_index(c).is_some()),
                    "no bundled face in the {mono} stack draws U+{:04X}",
                    u32::from(c)
                );
            }
        }
    }

    /// Adds the bundled faces to the document; a face that fails to load
    /// fails the test rather than leaving the browser to substitute one.
    async fn load_test_fonts() -> Vec<web_sys::FontFace> {
        let fonts = web_sys::window().unwrap().document().unwrap().fonts();
        let mut faces = Vec::new();
        for (family, bytes) in TEST_FONTS {
            let face = web_sys::FontFace::new_with_u8_array(family, bytes).unwrap();
            fonts.add(&face).unwrap();
            wasm_bindgen_futures::JsFuture::from(face.load().unwrap())
                .await
                .unwrap_or_else(|error| panic!("test font {family} failed to load: {error:?}"));
            faces.push(face);
        }
        faces
    }

    fn changes_list(container: &HtmlElement) -> HtmlElement {
        let section = query_all(container, ".gp-section")
            .into_iter()
            .find(|section| {
                query(section, ".gp-section-title")
                    .and_then(|title| title.text_content())
                    .as_deref()
                    == Some("Changes")
            })
            .expect("Changes section");
        query(&section, ".gp-section-files").expect("expanded Changes list")
    }

    /// The vertical extent of `label`'s painted glyphs, fallback faces
    /// included: its text box starts one ascent of the primary face above
    /// the baseline, and the glyphs reach from there as far as their ink.
    fn text_ink(
        canvas: &web_sys::CanvasRenderingContext2d,
        label: &web_sys::Element,
    ) -> (f64, f64) {
        let window = web_sys::window().unwrap();
        let range = window.document().unwrap().create_range().unwrap();
        range.select_node_contents(label).unwrap();
        let text_box = range.get_bounding_client_rect();
        let style = window.get_computed_style(label).unwrap().unwrap();
        let font = ["font-style", "font-weight", "font-size", "font-family"]
            .map(|property| style.get_property_value(property).unwrap())
            .join(" ");
        canvas.set_font(&font);
        let ink = canvas.measure_text(&label.text_content().unwrap()).unwrap();
        let baseline = text_box.top() + ink.font_bounding_box_ascent();
        (
            baseline - ink.actual_bounding_box_ascent(),
            baseline + ink.actual_bounding_box_descent(),
        )
    }

    /// Checks the "Changes" rows against what the user sees and returns their
    /// paths: each row sits where the complete list places that file, the
    /// rows cover the list's visible part without gaps, the list keeps the
    /// height of all `total` rows, no row lies beyond one viewport of the
    /// scroller, and every row keeps its controls and unclipped labels
    /// inside itself.
    fn changes_window(container: &HtmlElement, total: usize) -> Result<Vec<String>, String> {
        let view = query(container, ".gp-content")
            .unwrap()
            .get_bounding_client_rect();
        let list = changes_list(container);
        let list_rect = list.get_bounding_client_rect();
        let rows = query_all(&list, ".gp-file-row");
        if rows.is_empty() {
            return Err("the visible Changes list has no rows".to_owned());
        }
        let row_px = rows[0].get_bounding_client_rect().height();
        if view.height() <= 0.0 || view.height() >= list_rect.height() {
            return Err("the Git panel itself must scroll the long list".to_owned());
        }
        if (list_rect.height() - total as f64 * row_px).abs() >= 1.0 {
            return Err(format!(
                "list height {} must hold {total} rows of {row_px}px",
                list_rect.height()
            ));
        }
        let canvas = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("canvas")
            .unwrap()
            .dyn_into::<web_sys::HtmlCanvasElement>()
            .unwrap()
            .get_context("2d")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::CanvasRenderingContext2d>()
            .unwrap();
        let mut paths = Vec::new();
        let mut previous_bottom: Option<f64> = None;
        for row in &rows {
            let rect = row.get_bounding_client_rect();
            let index = ((rect.top() - list_rect.top()) / row_px).round() as usize;
            let path = query(row, ".gp-file-btn")
                .unwrap()
                .get_attribute("title")
                .unwrap();
            if path != changed_path(index) {
                return Err(format!("row {index} shows {path}"));
            }
            if previous_bottom.is_some_and(|bottom| (rect.top() - bottom).abs() >= 0.5) {
                return Err(format!("gap above row {index}"));
            }
            previous_bottom = Some(rect.bottom());
            for part in query_all(row, "button, .gp-status-icon, .gp-file-name, .gp-file-dir") {
                let part_rect = part.get_bounding_client_rect();
                if part_rect.top() < rect.top() - 0.5 || part_rect.bottom() > rect.bottom() + 0.5 {
                    return Err(format!(
                        "row {index} ({path}) paints {} at {}..{} outside its row at {}..{}",
                        part.class_name(),
                        part_rect.top(),
                        part_rect.bottom(),
                        rect.top(),
                        rect.bottom()
                    ));
                }
            }
            for label in query_all(row, ".gp-file-name, .gp-file-dir") {
                let clip = label.get_bounding_client_rect();
                let (ink_top, ink_bottom) = text_ink(&canvas, &label);
                if ink_top < clip.top() - 0.5 || ink_bottom > clip.bottom() + 0.5 {
                    return Err(format!(
                        "row {index} clips {:?}: ink {ink_top}..{ink_bottom} in a {}..{} box",
                        label.text_content().unwrap(),
                        clip.top(),
                        clip.bottom()
                    ));
                }
            }
            paths.push(path);
        }
        let first = rows[0].get_bounding_client_rect();
        let last = rows[rows.len() - 1].get_bounding_client_rect();
        if first.top() > view.top().max(list_rect.top()) + 0.5
            || last.bottom() < view.bottom().min(list_rect.bottom()) - 0.5
        {
            return Err("rows must cover the visible part of the list".to_owned());
        }
        if first.top() < view.top() - view.height() - row_px
            || last.bottom() > view.bottom() + view.height() + row_px
        {
            return Err(format!(
                "{} rows were built for a {}px view; rows beyond one viewport must not exist",
                rows.len(),
                view.height()
            ));
        }
        Ok(paths)
    }

    fn assert_changes_window(container: &HtmlElement, total: usize, context: &str) -> Vec<String> {
        changes_window(container, total).unwrap_or_else(|problem| panic!("{context}: {problem}"))
    }

    /// Scroll the Git panel so the Changes row at `index` leads the view.
    async fn scroll_to_change(container: &HtmlElement, index: usize) {
        let scroller = query(container, ".gp-content").unwrap();
        let list_offset = changes_list(container).get_bounding_client_rect().top()
            - scroller.get_bounding_client_rect().top()
            + f64::from(scroller.scroll_top());
        let row_px = query(&changes_list(container), ".gp-file-row")
            .unwrap()
            .get_bounding_client_rect()
            .height();
        scroll_git_to(container, (list_offset + index as f64 * row_px) as i32).await;
    }

    fn changes_count(container: &HtmlElement) -> String {
        let section = changes_list(container).parent_element().unwrap();
        section
            .query_selector(".gp-section-count")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap()
    }

    fn changed_root() -> ProjectRootGitStatus {
        root_with_unstaged("/repo")
    }

    fn root_with_unstaged(path: &str) -> ProjectRootGitStatus {
        ProjectRootGitStatus {
            root: ProjectRootPath(path.to_owned()),
            branch: Some("main".to_owned()),
            head_oid: None,
            empty_tree_oid: None,
            ahead: 0,
            behind: 0,
            clean: false,
            files: vec![ProjectGitFileStatus {
                relative_path: "src/foo.rs".to_owned(),
                staged: None,
                unstaged: Some(ProjectGitChangeKind::Modified),
                untracked: false,
            }],
            recent_commits: Vec::new(),
            history_has_more: false,
        }
    }

    fn root_with_staged(path: &str) -> ProjectRootGitStatus {
        ProjectRootGitStatus {
            root: ProjectRootPath(path.to_owned()),
            branch: Some("main".to_owned()),
            head_oid: None,
            empty_tree_oid: None,
            ahead: 0,
            behind: 0,
            clean: false,
            files: vec![ProjectGitFileStatus {
                relative_path: "src/staged.rs".to_owned(),
                staged: Some(ProjectGitChangeKind::Modified),
                unstaged: None,
                untracked: false,
            }],
            recent_commits: Vec::new(),
            history_has_more: false,
        }
    }

    fn conflicted_root() -> ProjectRootGitStatus {
        ProjectRootGitStatus {
            root: ProjectRootPath("/repo".to_owned()),
            branch: Some("main".to_owned()),
            head_oid: None,
            empty_tree_oid: None,
            ahead: 0,
            behind: 0,
            clean: false,
            files: vec![ProjectGitFileStatus {
                relative_path: "src/conflicted.rs".to_owned(),
                staged: Some(ProjectGitChangeKind::Unmerged),
                unstaged: Some(ProjectGitChangeKind::Unmerged),
                untracked: false,
            }],
            recent_commits: Vec::new(),
            history_has_more: false,
        }
    }

    fn clean_root_with_history() -> ProjectRootGitStatus {
        clean_root_with_history_at("/repo")
    }

    fn clean_root_with_history_at(path: &str) -> ProjectRootGitStatus {
        let oldest = "1111111111111111111111111111111111111111".to_owned();
        let newest = "2222222222222222222222222222222222222222".to_owned();
        ProjectRootGitStatus {
            root: ProjectRootPath(path.to_owned()),
            branch: Some("main".to_owned()),
            head_oid: Some(newest.clone()),
            empty_tree_oid: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_owned()),
            ahead: 0,
            behind: 0,
            clean: true,
            files: Vec::new(),
            recent_commits: vec![
                protocol::ProjectGitCommitSummary {
                    oid: newest,
                    first_parent_oid: Some(oldest.clone()),
                    subject: "Merge reviewed work".to_owned(),
                    author: "Ada".to_owned(),
                    authored_at_seconds: 1,
                    is_merge: true,
                },
                protocol::ProjectGitCommitSummary {
                    oid: oldest,
                    first_parent_oid: None,
                    subject: "Initial commit".to_owned(),
                    author: "Lin".to_owned(),
                    authored_at_seconds: 1,
                    is_merge: false,
                },
            ],
            history_has_more: false,
        }
    }

    fn long_clean_history(count: usize) -> ProjectRootGitStatus {
        let commits = (0..count)
            .map(|index| {
                let value = count - index;
                protocol::ProjectGitCommitSummary {
                    oid: format!("{value:040x}"),
                    first_parent_oid: (value > 1).then(|| format!("{:040x}", value - 1)),
                    subject: format!("Commit {value}"),
                    author: "Ada".to_owned(),
                    authored_at_seconds: 1,
                    is_merge: false,
                }
            })
            .collect::<Vec<_>>();
        ProjectRootGitStatus {
            root: ProjectRootPath("/repo".to_owned()),
            branch: Some("main".to_owned()),
            head_oid: commits.first().map(|commit| commit.oid.clone()),
            empty_tree_oid: Some("0".repeat(40)),
            ahead: 0,
            behind: 0,
            clean: true,
            files: Vec::new(),
            recent_commits: commits,
            history_has_more: false,
        }
    }

    /// The single active workspace draft summary the server emits per project.
    fn draft_summary() -> ReviewSummary {
        ReviewSummary {
            id: ReviewId("rev-1".to_owned()),
            scope: ReviewSummaryScope::Workspace,
            status: ReviewStatus::Draft,
            origin_session_id: SessionId("s".to_owned()),
            origin_agent_id: AgentId("project-review:rev-1".to_owned()),
            created_at_ms: 0,
            updated_at_ms: 1,
            user_comment_count: 1,
            pending_suggestion_count: 0,
            file_comment_counts: vec![],
        }
    }

    fn full_review() -> protocol::Review {
        use protocol::*;
        Review {
            id: ReviewId("rev-1".to_owned()),
            project_id: ProjectId("proj-1".to_owned()),
            origin_agent_id: AgentId("project-review:rev-1".to_owned()),
            origin_session_id: SessionId("s".to_owned()),
            selection: ReviewDiffSelection::Workspace {
                scope: ProjectDiffScope::Unstaged,
            },
            status: ReviewStatus::Draft,
            diffs: vec![],
            file_snapshots: Vec::new(),
            comments: vec![ReviewComment {
                id: ReviewCommentId("c1".to_owned()),
                location: ReviewLocation {
                    root: ProjectRootPath("/repo".to_owned()),
                    relative_path: "src/foo.rs".to_owned(),
                    target: protocol::ReviewTarget::UnstagedDiff,
                    anchor: ReviewAnchor::File,
                },
                anchor_status: ReviewAnchorStatus::Current,
                body: "note".to_owned(),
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

    fn mount_git_panel(
        container: HtmlElement,
        with_draft: bool,
    ) -> Mounted<Rc<RefCell<Option<AppState>>>> {
        mount_git_panel_with_roots(container, with_draft, vec![changed_root()])
    }

    fn mount_git_panel_with_root(
        container: HtmlElement,
        with_draft: bool,
        root: ProjectRootGitStatus,
    ) -> Mounted<Rc<RefCell<Option<AppState>>>> {
        mount_git_panel_with_roots(container, with_draft, vec![root])
    }

    fn mount_git_panel_with_roots(
        container: HtmlElement,
        with_draft: bool,
        roots: Vec<ProjectRootGitStatus>,
    ) -> Mounted<Rc<RefCell<Option<AppState>>>> {
        mount_git_panel_surface(container, with_draft, roots, false)
    }

    fn mount_git_panel_surface(
        container: HtmlElement,
        with_draft: bool,
        roots: Vec<ProjectRootGitStatus>,
        docked: bool,
    ) -> Mounted<Rc<RefCell<Option<AppState>>>> {
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h1".to_owned(),
                project_id: ProjectId("proj-1".to_owned()),
            }));
            state.git_status.update(|m| {
                m.insert(ProjectId("proj-1".to_owned()), roots);
            });
            if with_draft {
                state.review_summaries.update(|m| {
                    m.insert(ProjectId("proj-1".to_owned()), vec![draft_summary()]);
                });
                // Seed the full record so the status row does not fire a
                // network subscribe (which the headless bridge can't satisfy).
                state.reviews.update(|m| {
                    m.insert(ReviewId("rev-1".to_owned()), full_review());
                });
            }
            if docked {
                state.sidebar_layout.update(|layouts| {
                    layouts.mode = crate::sidebar_layout::InterfaceMode::Dinosaur;
                });
            }
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            if docked {
                view! {
                    <style>{PROD_STYLES}</style>
                    <div style="height:720px;width:1100px;display:flex;flex-direction:column">
                        <crate::components::workbench::Workbench />
                    </div>
                }
                .into_any()
            } else {
                view! { <GitPanel /> }.into_any()
            }
        });
        Mounted::new(handle, holder)
    }

    fn diff_key() -> DiffKey {
        DiffKey::new(
            "h1",
            ProjectId("proj-1".to_owned()),
            ProjectRootPath("/repo".to_owned()),
            ProjectDiffScope::Unstaged,
            "src/foo.rs",
        )
    }

    fn diff_content(key: &DiffKey) -> TabContent {
        TabContent::Diff {
            host_id: key.host_id.clone(),
            project_id: key.project_id.clone(),
            root: key.root.clone(),
            scope: key.scope,
            revision: key.revision.clone(),
            path: key.path.clone(),
        }
    }

    fn mount_side_open_panel(
        container: HtmlElement,
        width: f64,
    ) -> Mounted<Rc<RefCell<Option<AppState>>>> {
        stub_recording_bridge();
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h1".to_owned(),
                project_id: ProjectId("proj-1".to_owned()),
            }));
            state.git_status.update(|statuses| {
                statuses.insert(ProjectId("proj-1".to_owned()), vec![changed_root()]);
            });
            let workspace_width = CenterWorkspaceWidth::default();
            workspace_width.set(Some(width));
            provide_context(workspace_width);
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <GitPanel /> }
        });
        Mounted::new(handle, holder)
    }

    fn diff_occurrences(state: &AppState, key: &DiffKey) -> Vec<(PaneId, TabId)> {
        state
            .center_zone
            .with_untracked(|center_zone| center_zone.occurrences(&diff_content(key)))
    }

    fn row_button(container: &HtmlElement) -> HtmlElement {
        container
            .query_selector(".gp-file-btn")
            .unwrap()
            .expect("Git diff row button")
            .dyn_into()
            .unwrap()
    }

    fn query(container: &HtmlElement, selector: &str) -> Option<HtmlElement> {
        container
            .query_selector(selector)
            .unwrap()
            .map(|element| element.dyn_into::<HtmlElement>().unwrap())
    }

    /// The width of the ellipsis the browser paints in place of the text it
    /// drops, measured in the label's own font.
    fn ellipsis_width(element: &HtmlElement) -> f64 {
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        let computed = window.get_computed_style(element).unwrap().unwrap();
        let probe = document
            .create_element("span")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let style = probe.style();
        style.set_property("position", "absolute").unwrap();
        style.set_property("visibility", "hidden").unwrap();
        style.set_property("white-space", "pre").unwrap();
        style.set_property("left", "-9999px").unwrap();
        for property in [
            "font-family",
            "font-size",
            "font-weight",
            "font-style",
            "letter-spacing",
        ] {
            let value = computed.get_property_value(property).unwrap();
            style.set_property(property, &value).unwrap();
        }
        probe.set_text_content(Some("\u{2026}"));
        document.body().unwrap().append_child(&probe).unwrap();
        let width = probe.get_bounding_client_rect().width();
        probe.remove();
        width
    }

    /// How many leading characters of a label the user can actually read.
    ///
    /// Element geometry rounds to whole pixels, so a label a fraction of a
    /// pixel too narrow still reports `scroll_width == client_width` while
    /// rendering its last character as "…". Text advance alone is not the
    /// answer either: once the text does not fit, the browser paints an
    /// ellipsis in place of the tail, so a character reaches the screen only
    /// if it and that ellipsis both fit. Measuring the text on its own credits
    /// one character that the ellipsis has in fact replaced.
    ///
    /// Chrome will let the ellipsis overhang the box by a fraction of a pixel,
    /// which this does not, so the count can fall one character short of what
    /// is painted. It never runs over: this is a floor on what renders, which
    /// is what the assertions want from it.
    fn legible_chars(element: &HtmlElement) -> usize {
        let document = web_sys::window().unwrap().document().unwrap();
        let text_node = element.first_child().expect("label text");
        let text = text_node.text_content().unwrap_or_default();
        let total = text.encode_utf16().count();
        let box_right = element.get_bounding_client_rect().right();
        let range = document.create_range().unwrap();
        range.set_start(&text_node, 0).unwrap();
        range.set_end(&text_node, total as u32).unwrap();
        if range.get_bounding_client_rect().right() <= box_right + 0.01 {
            return total;
        }
        let ellipsis = ellipsis_width(element);
        let mut legible = 0;
        for chars in 1..=total {
            range.set_end(&text_node, chars as u32).unwrap();
            if range.get_bounding_client_rect().right() + ellipsis > box_right + 0.01 {
                break;
            }
            legible = chars;
        }
        legible
    }

    /// How far two rendered boxes lie on top of each other horizontally, or
    /// zero when they are clear of one another (including on separate lines).
    fn overlap_px(a: &web_sys::DomRect, b: &web_sys::DomRect) -> f64 {
        let horizontal = a.right().min(b.right()) - a.left().max(b.left());
        let vertical = a.bottom().min(b.bottom()) - a.top().max(b.top());
        if horizontal > 0.0 && vertical > 0.0 {
            horizontal
        } else {
            0.0
        }
    }

    fn query_all(container: &HtmlElement, selector: &str) -> Vec<HtmlElement> {
        let nodes = container.query_selector_all(selector).unwrap();
        (0..nodes.length())
            .map(|index| {
                nodes
                    .item(index)
                    .unwrap()
                    .dyn_into::<HtmlElement>()
                    .unwrap()
            })
            .collect()
    }

    fn click(element: &HtmlElement) {
        element.click();
    }

    fn history_toggle(container: &HtmlElement, index: usize) -> HtmlElement {
        query_all(container, "[data-test=gp-root-history-toggle]")
            .into_iter()
            .nth(index)
            .expect("history toggle for root")
    }

    fn commit_rows(container: &HtmlElement) -> Vec<HtmlElement> {
        query_all(container, "[role=option]")
    }

    /// The working tree is the panel's default: recent commits stay behind
    /// the root's history toggle. Once open, choosing a commit expands its
    /// detail directly beneath the row that was clicked (never at the far
    /// end of the panel), a range moves that detail under the oldest
    /// selected commit, and Escape or the toggle put the working tree back.
    #[wasm_bindgen_test]
    async fn history_is_opt_in_and_the_selected_commit_expands_in_place() {
        ensure_styles_loaded();
        let container = make_container();
        stub_recording_bridge();
        crate::dispatch::clear_host_seqs("h1");
        let mounted =
            mount_git_panel_with_root(container.clone(), false, clean_root_with_history());
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Working tree clean"));
        assert!(
            commit_rows(&container).is_empty(),
            "history must not render until the user asks for it"
        );
        assert!(
            !text.contains("Merge reviewed work"),
            "commit subjects must stay hidden while history is off"
        );
        let toggle = history_toggle(&container, 0);
        assert_eq!(
            toggle.get_attribute("aria-pressed").as_deref(),
            Some("false")
        );

        click(&toggle);
        next_tick().await;
        assert_eq!(
            toggle.get_attribute("aria-pressed").as_deref(),
            Some("true")
        );
        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Merge reviewed work"));
        assert!(
            !text.contains("Working tree clean"),
            "history replaces the working tree view for that root"
        );
        assert!(query(&container, ".gp-merge-badge").is_some());
        let rows = commit_rows(&container);
        assert_eq!(rows.len(), 2, "one option per commit and no synthetic rows");
        let newest = rows[0].clone();
        let oldest = rows[1].clone();
        assert!(
            !newest.text_content().unwrap_or_default().contains("Ada"),
            "collapsed rows show the subject, not the author"
        );
        let row_height = newest.get_bounding_client_rect().height();
        assert!(
            row_height > 0.0 && row_height <= 28.0,
            "a collapsed commit row must stay a single compact line; got {row_height}px"
        );
        assert!(
            query(&container, "[data-test=gp-commit-detail]").is_none(),
            "nothing is expanded before a commit is chosen"
        );

        click(&newest);
        next_tick().await;
        assert_eq!(
            newest.get_attribute("aria-selected").as_deref(),
            Some("true")
        );
        assert_eq!(
            oldest.get_attribute("aria-selected").as_deref(),
            Some("false")
        );
        let detail = newest
            .next_element_sibling()
            .expect("detail block follows the selected row");
        assert_eq!(
            detail.get_attribute("data-test").as_deref(),
            Some("gp-commit-detail"),
            "the selected commit expands directly beneath its own row"
        );
        let meta = detail.text_content().unwrap_or_default();
        assert!(
            meta.contains("22222222"),
            "expanded meta shows the sha: {meta}"
        );
        assert!(
            meta.contains("Ada"),
            "expanded meta shows the author: {meta}"
        );
        assert!(
            meta.contains("1 commit"),
            "expanded meta shows the count: {meta}"
        );
        let ai_review = query(&container, "[data-test=gp-commit-ai-review]")
            .expect("the expanded commit offers an AI review of exactly this range");
        assert!(
            ai_review.has_attribute("disabled"),
            "without a project review there is nothing for the AI to write into"
        );
        assert!(
            query(&container, "[data-test=gp-committed-review-starter]").is_none(),
            "a committed range never starts a separate review"
        );
        let state = mounted.borrow().clone().unwrap();
        assert!(
            state.center_zone.with_untracked(|zone| {
                !zone
                    .all_tabs()
                    .any(|(_, tab)| matches!(tab.content, TabContent::Diff { .. }))
            }),
            "selecting history must not auto-open a diff"
        );
        let (historical_key, request_id) = state.diff_request_ids.with_untracked(|requests| {
            requests
                .iter()
                .find(|(key, _)| {
                    matches!(key.revision, ProjectDiffRevision::CommittedRange { .. })
                        && key.path.is_empty()
                })
                .map(|(key, request_id)| (key.clone(), request_id.clone()))
                .expect("pending historical diff request")
        });
        let response = Envelope::from_payload(
            StreamPath("/project/proj-1".to_owned()),
            FrameKind::ProjectGitDiff,
            0,
            &ProjectGitDiffPayload {
                request_id: Some(request_id),
                root: historical_key.root.clone(),
                scope: historical_key.scope,
                revision: historical_key.revision.clone(),
                path: None,
                context_mode: state.diff_context_mode.get_untracked(),
                files: vec![ProjectGitDiffFile {
                    relative_path: "src/reviewed.rs".to_owned(),
                    change_kind: Some(ProjectGitChangeKind::Modified),
                    is_binary: false,
                    unmerged: false,
                    hunks: Vec::new(),
                }],
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "h1", response);
        next_tick().await;
        let range_text = container.text_content().unwrap_or_default();
        assert!(range_text.contains("Changed files"));
        assert!(range_text.contains("reviewed.rs"));
        assert!(
            query(&container, ".gp-file-row.readonly").is_some(),
            "committed files render as read-only rows"
        );
        assert!(
            query(&container, ".gp-file-action").is_none(),
            "committed files expose no staging or discard action"
        );
        click(
            &query(&container, ".gp-file-row.readonly .gp-file-btn").expect("committed file row"),
        );
        next_tick().await;
        let historical_tab_label = state.center_zone.with_untracked(|zone| {
            zone.all_tabs()
                .find_map(|(_, tab)| {
                    matches!(
                        &tab.content,
                        TabContent::Diff {
                            revision: ProjectDiffRevision::CommittedRange { .. },
                            path,
                            ..
                        } if path == "src/reviewed.rs"
                    )
                    .then(|| tab.label.clone())
                })
                .expect("committed diff tab")
        });
        assert!(historical_tab_label.contains("Committed"));
        assert!(historical_tab_label.contains("11111111"));
        assert!(historical_tab_label.contains("22222222"));

        let shift_click_init = web_sys::MouseEventInit::new();
        shift_click_init.set_shift_key(true);
        let shift_click =
            web_sys::MouseEvent::new_with_mouse_event_init_dict("click", &shift_click_init)
                .unwrap();
        oldest.dispatch_event(&shift_click).unwrap();
        next_tick().await;
        assert_eq!(
            newest.get_attribute("aria-selected").as_deref(),
            Some("true")
        );
        assert_eq!(
            oldest.get_attribute("aria-selected").as_deref(),
            Some("true")
        );
        let details = query_all(&container, "[data-test=gp-commit-detail]");
        assert_eq!(details.len(), 1, "a range expands exactly one detail block");
        let detail = oldest
            .next_element_sibling()
            .expect("range detail follows the oldest selected row");
        assert_eq!(
            detail.get_attribute("data-test").as_deref(),
            Some("gp-commit-detail")
        );
        let meta = detail.text_content().unwrap_or_default();
        assert!(
            meta.contains("2 commits"),
            "range meta shows the count: {meta}"
        );
        assert!(
            !meta.contains("Ada") && !meta.contains("Lin"),
            "a range has no single author line: {meta}"
        );

        let escape_init = web_sys::KeyboardEventInit::new();
        escape_init.set_key("Escape");
        let escape =
            web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &escape_init)
                .unwrap();
        oldest.dispatch_event(&escape).unwrap();
        next_tick().await;
        assert_eq!(
            newest.get_attribute("aria-selected").as_deref(),
            Some("false")
        );
        assert_eq!(
            oldest.get_attribute("aria-selected").as_deref(),
            Some("false")
        );
        assert!(
            query(&container, "[data-test=gp-commit-detail]").is_none(),
            "Escape collapses the expanded commit"
        );

        click(&newest);
        next_tick().await;
        assert!(query(&container, "[data-test=gp-commit-detail]").is_some());
        click(&history_toggle(&container, 0));
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Working tree clean"),
            "toggling history off restores the working tree"
        );
        assert!(commit_rows(&container).is_empty());
        click(&history_toggle(&container, 0));
        next_tick().await;
        assert!(
            query(&container, "[data-test=gp-commit-detail]").is_none(),
            "leaving history drops the selection so nothing stays expanded on return"
        );
    }

    #[wasm_bindgen_test]
    async fn historical_selection_stays_with_its_host_and_project() {
        let container = make_container();
        stub_recording_bridge();
        let mounted =
            mount_git_panel_with_root(container.clone(), false, clean_root_with_history());
        next_tick().await;
        click(&history_toggle(&container, 0));
        next_tick().await;
        click(&commit_rows(&container)[0]);
        next_tick().await;
        assert!(query(&container, "[data-test=gp-commit-detail]").is_some());

        let state = mounted.borrow().clone().unwrap();
        state.git_status.update(|statuses| {
            statuses.insert(
                ProjectId("proj-2".to_owned()),
                vec![clean_root_with_history()],
            );
        });
        state.active_project.set(Some(ActiveProjectRef {
            host_id: "h2".to_owned(),
            project_id: ProjectId("proj-2".to_owned()),
        }));
        next_tick().await;

        assert!(
            commit_rows(&container).is_empty(),
            "another project's root starts on its working tree"
        );
        assert!(
            query(&container, "[data-test=gp-commit-detail]").is_none(),
            "the previous project's range must not decorate the new project"
        );
        click(&history_toggle(&container, 0));
        next_tick().await;
        let switched_rows = commit_rows(&container);
        assert_eq!(switched_rows.len(), 2);
        assert_eq!(
            switched_rows[0].get_attribute("aria-selected").as_deref(),
            Some("false"),
            "the same oid in another project is not selected"
        );

        click(&switched_rows[0]);
        next_tick().await;
        assert!(state.diff_request_ids.with_untracked(|requests| {
            requests
                .keys()
                .any(|key| key.host_id == "h2" && key.project_id == ProjectId("proj-2".to_owned()))
        }));
    }

    #[wasm_bindgen_test]
    async fn docked_git_windows_file_rows_and_preserves_history() {
        let container = make_container();
        record_bridge();
        let mounted =
            mount_git_panel_surface(container.clone(), false, vec![long_clean_history(25)], true);
        next_tick().await;
        assert_eq!(
            query(&container, "[aria-label='Git panel']")
                .unwrap()
                .get_bounding_client_rect()
                .height(),
            0.0
        );
        click(&query(&container, ".dock-tab[aria-label=Git]").expect("Git tab"));
        next_tick().await;
        assert!(
            query(&container, "[aria-label='Git panel']")
                .unwrap()
                .get_bounding_client_rect()
                .height()
                > 0.0
        );
        click(&history_toggle(&container, 0));
        next_tick().await;

        assert_eq!(
            query_all(&container, "[role=option]:not([tabindex='-1'])").len(),
            20,
            "only the first history page may take keyboard focus"
        );
        click(&query(&container, ".gp-history-older").expect("load older history button"));
        next_tick().await;
        assert_eq!(
            query_all(&container, "[role=option]:not([tabindex='-1'])").len(),
            25
        );

        let state = mounted.borrow().clone().unwrap();
        let mut refreshed = long_clean_history(25);
        refreshed.ahead = 1;
        state.git_status.update(|statuses| {
            statuses.insert(ProjectId("proj-1".to_owned()), vec![refreshed]);
        });
        next_tick().await;
        assert_eq!(
            query_all(&container, "[role=option]:not([tabindex='-1'])").len(),
            25,
            "an unrelated status refresh must preserve the loaded history page"
        );
        assert!(query(&container, ".gp-history-older").is_none());
        assert_eq!(
            history_toggle(&container, 0)
                .get_attribute("aria-pressed")
                .as_deref(),
            Some("true"),
            "a status refresh must not flip the root back to the working tree"
        );

        click(&history_toggle(&container, 0));
        click(&query(&container, ".dock-tab[aria-label=Files]").expect("Files tab"));
        next_tick().await;
        crate::dispatch::prime_host_for_tests(&state, "h1");
        // The measured large-status case: every dirty file stays reachable,
        // but only rows near the scroller are built.
        let changed = 8192;
        let mut dirty = root_with_staged("/repo");
        dirty
            .files
            .extend((0..changed).map(|index| ProjectGitFileStatus {
                relative_path: changed_path(index),
                staged: None,
                unstaged: Some(ProjectGitChangeKind::Modified),
                untracked: false,
            }));
        let send_status = |seq: u64, roots: Vec<ProjectRootGitStatus>| {
            crate::dispatch::dispatch_envelope(
                &state,
                "h1",
                Envelope::from_payload(
                    StreamPath("/project/proj-1".to_owned()),
                    FrameKind::ProjectGitStatus,
                    seq,
                    &ProjectGitStatusPayload { roots },
                )
                .unwrap(),
            );
        };
        send_status(0, vec![dirty.clone()]);
        next_tick().await;
        assert!(
            query_all(&container, ".gp-file-row").is_empty(),
            "a hidden Git panel must not construct rows for incoming status"
        );

        click(&query(&container, ".dock-tab[aria-label=Git]").unwrap());
        next_frame().await;
        assert_eq!(
            changes_count(&container),
            changed.to_string(),
            "opening Git must render the latest server status"
        );
        assert_eq!(
            assert_changes_window(&container, changed, "opening Git")[0],
            changed_path(0)
        );
        assert!(query(&container, ".gp-file-btn[title='src/staged.rs']").is_some());
        click(&query(&container, "[data-test=gp-commit-toggle]").unwrap());
        next_tick().await;
        let draft = query(&container, ".gp-commit-input")
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        draft.set_value("Keep this unsent commit");
        draft
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        let changes = query_all(&container, ".gp-section-header")
            .into_iter()
            .find(|header| header.text_content().unwrap().contains("Changes"))
            .unwrap();
        click(&changes);
        next_tick().await;
        assert_eq!(query_all(&container, ".gp-file-row").len(), 1);
        click(&query(&container, ".dock-tab[aria-label=Files]").unwrap());
        next_tick().await;
        assert!(query_all(&container, ".gp-file-row").is_empty());
        click(&query(&container, ".dock-tab[aria-label=Git]").unwrap());
        next_frame().await;
        assert_eq!(
            query_all(&container, ".gp-file-row").len(),
            1,
            "hiding Git must preserve section expansion"
        );
        assert!(draft.is_same_node(Some(&query(&container, ".gp-commit-input").unwrap())));
        assert_eq!(draft.value(), "Keep this unsent commit");
        click(&changes);
        let staged_header = query_all(&container, ".gp-section-header")
            .into_iter()
            .find(|header| header.text_content().unwrap().contains("Staged"))
            .unwrap();
        click(&staged_header);
        next_frame().await;
        assert!(query(&container, ".gp-file-btn[title='src/staged.rs']").is_none());
        assert_changes_window(&container, changed, "expanding Changes");
        draft.focus().unwrap();
        draft.set_selection_range(5, 9).unwrap();

        scroll_to_change(&container, 4000).await;
        let deep = assert_changes_window(&container, changed, "scrolling deep");
        assert!(deep.contains(&changed_path(4000)));
        let file_at_top = |container: &HtmlElement| {
            let top = query(container, ".gp-content")
                .unwrap()
                .get_bounding_client_rect()
                .top();
            query_all(container, ".gp-file-row")
                .into_iter()
                .find(|row| row.get_bounding_client_rect().bottom() > top + 1.0)
                .map(|row| query(&row, ".gp-file-btn").unwrap().get_attribute("title"))
        };
        let top_before = file_at_top(&container);
        // A real status change while the user is mid-commit: one more staged
        // file, a changed file deleted, and the branch a commit ahead.
        let mut refreshed = dirty.clone();
        refreshed.ahead = 1;
        refreshed.files.push(ProjectGitFileStatus {
            relative_path: "src/also-staged.rs".to_owned(),
            staged: Some(ProjectGitChangeKind::Added),
            unstaged: None,
            untracked: false,
        });
        refreshed
            .files
            .iter_mut()
            .find(|file| file.relative_path == changed_path(4000))
            .unwrap()
            .unstaged = Some(ProjectGitChangeKind::Deleted);
        send_status(1, vec![refreshed.clone()]);
        next_frame().await;
        assert!(
            query(&container, ".gp-commit-input")
                .is_some_and(|input| draft.is_same_node(Some(&input))),
            "a status refresh must keep the open commit form"
        );
        assert_eq!(draft.value(), "Keep this unsent commit");
        let document = web_sys::window().unwrap().document().unwrap();
        assert!(
            document
                .active_element()
                .is_some_and(|focused| focused.is_same_node(Some(&draft))),
            "a status refresh must keep focus in the commit message"
        );
        assert_eq!(
            (draft.selection_start(), draft.selection_end()),
            (Ok(Some(5)), Ok(Some(9))),
            "a status refresh must keep the caret selection"
        );
        let section_count = |title: &str| {
            query_all(&container, ".gp-section-header")
                .into_iter()
                .find(|header| header.text_content().unwrap().contains(title))
                .and_then(|header| query(&header, ".gp-section-count"))
                .and_then(|count| count.text_content())
        };
        assert_eq!(section_count("Staged").as_deref(), Some("2"));
        assert!(
            query(&container, ".gp-file-btn[title='src/also-staged.rs']").is_none(),
            "a status refresh must keep a collapsed section collapsed"
        );
        assert_changes_window(&container, changed, "refreshing while scrolled");
        assert_eq!(
            file_at_top(&container),
            top_before,
            "a status refresh must keep the file under the top of the view"
        );
        let deleted = query_all(&container, ".gp-file-btn")
            .into_iter()
            .find(|row| row.get_attribute("title") == Some(changed_path(4000)))
            .expect("the refreshed row stays built");
        assert_eq!(
            query(&deleted, ".gp-status-icon")
                .unwrap()
                .text_content()
                .as_deref(),
            Some("D"),
            "a refreshed row must show its file's current status"
        );
        assert_eq!(
            query(&container, "[data-test=gp-root-state]")
                .unwrap()
                .text_content()
                .as_deref(),
            Some((changed + 2).to_string().as_str())
        );
        assert_eq!(
            query(&container, ".gp-root-ahead-behind")
                .and_then(|ahead| ahead.text_content())
                .as_deref(),
            Some("\u{2191}1")
        );
        click(&query(&container, "[title='Unstage all']").unwrap());
        next_tick().await;
        let selection: ProjectUnstageFilesPayload = sent_lines_joined()
            .lines()
            .map(|line| serde_json::from_str::<Envelope>(line).unwrap())
            .find(|envelope| envelope.kind == FrameKind::ProjectUnstageFiles)
            .expect("bulk unstage request")
            .parse_payload()
            .unwrap();
        assert_eq!(selection.root, refreshed.root);

        // The Font Size setting's range is 11px..=20px. The theme's monospace
        // stack ends in whichever face the platform supplies; the bundled
        // stacks pin two real monospace faces and their script fallbacks on
        // every host. Every case is measured first and asserted once the
        // document is back at its defaults, so a failure cannot leave the
        // rest of the suite rendering at 20px.
        assert_test_fonts_cover_rows();
        let test_fonts = load_test_fonts().await;
        let fallbacks = TEST_FONTS[2..]
            .iter()
            .map(|(family, _)| format!("\"{family}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let root_style = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .document_element()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .style();
        let mut font_problems = Vec::new();
        for font in [11, 20] {
            root_style
                .set_property("--base-font-size", &format!("{font}px"))
                .unwrap();
            for face in [None, Some(TEST_FONTS[0].0), Some(TEST_FONTS[1].0)] {
                match face {
                    Some(face) => root_style
                        .set_property("--font-mono", &format!("\"{face}\", {fallbacks}"))
                        .unwrap(),
                    None => {
                        root_style.remove_property("--font-mono").unwrap();
                    }
                }
                next_frame().await;
                scroll_git_to(&container, 0).await;
                let top = changes_window(&container, changed);
                scroll_to_change(&container, 4000).await;
                let deep = changes_window(&container, changed);
                let scroller = query(&container, ".gp-content").unwrap();
                scroll_git_to(&container, scroller.scroll_height()).await;
                let end = changes_window(&container, changed);
                for (at, window, expected) in [
                    ("top", top, 0),
                    ("deep", deep, 4000),
                    ("end", end, changed - 1),
                ] {
                    let case = format!("{font}px, {} monospace, {at}", face.unwrap_or("theme"));
                    match window {
                        Ok(paths) if paths.contains(&changed_path(expected)) => {}
                        Ok(_) => font_problems.push(format!("{case}: row {expected} is not built")),
                        Err(problem) => font_problems.push(format!("{case}: {problem}")),
                    }
                }
            }
        }
        root_style.remove_property("--base-font-size").unwrap();
        root_style.remove_property("--font-mono").unwrap();
        let fonts = web_sys::window().unwrap().document().unwrap().fonts();
        for face in &test_fonts {
            fonts.delete(face);
        }
        next_frame().await;
        assert!(font_problems.is_empty(), "{}", font_problems.join("\n"));

        state.toggle_sidebar(crate::sidebar_layout::SidebarSide::Left);
        next_tick().await;
        assert!(
            query_all(&container, ".gp-file-row").is_empty(),
            "a closed dock must defer rows even when Git remains its active tab"
        );
        state.activate_sidebar_tab(crate::sidebar_layout::SidebarTab::Git);
        next_frame().await;
        assert_changes_window(&container, changed, "reopening the dock");
        state.move_sidebar_tab(
            crate::sidebar_layout::SidebarTab::Git,
            crate::sidebar_layout::SidebarSide::Bottom,
            None,
        );
        next_frame().await;
        assert_changes_window(&container, changed, "moving Git to the bottom dock");
        state.sidebar_storage_blocked.set(true);
        next_tick().await;
        assert!(query_all(&container, ".gp-file-row").is_empty());
        state.sidebar_storage_blocked.set(false);
        next_frame().await;
        let scroller = query(&container, ".gp-content").unwrap();
        scroll_git_to(&container, scroller.scroll_height()).await;
        let end = assert_changes_window(&container, changed, "scrolling to the end");
        assert_eq!(end.last(), Some(&changed_path(changed - 1)));
        click(&query(&container, ".gp-file-btn[title='src/changed-8191.rs']").unwrap());
        next_tick().await;
        assert!(
            sent_lines_joined().contains("src/changed-8191.rs"),
            "the last of a long list must keep its working-tree diff action"
        );
        scroll_git_to(&container, 0).await;
        for file in &mut refreshed.files {
            if selection.relative_paths.contains(&file.relative_path) {
                match file
                    .staged
                    .take()
                    .expect("only staged files can be unstaged")
                {
                    ProjectGitChangeKind::Added => file.untracked = true,
                    kind => file.unstaged = Some(kind),
                }
            }
        }
        send_status(2, vec![refreshed]);
        next_frame().await;
        assert_eq!(section_count("Staged"), None);
        assert_eq!(changes_count(&container), (changed + 1).to_string());
        assert!(query(&container, ".gp-file-btn[title='src/staged.rs']").is_some());
        scroll_git_to(&container, scroller.scroll_height()).await;
        assert_eq!(section_count("Untracked").as_deref(), Some("1"));
        assert!(query(&container, ".gp-file-btn[title='src/also-staged.rs']").is_some());
    }

    #[wasm_bindgen_test]
    async fn committed_range_failures_leave_loading_and_allow_retry() {
        record_bridge();
        crate::dispatch::clear_host_seqs("h1");
        let container = make_container();
        let mounted =
            mount_git_panel_with_root(container.clone(), false, clean_root_with_history());
        next_tick().await;
        click(&history_toggle(&container, 0));
        next_tick().await;
        click(&commit_rows(&container)[0]);
        next_tick().await;

        let state = mounted.borrow().clone().unwrap();
        let (key, request_id) = state.diff_request_ids.with_untracked(|requests| {
            requests
                .iter()
                .find(|(key, _)| matches!(key.revision, ProjectDiffRevision::CommittedRange { .. }))
                .map(|(key, request_id)| (key.clone(), request_id.clone()))
                .expect("historical diff request")
        });
        let error = Envelope::from_payload(
            StreamPath("/host/h1".to_owned()),
            FrameKind::CommandError,
            0,
            &CommandErrorPayload {
                workbench_reason: None,
                context: None,
                request_id: Some(request_id.clone()),
                stream: StreamPath("/project/proj-1".to_owned()),
                request_kind: FrameKind::ProjectReadDiff,
                operation: "project_read_diff".to_owned(),
                code: CommandErrorCode::NotFound,
                message: "the pinned commit no longer exists".to_owned(),
                fatal: false,
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "h1", error);
        next_tick().await;
        assert!(query(&container, "[data-test=gp-historical-diff-error]").is_some());
        assert!(
            !container
                .text_content()
                .unwrap_or_default()
                .contains("Loading committed changes")
        );
        assert!(
            !state
                .diff_contents
                .with_untracked(|diffs| { diffs.get(&key).is_some_and(|diff| diff.pending) })
        );

        click(&query(&container, "[data-test=gp-historical-diff-error] button").expect("retry"));
        next_tick().await;
        let retry_id = state
            .diff_request_ids
            .with_untracked(|requests| requests.get(&key).cloned())
            .expect("retry request id");
        assert_ne!(retry_id, request_id);

        // Once the project has its review and a backend, the block's AI
        // review reads exactly this range inside that one review.
        state.review_summaries.update(|m| {
            m.insert(ProjectId("proj-1".to_owned()), vec![draft_summary()]);
        });
        state.reviews.update(|m| {
            m.insert(ReviewId("rev-1".to_owned()), full_review());
        });
        seed_host_settings(&state);
        next_tick().await;
        let ai_review = query(&container, "[data-test=gp-commit-ai-review]").expect("AI review");
        assert!(!ai_review.has_attribute("disabled"));
        click(&ai_review);
        next_tick().await;
        crate::components::review_view::wasm_tests::publish_default_review_plan(
            &state,
            "h1",
            &ReviewId("rev-1".to_owned()),
        );
        next_tick().await;
        let start = query(&container, ".review-dialog footer button:last-child").unwrap();
        assert!(!start.has_attribute("disabled"));
        click(&start);
        next_tick().await;
        let sent = sent_lines_joined();
        assert!(
            sent.contains("start_ai_review") && sent.contains("/review/rev-1"),
            "AI review must start on the workspace review stream; sent: {sent}"
        );
        assert!(
            sent.contains("\"kind\":\"committed_range\"")
                && sent.contains("2222222222222222222222222222222222222222")
                && sent.contains("1111111111111111111111111111111111111111"),
            "the reviewer is scoped to the selected range; sent: {sent}"
        );
        assert!(
            !sent.contains("review_create"),
            "no separate review is created for a committed range; sent: {sent}"
        );
        assert!(
            ai_review.has_attribute("disabled"),
            "the action gates itself until the server answers"
        );
    }

    fn seed_host_settings(state: &AppState) {
        state.selected_host_id.set(Some("h1".to_owned()));

        state.host_settings_by_host.update(|m| {
            m.insert(
                "h1".to_owned(),
                settings_model::HostSettings {
                    workbenches: Default::default(),
                    resume_previous_agents: settings_model::default_resume_previous_agents(),
                    pause_swarms_on_restart: false,
                    review: Default::default(),
                    self_improvement: Default::default(),
                    enabled_backends: vec![protocol::BackendKind::Codex],
                    default_backend: Some(protocol::BackendKind::Codex),
                    default_launch_profile_id: None,
                    enable_mobile_connections: false,

                    mobile_direct_hosting_enabled: false,
                    mobile_direct_bind_addr: None,
                    mobile_direct_public_origin: None,
                    mobile_direct_bundle_dir: None,
                    tyde_debug_mcp_enabled: false,
                    tyde_agent_control_mcp_enabled: false,
                    tyde_agent_control_max_depth: settings_model::default_agent_control_max_depth(),
                    delegation_launch_profile_order:
                        settings_model::default_delegation_launch_profile_order(),
                    complexity_tiers_enabled: false,
                    backend_tier_configs: std::collections::HashMap::new(),
                    background_agent_features: Default::default(),
                    supervisor: Default::default(),
                    usage_limits: Default::default(),
                    code_intel: Default::default(),
                    backend_config: std::collections::HashMap::new(),
                    launch_profiles: Default::default(),
                    hermes_disabled_providers: Default::default(),
                    voice: Default::default(),
                    tychat: Default::default(),
                    chatgpt_dots_enabled: false,
                },
            );
        });
    }

    /// A committed comment on a path badges that path inside the expanded
    /// range that was commented on, and nowhere else: not on the same path in
    /// another range, and not on the working-tree row.
    #[wasm_bindgen_test]
    async fn committed_file_rows_badge_only_that_ranges_comments() {
        stub_recording_bridge();
        crate::dispatch::clear_host_seqs("h1");
        let container = make_container();
        let mut root = clean_root_with_history();
        root.clean = false;
        root.files = vec![ProjectGitFileStatus {
            relative_path: "src/reviewed.rs".to_owned(),
            staged: None,
            unstaged: Some(ProjectGitChangeKind::Modified),
            untracked: false,
        }];
        let mounted = mount_git_panel_with_root(container.clone(), false, root);
        next_tick().await;
        let state = mounted.borrow().clone().unwrap();
        let count = |target: protocol::ReviewTarget, user: u32| protocol::ReviewFileCommentCount {
            root: ProjectRootPath("/repo".to_owned()),
            relative_path: "src/reviewed.rs".to_owned(),
            target,
            user_comment_count: user,
            ai_comment_count: 0,
            pending_suggestion_count: 0,
        };
        let mut summary = draft_summary();
        summary.file_comment_counts = vec![
            count(
                protocol::ReviewTarget::CommittedDiff {
                    base_oid: "1111111111111111111111111111111111111111".to_owned(),
                    tip_oid: "2222222222222222222222222222222222222222".to_owned(),
                },
                1,
            ),
            count(
                protocol::ReviewTarget::CommittedDiff {
                    base_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_owned(),
                    tip_oid: "1111111111111111111111111111111111111111".to_owned(),
                },
                5,
            ),
            count(protocol::ReviewTarget::UnstagedDiff, 3),
        ];
        state.review_summaries.update(|m| {
            m.insert(ProjectId("proj-1".to_owned()), vec![summary]);
        });
        state.reviews.update(|m| {
            m.insert(ReviewId("rev-1".to_owned()), full_review());
        });
        next_tick().await;
        let working_badge = query(&container, "[data-test=gp-file-comment-count]")
            .expect("the working-tree row badges its own comments");
        assert_eq!(working_badge.text_content().as_deref(), Some("(3)"));

        click(&history_toggle(&container, 0));
        next_tick().await;
        click(&commit_rows(&container)[0]);
        next_tick().await;
        let (key, request_id) = state.diff_request_ids.with_untracked(|requests| {
            requests
                .iter()
                .find(|(key, _)| matches!(key.revision, ProjectDiffRevision::CommittedRange { .. }))
                .map(|(key, request_id)| (key.clone(), request_id.clone()))
                .expect("historical diff request")
        });
        let response = Envelope::from_payload(
            StreamPath("/project/proj-1".to_owned()),
            FrameKind::ProjectGitDiff,
            0,
            &ProjectGitDiffPayload {
                request_id: Some(request_id),
                root: key.root.clone(),
                scope: key.scope,
                revision: key.revision.clone(),
                path: None,
                context_mode: state.diff_context_mode.get_untracked(),
                files: vec![
                    ProjectGitDiffFile {
                        relative_path: "src/reviewed.rs".to_owned(),
                        change_kind: Some(ProjectGitChangeKind::Modified),
                        is_binary: false,
                        unmerged: false,
                        hunks: Vec::new(),
                    },
                    ProjectGitDiffFile {
                        relative_path: "src/other.rs".to_owned(),
                        change_kind: Some(ProjectGitChangeKind::Added),
                        is_binary: false,
                        unmerged: false,
                        hunks: Vec::new(),
                    },
                ],
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "h1", response);
        next_tick().await;

        let badges = query_all(
            &container,
            ".gp-file-row.readonly [data-test=gp-file-comment-count]",
        );
        assert_eq!(
            badges.len(),
            1,
            "only the commented file in this range is badged"
        );
        assert_eq!(
            badges[0].text_content().as_deref(),
            Some("(1)"),
            "the badge counts this range's comments only, not another range's or the working tree's"
        );
    }

    /// A project with several roots keeps the panel to one header line per
    /// root that has nothing to show: dirty roots open, clean roots collapse.
    /// The user's own toggle wins over that default and outlives a status
    /// refresh, and a lone root never collapses.
    #[wasm_bindgen_test]
    async fn multi_root_collapses_clean_roots_and_remembers_toggles() {
        ensure_styles_loaded();
        let container = make_container();
        stub_recording_bridge();
        let mounted = mount_git_panel_with_roots(
            container.clone(),
            false,
            vec![
                root_with_unstaged("/repo-a"),
                clean_root_with_history_at("/repo-b"),
                clean_root_with_history_at("/repo-c"),
            ],
        );
        next_tick().await;

        let toggles = query_all(&container, "[data-test=gp-root-toggle]");
        assert_eq!(toggles.len(), 3);
        assert_eq!(
            toggles[0].get_attribute("aria-expanded").as_deref(),
            Some("true")
        );
        assert_eq!(
            toggles[1].get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        assert_eq!(
            toggles[2].get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        assert_eq!(query_all(&container, ".gp-file-name").len(), 1);
        let text = container.text_content().unwrap_or_default();
        assert!(
            !text.contains("Working tree clean"),
            "collapsed clean roots must not spend a body line on their state"
        );
        let states = query_all(&container, "[data-test=gp-root-state]");
        assert_eq!(states[0].text_content().as_deref(), Some("1"));
        assert_eq!(states[1].text_content().as_deref(), Some("\u{2713}"));
        let header_height = query(&container, ".gp-root-header")
            .unwrap()
            .get_bounding_client_rect()
            .height();
        assert!(
            header_height > 0.0 && header_height <= 32.0,
            "a root header is one compact line; got {header_height}px"
        );
        assert!(
            query(&container, ".gp-header").is_none() && query(&container, ".gp-branch").is_none(),
            "there is no panel-level header repeating the branch"
        );

        click(&toggles[1]);
        next_tick().await;
        assert_eq!(
            toggles[1].get_attribute("aria-expanded").as_deref(),
            Some("true")
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Working tree clean")
        );

        let state = mounted.borrow().clone().unwrap();
        let mut refreshed_b = clean_root_with_history_at("/repo-b");
        refreshed_b.ahead = 1;
        state.git_status.update(|statuses| {
            statuses.insert(
                ProjectId("proj-1".to_owned()),
                vec![
                    root_with_unstaged("/repo-a"),
                    refreshed_b,
                    clean_root_with_history_at("/repo-c"),
                ],
            );
        });
        next_tick().await;
        let toggles = query_all(&container, "[data-test=gp-root-toggle]");
        assert_eq!(
            toggles[1].get_attribute("aria-expanded").as_deref(),
            Some("true"),
            "an explicit expand must survive a status refresh"
        );
        assert_eq!(
            toggles[2].get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        assert!(
            toggles[1]
                .text_content()
                .unwrap_or_default()
                .contains("\u{2191}1")
        );

        click(&history_toggle(&container, 2));
        next_tick().await;
        let toggles = query_all(&container, "[data-test=gp-root-toggle]");
        assert_eq!(
            toggles[2].get_attribute("aria-expanded").as_deref(),
            Some("true"),
            "asking for a collapsed root's history opens that root"
        );
        assert_eq!(commit_rows(&container).len(), 2);

        let single = make_container();
        let _single = mount_git_panel_with_root(single.clone(), false, clean_root_with_history());
        next_tick().await;
        assert_eq!(
            query(&single, "[data-test=gp-root-toggle]")
                .unwrap()
                .get_attribute("aria-expanded")
                .as_deref(),
            Some("true"),
            "a lone root is always open, clean or not"
        );
        assert!(
            single
                .text_content()
                .unwrap_or_default()
                .contains("Working tree clean")
        );
    }

    /// The root name is the entry's identity, so a branch long enough to
    /// fill the header must not squeeze it to a couple of characters: down to
    /// the dock's default width the name stays whole and the branch is what
    /// truncates, and at the dock's 220px minimum the name still keeps the
    /// bulk of its text. Both full values stay reachable as hover titles, the
    /// status chip and history control keep their place, and nothing spills
    /// out of the header.
    #[wasm_bindgen_test]
    async fn long_branch_yields_header_width_to_the_root_name() {
        ensure_styles_loaded();
        stub_recording_bridge();
        let container = make_container();
        let mut root = root_with_unstaged("/Users/mike/src/AXD-Automation");
        let branch = "hersheys/qp-scan-isolated-05-slot-fanout-rollup";
        root.branch = Some(branch.to_owned());
        let _mounted = mount_git_panel_with_root(container.clone(), false, root);
        next_tick().await;

        let header = query(&container, ".gp-root-header").expect("root header");
        let name = query(&container, ".gp-root-name").expect("root name");
        let branch_el = query(&container, ".gp-root-branch").expect("branch label");
        let state = query(&container, "[data-test=gp-root-state]").expect("state chip");
        let history = history_toggle(&container, 0);

        assert_eq!(name.text_content().as_deref(), Some("AXD-Automation"));
        assert_eq!(branch_el.text_content().as_deref(), Some(branch));
        assert_eq!(
            name.get_attribute("title").as_deref(),
            Some("/Users/mike/src/AXD-Automation"),
            "the full root stays reachable once the label truncates"
        );
        assert_eq!(
            branch_el.get_attribute("title").as_deref(),
            Some(branch),
            "the full branch stays reachable once the label truncates"
        );

        // 220px is `--dock-min-width`, 320px `--dock-default-width`.
        for width in [440, 320, 220] {
            container
                .style()
                .set_property("width", &format!("{width}px"))
                .unwrap();
            next_tick().await;

            let name_box = name.get_bounding_client_rect();
            let branch_box = branch_el.get_bounding_client_rect();
            let state_box = state.get_bounding_client_rect();
            let history_box = history.get_bounding_client_rect();
            let header_box = header.get_bounding_client_rect();
            log::info!(
                "root header width={width}: name={} of {} branch={} state={} history={}",
                name_box.width(),
                name.scroll_width(),
                branch_box.width(),
                state_box.width(),
                history_box.width()
            );

            assert!(
                branch_el.scroll_width() > branch_el.client_width(),
                "the long branch is what gives way at {width}px"
            );
            assert!(
                branch_box.width() >= 8.0,
                "a sliver of branch must stay hoverable at {width}px; got {}px",
                branch_box.width()
            );
            assert!(
                name_box.right() <= branch_box.left() + 1.0,
                "the root name still reads before the branch at {width}px"
            );
            assert!(
                branch_box.right() <= state_box.left() + 1.0
                    && state_box.right() <= history_box.left() + 1.0,
                "status and history controls keep their place at {width}px"
            );
            assert!(
                state_box.width() > 0.0 && history_box.width() >= 40.0,
                "status and history controls stay visible at {width}px"
            );
            assert!(
                history_box.right() <= header_box.right() + 0.5
                    && header.scroll_width() <= header.client_width(),
                "the header must not overflow at {width}px"
            );

            // Allocated width is not the same as readable text: a box a
            // fraction of a pixel short of its text still rounds to the full
            // width while the browser draws "…" over the last character.
            let legible = legible_chars(&name);
            let letters = "AXD-Automation".chars().count();
            if width > 220 {
                assert!(
                    name.scroll_width() <= name.client_width() + 1,
                    "the root name must stay whole at {width}px; it renders {}px \
                     of {}px of text",
                    name.client_width(),
                    name.scroll_width()
                );
                assert_eq!(
                    legible,
                    letters,
                    "every character of the root name must render at {width}px, \
                     not merely be allocated for: {legible} of {letters} fit \
                     inside a {}px box",
                    name_box.width()
                );
            } else {
                let shown = f64::from(name.client_width()) / f64::from(name.scroll_width());
                assert!(
                    shown >= 0.6,
                    "at the dock minimum the root name keeps the bulk of its \
                     text; only {shown:.2} of it renders"
                );
                assert!(
                    legible >= 11,
                    "at the dock minimum the root name must still read as \
                     itself; only {legible} of {letters} characters render"
                );
            }
        }
    }

    /// A root row carries more than a name and a branch: a conflict count, an
    /// ahead/behind pair, the status chip and the history control. Those can
    /// together want more width than a narrow dock has at a large font, and
    /// when they do the row must still say which root it is. The name keeps an
    /// identifying stretch of its text, the secondary labels give theirs up
    /// first but never vanish outright, no label is ever drawn over the status
    /// text, and where the metadata genuinely takes the row it moves to a
    /// second line rather than pushing the name out of it.
    ///
    /// Widths are swept rather than sampled because the row is tightest just
    /// before it wraps, and that threshold moves with the font size: testing
    /// only the dock's named widths steps straight over the worst case. Each
    /// sweep runs twice, because a populated dock scrolls and its scrollbar
    /// takes 8px out of the row — the tightest case in the product is the
    /// narrowest dock at the largest font with that scrollbar present.
    #[wasm_bindgen_test]
    async fn crowded_root_header_keeps_the_root_name_readable() {
        struct Row {
            font: u32,
            width: u32,
            legible: usize,
            over_status: f64,
            past_toggle: f64,
            status_clipped: bool,
            status_before_history: bool,
            inside_header: bool,
            history_width: f64,
            counts_width: f64,
            counts_legible: usize,
            counts_painted: f64,
            scrolling: bool,
            scrolls: bool,
            scrollbar: f64,
        }

        ensure_styles_loaded();
        stub_recording_bridge();
        let container = make_container();
        let branch = "hersheys/qp-scan-isolated-05-slot-fanout-rollup";
        let root = ProjectRootGitStatus {
            root: ProjectRootPath("/Users/mike/src/AXD-Automation-Production".to_owned()),
            branch: Some(branch.to_owned()),
            head_oid: None,
            empty_tree_oid: None,
            ahead: 1000,
            behind: 1000,
            clean: false,
            files: (0..10)
                .map(|index| ProjectGitFileStatus {
                    relative_path: format!("src/conflict{index}.rs"),
                    staged: Some(ProjectGitChangeKind::Unmerged),
                    unstaged: Some(ProjectGitChangeKind::Unmerged),
                    untracked: false,
                })
                .collect(),
            recent_commits: Vec::new(),
            history_has_more: false,
        };
        let _mounted = mount_git_panel_with_root(container.clone(), false, root);
        next_tick().await;

        let header = query(&container, ".gp-root-header").expect("root header");
        let toggle = query(&container, "[data-test=gp-root-toggle]").expect("root toggle");
        let name = query(&container, ".gp-root-name").expect("root name");
        let branch_el = query(&container, ".gp-root-branch").expect("branch label");
        let ahead_behind = query(&container, ".gp-root-ahead-behind").expect("ahead/behind");
        let state = query(&container, "[data-test=gp-root-state]").expect("state chip");
        let history = history_toggle(&container, 0);

        assert_eq!(state.text_content().as_deref(), Some("10 conflicts"));
        assert_eq!(
            ahead_behind.text_content().as_deref(),
            Some("\u{2191}1000 \u{2193}1000")
        );
        assert_eq!(
            ahead_behind.get_attribute("title").as_deref(),
            Some("1000 ahead, 1000 behind"),
            "the counts stay reachable once the label gives up its width"
        );
        let letters = "AXD-Automation-Production".chars().count();
        assert_eq!(
            name.text_content().as_deref(),
            Some("AXD-Automation-Production")
        );

        // The font size setting scales the whole document, so every case is
        // measured first and asserted afterwards: a failing assertion must not
        // unwind out with the rest of the suite still rendering at 20px.
        let root_style = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .document_element()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .style();
        let content = query(&container, ".gp-content").expect("panel content");
        let mut rows = Vec::new();
        // A dock with enough in it to scroll loses 8px of every row to the
        // scrollbar, so the row is measured both ways round.
        for scrolling in [false, true] {
            container
                .style()
                .set_property("height", if scrolling { "120px" } else { "auto" })
                .unwrap();
            // 11px..=20px is the Font Size setting's range; these are the
            // default and the top of it.
            for font in [13, 20] {
                root_style
                    .set_property("--base-font-size", &format!("{font}px"))
                    .unwrap();
                // 220px is `--dock-min-width` and 320px
                // `--dock-default-width`; the step is fine enough to land on
                // the wrap threshold, which is where the labels are squeezed
                // hardest.
                for width in (220..=460).step_by(4) {
                    container
                        .style()
                        .set_property("width", &format!("{width}px"))
                        .unwrap();
                    next_tick().await;

                    let toggle_box = toggle.get_bounding_client_rect();
                    let state_box = state.get_bounding_client_rect();
                    let history_box = history.get_bounding_client_rect();
                    let header_box = header.get_bounding_client_rect();
                    let labels = [&name, &branch_el, &ahead_behind]
                        .map(|label| label.get_bounding_client_rect());
                    let row = Row {
                        font,
                        width,
                        legible: legible_chars(&name),
                        over_status: labels
                            .iter()
                            .map(|label| overlap_px(label, &state_box))
                            .fold(0.0, f64::max),
                        past_toggle: labels
                            .iter()
                            .map(|label| label.right() - toggle_box.right())
                            .fold(f64::NEG_INFINITY, f64::max),
                        status_clipped: state.scroll_width() > state.client_width(),
                        status_before_history: state_box.right() <= history_box.left() + 0.5,
                        inside_header: history_box.right() <= header_box.right() + 0.5
                            && header.scroll_width() <= header.client_width(),
                        history_width: history_box.width(),
                        counts_width: labels[2].width(),
                        counts_legible: legible_chars(&ahead_behind),
                        // What survives the toggle's clip is what is painted,
                        // and so what there is to point at.
                        counts_painted: overlap_px(&labels[2], &toggle_box),
                        scrolling,
                        scrolls: content.scroll_height() > content.client_height(),
                        scrollbar: content.get_bounding_client_rect().width()
                            - f64::from(content.client_width()),
                    };
                    log::info!(
                        "crowded root {width}px at {font}px (scrollbar {}px): \
                         name reads {} of {}, counts {}px wide reading {}, over \
                         status {}px, past toggle {}px, header {}px tall",
                        row.scrollbar,
                        row.legible,
                        letters,
                        row.counts_width,
                        row.counts_legible,
                        row.over_status,
                        row.past_toggle,
                        header_box.height()
                    );
                    rows.push(row);
                }
            }
        }
        container.style().remove_property("height").unwrap();
        root_style.remove_property("--base-font-size").unwrap();
        next_tick().await;

        for row in rows {
            let (width, font) = (row.width, row.font);
            // A case that was meant to carry a scrollbar and does not would
            // quietly test the roomier layout twice.
            assert_eq!(
                row.scrolls,
                row.scrolling,
                "the {}px-tall panel must {}scroll at {width}px and {font}px \
                 text, or this case does not measure what it claims",
                if row.scrolling { 120 } else { 0 },
                if row.scrolling { "" } else { "not " }
            );
            if row.scrolling {
                assert!(
                    (row.scrollbar - 8.0).abs() <= 0.5,
                    "the scrollbar must take its 8px out of the row at \
                     {width}px and {font}px text; it took {}px",
                    row.scrollbar
                );
            }
            // The scrollbar costs the row 8px, and at the narrowest dock and
            // the largest font that is the difference between twelve
            // characters and eleven. Both are enough to tell roots apart,
            // which is what the floor is for.
            let floor = if row.scrolling { 11 } else { 12 };
            assert!(
                row.legible >= floor,
                "the crowded row must still identify its root at {width}px and \
                 {font}px text{}; only {} of {letters} characters of \
                 \"AXD-Automation-Production\" render",
                if row.scrolling {
                    " with the panel scrolled"
                } else {
                    ""
                },
                row.legible
            );
            // Yielding width first is right; yielding all of it is not. At zero
            // width the counts paint nothing at all — not even the ellipsis —
            // and a box with no area answers no hit test, so the title that
            // carries the numbers has nothing to hover and the counts become
            // undiscoverable rather than merely truncated.
            assert!(
                row.counts_width > 0.0 && row.counts_painted > 0.0,
                "the ahead/behind counts must keep a painted sliver to point \
                 at {width}px and {font}px text; the label is {}px wide and \
                 {}px of it survives the toggle's clip",
                row.counts_width,
                row.counts_painted
            );
            assert!(
                row.counts_legible >= 1,
                "the counts must show an arrow before the ellipsis at {width}px \
                 and {font}px text, so the row says there is something to \
                 hover; {} characters render inside {}px",
                row.counts_legible,
                row.counts_width
            );
            assert!(
                row.over_status <= 0.0,
                "no label may be drawn over the status text at {width}px and \
                 {font}px text; one covers {}px of it",
                row.over_status
            );
            assert!(
                row.past_toggle <= 0.5,
                "the labels must stay inside the toggle at {width}px and \
                 {font}px text; one reaches {}px past its right edge",
                row.past_toggle
            );
            assert!(
                !row.status_clipped
                    && row.status_before_history
                    && row.history_width >= 40.0
                    && row.inside_header,
                "the status chip must read in full, before the history \
                 control, inside the header at {width}px and {font}px text"
            );
        }
    }

    /// The commit message box is behind the Staged section's "Commit…"
    /// action, so a root with staged files does not permanently spend the
    /// space, and committing sends the typed message for that root and closes
    /// the box. The form and its draft belong to one root of one project: a
    /// status refresh keeps them, and no other root, nor a root at the same
    /// path in another project, shows them.
    #[wasm_bindgen_test]
    async fn commit_form_is_behind_the_staged_commit_action() {
        record_bridge();
        crate::dispatch::clear_host_seqs("h1");
        let container = make_container();
        let mounted = mount_git_panel_with_roots(
            container.clone(),
            false,
            vec![root_with_staged("/repo"), root_with_staged("/other")],
        );
        next_tick().await;

        assert!(
            query(&container, ".gp-commit-input").is_none(),
            "the commit box must not render until asked for"
        );
        let toggles = query_all(&container, "[data-test=gp-commit-toggle]");
        assert_eq!(toggles.len(), 2);
        let toggle = toggles[0].clone();
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        click(&toggle);
        next_tick().await;
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("true")
        );
        assert_eq!(
            toggles[1].get_attribute("aria-expanded").as_deref(),
            Some("false"),
            "opening one root's commit box leaves the other root's closed"
        );
        let input: web_sys::HtmlTextAreaElement = query(&container, ".gp-commit-input")
            .expect("commit box")
            .dyn_into()
            .unwrap();
        assert!(
            input.closest("[data-root='/repo']").unwrap().is_some(),
            "the commit box opens in the root whose action was used"
        );
        let commit_button = query(&container, ".gp-commit-btn").expect("commit button");
        assert!(commit_button.has_attribute("disabled"));

        input.set_value("Fix staged thing");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(!commit_button.has_attribute("disabled"));

        let state = mounted.borrow().clone().unwrap();
        let mut other = root_with_staged("/other");
        other.files.push(ProjectGitFileStatus {
            relative_path: "src/new.rs".to_owned(),
            staged: Some(ProjectGitChangeKind::Added),
            unstaged: None,
            untracked: false,
        });
        state.git_status.update(|statuses| {
            statuses.insert(
                ProjectId("proj-1".to_owned()),
                vec![root_with_staged("/repo"), other],
            );
        });
        next_tick().await;
        assert!(
            query(&container, ".gp-file-btn[title='src/new.rs']").is_some(),
            "the refresh reached the panel"
        );
        assert!(
            query(&container, ".gp-commit-input")
                .is_some_and(|current| input.is_same_node(Some(&current))),
            "a status refresh must keep the open commit box"
        );
        assert_eq!(input.value(), "Fix staged thing");
        assert_eq!(query_all(&container, ".gp-commit-input").len(), 1);

        click(&commit_button);
        next_tick().await;
        let sent = sent_lines_joined();
        assert!(
            sent.contains("project_git_commit") && sent.contains("Fix staged thing"),
            "committing must send the typed message; sent: {sent}"
        );
        assert!(
            sent.contains("/repo"),
            "the commit targets its root; sent: {sent}"
        );
        // A send only admits the command. In the desktop app an identity
        // rejection arrived after the old assertion already saw a closed,
        // empty form. Only the server's commit result confirms success.
        assert!(commit_button.has_attribute("disabled"));
        assert_eq!(input.value(), "Fix staged thing");
        let stream = StreamPath("/project/proj-1".to_owned());
        let error = Envelope::from_payload(
            StreamPath("/host/h1".to_owned()),
            FrameKind::CommandError,
            0,
            &CommandErrorPayload {
                workbench_reason: None,
                context: None,
                request_id: None,
                stream: stream.clone(),
                request_kind: FrameKind::ProjectGitCommit,
                operation: "project_git_commit".to_owned(),
                code: CommandErrorCode::InvalidInput,
                message: "Author identity unknown".to_owned(),
                fatal: false,
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "h1", error);
        next_tick().await;
        assert!(
            query(&container, "[role=alert]")
                .unwrap()
                .inner_text()
                .contains("Author identity unknown")
        );
        assert_eq!(input.value(), "Fix staged thing");
        assert!(!commit_button.has_attribute("disabled"));

        click(&commit_button);
        next_tick().await;
        let malformed = Envelope::from_payload(
            stream.clone(),
            FrameKind::ProjectGitCommitResult,
            0,
            &serde_json::json!({}),
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "h1", malformed);
        next_tick().await;
        assert!(
            query(&container, "[role=alert]")
                .unwrap()
                .inner_text()
                .contains("Check Git history before retrying")
        );
        assert_eq!(input.value(), "Fix staged thing");
        assert!(!commit_button.has_attribute("disabled"));

        let committed = |seq| {
            let result = Envelope::from_payload(
                stream.clone(),
                FrameKind::ProjectGitCommitResult,
                seq,
                &protocol::ProjectGitCommitResultPayload {
                    root: ProjectRootPath("/repo".to_owned()),
                    commit_hash: "a".repeat(40),
                },
            )
            .unwrap();
            crate::dispatch::dispatch_envelope(&state, "h1", result);
        };
        click(&commit_button);
        next_tick().await;
        assert!(query(&container, "[role=alert]").is_none());
        input.set_value("Another change");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        committed(1);
        next_tick().await;
        assert_eq!(input.value(), "Another change");
        click(&commit_button);
        next_tick().await;
        committed(2);
        next_tick().await;
        assert!(
            query(&container, ".gp-commit-input").is_none(),
            "committing closes the commit box"
        );
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        click(&toggle);
        next_tick().await;
        let input: web_sys::HtmlTextAreaElement = query(&container, ".gp-commit-input")
            .expect("commit box")
            .dyn_into()
            .unwrap();
        assert_eq!(input.value(), "", "the box clears after committing");

        input.set_value("Unsent in proj-1");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        state.git_status.update(|statuses| {
            statuses.insert(
                ProjectId("proj-2".to_owned()),
                vec![root_with_staged("/repo")],
            );
        });
        state.active_project.set(Some(ActiveProjectRef {
            host_id: "h1".to_owned(),
            project_id: ProjectId("proj-2".to_owned()),
        }));
        next_tick().await;
        assert!(
            query(&container, ".gp-commit-input").is_none(),
            "another project's root at the same path starts with its commit box closed"
        );
        click(&query(&container, "[data-test=gp-commit-toggle]").unwrap());
        next_tick().await;
        assert_eq!(
            query(&container, ".gp-commit-input")
                .unwrap()
                .dyn_into::<web_sys::HtmlTextAreaElement>()
                .unwrap()
                .value(),
            "",
            "another project must not show this project's unsent draft"
        );
    }

    /// Splits are created by dragging tabs: a git diff row is a plain
    /// open-on-click control with no side-open action, menu, or chord.
    #[wasm_bindgen_test]
    async fn git_diff_rows_have_no_side_open_control() {
        let container = make_container();
        let _holder = mount_side_open_panel(container.clone(), 900.0);
        next_tick().await;

        assert!(
            container
                .query_selector("[data-test=\"gp-diff-open-side\"]")
                .unwrap()
                .is_none(),
            "git diff rows must not expose a side-open control"
        );
        assert!(
            container
                .query_selector("[data-test=\"gp-diff-open-menu\"]")
                .unwrap()
                .is_none(),
            "git diff rows must not expose an open menu"
        );
    }

    #[wasm_bindgen_test]
    async fn unmerged_file_renders_once_in_conflicts_with_safe_actions() {
        let container = make_container();
        stub_recording_bridge();
        let mounted = mount_git_panel_with_root(container.clone(), false, conflicted_root());
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Conflicts"));
        assert!(!text.contains("Changes"));
        assert!(!text.contains("Staged"));
        assert_eq!(
            container
                .query_selector_all(".gp-file-name")
                .unwrap()
                .length(),
            1,
            "the conflicted path must not be duplicated into staged or changes"
        );
        assert_eq!(
            container
                .query_selector(".gp-status-icon.unmerged")
                .unwrap()
                .expect("unmerged status icon")
                .text_content()
                .as_deref(),
            Some("U")
        );
        assert!(
            container.query_selector(".gp-stage-btn").unwrap().is_some(),
            "whole-file staging remains available after conflict resolution"
        );
        assert!(
            container
                .query_selector(".gp-unstage-btn")
                .unwrap()
                .is_none()
        );
        assert!(
            container
                .query_selector(".gp-discard-btn")
                .unwrap()
                .is_none()
        );
        let root_state = query(&container, "[data-test=gp-root-state]").unwrap();
        assert!(
            root_state
                .text_content()
                .unwrap_or_default()
                .contains("1 conflict"),
            "the root header calls out conflicts"
        );

        row_button(&container).click();
        next_tick().await;

        let state = mounted.borrow().clone().unwrap();
        let key = DiffKey::new(
            "h1",
            ProjectId("proj-1".to_owned()),
            ProjectRootPath("/repo".to_owned()),
            ProjectDiffScope::Unstaged,
            "src/conflicted.rs",
        );
        assert_eq!(diff_occurrences(&state, &key).len(), 1);
        assert!(
            state
                .diff_contents
                .with_untracked(|diffs| diffs.contains_key(&key)),
            "the conflict row must request the typed unstaged diff"
        );
    }

    #[wasm_bindgen_test]
    async fn ordinary_diff_click_still_opens_in_focused_pane() {
        let container = make_container();
        record_bridge();
        let holder = mount_git_panel_surface(container.clone(), false, vec![changed_root()], true);
        next_tick().await;
        click(&query(&container, ".dock-tab[aria-label=Git]").unwrap());
        next_tick().await;

        row_button(&container).click();
        next_tick().await;

        let state = holder.borrow().clone().unwrap();
        let key = diff_key();
        let occurrences = diff_occurrences(&state, &key);
        assert_eq!(occurrences.len(), 1);
        assert_eq!(occurrences[0].0, PaneId::Primary);
        assert!(!state.center_zone.with_untracked(CenterZoneState::is_split));

        let mut root = root_with_unstaged("/projects/a-long-common-workspace-name");
        root.files = ["one/new/", "two/new/"]
            .map(|path| ProjectGitFileStatus {
                relative_path: path.to_owned(),
                staged: None,
                unstaged: None,
                untracked: true,
            })
            .to_vec();
        state.git_status.update(|statuses| {
            statuses.insert(key.project_id.clone(), vec![root]);
        });
        next_tick().await;
        let folders = query_all(&container, ".gp-file-btn");
        assert_eq!(folders.len(), 2);
        for row in folders {
            assert_eq!(query(&row, ".gp-file-name").unwrap().inner_text(), "new/");
            row.click();
            next_tick().await;
        }
        for folder in ["one/new/", "two/new/"] {
            let tab = query_all(&container, ".tab")
                .into_iter()
                .find(|tab| tab.title().contains(folder))
                .expect("folder diff tab");
            assert!(tab.title().contains("a-long-common-workspace-name"));
            let label = query(&tab, ".tab-label").unwrap();
            let visible: String = label
                .inner_text()
                .chars()
                .take(legible_chars(&label))
                .collect();
            assert!(
                visible.contains(folder),
                "directory must be legible: {visible}"
            );
        }

        let mut root = root_with_staged("/repo");
        root.files = vec![ProjectGitFileStatus {
            relative_path: "retained".to_owned(),
            staged: Some(ProjectGitChangeKind::Deleted),
            unstaged: None,
            untracked: true,
        }];
        root.files
            .extend([" ", "  ", r"\x20"].map(|name| ProjectGitFileStatus {
                relative_path: name.to_owned(),
                staged: Some(ProjectGitChangeKind::Added),
                unstaged: None,
                untracked: false,
            }));
        state.git_status.update(|statuses| {
            statuses.insert(key.project_id.clone(), vec![root]);
        });
        next_tick().await;
        let icons: Vec<_> = query_all(&container, ".gp-file-btn[title='retained'] .gp-status-icon")
            .into_iter()
            .map(|icon| icon.inner_text())
            .collect();
        assert_eq!(icons, ["D", "?"]);
        for name in [r"\x20", r"\x20\x20", r"\\x20"] {
            let button = query_all(&container, ".gp-file-btn")
                .into_iter()
                .find(|button| button.title() == name)
                .expect("escaped path in tooltip");
            assert_eq!(query(&button, ".gp-file-name").unwrap().inner_text(), name);
            let row = button
                .parent_element()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap();
            assert_eq!(
                query(&row, ".gp-unstage-btn")
                    .unwrap()
                    .get_attribute("aria-label"),
                Some(format!("Unstage {name}"))
            );
        }
    }

    /// No draft review ⇒ the git panel shows no review status row: there is
    /// no active workspace draft to summarize.
    #[wasm_bindgen_test]
    async fn no_draft_shows_no_review_status_row() {
        let container = make_container();
        let _mounted = mount_git_panel(container.clone(), false);
        next_tick().await;

        assert!(
            query(&container, "[data-test=gp-review-status]").is_none(),
            "the review status row must not show without an active draft review"
        );
    }

    // The old test bounded only the header while twelve long findings made
    // the card taller than the entire Git dock. Bound the whole card, and
    // preserve access to the actions and findings in the main review surface.
    #[wasm_bindgen_test]
    async fn draft_keeps_git_compact_and_opens_full_review_controls() {
        ensure_styles_loaded();
        let container = make_container();
        record_bridge();
        container.style().set_property("width", "320px").unwrap();
        let mounted = mount_git_panel(container.clone(), true);
        let state = mounted.borrow().clone().unwrap();
        state.agents.update(|agents| {
            agents.push(crate::state::AgentInfo {
                owner: None,
                tyde_permissions: Default::default(),
                host_id: "h1".to_owned(),
                agent_id: AgentId("implementer".to_owned()),
                name: "Implementer".to_owned(),
                origin: protocol::AgentOrigin::User,
                backend_kind: protocol::BackendKind::Codex,
                workspace_roots: vec![],
                project_id: Some(ProjectId("proj-1".to_owned())),
                parent_agent_id: None,
                team_member_id: None,
                session_id: None,
                custom_agent_id: None,
                workflow: None,
                created_at_ms: 1,
                instance_stream: StreamPath("s".to_owned()),
                started: true,
                fatal_error: None,
                activity_summary: Default::default(),
                review_recipient: true,
            });
        });
        let finding_body = "Long review finding with actionable source context. ".repeat(80);
        state.reviews.update(|reviews| {
            let review = reviews.get_mut(&ReviewId("rev-1".to_owned())).unwrap();
            review.suggestions = (0..12)
                .map(|index| protocol::ReviewSuggestedComment {
                    execution_id: None,
                    audit: Vec::new(),
                    id: protocol::ReviewSuggestionId(format!("finding-{index}")),
                    location: review.comments[0].location.clone(),
                    anchor_status: protocol::ReviewAnchorStatus::Current,
                    body: finding_body.clone(),
                    rationale: None,
                    severity: protocol::ReviewSeverity::Warn,
                    state: protocol::ReviewSuggestionState::Pending,
                    reviewer_agent_id: AgentId("reviewer".to_owned()),
                    created_at_ms: 1,
                })
                .collect();
            review.ai_reviewer.status = protocol::ReviewAiReviewerStatus::Completed;
            review.ai_reviewer.rounds.push(protocol::ReviewRound {
                request_id: None,
                mode: Some(protocol::ReviewMode::ReviewTeam),
                id: "round-1".to_owned(),
                snapshot_id: Some("snapshot-1".to_owned()),
                scope: Default::default(),
                started_at_ms: 1,
                requested_by: Some(AgentId("requester".to_owned())),
                reviewers: vec![protocol::ReviewReviewerRun {
                    context_key: None,
                    reused_context: false,
                    reviewer_id: None,
                    target: None,
                    session_settings: Default::default(),
                    aspects: vec![protocol::ReviewAspectSnapshot {
                        id: "tests".to_owned(),
                        name: "Test quality".to_owned(),
                        description: "Catch regressions".to_owned(),
                        instructions: "Frozen original test instructions".to_owned(),
                    }],
                    name: "Test coverage · Codex".to_owned(),
                    backend_kind: protocol::BackendKind::Codex,
                    agent_id: Some(AgentId("reviewer".to_owned())),
                    status: protocol::ReviewAiReviewerStatus::Completed,
                    error: None,
                }],
                dispositions: Default::default(),
                delivery_error: None,
            });
            let round = review.ai_reviewer.rounds.last_mut().unwrap();
            let mut claude = round.reviewers[0].clone();
            claude.name = "Test coverage · Claude".to_owned();
            claude.backend_kind = protocol::BackendKind::Claude;
            claude.agent_id = Some(AgentId("claude-reviewer".to_owned()));
            round.reviewers.push(claude);
        });
        next_tick().await;

        let rows = query_all(&container, "[data-test=gp-review-status]");
        assert_eq!(rows.len(), 1, "exactly one review status row must render");
        let text = query(&container, "[data-test=gp-review-counts]")
            .expect("counts element present")
            .text_content()
            .unwrap_or_default();
        assert!(
            text.contains("1 comment"),
            "expected the workspace comment count in the row; got: {text}"
        );
        assert!(text.contains("12 AI"));
        let card = query(&container, "[data-test=gp-review-card]").expect("review card");
        let card_height = card.get_bounding_client_rect().height();
        web_sys::console::log_1(
            &format!("Git review card height with 12 long findings: {card_height}px").into(),
        );
        assert!(
            card_height > 0.0 && card_height <= 80.0,
            "The whole review card must stay compact, not just its header: {card_height}px"
        );
        assert!(
            !container
                .text_content()
                .unwrap_or_default()
                .contains(&finding_body),
            "Detailed findings belong in the main review tab, never the Git sidebar"
        );
        let select: web_sys::HtmlSelectElement =
            query(&container, "[data-test=review-submit-target]")
                .expect("The Git review card offers a recipient without opening the review")
                .dyn_into()
                .unwrap();
        assert_eq!(select.value(), "existing:implementer");
        let send = query(&container, "[data-test=review-send-btn]").expect("Git card Send");
        assert!(!send.has_attribute("disabled"));
        click(&send);
        next_tick().await;
        let sent = sent_lines_joined();
        assert!(
            sent.contains("/review/rev-1")
                && sent.contains("submit")
                && sent.contains("implementer"),
            "Send must submit the workspace review to the preselected agent; sent: {sent}"
        );
        let open = query(&container, "[data-test=gp-review-open]").expect("Open review button");
        assert_eq!(open.text_content().as_deref(), Some("Open review"));
        click(&open);
        next_tick().await;
        assert!(
            state
                .center_zone
                .with_untracked(|zone| zone.all_tabs().any(|(_, tab)| {
                    matches!(&tab.content, TabContent::Comments { host_id, project_id }
                if host_id == "h1" && project_id.0 == "proj-1")
                }))
        );
        let main = make_container();
        main.style().set_property("width", "1000px").unwrap();
        main.style().set_property("height", "800px").unwrap();
        let main_state = state.clone();
        let handle = mount_to(main.clone(), move || {
            provide_context(main_state);
            view! { <crate::components::review_view::ReviewCommentsSurface
            host_id="h1".to_owned() project_id=ProjectId("proj-1".to_owned()) /> }
        });
        let _main_mounted = Mounted::new(handle, ());
        next_tick().await;
        assert!(
            main.inner_text()
                .contains("Long review finding with actionable source context."),
            "Full findings must remain visible in the main review surface"
        );
        // History is intentionally collapsed; open it before asserting visible round text.
        let history = query(&main, ".review-history").unwrap();
        wasm_bindgen_test::console_log!(
            "Review history initially open={}",
            history.has_attribute("open")
        );
        click(
            history
                .query_selector("summary")
                .unwrap()
                .unwrap()
                .unchecked_ref(),
        );
        next_tick().await;
        assert!(history.has_attribute("open"));
        let groups = main
            .query_selector_all("[aria-label='Review aspect results']")
            .unwrap();
        assert_eq!(
            groups.length(),
            1,
            "Both independent reviewers must be grouped under their aspect"
        );
        let group = groups.item(0).unwrap().text_content().unwrap();
        assert!(
            group.contains("Test quality")
                && group.contains("Test coverage · Claude")
                && group.contains("Test coverage · Codex")
        );
        assert!(group.contains("Frozen original test instructions"));
        // Historical `deep` renders Review team; retain the exact completion count.
        assert!(
            main.inner_text()
                .contains("Review team · 2 of 2 reviewers completed")
        );
        click(
            &query(&main, "[data-test=review-actions-toggle]").expect("Review actions disclosure"),
        );
        next_tick().await;
        assert!(
            query(&main, "[data-test=review-run-ai]").is_some()
                && query(&main, "[data-test=review-submit-target]").is_some()
                && query(&main, "[data-test=review-send-btn]").is_some()
                && query(&main, "[data-test=review-clear-btn]").is_some(),
            "The main review surface retains the AI reviewer, send, and clear controls"
        );
        assert!(
            query(&container, "[data-test=review-run-ai]").is_none(),
            "Review controls must not crowd the Git file navigation"
        );
        let height = rows[0].get_bounding_client_rect().height();
        assert!(
            height > 0.0 && height <= 32.0,
            "the status header stays one line; got {height}px"
        );
    }

    /// A file with review comments shows a per-file "(N)" badge in the file
    /// list. `mount_git_panel` seeds one User comment on `src/foo.rs` in
    /// `/repo`; with the workspace summary carrying no per-file counts, the
    /// badge derives from the loaded review record, filtered to this root.
    #[wasm_bindgen_test]
    async fn file_row_shows_comment_count_badge() {
        let container = make_container();
        let _mounted = mount_git_panel(container.clone(), true);
        next_tick().await;
        next_tick().await;

        let badge = container
            .query_selector("[data-test=\"gp-file-comment-count\"]")
            .unwrap()
            .expect("a comment-count badge must render for a file with comments");
        let text = badge.text_content().unwrap_or_default();
        assert!(
            text.contains("(1)"),
            "badge must show the per-file comment count; got: {text}"
        );
    }

    /// No draft review ⇒ no per-file badges at all.
    #[wasm_bindgen_test]
    async fn file_row_has_no_badge_without_review() {
        let container = make_container();
        let _mounted = mount_git_panel(container.clone(), false);
        next_tick().await;
        next_tick().await;

        assert!(
            container
                .query_selector("[data-test=\"gp-file-comment-count\"]")
                .unwrap()
                .is_none(),
            "no comment-count badge without a draft review"
        );
    }

    /// A multi-root project renders exactly ONE review status row (not one
    /// per root), and its Open button opens the project-level (workspace)
    /// comments surface.
    #[wasm_bindgen_test]
    async fn review_status_open_opens_project_comments() {
        stub_recording_bridge();
        let container = make_container();
        let mounted = mount_git_panel_with_roots(
            container.clone(),
            true,
            vec![root_with_unstaged("/repo-a"), root_with_unstaged("/repo-b")],
        );
        next_tick().await;

        assert_eq!(
            query_all(&container, "[data-test=gp-review-status]").len(),
            1,
            "a multi-root project must render exactly one review status row"
        );

        click(&query(&container, "[data-test=gp-review-open]").expect("Open button"));
        next_tick().await;

        let state = mounted.borrow().clone().unwrap();
        let opened = state.center_zone.with_untracked(|cz| {
            cz.all_tabs().find_map(|(_, t)| match &t.content {
                TabContent::Comments { project_id, .. } => Some(project_id.clone()),
                _ => None,
            })
        });
        let pid = opened.expect("a workspace comments tab must open on Open");
        assert_eq!(
            pid,
            ProjectId("proj-1".to_owned()),
            "Open must show the project's workspace comments surface"
        );
    }

    /// The create flow (server echoes `ReviewListChanged` for a pending
    /// create) must NOT auto-open any review surface tab — it only releases
    /// the pending token. Driven through `dispatch_envelope` so no network is
    /// touched.
    #[wasm_bindgen_test]
    async fn create_flow_does_not_open_review_tab() {
        let container = make_container();
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;

        let state = holder.borrow().clone().unwrap();
        crate::dispatch::prime_host_for_tests(&state, "h1");
        let project_stream = StreamPath("/project/proj-1".to_owned());
        let bootstrap_env = Envelope::from_payload(
            project_stream.clone(),
            FrameKind::ProjectBootstrap,
            0,
            &ProjectBootstrapPayload {
                project: Project {
                    id: ProjectId("proj-1".to_owned()),
                    name: "proj".to_owned(),
                    source: ProjectSource::Standalone {
                        roots: vec![ProjectRootPath("/repo".to_owned())],
                    },
                    sort_order: 0,
                },
                file_list: ProjectFileListPayload {
                    incremental: false,
                    roots: vec![],
                },
                git_status: ProjectGitStatusPayload { roots: vec![] },
                review_summaries: vec![],
            },
        )
        .expect("synthetic ProjectBootstrap");
        crate::dispatch::dispatch_envelope(&state, "h1", bootstrap_env);

        let key = ("h1".to_owned(), ProjectId("proj-1".to_owned()));
        state.review_create_pending.update(|m| {
            m.insert(key.clone(), 1);
        });

        let env = Envelope::from_payload(
            project_stream,
            FrameKind::ProjectEvent,
            1,
            &ProjectEventPayload::ReviewListChanged {
                reviews: vec![draft_summary()],
            },
        )
        .expect("synthetic ReviewListChanged");
        crate::dispatch::dispatch_envelope(&state, "h1", env);

        let pending = state
            .review_create_pending
            .with_untracked(|m| m.get(&key).copied().unwrap_or(0));
        assert_eq!(pending, 0, "create-pending token must be released");
        let opened_surface = state.center_zone.with_untracked(|cz| {
            cz.all_tabs()
                .any(|(_, t)| matches!(t.content, TabContent::Diff { .. }))
        });
        assert!(
            !opened_surface,
            "ReviewListChanged must not auto-open a diff surface tab"
        );
        let known = state
            .review_summaries
            .with_untracked(|m| m.get(&ProjectId("proj-1".to_owned())).map(|v| v.len()))
            .unwrap_or(0);
        assert_eq!(known, 1, "the review summary should be recorded");
    }

    /// Regression: a fallback `ReviewCreate` resolves to an *existing* draft,
    /// and a `ProjectBootstrap` (reconnect / re-subscribe) folds that draft
    /// summary into `review_summaries` before the server's `ReviewListChanged`
    /// echo is handled. The echo then carries no *new* id, but the pending
    /// create token must still be released.
    #[wasm_bindgen_test]
    async fn create_flow_releases_pending_without_new_id() {
        let container = make_container();
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;

        let state = holder.borrow().clone().unwrap();
        crate::dispatch::prime_host_for_tests(&state, "h1");
        let project_stream = StreamPath("/project/proj-1".to_owned());
        let bootstrap_env = Envelope::from_payload(
            project_stream.clone(),
            FrameKind::ProjectBootstrap,
            0,
            &ProjectBootstrapPayload {
                project: Project {
                    id: ProjectId("proj-1".to_owned()),
                    name: "proj".to_owned(),
                    source: ProjectSource::Standalone {
                        roots: vec![ProjectRootPath("/repo".to_owned())],
                    },
                    sort_order: 0,
                },
                file_list: ProjectFileListPayload {
                    incremental: false,
                    roots: vec![],
                },
                git_status: ProjectGitStatusPayload { roots: vec![] },
                review_summaries: vec![draft_summary()],
            },
        )
        .expect("synthetic ProjectBootstrap");
        crate::dispatch::dispatch_envelope(&state, "h1", bootstrap_env);

        let key = ("h1".to_owned(), ProjectId("proj-1".to_owned()));
        state.review_create_pending.update(|m| {
            m.insert(key.clone(), 1);
        });

        let env = Envelope::from_payload(
            project_stream,
            FrameKind::ProjectEvent,
            1,
            &ProjectEventPayload::ReviewListChanged {
                reviews: vec![draft_summary()],
            },
        )
        .expect("synthetic ReviewListChanged");
        crate::dispatch::dispatch_envelope(&state, "h1", env);

        let pending = state
            .review_create_pending
            .with_untracked(|m| m.get(&key).copied().unwrap_or(0));
        assert_eq!(
            pending, 0,
            "create-pending token must release even with no new id"
        );
        let opened_surface = state.center_zone.with_untracked(|cz| {
            cz.all_tabs()
                .any(|(_, t)| matches!(t.content, TabContent::Diff { .. }))
        });
        assert!(
            !opened_surface,
            "ReviewListChanged must not auto-open a diff surface tab"
        );
    }

    /// Recording bridge stub: counts `invoke` calls (i.e. frame sends) in a
    /// global so a test can assert how many `ReviewSubscribe`s went out.
    fn stub_recording_bridge() {
        let _ = js_sys::eval(
            "(function(){ \
               window.__invoke_count = 0; \
               window.__TAURI__ = window.__TAURI__ || {}; \
               window.__TAURI__.core = window.__TAURI__.core || {}; \
               window.__TAURI__.core.invoke = function(){ window.__invoke_count++; return Promise.resolve(); }; \
               window.__TAURI__.event = window.__TAURI__.event || {}; \
               window.__TAURI__.event.listen = function(){ return Promise.resolve(function(){}); }; \
             })();",
        );
    }

    fn invoke_count() -> i32 {
        js_sys::eval("window.__invoke_count")
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as i32
    }

    /// Recording bridge that captures the serialized envelope `line` of every
    /// `send_host_line` invoke into `window.__sent_lines`.
    fn record_bridge() {
        let _ = js_sys::eval(
            "(function(){ \
               window.__sent_lines = []; \
               window.__TAURI__ = window.__TAURI__ || {}; \
               window.__TAURI__.core = window.__TAURI__.core || {}; \
               window.__TAURI__.core.invoke = function(cmd, args){ \
                 try { \
                   if (cmd === 'send_host_line' && args) { \
                     var line = (args.line !== undefined) ? args.line \
                       : (args.get ? args.get('line') : undefined); \
                     if (line !== undefined) { window.__sent_lines.push(line); } \
                   } \
                 } catch (e) {} \
                 return Promise.resolve(); }; \
               window.__TAURI__.event = window.__TAURI__.event || {}; \
               window.__TAURI__.event.listen = function(){ return Promise.resolve(function(){}); }; \
             })();",
        );
    }

    fn sent_lines_joined() -> String {
        js_sys::eval("(window.__sent_lines||[]).join('\\n')")
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default()
    }

    /// `subscribe_review_reactive` must retry reactively: it subscribes when
    /// the record is absent, stays quiet while it's present, and
    /// **resubscribes when the record is later lost**.
    #[wasm_bindgen_test]
    async fn hub_resubscribes_when_record_lost() {
        stub_recording_bridge();
        let review_id = ReviewId("rev-1".to_owned());
        let container = make_container();
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            let target: Memo<Option<(String, ReviewId)>> =
                Memo::new(move |_| Some(("h1".to_owned(), ReviewId("rev-1".to_owned()))));
            crate::components::review_view::subscribe_review_reactive(&state, target);
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;

        assert_eq!(
            invoke_count(),
            1,
            "the helper must subscribe while the record is absent"
        );

        let state = holder.borrow().clone().unwrap();
        state.reviews.update(|m| {
            m.insert(review_id.clone(), full_review());
        });
        next_tick().await;
        assert_eq!(
            invoke_count(),
            1,
            "no resubscribe should fire while the record is present"
        );

        state.reviews.update(|m| {
            m.remove(&review_id);
        });
        next_tick().await;
        assert_eq!(
            invoke_count(),
            2,
            "the helper must resubscribe after the record is lost"
        );
    }

    async fn sleep_ms(ms: i32) {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    /// A persistently-failing subscribe must NOT tight-loop: the first attempt
    /// fires, then retries are deferred behind a backoff timer.
    #[wasm_bindgen_test]
    async fn hub_subscribe_failure_backs_off_no_tight_loop() {
        let _ = js_sys::eval(
            "(function(){ \
               window.__invoke_count = 0; \
               window.__TAURI__ = window.__TAURI__ || {}; \
               window.__TAURI__.core = window.__TAURI__.core || {}; \
               window.__TAURI__.core.invoke = function(){ \
                 window.__invoke_count++; return Promise.reject('boom'); }; \
               window.__TAURI__.event = window.__TAURI__.event || {}; \
               window.__TAURI__.event.listen = function(){ return Promise.resolve(function(){}); }; \
             })();",
        );
        let container = make_container();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            let target: Memo<Option<(String, ReviewId)>> =
                Memo::new(move |_| Some(("h1".to_owned(), ReviewId("rev-1".to_owned()))));
            crate::components::review_view::subscribe_review_reactive(&state, target);
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());

        next_tick().await;
        next_tick().await;
        next_tick().await;
        assert_eq!(
            invoke_count(),
            1,
            "a failed subscribe must not re-issue immediately (tight loop)"
        );

        sleep_ms(400).await;
        let after = invoke_count();
        assert!(
            (2..=4).contains(&after),
            "backoff retry must fire but not tight-loop (got {after} attempts)"
        );
    }

    /// A subscribe that succeeded but never received a bootstrap must recover
    /// on reconnect: a disconnect clears the in-flight latch, and reconnect
    /// re-runs the effect and resubscribes.
    #[wasm_bindgen_test]
    async fn hub_resubscribes_on_reconnect() {
        stub_recording_bridge();
        let container = make_container();
        let holder: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            let target: Memo<Option<(String, ReviewId)>> =
                Memo::new(move |_| Some(("h1".to_owned(), ReviewId("rev-1".to_owned()))));
            crate::components::review_view::subscribe_review_reactive(&state, target);
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        assert_eq!(invoke_count(), 1, "initial subscribe");

        let state = holder.borrow().clone().unwrap();
        state.connection_statuses.update(|m| {
            m.insert(
                "h1".to_owned(),
                crate::state::ConnectionStatus::Disconnected,
            );
        });
        next_tick().await;
        assert_eq!(
            invoke_count(),
            1,
            "no subscribe should be sent while disconnected"
        );

        state.connection_statuses.update(|m| {
            m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
        });
        next_tick().await;
        assert_eq!(
            invoke_count(),
            2,
            "the helper must resubscribe after reconnecting"
        );
    }

    /// If the subscribe target temporarily becomes `None` after a subscribe
    /// that never received a bootstrap, the in-flight latch must be dropped so
    /// the same target reappearing resubscribes.
    #[wasm_bindgen_test]
    async fn subscribe_resubscribes_when_target_disappears_and_returns() {
        stub_recording_bridge();
        let container = make_container();
        let holder: Rc<RefCell<Option<RwSignal<Option<(String, ReviewId)>>>>> =
            Rc::new(RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            let target_sig: RwSignal<Option<(String, ReviewId)>> =
                RwSignal::new(Some(("h1".to_owned(), ReviewId("rev-1".to_owned()))));
            let target: Memo<Option<(String, ReviewId)>> = Memo::new(move |_| target_sig.get());
            crate::components::review_view::subscribe_review_reactive(&state, target);
            *holder_for_mount.borrow_mut() = Some(target_sig);
            provide_context(state);
            view! { <div></div> }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;
        assert_eq!(invoke_count(), 1, "initial subscribe");

        let target_sig = holder.borrow().clone().unwrap();
        target_sig.set(None);
        next_tick().await;
        assert_eq!(invoke_count(), 1, "no subscribe while the target is None");

        target_sig.set(Some(("h1".to_owned(), ReviewId("rev-1".to_owned()))));
        next_tick().await;
        assert_eq!(
            invoke_count(),
            2,
            "the same target reappearing must resubscribe"
        );
    }
}
