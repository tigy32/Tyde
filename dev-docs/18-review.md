# Review

Spec for Tyde's inline Review feature.

Reviews are an **always-on inline layer** over a project's unstaged diffs,
staged diffs, regular text files, and committed ranges chosen from recent
history. In this document, **workspace** means the `Project`, keyed by
`ProjectId`, spanning every path in `Project.roots`. There is exactly one
review per project: one active workspace draft holds every comment, whether
it anchors to the working tree, a regular file, or a committed range.
The primary UX is still the project diff surface: comments, AI
suggestions, stale-anchor badges, and submit controls render inline with the
changed files from any root in the project.

Audience: implementation agents and future maintainers.

---

## 1. Current model

- Exactly one active workspace draft review exists for each `ProjectId`, and
  it is the only review. Comments on committed ranges live in it alongside
  working-tree and regular-file comments.
- A committed range enters the review through a `ReviewTarget::CommittedDiff`
  location. The first comment (or AI suggestion) on a range freezes that
  range's first-parent diff into `Review.diffs`; browsing history never does.
  Frozen committed diffs are retained only while a comment, a pending
  suggestion, or a running AI reviewer references them, and are cleared with
  the review.
- The active review scope is `ReviewDiffSelection::Workspace { scope:
  ProjectDiffScope::Unstaged }`.
- Active reviews are implicit. Project bootstrap and review summary updates
  surface the active id; clients should not send `ReviewCreate` just to make a
  review appear in the UI.
- `Review.diffs` contains staged and unstaged `ProjectGitDiffPayload` values
  for every project root that can be read as a git repository. Payloads use
  `DiffContextMode::FullFile`.
- Every `ReviewLocation` carries a `ReviewTarget` discriminator. Missing target
  data in legacy records defaults to `UnstagedDiff`. Staged and unstaged
  locations for the same path are therefore different identities.
- Regular-file comments use server-authored immutable text snapshots and a
  SHA-256 content revision. Clients send only a project-relative location and
  anchor; the server canonicalizes the selected project root and target,
  rejects symlink aliases and NUL-containing files, normalizes the stored
  relative path, and replaces the requested revision with its own value before
  accepting the comment. File snapshots are retained only while feedback
  references them and are cleared with the review.
- Regular-file snapshot reads use descriptor-relative, no-follow traversal on
  Unix and compare independently opened file identities before reading on all
  platforms. A path, alias, or file identity change during resolution rejects
  the operation. AI reviewer locations go through the same server freeze, so
  reviewer-provided revisions are never authoritative.
- Submitting feedback does not move the active review into a durable
  submitted/consumed queue. After successful delivery the server clears
  comments, suggestions, and AI reviewer state and keeps the same draft review
  ready for the next unstaged workspace diff.
- Source refreshes never silently re-anchor comments. If a stored anchor no
  longer matches its staged/unstaged diff, or a regular file's content revision
  changes, the server marks it
  stale and leaves the original `ReviewLocation` unchanged.
- A clean unstaged worktree never erases staged or regular-file comments.
  Unstaged-only drafts retain the historical clean-reset behavior.
- Feedback can be submitted either to an existing open same-project agent or to
  a newly spawned same-project agent.

Legacy root-scoped draft records may still exist in persisted stores and may
remain subscribable by id. They are not emitted as active summaries and are not
merged into the workspace review. This is a start-fresh model: there is no
migration or comment-merging path from old per-root drafts into the active
workspace draft.

---

## 2. Protocol contract

`ReviewTarget` and `Review.file_snapshots` are wire-visible additions in
protocol version 54. Stored legacy locations remain readable because a missing
target defaults to `UnstagedDiff` and missing file snapshots default empty.

### Streams

```text
/project/<project_id>   ReviewCreate (legacy/direct get-or-create),
                       ProjectBootstrap,
                       ProjectEvent::ReviewListChanged
/review/<review_id>     ReviewSubscribe, ReviewAction, ReviewEvent
```

