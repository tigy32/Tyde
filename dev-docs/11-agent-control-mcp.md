# Agent Control MCP

External MCP control surface for Tyde2 agents. This builds on:

- `01-philosophy.md`
- `02-protocol.md`
- `03-agents.md`
- `10-dev-instance-mcp.md`

---

## Problem

The old Tyde had a genuinely useful capability: an MCP client such as Codex or
Claude Code could ask Tyde to spawn other agents, wait for them, message them,
and inspect their output.

That enabled workflows like:

- Codex spawning a Claude helper for a bounded subtask
- a parent agent fanning work out across multiple agents
- blocking until the first child finishes
- keeping Tyde as the owner of long-lived agent sessions instead of each tool
  caller inventing its own subprocess model

We want that capability in Tyde2, but we do **not** want to repeat the old
ownership mistakes.

---

## Legacy Reference

Relevant old-app references:

- `~/Tyde/dev-docs/agent-mcp.md`
- `~/Tyde/src-tauri/src/agent_mcp_http.rs`

The legacy server exposed these tools:

- `tyde_run_agent`
- `tyde_spawn_agent`
- `tyde_await_agent`
- `tyde_send_agent_message`
- `tyde_cancel_agent`
- `tyde_list_agents`

Some names remain useful, but the Tyde2 surface intentionally drops the
synchronous run/cancel tools and makes output reads explicit. The other main
problem was where the server lived.

---

## What Went Wrong Before

The old app put the MCP server inside Tauri. That violated the rewrite
philosophy in the same way the old dev-instance MCP did.

### MCP Lived Inside The Product Shell

The shell owned:

- MCP tool definitions
- MCP transport lifetime
- agent wait logic
- dashboard/list state derivation
- app settings for enabling/disabling the server

That is not transport work. It is external integration logic.

### The Control Surface Bypassed The New Boundary We Actually Want

Tyde2 already has the correct internal boundary:

- `server` owns agent lifecycle
- `protocol` defines typed host/agent events
- `client` connects to that protocol

If agent control is rebuilt, it should sit **on top of** that boundary, not
next to it.

### Settings-Owned MCP Is The Wrong Shape (Legacy)

The old app persisted MCP enablement inside product settings. That was wrong
**for the old app** because it made a developer/integration surface into app
runtime state.

For Tyde2, agent control is a first-class host capability, not a developer
tool. The host **should** have a setting for it because it controls whether
spawned agents can orchestrate other agents.

---

## Tyde2 Design

Agent control MCP follows the same pattern as debug MCP (`10-dev-instance-mcp.md`):
an embedded loopback HTTP MCP server inside `tyde-server`.

```text
Tyde agent (backend process)
    |
    | startup MCP injection
    v
tyde-server agent-control MCP (loopback HTTP)
    |
    | direct access
    v
tyde-server HostHandle (agent lifecycle)
```

### Core Rule

**Tyde2 agent control MCP is an embedded loopback HTTP MCP server inside
`tyde-server`, injected into agents as a startup MCP server.**

The desktop app does **not** speak MCP externally. The server owns the MCP
boundary internally and injects the loopback HTTP URL into agent spawn configs
when the setting is enabled.

This exactly follows the rewrite philosophy:

- one source of truth: `protocol`
- server owns behavior
- shell stays transport-only
- MCP ends at the server boundary

And matches the proven debug MCP pattern:

- server starts an HTTP MCP listener on `127.0.0.1:0`
- when spawning an agent, if `tyde_agent_control_mcp_enabled` is true, the
  server registers canonical agent-control and await MCP servers
- depth counts the root agent as level 1. Below `tyde_agent_control_max_depth`,
  agents receive delegation tools and config MCP. At the maximum, they receive
  only the read-only `tyde_get_permissions` self-query plus configured
  review, preview and finding tools; no config MCP or recursive implementation
  delegation. The self-query uses the same current role/guidance source as
  config MCP and accepts no target agent or configuration arguments. Config MCP
  retains its distinct `tyde_config_get_permissions` tool: public tool names
  must be unique across the normal managed server set. Discovery and dispatch enforce the same scope,
  and the spawn path independently rejects further implementation levels
- configured reviewers use the existing dedicated reviewer path, not ordinary
  implementation-spawn admission: Tyde injects only review-feedback MCP
  and asks reviewers not to edit files
- `tyde_spawn_agent` returns current server-owned `agent_control` capabilities:
  root-inclusive `depth`, `max_depth`, and `scope` (`delegation`, `review_only`,
  or `disabled`). This is not an MCP handshake or callable-tool attestation.
  Leaf launch steering explains the same depth boundary
