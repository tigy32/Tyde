# Projects

This document specifies project modeling in Tyde2.

It builds on:

- `01-philosophy.md` for the architecture constraints
- `02-protocol.md` for framing and stream rules
- `03-agents.md` for agent lifecycle
- `05-session-resume.md` for persisted session metadata

---

## 1. Goals

We want a first-class server-owned concept of a **project**:

- A project is a named place an agent works in.
- A project has one stable identity and one explicit set of git roots.
- The server persists projects on disk.
- The server replays existing projects to new host subscribers.
- Live project changes are broadcast to every connected host stream.
- Spawning or resuming an agent may explicitly associate that live agent with a
  project.

This is not a frontend cache. Projects are part of the server's state model.

---

## 2. Data Model

Projects are protocol types, not ad hoc server-only structs.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub roots: Vec<String>,
}
```

Rules:

- `id` is server-generated UUID text.
- `name` is user-provided and must be non-empty.
- `roots` is the explicit list of git roots for the project.
- `roots` must contain at least one entry.
- `roots` must not contain empty or duplicate entries.

Projects are stored at `~/.tyde/projects.json`.

The store is server-owned and authoritative. If the file is invalid, loading
fails loudly. We do not silently recover with empty state.

---

## 3. Protocol Additions

### 3.1 Input events

All project mutation inputs are sent on the host stream.

```rust
pub enum FrameKind {
    ProjectCreate,
    ProjectRename,
    ProjectAddRoot,
    ProjectDelete,
    ProjectNotify,
}
```

Payloads:

```rust
pub struct ProjectCreatePayload {
    pub name: String,
    pub roots: Vec<String>,
}

pub struct ProjectRenamePayload {
    pub id: ProjectId,
    pub name: String,
}

pub struct ProjectAddRootPayload {
    pub id: ProjectId,
    pub root: String,
}