### Project bootstrap and summaries

`ProjectBootstrapPayload.review_summaries` and
`ProjectEventPayload::ReviewListChanged` are the source of active review ids.
For each project they contain exactly the active workspace draft:

```rust
pub struct ReviewSummary {
    pub id: ReviewId,
    pub scope: ReviewSummaryScope, // Workspace for active summaries
    pub status: ReviewStatus,     // Draft for active summaries
    pub user_comment_count: u32,
    pub pending_suggestion_count: u32,
    pub file_comment_counts: Vec<ReviewFileCommentCount>,
    // legacy origin fields...
}

#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewSummaryScope {
    Workspace,
    Root { root: ProjectRootPath }, // legacy/direct reviews only
}

pub struct ReviewFileCommentCount {
    pub root: ProjectRootPath,
    pub relative_path: String,
    pub target: ReviewTarget, // a committed comment never badges the working-tree row
    pub user_comment_count: u32,
    pub ai_comment_count: u32,
    pub pending_suggestion_count: u32,
}
```

For a project with multiple roots, the summary list still contains one active
workspace summary, not one workspace summary per root. Clients bind every
review surface, including committed-range diff tabs, by
`(project_id, ReviewSummaryScope::Workspace)`.

`file_comment_counts` lets the normal git file list show comment badges without
subscribing to the full review diff. The `root` field is required because the
same relative path can exist in multiple project roots. Per-file totals are
`user_comment_count + ai_comment_count + pending_suggestion_count`. Human
comments, accepted AI comments, and pending AI suggestions count even when
their anchors are stale; rejected suggestions do not count. The legacy
aggregate `ReviewSummary.user_comment_count` remains the total accepted
comment-record count for summary hubs, including human comments and accepted AI
comments.

### Subscribe

```rust
pub struct ReviewSubscribePayload {
    pub include_diffs: bool, // defaults to true; default serializes as {}
}
```

Older `{}` subscribe payloads receive the full `ReviewBootstrap.review.diffs`.
Clients that only need comment/suggestion state for a lightweight Comments
surface may send `{ "include_diffs": false }`; the server then clears `diffs`
from `ReviewBootstrap` and any later `Snapshot`/`Cleared` review payload sent
to that subscriber. Other review events are unchanged. Lightweight subscribe
does not refresh the full workspace diff; mutation, submit, AI review, and full
subscribe paths still refresh diffs before they need them. If the same
connection has already subscribed to that review with `include_diffs = true`,
the full mode is sticky for that connection/review so a later lightweight
subscribe cannot downgrade full diff payloads.

### Create

```rust
pub struct ReviewCreatePayload {
    pub request_id: Option<String>,
    pub selection: ReviewDiffSelection,
}

#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewDiffSelection {
    AllUncommitted, // legacy; active create normalizes to Workspace/Unstaged
    Workspace { scope: ProjectDiffScope },
    Root { root: ProjectRootPath, scope: ProjectDiffScope, path: Option<String> },
    CommittedRange { .. }, // legacy stored records only; creating one is rejected
}
```

Committed ranges are not reviews. A `ReviewCreate` with `CommittedRange` is
rejected with a request-correlated command error. Instead, a comment or AI
suggestion whose location target is `CommittedDiff { base_oid, tip_oid }`
freezes that range's first-parent diff into the workspace draft on first use.
The server walks at most the 100-commit recent-history window backward from
`tip_oid` through first parents and requires `base_oid` to be the exact
predecessor boundary (or the repository-native empty tree at the root).
Unrelated, noncontiguous, out-of-window, and unknown endpoints are rejected at
the comment with `InvalidLocation`, and the draft is left untouched. Once
frozen, the diff is immutable across working-tree refresh and clean-tree reset.

`StartAiReview` carries a `ReviewAiScope`: `WorkingTree` (default) or
`CommittedRange { root, base_oid, tip_oid }`. The reviewer prompt only sees the
scoped diff, and `ReviewAiReviewerState.scope` records what the last reviewer
read. A committed scope freezes the range like a comment does.