- disabling agent-control MCP still omits its registration and rejects stale
  ordinary callers; review enablement and unsupported-fork failures remain
  independent
- the agent discovers the MCP surface automatically

The original registration boundary was introduced by `481fe84e` (2026-08-12).
Review admission reused implementation depth in `847c4572` (2026-09-21), and
config MCP gained the depth condition in `cf1b5c29` (2026-10-13). Together these
made an allowed leaf worker unable to request its configured review; this was
not evidence of a provider transport or authorization failure.

---

## Ownership

### `server`

`server` owns everything:

- the loopback HTTP MCP server (`agent_control_mcp.rs`)
- MCP tool definitions
- agent creation, input routing, output events
- canonical agent history
- wait/block semantics
- state derivation from its own agent records

This is simpler than the old external-driver design because the server already
has direct access to all agent state. No protocol connection bootstrapping, no
snapshot derivation from events, no external process coordination.

### `settings-model` and `protocol`

`settings-model` owns `HostSettings.tyde_agent_control_mcp_enabled`; `protocol`
owns the generic `SettingsWrite` transport used to update it.


### `frontend/tauri-shell`

The shell owns nothing for this feature. No loopback endpoint, no MCP, no
settings beyond the existing `HostSettings` event rendering.

### `frontend`

The frontend adds a toggle for the setting in the settings panel, same pattern
as the debug MCP toggle.

---

## Setting

`HostSettings` gains a new field:

```rust
pub struct HostSettings {
    pub enabled_backends: Vec<BackendKind>,
    pub default_backend: Option<BackendKind>,
    pub tyde_debug_mcp_enabled: bool,
    pub tyde_agent_control_mcp_enabled: bool,  // new
}
```

Default: **`true`**.

Agent control is a core host capability. Agents should be able to orchestrate
other agents by default. Users can disable it if they want to restrict that.

The setting is toggled with a compare-and-swap `SettingsWrite` operation:

```rust
SettingOp::Replace {
    path: "/tyde_agent_control_mcp_enabled".into(),
    value: enabled.into(),
    expected,
}
```

---

## MCP Surface

The MCP surface is deliberately small. Output is never coupled to user-message
queues, list responses, spawn responses, or await responses. Normal callers
read the latest result with `tyde_read_agent`; diagnostics use the separate
incremental `tyde_read_agent_debug` event API.

Tools:

- `tyde_spawn_agent`
- `tyde_list_agents`
- `tyde_await_agents`
- `tyde_send_agent_message`
- `tyde_read_agent`
- `tyde_read_agent_debug`
- `tyde_list_launch_options`

There is no `run` convenience tool and no MCP `cancel` tool in this surface.
Clients compose the primitives explicitly: spawn, await status, then read output.

### Status Model

Tool-visible agent status is the protocol `AgentControlStatus` enum with exactly four values:

- `thinking`: the agent has not completed the current turn, or has not emitted
  its initial completion yet
- `awaiting_user`: the agent is waiting on the user's answer — a blocking
  question or plan approval, or an async question left unanswered after the
  turn ended. It has not finished and its latest output may be empty; only the
  user can move it on.
- `idle`: the agent is available for more input
- `failed`: the agent reached a terminal failure

The server derives `awaiting_user` from its own pending user-interaction state
(`AgentStatus::activity`), the same value it publishes to clients as
`AgentActivity::AwaitingUser`. It is never `thinking`: a turn blocked on an
answer has stopped typing. An async question does not hold the turn, so while
the agent keeps working it is `thinking`; once that turn ends with the card
unanswered the agent is `awaiting_user`, because the user's answer is what it
is waiting for.

Statuses are metadata only. They must not carry final messages, summaries, or
error text.

### Tool Semantics

#### `tyde_spawn_agent`

Spawns an agent and returns immediately with metadata:

- `agent_id`
- `name`
- `status`

Input:

- `workspace_roots`
- `prompt`
- `launch_profile_id?`
- `backend_kind?`
- `parent_agent_id?`
- `project_id?`
- `name?`
- `cost_hint?`
- `custom_agent_id?`
- `global?`: default `false`

`custom_agent_id` selects the child's agent type: a custom agent from
`tyde_list_launch_options`. The child is spawned exactly as a user selection of
that custom agent would be, so its instructions, skills, MCP servers, and tool
policy come from the record and the prompt carries only the task. This is how
coordinators delegate to the built-in Implementer and Lander without pasting
their workflows into every spawn. Unknown ids are rejected. The host Operator
(`tyde-help`) is refused because it would grant the child host-configuration
tools.