pub struct ProjectDeletePayload {
    pub id: ProjectId,
}
```

### 3.2 Output event

The server emits one host event shape for both replay and live updates:

```rust
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectNotifyPayload {
    Upsert { project: Project },
    Delete { project: Project },
}
```

Why a tagged event instead of separate frame kinds:

- replay and live updates use the same event model
- create/rename/add-root all collapse into `Upsert`
- delete still carries the full deleted project payload, so the client never
  has to look elsewhere for the last known data

---

## 4. Replay Semantics

When a new host stream is registered:

1. The server emits `project_notify/upsert` for every persisted project.
2. Only after all projects are replayed does the server replay existing agents.

This ordering is required. Agents may carry `project_id`, so projects must
exist in the client's model before any agent references them.

This follows the philosophy document directly:

- ownership is explicit in protocol data
- initial state and live updates use the same event model
- no frontend inference or repair logic is needed

---

## 5. Agent and Session Association

`SpawnAgentPayload` gains an explicit optional `project_id`:

```rust
pub struct SpawnAgentPayload {
    pub name: String,
    pub parent_agent_id: Option<AgentId>,
    pub project_id: Option<ProjectId>,
    pub params: SpawnAgentParams,
}
```

The project association is also carried on:

- `AgentStartPayload`
- `NewAgentPayload`
- `SessionSummary`
- persisted `SessionRecord`

Rules:

- New agent spawn may specify `project_id`.
- Resume may specify `project_id`.
- Resume without `project_id` inherits the stored session's `project_id`.
- If a `project_id` is provided, that project must already exist.
- The server never infers workspace roots from the project.
  `workspace_roots` remain explicit protocol data.

This keeps project ownership explicit while avoiding the forbidden fallback of
"guess the roots from the project."

---

## 6. Deletion Rule

Deleting a project detaches dependent metadata before removing the project
record:

- persisted sessions keep their history, but their `project_id` is cleared
- project-scoped steering is deleted
- team members drop the deleted project id from `project_ids`

If a team member loses its last project, it remains in the team with an empty
`project_ids` list and cannot spawn a fresh project-bound agent until a project
is assigned again.

---

## 7. Storage

Projects are stored in:

`~/.tyde/projects.json`

Shape:

```json
{
  "records": {
    "<project-id>": {
      "id": "<project-id>",
      "name": "Tyde",
      "roots": ["/path/to/repo-a", "/path/to/repo-b"]
    }
  }
}
```

Writes are atomic:

- serialize full store
- write temp file
- `fsync`
- rename into place

This matches the existing session store pattern.

---

## 8. Non-Goals

- No frontend-side project registry.
- No special local-vs-remote project behavior in the client.
- No automatic workspace-root derivation from project roots.
- No silent delete of dangling session references.

## 9. Backend workspace relocation

`Backend::set_workspace_roots(&mut self, Vec<String>)` changes the execution
workspace of an idle conversation without sending a prompt or replacing its
session identity. It is a backend primitive, not a project-move protocol event:
the desktop frontend exposes it through **Move to project…** in an agent's
actions menu and expanded card.

The first root is the default working directory. Unsupported root sets are
rejected rather than truncated. Callers must serialize relocation with other
input, settings, and compaction. The implementations reject ongoing turns,
tracked background work, and compaction. Initial support requires existing,
absolute directories on the server that owns the session. Relocation cannot
move a session between servers.

| Backend | Implementation | Root sets |
| --- | --- | --- |
| Codex | `thread/settings/update` acknowledges cwd; subsequent `turn/start` requests carry the replacement runtime roots | One or more |
| Hermes | `session.cwd.set` for cwd; ordered roots supplied in provider prompt context | One or more |
| Claude | Native `set_cwd` plus `apply_flag_settings` for additional directories; `--add-dir` on startup/resume | One or more |
| Kiro | ACP `session/load` with the existing session ID and new directory; suppresses replayed history and restores model/mode | One or more |
| OpenCode | Stop ACP, export/import the existing session in the destination using native CLI commands, verify identical messages, then reload | One or more |
| Grok | Stop ACP, alias the single native transcript into the new directory scope, update saved cwd/context under the native summary lock, then reload a dedicated process | One or more, local Unix |
| Antigravity | Keep a primary native project directory, supply all project roots in prompt context, and update native metadata before restart/resume | One or more |

See `backend-conformance.md` for real-provider verification, models, and
limitations. ACP providers must advertise `session/load`. Claude requires a
persistent session. Tyde projects are trusted: the adapter passes native
`trust_accepted` with `trusted_directory` pinned to the validated canonical
root. The CLI still validates the destination and its permission rules; a
changed canonical destination is rejected without granting trust to it.
Its native setter also refreshes destination project configuration
and relocates the transcript. Hermes waits up to ten seconds for native
post-turn cleanup when its cwd setter explicitly reports busy without mutation.
Codex supplies runtime roots on thread creation and stages them in the live
adapter on startup, resume, and after native cwd acknowledgement; those roots are
materialized on the next turn, including Tyde background wake turns. Callers
must persist the requested roots for later process-level resume.

Claude, Kiro, Grok, OpenCode, Hermes, and Antigravity retain
all project roots and prepend the current ordered list to provider prompts.
The first root remains the native cwd; additional roots use absolute paths
with the existing tool permission policies. Each list replaces the previous
one, including when extra roots are removed without changing the primary.
The adapter restores the list from the caller's roots on startup/resume and
removes this context prefix from replayed user messages. Claude additionally
uses native additional-directory settings to grant directory access. Native
permissions alone did not replace the old root list in resumed model context.

Grok and OpenCode restore the directory saved with the native session, so a
new process or ACP directory argument alone is insufficient. Grok's aliases
retain one transcript; old and new directory scopes never contain divergent
copies. Its saved cwd, prompt context, and current git metadata move together
while the native process is stopped. OpenCode's native import updates the
existing session's project and directory while retaining message identities;
the adapter compares the complete exported messages before and after import.

IBM Bob supports workbench removal for **closed** conversations only.
Bob Shell keys each task to the directory the process sees. When a
Bubblewrap checkout and its parent share that directory, the adapter verifies
the task in read-only mode. For a different directory it changes only the
native project key and workspace fields of the idle task tree in one SQLite
statement. Bob's import would assign new IDs. A mismatched source, active
lease or different task store rejects the move without changing history.

Antigravity registers only the primary project directory with native terminals:
empty-cwd calls otherwise choose different project roots between calls.
Additional project directories remain available through absolute-path tools
and the ordered prompt context. Native skill projections are retained.
Antigravity restores native workspace URIs from its SQLite trajectory metadata.
The adapter replaces only protobuf fields 1 and 7, preserving all other
fields byte-for-byte, with a compare-and-swap transaction. It restores the
previous metadata and runtime if reopening fails and the metadata has not
changed concurrently. These storage migrations require ownership of the idle
native conversation; another native client must not operate it concurrently.
These migrations do not rewrite conversation or tool history. ACP process
replacement retains Tyde's event stream and suppresses replay during the native reload.

`real_workspace_relocation` exercises the same history-preserving move, real
file reads/writes, invalid-request rejection, and return move on every backend
declaring `SetWorkspaceRoots`. `real_multiple_workspace_relocation` repeats
that flow with two destination roots for every relocating backend and checks
that it declares `SetMultipleWorkspaceRoots`.
The scenarios never give the model the destination paths or file contents.
They require checking runtime cwd before writing; all filesystem assertions
remain identical across providers. Every flow creates fresh destination
directories without pre-trusting them or editing provider configuration.
Workspace trust must be handled by the production backend adapter, not by
conformance setup.

The host `AgentMove` operation resolves every destination project root and
serializes relocation through the agent actor. It rejects active turns,
queued work, compaction, background work, and team/workflow/independent-child
ownership. Native descendants move with their owner; native registration and
actual child work block entry, but completed retained conversations do not.
It persists roots and project assignment after provider acknowledgement and
broadcasts `AgentMoveResult` to connected host clients. Existing chat tabs,
messages, and drafts retain their identity. The live agent keeps its current
instructions, skills, MCP tools, and settings; moving is not a customization
reload. Opening a saved conversation follows normal project configuration
resolution. Native directory-specific instructions follow backend behavior.
If relocation or persistence fails, the actor attempts to restore its prior
roots. An unreconciled provider is closed before accepting further input.
Persist roots only after provider acknowledgement. A transport failure or mismatched reply
can leave the provider state uncertain; it is not proof of rollback, and must
be reconciled before continuing the conversation.

## Nonblocking catalog operations

One catalog actor owns project/workbench records, order, mutation reservations,
and binding admission. It publishes immutable committed records for readers;
there is no parallel `ProjectStore` or parent mutex writer. Connection commands
for create/delete, add/delete root, workbench create/remove, rename and reorder
wait for admission only. Resource conflicts are explicit errors. MCP can await
completion within its own handler. Independent mutations may execute Git and
filesystem workers concurrently; catalog persistence is serialized against
the latest committed record set.

`ProjectOperationPayload` is the server-emitted resource lifecycle. Its
server-owned stream identifies the admitted operation, not a client request.
It includes host ownership, the canonical `ProjectMutation`, and typed
admitted/running/committed/failed state. Running stages identify queue, Git,
filesystem, persistence, cleanup, fanout, or workflow work. Failure identifies
whether destructive cleanup may already be partial. A durable catalog commit
remains committed if subsequent derived publication/workflow work fails;
those failures are explicit warnings. Legacy scoped `CommandError` events
remain available for admission and pre-commit failures. A post-commit derived
failure also reports an explicit error to the submitting connection and MCP
completion caller, clearly stating that the catalog committed and the mutation
must not be repeated. Its `ProjectMutationCommitted` context and resource
`Committed { warnings }` event preserve that distinction; the durable record
is not rolled back.

Bootstrap replays current operations using the same events. Disconnect does not
cancel owned work. There is no automatic resend, deduplication, or exactly-once
promise. Workbench creation additionally persists typed ownership intents and
the latest 128 creation outcomes in the project store so crash recovery has a
durable completion event, even if it finishes before a client reconnects.

Before creating a branch, source worktree, or environment, the catalog persists
`WorkbenchCreationIntent`. Its operation UUID claims the branch through a Git
ref transaction and the environment through an internal `claim.json` acquired
atomically with its directory. The intent records the canonical absolute source
path before creation by resolving its existing parent directory, so ownership
comparison does not depend on a symlink spelling or the source still existing.
The final catalog write registers the project and settles its intent together.
A committed project is never rolled back on
restart or because subsequent derived work fails.

The registration commit records follow-up as unconfirmed until the catalog
actor persists the actual settled warnings before terminal publication. A
restart during follow-up therefore reports unconfirmed derived state, not
invented clean success; later warning replay preserves required repair.

Startup rolls back only resources proven to belong to an unsettled intent. Git
registration is checked independently of directory existence and must be gone
before its branch/claim are released. A registration of the claimed branch at
another path is an ownership conflict: preserve the relocated worktree, branch,
claim and intent rather than adopting or deleting them. Environment cleanup
requires the exact internal claim, including incomplete environments and pre-rename staging
directories. It does not inspect or publish build artifacts. Missing, malformed,
symlinked, or different claims preserve the resource and intent; source/ref
ownership conflicts do likewise. Retained intents keep their resource-scoped
reservations and expose failed recovery through `ProjectOperationPayload`.

`WorkbenchRecover` retries owned rollback for an exact operation and canonical
parent, also exposed as `tyde_recover_workbench_creation`. Authorized workbench
listing includes the typed unsettled intents. Recovery never discovers or
adopts projects from directory names, and cannot claim legacy resources that
predate the journal. After successful rollback, the original CREATE can be
retried. Explicit recovery publishes the original operation's settlement before
its own completion, so connected clients do not need to reconnect. Unknown
occupants must be safely removed or the original owned
resource restored before recovery can complete.

Git preflight requires distinct common directories across parent roots: linked
roots of one repository cannot check out the same new branch twice. Both
engines reject this layout before acquiring any branch or creation claims.

The catalog sends generation-stamped full records one-way to project actors.
Root authorization and root-scoped metadata are adopted before watcher/scanning
publication. Slow scans execute outside actor turns, and an older generation
cannot publish files or Git state for a removed root. No catalog/project actor
request/reply cycle is needed.

Deletion completes required cleanup before persisting and publishing Delete.
The shared canonical agent-close path snapshots/transitions host state briefly
and performs asynchronous close, cleanup, and persistence outside its guard.
Preferences and workflow-run stores have single persistence owners; readers use
owner-published state and writers enqueue atomic operations without waiting
under `HostState`. Review, session, annotation, team, steering, terminal, and
workflow cleanup errors propagate rather than pretending deletion succeeded.
Scoped traces retain sanitized phase, queue, count, and completion evidence;
they do not record conversation contents or credentials.

Required close cleanup settles before its in-memory removal and current-client
fanout, retaining Usage's accounting-before-Completed-before-Closed ordering.
Workbench removal moves agents and sessions to the parent project before any
dependent cleanup, so a failed cleanup never consumes them. Corrupt required annotation storage is an explicit cleanup
failure, not an empty store. Repair and an explicit retry can finish partial
cleanup without a journal. Known post-commit publication/workflow errors are
committed warnings; later watcher/scan failures remain project-owned typed
errors and state, never a catalog rollback.

Shared session-list fanout reads storage outside host ownership. Each subscriber
owns read generations so a superseded read cannot replace its newer list or
bootstrap. Real read failures produce typed errors, not an empty or stale-list
success; session deletion preserves its committed fact when derived publication
fails. Required list publication settles before canonical close success.

Bubblewrap engine selection, preparation and owned resource cleanup use the
same catalog admission and worker path as Native. Its existing durable Removing
phases are intermediate catalog records, not a successful Delete: the reservation
remains held until required cleanup and the final deletion commit. Failed teardown
retains that persisted phase for an explicit retry. Scheduled entry uses catalog
binding reservations and owned settlement/retirement work, not a second per-parent
catalog writer. Native remains the default; Bubblewrap prerequisites and live-move
restrictions are unchanged.

Watcher queue-loss catch-up invalidates file versions for files a client has
actually read; it cannot reconstruct which unopened files changed. Unopened
entries converge through full file listings. Protocol flows must observe a
file before asserting its version invalidation, and wait on watcher
registration/removal completion before checking OS watch ownership. This keeps
rename and ignore-policy checks valid even when unrelated native events fill
the bounded queue.

Preferences notifications are full-state events, not mutation acknowledgements.
AgentStart and session-binding publication are separate events: the latter may
publish the same pins while a Pin/Unpin command is pending. Protocol flows must
assert the settled snapshot after same-stream command completion rather than
pairing each command with the next notification. Canonical transient targets
resolve through actual pending/public session bindings; persisted unpin state
must agree with a fresh bootstrap.

## Explicit Create/Add root selection

The folder picker distinguishes its editable target from the directory being
listed. Opening the picker does not select the initial directory. Typing or
pasting a path selects that target without requiring Enter; Enter and directory
rows only browse. Selecting the displayed directory explicitly permits home.
Late directory listings never replace an edited target. Empty input cannot
submit. The dialog shows the target and whether it creates a project or adds a
root to a named project.

`HostBrowseSubmit` carries the target and typed intent on the connection-owned
browse stream. The host validates the directory, then uses normal catalog
admission and persistence. `HostBrowseOperation` associates the owned browse
stream with its canonical operation stream before the worker starts. The picker derives lifecycle only
from the existing `ProjectOperation` event map: admitted is not committed.
Failed attempts remain editable; warning-free commitment closes the picker.
Committed warnings remain visible until Close, with editing and resubmission
disabled. Closing an admitted attempt does not cancel it. Reopened pickers
ignore events from closed streams and do not render historical host-wide
project failures. Duplicate
preflight derives from the host's emitted project catalog; the store's duplicate
guard remains authoritative, including races after preflight.

### Confirmed regression history

- `44392cfc` introduced the browser's separate address draft, committed only by
  Enter, while confirmation read `current_path`, even after the input was
  cleared. Authored April 15, 2026 at 21:22:12 PDT; committed April 16 at
  15:21:32 PDT. The parent did not contain `host_browser.rs`.
- `8392085b` copied that behavior into Add Root. Authored April 24 at 12:48:12
  PDT; committed at 12:50:37 PDT. `44cccbd98` changed its opening location to
  ProjectRoots on June 11 (authored 01:31:00, committed 01:31:17 PDT).
- `edde2684` introduced nonblocking catalog admission (authored October 19 at
  17:47:25, committed October 20 at 08:23:50 PDT). A duplicate can be admitted
  and subsequently fail persistence; this is not itself a lifecycle defect.
- `d0e40291` added host/project-wide operation details to the browser, allowing
  unrelated Create failures into new pickers while excluding their own Add
  Root failures. Authored October 26 at 04:27:44 PDT; committed at 05:33:08 PDT.

Isolated Linux Native reproduction on November 2 confirmed typed and pasted
Create drafts selected the previously listed folder; typed Add selected an
existing root and failed the duplicate guard; unrelated pickers displayed old
Create errors. Corrected Add after Enter succeeded: no lockup was established.
A real DOM regression against the original picker failed because confirmation
bypassed target validation (870 other wasm tests passed).
These observations do not establish the customer's input sequence, onset time,
or any macOS, authentication, or freeze diagnosis. Baseline native artifacts:
`/home/tyggs/tyde-evidence/root-picker-flow-20261102/BASELINE-RESULT.json`.

Existing DOM flows were updated where they encoded the superseded behavior:
listing a folder alone enabled confirmation, onboarding clicked “Open Project
Here” and expected a direct Create command, and a fresh picker displayed old
Create/Reorder failures. The rendered picker now requires explicit selection,
submits typed intent, and hides unrelated history without deleting its canonical
diagnostics. The flows retain pointer-hit, layout, catalog-authority, and
admitted-versus-committed assertions. Early stale assertions left a modal mounted;
subsequent hit-test failures explicitly identified that browser overlay covering
otherwise unrelated controls. Those geometry assertions were not changed.

## Project board lanes (protocol 98)

`protocol/src/types.rs` defines the board model. Send `FrameKind::BoardCommand`
on the host stream with `BoardCommandPayload` (`client::Connection::board_command`
provides the typed client send path):

- `Read(BoardReadPayload)` subscribes the connection to the board and emits its
  current `BoardStatePayload` as `FrameKind::BoardState`.
- `Lanes(BoardLanesPayload)` replaces the ordered lanes using the board's lane
  `version` as `expected_version`. Preserve each `BoardLaneId` across renames;
  new lanes require a new ID. Names are nonblank and case-insensitively unique;
  IDs and positions are unique. At least one lane is required.
- `Move(BoardMovePayload)` uses the card's `version` as `expected_version`.
  `BoardDestination::Lane { name }` moves or un-nests; `Parent { card_id }`
  nests one level deep. `position` and `note` are optional.
- `Remove` removes a closed, retained card and releases its children into its
  lane. Close a live agent with the existing close-agent command first.

Explicit commands return a complete `BoardStatePayload`. The connection keeps
dispatching requests after enqueue; a full queue rejects new client commands
with a typed error. The board actor excludes removal of the target project
through publication, waits on storage outside the host-state owner and publishes
snapshots in commit order. It refreshes subscriptions when agents join, leave
or change metadata, not on ordinary activity.
`BoardErrorPayload` (`FrameKind::BoardError`) reports typed
`StaleVersion`, `InvalidInput`, `NotFound`, `Forbidden`, or `Storage` failures;
rejected commands do not mutate state. A stale move is not silently retried. A live subscription storage failure emits
`BoardError` and terminates that project's subscription; stale state is not
presented as a successful read.

Boards belong to standalone parent projects. Workbench IDs canonicalize to the
parent board. Only top-level agents are cards; swarm members are not. The server supplies default
locations and complete card projections; clients must not reconstruct them.
`live_agents` carries current agent metadata, never persisted board state.
`navigation` is built for visible live cards only. Closed cards retain their
placement without loading their saved sessions for a board refresh.

`server/src/board.rs` uses the session writer for reconciliation and edits in
`sessions.sqlite3`: `board_lanes`, `board_versions`, `board_cards`, `board_moves`.
It reads live identities and permissions from registry publications after writer
admission. Tool discovery reads just the board version on a reader connection.
Default lanes (Active, Done) are synthesized only when none have been stored.
Ordinary chats and reads create no board rows. A first move or nesting retains
the involved cards; rows contain identity, placement, title and history, never
live agent activity. Closing untouched agents removes them from the projection;
retained cards outlive closing and workbench/session deletion. Compaction rotates
the card's agent/session binding, not its stable `BoardCardId`, placement or
history. An untouched replacement keeps its logical card ID in the existing
session metadata without creating a card row. Session compaction metadata and
board rebinding commit in the board leaf's single SQLite transaction; failure
uses the existing replacement cleanup and reservation-release path. Resuming a
retained saved session rebinds its existing card. Closing and rotation use the
explicit saved-session identity even when no board viewers are subscribed;
closing also settles canonical project ownership. Explicit project reassignment
transfers that same card, releases nesting, and records the first-lane move with
`BoardActor::ProjectChange`. Lane removal relocates retained cards to the new first lane and records
that move. Untouched cards always appear in the current first lane.

Lane text is resolved only in `resolve_steering_body` in
`server/src/agent/customization.rs`, via fresh actor reads before spawn
customization. The parent section is also supplied for its workbenches:

```text
Lanes. Call tyde_board_read to see which one you're in.

In Progress: Keep work scoped.
```

Only lanes with nonblank instructions contribute. Without any text the existing
steering is byte-identical. Edits affect future spawn configurations, not running
agents. Moves have no steering, messaging, lifecycle or backend side effects.

Lane locations carry both `project_id` and `lane_id`, including immutable move
history. This keeps prior ownership explicit after cross-project reassignment;
a project's default lane IDs are not a global namespace.

Membership-only agent waits use `tyde_await_board` on the await MCP surface;
see [Await board membership](11-agent-control-mcp.md#await-board-membership).