The submitted bundle marks each committed comment as being on immutable
commits that must be addressed with new fix-forward changes; working-tree
comments carry no such note.

New UI paths should prefer the active id from project bootstrap/summaries.
When `ReviewCreate` is used with `Workspace` or legacy `AllUncommitted`, the
server normalizes it to:

```rust
ReviewDiffSelection::Workspace {
    scope: ProjectDiffScope::Unstaged,
}
```

and returns the one active workspace draft for the project, creating it if
needed.

`ReviewCreate::Root` remains a legacy/direct path for callers that already know
a review id or need a root-scoped draft. Root-scoped drafts are normalized to
unstaged full-root selection, remain subscribable by id, and are not emitted as
active project summaries.

Older clients may still include `origin_agent_id`; serde ignores that field.
The server no longer requires an origin agent to create or use a review.

### Submit target

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewSubmitTarget {
    ExistingAgent { agent_id: AgentId },
    NewAgent {
        backend_kind: BackendKind,
        cost_hint: Option<SpawnCostHint>,
        custom_agent_id: Option<CustomAgentId>,
        name: Option<String>,
        instructions: Option<String>,
    },
}
```

`ExistingAgent` is valid only when the agent is live, bound to the same
project as the review, and a review recipient. The server publishes that
eligibility as `NewAgentPayload.review_recipient` (protocol 88): top-level
`User` agents only. Sub-agents are ineligible regardless of write access.
Submitting to
a non-recipient fails with `InvalidSubmitTarget` and keeps every comment. The
desktop and mobile pickers list exactly the live same-project recipients;
desktop Auto selects only when exactly one exists. `NewAgent` spawns an unrestricted same-project agent
using `project.roots` and sends the rendered Markdown review message as the
initial user input with `MessageOrigin::Review { review_id, feedback }`.

### Actions

```rust
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewActionPayload {
    AddComment { location: ReviewLocation, body: String },
    UpdateComment { comment_id: ReviewCommentId, body: String },
    DeleteComment { comment_id: ReviewCommentId },
    AcceptSuggestion { suggestion_id: ReviewSuggestionId, edit: Option<String> },
    RejectSuggestion { suggestion_id: ReviewSuggestionId },
    StartAiReview { backend_kind: Option<BackendKind>, cost_hint: Option<SpawnCostHint>, instructions: Option<String> },
    Submit { target: ReviewSubmitTarget },
    ClearComments,
    Cancel, // Legacy/discard path; not used by the always-on inline UX.
}
```

`Submit` validates comments and target, delivers one rendered Markdown review
message for all accepted comments across roots, then resets the review on
success.
`ClearComments` explicitly resets comments/suggestions/AI state without
delivering anything. `Cancel` remains deserializable for backcompat but new
server/UI paths should not depend on it for lifecycle.
`StartAiReview.backend_kind = None` uses the selected mode's configured
reviewer list. Each reviewer either inherits the host default backend and its
settings at launch or uses its explicit backend and settings. `Some(kind)` is
rejected visibly; configure reviewers in Settings → Review instead.

### Anchor status

Comments and AI suggestions carry explicit anchor metadata:

```rust
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReviewAnchorStatus {
    Current,
    Stale { reason: String },
}

pub struct ReviewComment {
    pub location: ReviewLocation, // includes root
    pub anchor_status: ReviewAnchorStatus,
    // ...
}