With `global: true` the spawn creates an independent top-level agent through
the same path the Tyde Operator uses: no parent, and nothing inherited from the caller.
Supply a `project_id` from `tyde_list_workbenches` with `global: true`, or
absolute `workspace_roots`. The caller reaches the new agent with the `global`
forms of await, read, and send; it is not a child, so close does not apply.

`backend_kind` is optional only if the host has an explicit `default_backend` in
`HostSettings` and no `launch_profile_id` was supplied. A launch profile selects
its server-owned backend and settings; supplying a conflicting `backend_kind`
is rejected. `cost_hint` is exposed and honored only while task complexity
tiers are enabled. The tool does not accept raw session settings, so agents
cannot directly choose a model or reasoning effort. Each injected agent
receives a server-signed bearer credential
bound to its `AgentId`; that authenticated identity becomes the parent. Header
and query identities are claims only and must match the credential. Root/admin
spawns use the separate typed host protocol/dev-driver surface, not bare MCP.

Call `tyde_list_launch_options` before spawning unless the user already made an
explicit backend or launch-profile choice. Its `launch_profile_preference` is
ordered, host-persistent advice; it does not change omitted-selection semantics
and never overrides explicit input.

#### `tyde_list_launch_options`

Returns the live host settings and catalog projection on every call, so a
running agent observes preference changes without relaunch. The response
contains enabled backends, ready launch profiles, defaults, complexity-tier
availability, the saved ordered preference, and `custom_agents` (id, name,
description) accepted as `custom_agent_id`, excluding the host Operator. Saved IDs remain in the
preference even when absent from the current catalog.

`backend_limits` is backend-scoped and contains an entry only when the host has
an actual `CapacityReport`. Each entry reuses the canonical report, including
its buckets, coverage, source, and optional observation time, plus the host's
retrieval timestamp. Retained reports remain factual after aging; the MCP
projection does not add freshness labels, health classifications, predictions,
or interpretations. Unavailable, unsupported, authentication-error, and
rate-limited states are omitted.

Because quota is account-sensitive, this otherwise read-only tool requires the
same server-signed agent bearer credential as the other caller-bound tools.

#### `tyde_list_agents`

Lists only agents whose server-owned `parent_agent_id` is the authenticated
calling agent id. It excludes grandchildren, unrelated host agents, and
children owned by other callers. `global: true` instead lists every live agent on
the host. Missing, invalid, or mismatched credentials
are rejected.
It returns metadata only:

- `agent_id`
- `name`
- `backend_kind`
- `origin`
- `status`
- `workspace_roots`
- `parent_agent_id`
- `project_id`
- `created_at_ms`

It must not include latest messages, errors, summaries, or output snippets.

#### `tyde_await_agents`

Waits like `select(2)` over the supplied agent ids. It returns when any watched
agent becomes non-`thinking`. It has no tool-level timeout and accepts neither
`timeout` nor `timeout_ms`. While every watched agent is still `thinking`, the
call remains pending unless the request is cancelled or the status channel
fails. Codex otherwise applies a 300-second default per-server MCP deadline.
Tyde therefore exposes only this tool on the separate `tyde-agent-await`
endpoint and gives only that MCP server a session-scale client horizon. The
normal `tyde-agent-control` tools retain Codex's ordinary deadline. The await
tool itself has no timer or retry loop; the long client horizon is necessary
because current Codex config has no representation for an unlimited timeout.

Input:

- `agent_ids`

Output:

- `ready`: watched agents whose status is `idle`, `awaiting_user`, or `failed`.
  An `awaiting_user` agent is returned so the caller never blocks on an answer
  only the user can give; it has not finished.
- `still_thinking`: watched agents that are still `thinking`

It returns status only. Call `tyde_read_agent` to inspect output.

`tyde_read_agent` returns the agent's current `status` beside its latest
output, so an empty output from an `awaiting_user` agent is not mistaken for a
finished one.

#### `tyde_send_agent_message`

Sends a follow-up message to an existing agent. This does not return agent
output. By default, a busy child takes the message into its running turn
through native in-turn steering; when the backend cannot steer, Tyde cancels
that turn and sends the message next. This includes Claude turns blocked on a
user question or plan approval, which cannot accept native steering. With
`interrupt: true`, Tyde
always cancels the running turn and sends the message next, even when the
backend could steer, like the UI's Cancel + send action. An idle child starts
immediately in either mode. Existing queued messages are preserved. Acceptance is acknowledged
by the actor before the tool returns, so an immediate await sees pending work.

Input:

- `agent_id`
- `message`
- `interrupt`: optional boolean, default `false`

Schedule tasks, call `tyde_await_agents` with all pending child IDs, read each
ready child with `tyde_read_agent`, act on the output, then await the remaining
work. Await is select-like, not an all-children join; results are not injected.
Native subagent-count limits do not apply to Tyde children. Native subagents are
also permitted for same-backend work; cross-backend delegation uses Tyde MCP
unless the user explicitly requests a shell CLI.

Await, read, debug-read, send, close, and list centrally authorize targets
against the server-owned direct-child relation. Knowing another agent id is
insufficient. Team members are spawned without a parent, so await, read, and
debug-read also admit one server-owned team relation: the caller is its team's
active manager and the target is the live agent bound to a report on that team
(`19-agent-teams.md` §8). Managers message reports only through
`tyde_team_message_member`; send, close, and list stay direct-child only.

List, await, read, and send accept an optional `global` boolean, default
`false`. With `global: true` the caller opts out of child scoping: list returns
every live agent on the host, and await, read, and send admit any live agent
other than the caller itself, including other top-level agents. Unknown targets
and self-targets are rejected. Close and debug-read never take `global`; they
stay child- or report-scoped.

Ordinary child agents retain the existing child-scoped MCP surface: their
`tools/list` omits `global`, and global calls are rejected. Explicitly assigning
Orchestrator or Root enables global tools even when the caller has a parent.
Parentless agents, including human-created and agent-created roots, default
to Agent role guidance: control own children, do not send unsolicited updates
to peers or parents, and report results by completing the turn. Being a root
in the hierarchy is not the Root permission role.

Tyde permissions are advisory behavior, not a security boundary. Both MCP
self-queries and config tool results share the current role guidance.
Installing or editing skills (including `SKILL.md`) and refreshing the index
are not configuration changes: any role may use `tyde_config_upsert_skill`
and `tyde_config_refresh_skills` when available, subject to execution mode.
Orchestrator may add steering, agent presets, and review aspects; only Root
guidance permits deleting skills or editing/removing existing configuration.
API access outside this surface can bypass the guidance.
New agents never inherit an Orchestrator or Root role from their parent.

#### `tyde_read_agent`

Reads exactly one latest output record from one agent. The result is one of:

- `message`, containing only assistant-visible text
- `error`, containing the typed `AgentErrorPayload`
- `empty`, when there is no output record or the latest assistant message has
  no visible text

The read never falls back to an earlier message. Reasoning, tool calls,
metadata, and prior output are not returned.

Input:

- `agent_id`

Output:

- `agent_id`
- `output`

#### `tyde_read_agent_debug`

Preserves the detailed incremental event API for diagnostics.

Input:

- `agent_id`
- `after_seq?`
- `limit?`
- `max_bytes?`

Output:

- `agent_id`
- `events`
- `next_after_seq`
- `max_bytes`
- `omitted_events`
- `omitted_event_bytes`

The event stream uses protocol `Envelope` values directly. Readable output is
limited to agent output events, currently `ChatEvent` and `AgentError` frames.

### No Child-Completion Queue Injection

Child completion notices must not be auto-enqueued onto a parent as synthetic
follow-up/user messages. That was the coupling that made queued user messages and
child-agent output interleave unpredictably.

Parent agents that need child results should use the explicit MCP flow:

1. `tyde_spawn_agent`
2. `tyde_await_agents`
3. `tyde_read_agent`
4. `tyde_send_agent_message` if the parent wants to incorporate the result into
   a later turn

The server still owns all agent state and all output events; it just no longer
converts child output into hidden parent input.

---

## Tool Call Presentation

How these tool calls *render* is part of the contract, not a frontend detail.
Left untyped, every orchestration call arrives as `ToolRequestType::Other { args }`
and is dispatched to the generic renderer, which prints the MCP execution envelope
as raw JSON — call args and result — in every card. For the two tools whose payload
is human-meaningful, that was actively worse than showing nothing: a
`tyde_send_agent_message` card printed the sent message **twice**, escaped and
monospaced, and a `tyde_await_agents` card dumped JSON underneath a purpose-built
live card that was strictly more informative.

The fix is typed protocol variants, not a suppression flag in the UI. Because
`ToolRequestType` is matched exhaustively in the frontend, a typed variant simply
never reaches the generic renderer — the duplication is gone by construction, and
the compiler refuses to build until a renderer exists.

### Typed request / completion contract

`protocol/src/types.rs` owns these. They are the single source of truth; no
frontend parses tool arguments.

| Tool | `ToolRequestType` | `ToolExecutionResult` |
| --- | --- | --- |
| `tyde_send_agent_message` | `TydeSendAgentMessage { agent_id, message, interrupt }` | `TydeSendAgentMessage` (unit) |
| `tyde_await_agents` | `TydeAwaitAgents { agent_ids }` | `TydeAwaitAgents { ready, still_thinking }` of `TydeAgentWaitStatus { agent_id, status }` |