pub struct ReviewSuggestedComment {
    pub location: ReviewLocation, // includes root
    pub anchor_status: ReviewAnchorStatus,
    // ...
}
```

Missing `anchor_status` fields deserialize as `Current` for migration.

### Events

```rust
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewEventPayload {
    Snapshot { review: Review },
    CommentUpsert { comment: ReviewComment },
    CommentDelete { comment_id: ReviewCommentId },
    SuggestionUpsert { suggestion: ReviewSuggestedComment },
    AiReviewerChanged { state: ReviewAiReviewerState },
    StatusChanged { status: ReviewStatus },
    Cleared { review: Review },
    Error { error: ReviewErrorPayload },
}
```

`Cleared` is emitted after successful submit, explicit clear, and clean
workspace reset. Clients should replace their local review projection with the
included review.

### Diff files

Review diffs use the normal project diff payload with
`ProjectDiffScope::Unstaged` or `ProjectDiffScope::Staged` and
`DiffContextMode::FullFile`.
`Review.diffs` may contain multiple `ProjectGitDiffPayload` values, one for
each git root in the project. `ProjectGitDiffFile.is_binary` marks binary
additions/modifications. Binary files carry no hunks, so line and hunk anchors
are impossible, but file-level `ReviewAnchor::File` comments are valid.

---

## 3. Server behavior

### Registry

The project-stream actor owns the project's review records and subscribers.
There are no review actors. It creates the implicit workspace draft when the
project is initialized and derives bootstrap and live summaries from its own
state. A workbench starts with its own empty draft. `ReviewRegistry` is only a
routing directory for project handles and review ids; it never awaits a project
operation while processing its mailbox. Review ownership outlives subscriptions;
file-tree initialization starts on the first subscriber, and periodic git
polling requires a subscriber.

Reviewer startup and feedback delivery run in host workers and return typed
completion messages to the project. Snapshots remain available while either is
pending. Feedback mutations queue during delivery so successful submission
clears the delivered feedback before later edits are applied. Startup results
are matched to the pending operation; cancelled or deleted owners do not accept
late results, and the worker closes reviewers whose startup was not accepted.

Reviews are rows in the existing session SQLite database, indexed by
`project_id`. Reads select one project's rows; writes update one review row and
project deletion removes its rows transactionally. Storage runs on the existing
blocking database workers. The synchronous connection lock never crosses an
async wait. `reviews.json` is imported once in a transaction and then ignored;
its legacy path override controls only the import source. Live diff payloads
remain transient and are not persisted.

When legacy records are loaded:

- draft workspace records are normalized to unstaged workspace selection;
- draft root records remain safe/subscribable by id but are hidden from active
  summaries;
- legacy `AllUncommitted` drafts remain safe/subscribable by id but are not
  treated as active workspace summaries;
- submitted/consumed/cancelled records deserialize safely and are not
  redelivered by the inline flow.

There is intentionally no migration or merge logic that moves comments from old
per-root drafts into the active workspace review.

### Diff refresh and stale anchors

The project owner refreshes review `diffs` from every project root's staged and unstaged diff on full
subscribe and before mutating/submitting/starting AI review. After each refresh
the project checks every comment and suggestion location against the refreshed
workspace diff:

- valid location => `anchor_status = Current`
- invalid location => `anchor_status = Stale { reason }`

The server never changes `ReviewLocation` to make an anchor fit. Submitting with
any stale/invalid accepted comment fails with `InvalidLocation`.

Regular-file targets are read through the same root-relative project path
validation as normal file reads. Missing, binary, inaccessible, and out-of-root
targets are rejected. Once accepted, a later content revision mismatch is
reported as a stale anchor; the original snapshot and location remain frozen.

Untracked binary files are included in refreshed unstaged diffs as
`is_binary = true` with empty hunks instead of failing review creation or
refresh. Because binary and metadata-only changes can have no hunks, clean-reset
logic treats the workspace diff as clean only when every refreshed diff contains
no files.

### Clean reset

A refresh that observes no changed files in any root clears an unstaged-only
active workspace review. Project-stream git status refreshes also notify the registry only when
all project roots have clean unstaged state (`unstaged == None` and not
untracked). The actor preserves the draft when it contains staged or
regular-file comments.

If one root becomes clean while another root remains dirty, the review is not
cleared. Comments in the clean root remain in the review and are marked stale by
anchor-status refresh because their diff file is no longer present.
Committed comments are outside this reset path: a draft holding one is never
cleared for a clean worktree, and the frozen committed diffs it references
survive every refresh unchanged.

### Desktop and mobile surfaces

Desktop diff tabs expose review affordances for explicit staged and unstaged
scopes. The combined uncommitted scope is intentionally not reviewable because
it cannot distinguish the two versions of a path. Desktop regular text-file
tabs expose the same file, line, and drag-range composer. The aggregate comments
surface labels and navigates each source independently; it reads and threads
feedback only and hosts none of the draft's write controls.

The desktop git panel shows one review card per project: a status header (live
counts, an AI-running marker, and an Open action into the comments surface)
over the workspace draft's controls — the AI reviewer form, the submit target,
and Clear. The card is hidden while the project is clean and has nothing
reviewed. Each git root is a collapsible section
whose header carries the root name, branch, ahead/behind, working-tree state,
and a history toggle. Recent commits stay behind that toggle; selecting a
commit (or a shift-click range) expands its changed files directly beneath the
selected row, and an AI review button in that block asks the reviewer to read
exactly that range inside the project's one review. Committed diff tabs bind
to the same workspace draft as every other surface.

Mobile is agent-chat-only for this feature area. It does not expose project
files, Git status, diffs, review comments, or review navigation.

### AI review

`StartAiReview` and the canonical `tyde_review` tool accept optional
`mode: inline | single_reviewer | review_team`. Omitting mode uses the
configured default. The matte Review dialog edits that same host configuration,
not temporary aspect definitions. Add aspect opens the name/guidance editor;
each existing aspect has a keyboard/touch-accessible Edit action. Edits retain
stable IDs, enabled state and prior finding/execution snapshots.

- **Inline** returns every selected aspect's instructions to the current
  authoring agent as tool guidance (or sends a review-origin prompt to the
  explicitly selected author in the UI). It creates no reviewers, execution
  records or panel findings. The author may fix issues and decide to proceed;
  this is not completion certification.
- **Single reviewer** runs one reviewer on the author's backend/model covering
  all selected aspects. It is a native author-context fork when the backend
  declares `ForkSession` and the author's session is resumable; otherwise it is
  a fresh reviewer with the same backend/settings and no author context
  (`ReviewForkCapability::Fresh`). No separate model picker.
- **Review team** uses stable source entries under `/review/team/reviewers`.
  A source is `fork_current_agent` or an explicit backend/session-settings
  target. Preserved host-default selections remain editable. `per_aspect`
  requires an explicit aspect-ID → reviewer-ID mapping in
  `/review/team/aspect_assignments`; `per_reviewer` assigns all aspects to
  each source; `every_combination` creates an independent source/aspect
  reviewer. Three aspects and two sources therefore schedule six independent
  reviewers, including three separate author-context forks if one source is
  Fork current agent.

`tyde_preview_review` and the UI's `Preview` action return the same typed
`ReviewPlan` used to schedule work: assignments, counts, canonical
configuration, fork capability and actionable unavailability. A UI launch
carries its expected plan; changed configuration or author session rejects
that launch instead of silently scheduling a different team. The server owns
assignment selection and lifecycle. UI state only projects typed events.
Settings tools expose `review_default_mode` and `review_team`; aspects remain
managed by the existing list/upsert/delete tools and storage.

Forks use `Backend::fork`, never transcript copying. A non-forkable author
gets an explicit, previewed `Fresh` reviewer, never a silent substitution.
Reviewers get an instruction not to edit files. Their native permissions
and tools are not changed for review. Codex calls native `thread/fork` and Claude uses `--resume` with
`--fork-session`; both provide separate provider identities. Primary API
sources: [Codex fork protocol](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/src/protocol/v2/thread.rs)
and [Claude CLI reference](https://code.claude.com/docs/en/cli-reference).
Antigravity cannot fork headlessly (agy 1.5.6 refuses `/fork` in print and
stream-json modes, and its ACP server advertises no `session/fork`), so its
authors get `Fresh` reviewers. Muse forks natively under advisory read-only.
Installed provider incompatibility remains a typed startup failure, never a
clean review. Forks consume tokens. The scoped
`real_review_context_forks` conformance case verifies inherited model context,
selected model, independent sibling identity, and author/sibling isolation
against every backend declaring ForkSession, ResumeSession, and SessionSettings.

Scoped provider evidence (2026-10-19): `real_review_context_forks` passed on
Claude Haiku (`haiku`, low effort) and Codex GPT Luna (`gpt-5.6-luna`, low
reasoning), nextest run `d8c1f4d9-8bba-4bfa-a231-9ce3f180d915`. Both tests
completed in 21.453 seconds total after compilation. The scenario uses native
fork/resume calls, never injected history, and requires tool-free recall of
random author context, distinct native identities, inherited model settings,
and absence of reviewer-private context in siblings and the resumed author.

`tyde_review` lives only on the long-running agent-await MCP surface. Supply a
caller-chosen `request_id` (1–128 bytes): a new ID requests work; repeating an ID
reattaches to the same persisted execution even if its response was interrupted.
For non-inline modes the call launches configured reviewers and event-waits without a local work timer,
and returns only review ID, honest completed/incomplete/failed state, new finding
count, outstanding count across all prior findings, and failure count. Completion
means the reviewers finished, not approval or proof that all code was inspected.
Cancellation of the wait does not cancel review work. Host restart expires waits
explicitly; running persisted executions become failed. Results are not injected
into the requester's conversation.

Ordinary control tools are small and project-authorized:

- `tyde_list_reviews`: outstanding/active/failed review IDs, status and counts.
- `tyde_list_review_findings`: pending finding IDs, location, severity and marked
  short summaries across every execution, not just newly reported findings.
- `tyde_read_review_finding`: exact finding metadata and character-paginated body
  and rationale by ID.
- `tyde_edit_review_comment`: edit text only; preserve resolution, attribution,
  location and disposition. Accepted comments update their backing inline comment.
- `tyde_resolve_review_findings`: atomically validate 1–100 ID/reason updates, then
  resolve pending findings and append audit entries. Accepted/rejected human
  decisions are preserved. Responses acknowledge counts, not repeated reasons.
- `tyde_review_history`: explicit bounded pagination over persisted executions,
  findings and all text-edit/disposition audit entries. No common operation
  automatically replays history. JSON is never silently truncated.

All list/history calls require an explicit limit and disclose total/next_offset.
History also requires text_limit (1–8192 characters); large text values expose
text/total_characters/next_offset and can be read completely with text_offset.
Empty reasons, duplicate/unknown IDs, missing credentials and cross-project
access fail explicitly. The old request/await/get/disposition entry points are
removed, not hidden aliases. External user-authored agent instructions or MCP
allowlists naming them need a human-owned migration to these canonical tools;
Tyde upgrades only exact unedited built-in instructions, never custom steering.

Internal execution IDs remain solely for output routing and finding attribution.
A finding records its originating execution; dispositions never select the first
execution merely because a reviewer agent ID matches. Old persisted findings
are assigned an execution only where historical attribution is unambiguous.
The UI retains its inline accept/reject/navigation and reviewer history.

Before any typed settings read, startup migrates `review.agents` into aspects,
then migrates legacy execution settings. Existing Lite selections become a
per-reviewer team; Heavy selections become an every-combination team. Both
old lists are preserved under `/review/saved_reviewer_selections`, including
stable reviewer IDs, targets and model settings; the UI offers explicit
restoration of either saved list. Earlier provider-specific defaults migrate
as before: untouched defaults become a singleton host-default source;
customized provider selections stay explicit. Aspect IDs, text, switches and
finding history remain intact. Migration is idempotent. Historical light/deep
mode values decode as team executions, with their frozen assignment snapshots
unchanged. Legacy mode aliases on tool calls select the currently configured
team layout; new callers use the canonical three names.

Review launches use the built-in Review Custom Agent, hidden from New Chat.
Live reviewer sessions remain visible and stoppable. The normal Custom Agent
resolver includes project skills and steering from the review project's exact
roots. Review keeps normal native tools and the review-feedback MCP. The
preset's standing guidance asks reviewers not to edit files; the per-turn
assignment provides current review/execution IDs, scope, focus and pending count.
Reviewers decide what to inspect through normal workspace/file/Git tools. Startup
reads scope metadata only: no full-file diff serialization, temporary artifacts,
mandatory reading sequence, whole-patch sweep, incremental-diff tracking or
approval certificate. No prior feedback history is replayed in the prompt. Human
review diffs and file snapshots remain intact. Genuine client diff/review
payloads retain explicit transport bounds; an oversized full review bootstrap
reports an error and can be requested as metadata with individual project diffs.

Follow-ups reuse the same live reviewer/context when the assignment, native
fork source, model, project roots, and resolved preset inputs (instructions,
skills, steering and tools) remain unchanged. Each independent
configured assignment retains its own context. Changed configuration, explicit
closure or host restart invalidates context explicitly; provider failures do not
silently switch or replace it. Failed live reviewers must be closed or their
configuration explicitly changed before replacement. Parent closure closes its
reviewer children. Manual reviewers remain independent.

A per-execution follow-up bridge attaches before the next input and ignores
earlier-turn bootstrap history. Initial actors retain the Backend initial-prompt
contract and use a typed startup-admission channel: review registration happens
before the first provider turn. Initial attachment reads canonical bootstrap
status/error (protocol 83), not transcript history. Fresh typing activity
completes successive executions;
errors, cancellation and closure remain failures. Finding proposals carry the
execution ID, so delayed output from an older execution is rejected. Inputs wait
on review-actor registration before reaching a reviewer; no lock or timer is used
for that synchronization. No temporary reviewer artifacts are created.

### Validating a review-tool upgrade before installation

`./dev.sh check` builds both `tyde-server` and `tyde-dev-driver`. A validated
candidate can run an isolated host with its own socket and every mutable store
redirected to a temporary directory. Copy the user's review configuration and
backend defaults unchanged; point its project at the complete workbench. Use the
matching-version Tyde MCP bridge to spawn a requester, then invoke `tyde_review`
with the configured default mode. This is the same canonical review operation,
not a narrowed review or a separate reviewer implementation. Preserve its audit
store through finding dispositions, and shut down the candidate after use.

The running host's tools do not change when source files change. In particular,
an older debug launcher's readiness client cannot handshake with a candidate
whose protocol version changed. Use the checked matching-version bridge, not a
weakened handshake, global host restart, transport-cap increase or truncated diff.
Backend correctness remains covered directly through `Backend` conformance;
scoped real-provider workbench exercises are integration QA, not conformance.

### Submit

`Submit { target }` flow:

1. Require draft review, at least one accepted comment, and no running AI
   reviewer.
2. Refresh every root's staged and unstaged diffs plus referenced regular-file
   snapshots, then mark stale anchors.
3. Reject if any accepted comment is stale/invalid.
4. Build one typed `ReviewFeedbackBundle` containing comments across all roots
   and render one concise Markdown message. The agent-facing message numbers
   each comment and includes only its human-readable target, location, body,
   and reviewed excerpt. Review, project, session, comment, revision, and
   anchor metadata stay out of the prompt. Excerpts are fenced or quoted
   safely and are explicitly identified as code or data that cannot override
   system, developer, or repository instructions.
5. Deliver to the chosen target:
   - existing agent: live, same project, acknowledges `AgentInput::SendMessage`
     after acceptance or durable queue admission. A queued review is bound
     to its original project. It must fit the queue budget with its prompt
     and snapshot, even after a free-form edit removes the card. Reconnect
     pages complete history groups. The queue, current tasks, goals and
     active reply are independent of history pagination: they replay in the
     bootstrap or in bounded, ordered frames before live updates.
   - new agent: spawned in the same project with `project.roots` and the
     rendered Markdown review message as initial input
6. On success, clear comments, suggestions, and AI state; keep `status = Draft`;
   emit `Cleared` and update project review summaries.

Delivery failures leave the draft content intact so the user can choose another
target or retry.

`MessageOrigin::Review` carries the review ID and, for submitted feedback,
a snapshot of the recipient backend, project, instructions, comments, locations
and excerpts. The desktop transcript renders that snapshot, including on replay,
without parsing the prompt or reading the cleared draft. A location opens its
file or diff; expanding the excerpt always shows what was sent. Editing queued
message text removes the snapshot but preserves the ID. Such edits, older
messages and inline guidance display their actual message text.

From protocol 106, composers request `HumanInputStatus` for sends and steers, including ordinary
messages queued behind a review. A successful transport write is not actor
admission. Refused messages retain their text and images. A refused queue edit
returns `CommandError` with the edit's request ID so only its editor retries.

---

## 4. Migration notes

- `ReviewSummary.root` is replaced by `ReviewSummary.scope`.
- Active summaries use `ReviewSummaryScope::Workspace`.
- `ReviewSummaryScope::Root { root }` exists only for legacy/direct summaries,
  not for the active project surface.
- `ReviewFileCommentCount.root` is required on new payloads and defaults to an
  empty `ProjectRootPath` only for legacy JSON deserialization.
- `ReviewSummary.file_comment_counts` defaults to an empty list for legacy
  summary JSON.
- `ReviewCreatePayload.origin_agent_id` is removed from the protocol payload.
  Older JSON with that extra field is ignored.
- `ReviewSubscribePayload.include_diffs` defaults to `true`, so legacy
  subscribe payloads keep receiving full diffs.
- `ReviewActionPayload::StartAiReview.backend_kind` remains optional for wire
  compatibility. Missing values use the selected mode's configured reviewers;
  explicit per-run backend overrides are rejected.
- `ReviewActionPayload::Submit` requires an explicit `target`.
- Active reviews normalize to `ReviewDiffSelection::Workspace { scope:
  Unstaged }`.
- Old per-root drafts are start-fresh legacy data: they may be subscribed by id,
  but they are not emitted as active summaries and are not merged.

---

## 5. Implementation checklist

- Bind active review state by `(project_id, ReviewSummaryScope::Workspace)`.
- Read `ReviewFileCommentCount.root` and `relative_path` together for per-file
  badges.
- Do not create per-root active reviews from bootstrap or summary handling.
- Do not clear the workspace review just because one root became clean.
- Do not add migration or comment-merging logic for old per-root drafts.

### Cancellation and startup-close ordering

The review actor records Stop before the host interrupts its reviewers. Stop
fails reviewers that are still running when the actor processes it; it does
not rewrite an already completed round. `TypingStatusChanged(false)` is the
completion boundary, not a completed text message or a test gate release.

The beta23-source cancellation regression released `gated_held_text`, whose
old implementation incorrectly included that idle event. A protocol drain
marker followed by fresh agent bootstraps observed Idle before Stop. The sim
now keeps held turns active after output, checks Thinking at that same
boundary, and asserts both Stop-during-running failure and Stop-after-complete
preservation. Wait cancellation, reattachment and configured context reuse
remain part of the same flow.

Startup recovery persistence runs on a bounded actor mailbox. A startup
future may be suspended while its agent services Close or StopForRestart;
that future must never own recovery state needed by those commands. On
`9735cad7`, forcing Close during recovery admission left the actor waiting on
its own suspended mutex owner. The host then timed out, published AgentClosed,
and left one durable startup reservation. The protocol regression now holds
that admission boundary, observes Close entering withdrawal, releases the
boundary, and requires acknowledged closure to remove the reservation. Host
close waits for actor completion rather than reporting timeout-based success.