The send completion is a **unit variant** on purpose: the MCP tool returns
`{"ok": true}` and nothing else, so there is no result body to render — the card's
header status carries the whole outcome. The await completion mirrors
`AwaitAgentsResult` exactly, which is status-only (see `tyde_await_agents` above).

Everything else — `tyde_spawn_agent`, `tyde_team_message_member`, `tyde_read_agent`,
`tyde_read_agent_debug`, `tyde_list_agents`, `tyde_list_launch_options`, and the
workflow tools — stays `Other`. For those, the structured result **is** the payload
the caller wants; there is no competing semantic card, and typing them would be a
broad change to generic tool rendering with no evidence behind it.

### Normalizer invariant: never a silent `Other`

The backend maps tool name + arguments into these typed variants (handling the bare,
`mcp__tyde-agent-control__…`, and `mcp__tyde-agent-await__…` spellings). If it sees a
canonical Tyde tool name and **cannot** parse its arguments, it must not quietly emit
`ToolRequestType::Other`. That is an invariant violation: it must log with the tool
name, `tool_call_id`, and the parse detail, and surface a visible error. The raw
payload may still be shown *because the failure is loud* — that is inspection, not a
fallback.

This state is near-unreachable by construction: the MCP inputs are
`#[serde(deny_unknown_fields)]` with required fields, ids are validated, and empty
messages are rejected before execution. A parse failure here means protocol drift,
which is exactly what should scream.

### Disclosure rule

`ToolOutputMode` is an existing, typed, user-driven control, so it carries this —
no new affordance, no new mental model.

| Mode | `tyde_send_agent_message` | `tyde_await_agents` |
| --- | --- | --- |
| Summary | Semantic only. Zero raw JSON. | Semantic only. Zero raw JSON. |
| Compact | Semantic only. Zero raw JSON. | Semantic only. Zero raw JSON. |
| Full | Semantic + a **closed** `Typed request` disclosure | Semantic only. **No raw, even in Full.** |

The `Full` disclosure is labeled **`Typed request`**, not "raw tool data", because
that is what it holds: the canonical typed request the server produced and the card
rendered. It is not the MCP envelope, and it must not claim to be — in the one case
where you would genuinely want the envelope (a normalization failure) the request has
already fallen back to `Other` and the generic renderer shows the real raw anyway.

Both surfaces honor these modes. Mobile is not exempt: a user who selects `Summary` to
quiet the conversation gets quiet on the phone too (see **Long content** below).

Await omits raw even in `Full` because the typed request and completion are
lossless with respect to the tool's semantics — the only residue in the raw
envelope is tycode transport metadata (`id`, `server`, `pluginId`, `durationMs`,
`appContext`), which belongs in logs, not in the conversation. Stated as a conscious
trade: `durationMs` leaves the UI for this tool.

**Errors are never hidden.** A `ToolExecutionResult::Error` short-circuits to the
error renderer before any of this, in every mode.

### The spawn prompt must stay visible

`SpawnAgentToolInput` carries `prompt` — the full task brief — and today it is
visible **only** in the raw args block. Any rule of the form "orchestration cards
suppress raw" therefore **deletes the spawn prompt from the default view**.

The rule above is keyed on **typed variant identity**, never on "is this an
agent-control card". That distinction is load-bearing: spawn stays `Other`, keeps
dispatching to the generic renderer, and keeps showing its prompt exactly as before
— zero diff on that path. A wasm test (`spawn_card_keeps_prompt_visible`) locks it.

If spawn is typed later, it needs its own semantic renderer that shows the prompt
as Markdown *before* it stops routing to the generic one. Do not "simplify" the rule
into a blanket suppression; that would silently delete real content.

### Rendering

- **Desktop** — `frontend/src/components/tool_card/tyde_send_agent_message.rs` and
  `tyde_await_agents.rs`, dispatched from `render_body`'s exhaustive match.
- **Mobile** — `mobile-frontend/src/components/tool_card.rs`. Mobile dispatches with
  `if let`, not an exhaustive `match`, so a typed variant with no mobile arm falls
  through **silently** to a Rust `Debug` dump. The compiler will not catch that. Any
  new typed orchestration variant must land its mobile arm in the same change.
- **Agent identity** — cards name a child agent by its live name from server-owned
  agent state, falling back to the raw id. Never an invented label; a bare uuid is
  unreadable, but a wrong name is worse.

### Markdown is an injection sink

The sent message is fed into `inner_html` on **both** surfaces, and it is not
necessarily authored by the agent you are talking to — agents routinely relay text they
did not write (a fetched page, a file's contents, another agent's output). Both
renderers therefore carry the same hardening contract, and any new consumer must use
one of them rather than rolling its own:

- raw block/inline HTML is downgraded to escaped text (so `<img src=x onerror=…>` and
  `<svg onload=…>` render as visible text, not as live markup with live handlers);
- link/image URLs are scheme-filtered to `http` / `https` / `mailto` / relative
  (so `javascript:` and `data:` cannot survive).

`frontend/src/markdown.rs` and `mobile-frontend/src/markdown.rs` share that contract
and use syntect's bundled grammars for language-tagged fences. Desktop adds a
language label and copy button; mobile colors tokens with its light or dark theme.

### The await card has exactly one agent roster

The live rows (from `AgentControlProgress`) name every watched agent with live status.
The completion renderer must **not** list them again: a second roster is the same
duplication the raw JSON was, just prettier. It contributes only what the live rows
cannot — they always render *now* — namely the wait's verdict at the moment it
returned: a single concise line of counts (`Wait returned · 2 ready · 1 still
thinking`), plus any agent that came back **failed**, named explicitly, since counts
alone would bury a failure and the live row beside it may since have changed.

Statuses in that verdict are the tool's own, rendered **verbatim** — never re-derived
from current agent state, which would silently rewrite history.

Mobile has no `ToolProgress` wiring, so on mobile the typed request/completion *is* the
roster. That is not a duplicate — it is the sole presentation there.

### Long content

A sent message can be thousands of characters, and it must never swallow the view.

- **Desktop** clamps the *rendered* container by `max-height` (never the Markdown
  source — truncating source breaks mid-fence and mid-table) with a `Show more` toggle.
  The overflow is measured from the DOM and **re-measured on resize** via a
  `ResizeObserver`: measured only at mount, a card narrowed afterwards (a dragged
  splitter, the 720px reflow) would clip content with no toggle to reveal it. Because
  `overflow: hidden` clips visually but leaves children in the tab order, focus inside
  the clipped region **expands** the card, so nothing is ever focused while invisible.
- **Mobile** bounds the body's height and makes it **scrollable** instead. Stated
  plainly as a deliberate divergence: the behavior differs, the guarantee does not —
  full content, always reachable, never dominating. A scroll container needs no
  measurement, no `ResizeObserver`, and can never leave a focusable child clipped out of
  sight. In `Summary`, mobile puts the message behind a **closed** disclosure so the
  mode does what it says.

## Implementation

### Server Structure

`server/src/agent_control_mcp.rs` follows the same embedded-loopback pattern as
`server/src/debug_mcp.rs`:

- `start_server()` returns normal-control and await-only HTTP URLs plus a
  private credential authority
- loopback-only bind, reject non-loopback peers
- MCP tool dispatch routes to `HostHandle` / agent actor operations
- tool responses use protocol types directly where protocol events are returned

### Discovery Reads Published State

`tools/list` is on every provider's startup and restore path, so it must not
queue behind unrelated work. It reads only authoritative published state and
never awaits the host state owner, another actor, or disk:

- The agent registry publishes each agent's discovery entry (its own
  start-payload watch, parent link, and spawn-bound swarm workspace policy)
  before the agent's actor starts, and retracts it on removal. Role changes are
  sent on that start watch before they are acknowledged.
- The settings store publishes every committed document before acknowledging
  the write. That publication is the single authority for agent-control
  enablement and depth limits (the MCP servers and depth guidance an agent is
  launched with, swarm launch, discovery, and invocation) and for complexity
  tiers. A hand edit of `settings.json` takes effect when the store next
  commits a write or the host restarts.
- Depth, delegation capability, swarm policy, role, and tier filtering use
  exactly the same rules as invocation.
- An unregistered caller, an undeterminable depth, or a closed publication is
  an explicit error. There is no fallback catalog.

`tools/call` keeps its live checks: a swarm member's current membership and
policy, committed settings, and live caller authority are re-checked on every
invocation. Discovery reflects the swarm policy bound at spawn, which cannot
change for an existing session.

Content-free diagnostics are opt-in. `RUST_LOG=tyde_mcp_discovery=debug`
traces each MCP HTTP exchange (received, response head, and whether the body
completed, errored, or was dropped) and each discovery result. Those events
carry a hashed caller reference, outcome, tool count, and duration, plus the
host state owner's executing operation and awaited leaf at receipt.
`RUST_LOG=tyde_host_state=debug` traces each owner operation's enqueue, start,
and end, with call site, queue wait, run time, and outcome. It also traces each
swarm-registry or session-store request made while an operation executes.
Neither target records credentials, raw IDs, request or response bodies,
schemas, or chat content.

### Startup MCP Injection

In `startup_mcp_servers_for_settings()`, add the agent-control MCP URL when
`settings.tyde_agent_control_mcp_enabled` is true:

```rust
if settings.tyde_agent_control_mcp_enabled {
    servers.push(StartupMcpServer {
        name: "tyde-agent-control".to_string(),
        transport: StartupMcpTransport::Http {
            url: agent_control_mcp.url.clone(),
            headers: HashMap::new(),
            bearer_token_env_var: None,
        },
    });
    servers.push(StartupMcpServer {
        name: "tyde-agent-await".to_string(),
        transport: StartupMcpTransport::Http {
            url: agent_control_mcp.await_url.clone(),
            headers: HashMap::new(),
            bearer_token_env_var: None,
        },
    });
}
```

When the registry assigns the new `AgentId`, it injects the corresponding
signed bearer credential into both HTTP transports. The credential is not
derived from or replaceable by an `agent_id` query/header value.

### Agent Output Storage

Agent actors own a typed `AgentControlLatestOutput` record and update it by
observing output events in original source order. They never reverse-scan or
fall back through replay history. `AgentBootstrapPayload` carries this typed
record explicitly, so reconnect history cannot overwrite a newer error with an
older message. Production and dev-driver projection, debug result shape, and
byte-capping logic all come from protocol shared code.

### Advantage Over External Driver

Because the server owns agent state directly, the embedded implementation stays
simple:

- no protocol connection bootstrapping for the production MCP surface
- no snapshot derivation from client-side event streams
- no bootstrap quiescence window
- direct access to agent records, status, and actor-owned event history
- no synthetic parent queued-message path for child output

The dev-driver connection is the explicit host/admin surface: it uses Tyde's
typed host protocol rather than the caller-authenticated MCP endpoint. Its
stdio tool server scopes targets it creates; in-process test handles may opt
into the host/admin view explicitly.

## Non-Goals For This Slice

This implementation does **not** try to rebuild every legacy integration
feature.

Specifically out of scope:

- persisted UI toggles beyond `HostSettings` (no separate config file)
- tool-policy enforcement in the MCP server
- remote control / SSH tunneling
- synchronous spawn-and-read convenience tools
- MCP cancellation tools

## Future Work

Once the embedded shape is stable, the next useful additions are:

1. Recursive agent control: agents spawned via agent-control MCP themselves
   receive the agent-control MCP surface.
2. Host-owned cost/concurrency limits for MCP-spawned agents.
3. Tool-policy enforcement (restrict which tools spawned agents can use).

---

## Summary

Agent control MCP follows the same pattern as debug MCP:

- embedded loopback HTTP MCP server in `tyde-server`
- injected into agents as a startup MCP server
- `HostSettings.tyde_agent_control_mcp_enabled` (default: true)
- `HostSettings.tyde_agent_control_max_depth` (default: 3)
- no external process, no shell involvement, no separate protocol connection
- server has direct access to agent lifecycle — simpler implementation
- explicit await/read flow; no child-output injection into parent user queues

That keeps the workflow power while staying aligned with the rewrite
philosophy and the proven debug MCP pattern.

---

## Workbench Tools

The control endpoint also exposes `tyde_list_workbenches` and
`tyde_create_workbench`. Both require an authenticated, active caller. Access
mode is advisory and does not change tool availability.

These tools are deliberately least-privilege scoped. The caller must be
assigned to a project. The server resolves that assignment to its canonical
standalone parent, and listing returns only that parent and its workbenches.
`caller_project_id` remains the caller's actual assigned project, not that
canonical parent. A worker spawned with a workbench's `project_id` is already
in that workbench; it must not create or enter another one to start work.
Creation requires that exact parent id; an unrelated project id is rejected.
The explicit id is retained as a confirmation guard rather than inferred from
ambient paths.

Swarm workspace authorization is separate from ordinary caller scope.
Writable project members list the selected parent and its current workbenches
and may create or remove workbenches under that parent. Writable host members
list every current project/workbench and may create or remove workbenches under
any parent project on that host. These lists include workbenches created after
swarm launch. Read-only and single-workbench members cannot manage workbenches.
All swarm members remain unable to spawn children, reviews, workflows, or
teams; their additional workspace authority is not delegation authority.

Creation accepts a branch, an optional non-blank display name, and optional
`base_ref`. The server resolves the base in every parent root before mutation,
passes only full commit SHAs to git, and reports each parent root, worktree
root, base SHA, and dirty-parent flag. Dirty parent content is never copied.

Workbench creation has two actions: `action: "create_only"` (the default)
leaves the caller in its project, while `action: "enter"` schedules entry into
the new workbench. Coordinators create only and call `tyde_spawn_agent` with
the workbench's `project_id`; workers request reviews of their own project.

`tyde_move_to_project` enters an existing workbench or returns to its standalone
parent. It accepts an explicit project id within the caller's canonical project
scope. The caller must finish its current turn immediately after scheduling
entry, without editing or requesting review. At the safe idle boundary the
server changes the native backend workspace and saved conversation assignment,
emits `AgentProjectChanged` with the canonical `AgentStartPayload`, and sends
an automatic continuation. Agent identity, conversation, and parent-agent
relationship are preserved. UI grouping, workspace roots, and reviews follow
that one project assignment; shell directory changes never reassign it.
Pending entry blocks child spawns and reviews. User interruption cancels it.
Destination removal or relocation failure is surfaced explicitly without
claiming the agent entered it. Team, workflow, and swarm scopes cannot move
independently; existing manual UI moves still require an idle standalone agent.

The server derives authoritative roots from the selected project. Supplied roots must
match; missing/removing projects, mismatches, and a request with neither a
project nor roots fail before agent registration.

### Board tools (protocol 98)

`tyde_board_read`, `tyde_board_move`, and `tyde_board_lanes` on agent-control
call the same `BoardCommandPayload` handler as the host UI stream. The bearer
credential identifies the caller's own top-level card and canonical parent
project. There is no `tyde_board_nest` tool: move's destination is a lane name
or a parent `BoardCardId`; a lane destination also un-nests.

Before the first actual lane edit, Agent sees no board tools and Orchestrator
and Root see only `tyde_board_lanes`. After editing, Agent sees read and move;
Orchestrator and Root see all three. Invocation rechecks these rules, project
ownership and the current role. Agent cannot pass `card_id`, even its own;
privileged roles may specify any card on their project board. Unknown lane
errors list the project's lane names. A move sends no agent messages, except
the keep-working wake below.

### Keep-working lanes (protocol 104)

`BoardLane.keep_working` forbids idling. Whenever a top-level agent whose card
(or nested card's parent) sits in such a lane is idle, its actor immediately
sends a `MessageOrigin::LaneKeepWorking` message naming the lane. There is no
kick budget: wakes repeat on every idle edge, and moving an idle card into the
lane (or enabling the flag) wakes it too. The host publishes card placement
through a watch; the actor alone decides from its own idle state. It does not
wake while a turn, queued or held input, user question, background work,
compaction, project move or usage pause is pending, and a user Stop suspends
wakes until the next user or agent message.

Lane reads omit the optional `lanes` input; replacements include it. Move input
is `BoardToolMoveInput` (destination, optional note, optional card_id). Tool
schemas are generated from protocol types. UI moves must supply their observed
card version; MCP moves read the current card and submit the same versioned
command, so concurrent edits still reject rather than overwrite.

`tyde_board_read` returns `BoardToolReadResult`: the typed board snapshot plus
`own_card_id`, resolved from the bearer identity. Agents do not guess which
card is theirs from names or history.

### Await board membership

`tyde_await_board` is on **agent-await**, not agent-control. Like board read,
it is discoverable only for a top-level caller with customized lanes, scoped
to the standalone parent project (including its workbenches). Children and
swarm members cannot use it. All roles may watch their own project.

Input is `{scope, members}`. Scope is `{kind: "board"}` or
`{kind: "lane", lane_id: "<stable lane ID>"}`; `members` is the last observed
set of stable `BoardCardId`s, with no duplicates. Lane membership includes
nested cards in their parent's lane. Board membership includes every card,
regardless of placement. Compare sets, not ordering, names, activity, session
bindings, card versions or the lane-configuration version.

Return `{project_id, scope, members, added, removed}` immediately if the current
set differs, otherwise wait for a server event without a deadline. Empty input
membership returns existing members immediately, or waits if the scope is empty.
Use board read for card details; carry the returned membership into the next
wait. For a landing queue, snapshot ready commits, process that batch, then
wait with the previously observed membership: arrivals during the batch return
immediately. A leave-and-return between observations is not a net membership
change and is intentionally not an event journal.

The host subscribes before reading the authoritative board; mutations and live
card lifecycle changes signal its actor-owned watch channel. Notifications are
runtime invalidations, not a second board model. Unrelated activity can cause
an internal reread, never a successful unchanged result. Progress notifications
keep the MCP transport alive but do not poll state. Cancellation, closing the
caller, and host restart use the same await lifecycle as agent waits. Removing
the watched lane, deleting the project, moving the caller to another parent
project, or storage failures explicitly fail the wait. Lane renaming preserves
the watch. No move sends a message or starts an agent.
