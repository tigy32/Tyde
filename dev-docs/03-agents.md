# Agent Protocol

This document specifies the protocol additions for agent lifecycle and chat
streaming in Tyde2. It builds on the wire protocol defined in `02-protocol.md`
and follows the philosophy in `01-philosophy.md`.

---

## 1. Overview

An **agent** is a long-lived coding assistant session managed by the server. The
client creates agents by sending input events; the server streams output events
back as the agent works. All agent state lives on the server. The client renders
whatever events arrive.

The protocol is event-driven. There are no request IDs, no response correlation,
and no request/response pairing. The client sends a `spawn_agent` event and then
listens for output events on the agent's stream. The stream URL is the
correlation mechanism.

Key principles:
- **Server owns agent state.** The client never reconstructs agent semantics.
- **Streams are the routing key.** Every agent gets its own stream per
  subscriber. Events on that stream are that agent's events.
- **`ChatEvent` is the output event model.** The battle-tested `ChatEvent` enum
  from the old protocol is carried forward exactly. It is wrapped in a single
  `FrameKind::ChatEvent` variant, not decomposed into individual frame kinds.
- **Strong typing everywhere.** IDs are newtypes (`AgentId`), states are enums,
  tool types are tagged unions.

### Relation to old Tyde protocol

Carry forward (minimal subset):
- A trimmed `ChatEvent` enum with 12 core variants and their data types
  (`ChatMessage`, `TypingStatusChanged`, `StreamStartData`,
  `StreamTextDeltaData`, `StreamEndData`, `ToolRequest`,
  `ToolExecutionCompletedData`, etc.)
- Typed tool request/result modeling (`ToolRequestType`, `ToolExecutionResult`)
- `TypingStatusChanged(bool)` as the single source of truth for agent
  activity (typing indicator, shimmer, button state)

Redesign:
- Remove `Invoke/Result` request-response framing entirely
- Replace string event dispatch (`event: "..."`) with `FrameKind` enum variants
- Use stream paths as routing/correlation (`/agent/<id>/<instance>`), not
  `conversation_id` strings
- `TypingStatusChanged(bool)` carried forward from old protocol as the
  exclusive signal for agent activity state

---

## 2. Stream URLs for Agents

### Pattern

```
/agent/<agent_id>/<instance_id>
```

Example: `/agent/a1b2c3d4-e5f6-7890-abcd-ef1234567890/f9e8d7c6-b5a4-3210-fedc-ba0987654321`

- `agent_id` — The persistent agent identity on the server (UUID,
  server-generated). This is how you address the agent.
- `instance_id` — A per-subscriber stream instance (UUID, server-generated per
  connection). This is how the server routes events to a specific subscriber.

### Rules

- The **server** generates both UUIDs. The client does not generate agent
  stream URLs.
- The server sends all output events for that agent on this stream.
- The client sends follow-up input events (e.g. `send_message`) on the same
  stream.
- Each agent stream instance has independent sequence counters for each
  direction (client→server and server→client), both starting at 0.
- An agent stream instance is tied to its connection. When the connection
  closes, the instance is gone.

### Multi-frontend and replay

Multiple frontends can connect to the same server. Each gets their own
`instance_id` for the same `agent_id`, and both converge on the same agent
state.

When a new frontend subscribes to an existing agent, the server replays a
semantic history on the new instance stream, then continues streaming live
events. Live subscribers receive granular streaming events as they happen, but
completed streams are stored for replay as `MessageAdded` plus any tool
events. Metadata-only `MessageMetadataUpdated` events are stored in the raw
agent output log with their own sequence numbers, so incremental readers such
as `read_output(after_seq)` and `tyde_read_agent` can observe them. The
`agent_bootstrap` projection folds those metadata updates into the matching
`MessageAdded` row when the referenced `message_id` is present, then omits the
standalone metadata event from the bootstrap payload. Late subscribers
therefore see one patched bootstrap row instead of an unpatched row followed by
a patch. If a subscriber joins while a stream is active, the replay includes
the completed semantic history, then one `StreamStart` plus aggregated text and
reasoning deltas for the in-progress stream. The replayed events have fresh
sequence numbers (starting at 0) on the new instance — they are not copies of
sequence numbers from other instances.

A backend may reserve an authoritative provider message identity before it has
renderable evidence. It publishes `StreamStart` only once text, reasoning, an
explicit tool container, or images supplied by that backend's authoritative
schema make the response visible. The shared message model treats schema-backed
images as renderable. Codex's completed `imageGeneration` items supply generated
image payloads; those images remain renderable even without accompanying text.
An empty reasoning item completes only that item, not its containing provider
response. Each thread selects one response projection at startup or resume;
no-output completions and projection errors never select a second handler.
A truly contentless authoritative completion publishes no stream, metadata
patch, or durable message row. Clients preserve reasoning/tool/image-only messages as
received and never synthesize fallback response text.

This means:
- Frontend A spawns an agent. It gets `/agent/<id>/<instance_A>`.
- Frontend B connects later and subscribes. It gets `/agent/<id>/<instance_B>`
  with a compact replay of all completed work, followed by live events going
  forward.
- Both frontends see the same logical agent state. The server stores the
  canonical replay log per agent, not per subscriber.

When a new client completes the handshake, the server automatically subscribes
it to all active (non-terminated) agents. For each active agent, the server
allocates a new `instance_id`, replays the semantic history, and then streams
live events. There is no explicit "subscribe" input event — subscription is
automatic on connection.

### Why server-generated?

The server owns agent identity. If the client generated the UUID, it would need
to optimistically assume the agent exists before the server confirms creation.
Instead: the client sends `spawn_agent` on the `/host/<uuid>` stream (the
connection control stream). The server creates the agent, generates its
`agent_id` and `instance_id`, and emits `AgentStart` (the birth certificate,
always seq 0) on the new `/agent/<agent_id>/<instance_id>` stream. The client
learns the stream URL from this event.

---

## 3. New FrameKind Variants

The `FrameKind` enum gains these variants:

```rust
pub enum FrameKind {
    // Existing handshake kinds
    Hello,
    Welcome,
    Reject,

    // Input events (client → server)
    SpawnAgent,
    SendMessage,

    // Output events (server → client)
    AgentStart,
    ChatEvent,
    AgentError,
}
```

### Input kinds

| Kind           | Stream                              | Direction        | Description |
|----------------|-------------------------------------|------------------|-------------|
| `SpawnAgent`   | `/host/<uuid>`                      | client → server  | Create a new agent |
| `SendMessage`  | `/agent/<agent_id>/<instance_id>`   | client → server  | Send follow-up message to existing agent |

### Output kinds

| Kind           | Stream                              | Direction        | Description |
|----------------|-------------------------------------|------------------|-------------|
| `AgentStart`   | `/agent/<agent_id>/<instance_id>`   | server → client  | Agent birth certificate (first frame, seq 0) |
| `ChatEvent`    | `/agent/<agent_id>/<instance_id>`   | server → client  | All chat/streaming events (wraps `ChatEvent` enum) |
| `AgentError`   | `/agent/<agent_id>/<instance_id>`   | server → client  | Agent-level error |

### Notes

- `SpawnAgent` is sent on the `/host/<uuid>` stream because the agent doesn't
  exist yet — there's no agent stream to send it on.
- `SendMessage` is sent on the agent's stream because the agent already exists.
- All output events are sent on the agent's stream, including the very first
  `AgentStart` event that tells the client the agent was created.
- `AgentStart` is always seq 0 on any agent stream — it is the first frame.
- `ChatEvent` is a single frame kind that wraps the entire `ChatEvent` enum.
  The inner enum's `kind` tag discriminates the specific event type
  (`StreamStart`, `StreamDelta`, `ToolRequest`, etc.).

---

## 4. Input Event Payloads (Client → Server)

### SpawnAgentPayload

Sent on `/host/<uuid>` with kind `SpawnAgent`.

```rust
pub struct SpawnAgentPayload {
    pub name: String,
    pub parent_agent_id: Option<AgentId>,
    pub project_id: Option<ProjectId>,
    pub params: SpawnAgentParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnAgentParams {
    New {
        workspace_roots: Vec<String>,
        prompt: String,
        backend_kind: BackendKind,
        cost_hint: Option<SpawnCostHint>,
    },
    Resume {
        session_id: SessionId,
        prompt: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnCostHint {
    Low,
    #[serde(rename = "med", alias = "medium")]
    Medium,
    High,
}
```

- `name` — Human-readable label for the agent.
- `parent_agent_id` — If this is a sub-agent spawned by another agent.
- `project_id` — Optional project association for this live agent.
- `params` — Explicit `new` vs `resume` spawn mode.
- `params.new.cost_hint` — Optional backend-agnostic startup hint. `low`,
  `med`, and `high` are mapped by each backend to its own cheaper or more
  capable defaults.

### SendMessagePayload

Sent on `/agent/<agent_id>/<instance_id>` with kind `SendMessage`. The stream
path identifies the target agent — no `agent_id` field needed.

```rust
pub struct SendMessagePayload {
    pub message: String,
    pub images: Option<Vec<ImageData>>,
    pub origin: Option<MessageOrigin>,
    pub tool_response: Option<SendMessageToolResponse>,
}

#[serde(tag = "kind")]
pub enum SendMessageToolResponse {
    ExitPlanMode {
        tool_call_id: String,
        decision: ExitPlanModeDecision, // approve | reject
        feedback: Option<String>,
    },
}
```

- `message` — The follow-up message content.
- `tool_response` — Optional structured response to an interactive tool request
  (currently `ExitPlanMode` approval/rejection). When present, the backend
  consumes the payload instead of treating it as a normal user turn.

**Terminated agent rule:** If the client sends `SendMessage` to an agent that
is terminated, the server emits
`AgentError { code: internal, message: "agent not running", fatal: false }` on
that stream. It does not silently discard the message.

**Stream auth rule:** The server validates that the `instance_id` in the stream
path was issued to the current connection. A `SendMessage` on an `instance_id`
that was not issued to this connection is a protocol violation — the server
panics with diagnostics (fail fast).

---

## 5. Output Event Payloads (Server → Client)

All output events are emitted on `/agent/<agent_id>/<instance_id>`. The stream
path carries the agent identity, so `ChatEvent` payloads do not need additional
agent routing. Only `AgentStartPayload` and `AgentErrorPayload` include
`agent_id` because they carry identity or standalone error context.

**Invariant:** The `agent_id` in `AgentStartPayload` and `AgentErrorPayload`
MUST match the `<agent_id>` segment in the stream path. The receiver asserts
this — a mismatch is a bug.

### AgentStartPayload

Agent birth certificate. This is always the first event on any agent stream
(seq 0). It is emitted exactly once per stream instance — it announces the
agent's existence and provides its immutable metadata. It is not a state
change event and is never emitted again.

```rust
pub struct AgentStartPayload {
    pub agent_id: AgentId,
    pub name: String,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub project_id: Option<ProjectId>,
    pub parent_agent_id: Option<AgentId>,
    pub session_id: Option<SessionId>,
    pub created_at_ms: u64,
}
```

- The `AgentStart` event is how the client learns the agent's stream URL and
  ID. After receiving it, the client renders events from this stream.
- There is no `state` field. Agent activity state is signaled by
  `TypingStatusChanged(bool)` events on the chat stream.
- There is no `summary`, `error`, or `updated_at_ms` field. These are
  runtime-mutable concerns that don't belong in a birth certificate.
- `project_id` is included because project ownership is explicit server-owned
  state, not UI inference.
- `session_id` is optional for backward compatibility and failed startups, but
  is set once the live backend session is known. Clients retain this value on
  their agent state and use it when requesting a session fork.

### ChatEvent (payload)

The `ChatEvent` enum is the payload for `FrameKind::ChatEvent`. It is carried
forward exactly from the old protocol. On the wire it looks like:

```json
{
  "stream": "/agent/<agent_id>/<instance_id>",
  "kind": "chat_event",
  "seq": 5,
  "payload": {
    "kind": "StreamDelta",
    "data": { "text": "Let me look at the code." }
  }
}
```

The inner `kind` + `data` structure comes from the `ChatEvent` enum's
`#[serde(tag = "kind", content = "data")]` representation. See section 6 for
the full enum definition and all referenced data types.

### AgentErrorPayload

Agent-level error. This is for errors that aren't tool failures or stream
issues — things like backend crashes, protocol errors with the subprocess,
or internal server errors related to this agent.

```rust
pub struct AgentErrorPayload {
    pub agent_id: AgentId,
    pub code: AgentErrorCode,
    pub message: String,
    pub fatal: bool,
}
```

- `agent_id` — Included for standalone error context.
- `code` — Machine-readable error category (enum).
- `fatal` — If `true`, the agent is dead. No further events will arrive on
  this stream after a fatal `AgentError`. If `false`, the stream continues
  (e.g. a recoverable backend hiccup).

---

## 6. Rust Types

All types below belong in `protocol/src/types.rs`.

### Typed IDs

```rust
/// Strongly typed agent identifier. Wraps a UUID string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(pub String);

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
```

### BackendKind

```rust
/// Which coding agent backend to use. Enum, not string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Tycode,
    Acp,
    Claude,
    Codex,
    Antigravity,
    Hermes,
}
```

These variants match the backends currently exposed by Tyde2: `Tycode`, `Acp`,
`Claude`, `Codex`, `Antigravity`, and `Hermes`.

`Acp` is the one open variant. It is not a single vendor's agent but any agent
that speaks the Agent Client Protocol over stdio, and *which* agent runs is a
property of the launch profile rather than the backend kind:

- The built-in `acp:kiro` profile, shown as **Kiro (ACP)**, is always present.
- Any other agent is added from Settings → Launch Profiles by giving a command,
  optional arguments, and an adapter (`stock` for a spec-conforming agent,
  `kiro` for the Kiro CLI's quirks). No code change is needed to add one.

Because the agent is per profile, so is everything derived from it: the session
settings schema is probed per agent, and backend setup probes each configured
agent's command. Surfaces that are keyed by `BackendKind` and have no profile in
hand — notably `backend_tier_configs` — resolve against the built-in profile.

### AgentErrorCode

```rust
/// Machine-readable agent error categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorCode {
    BackendFailed,
    Internal,
    Unsupported,
}
```

Minimal — only codes that exist now. More variants will be added when error
scenarios are implemented.

### FrameKind (updated)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    // Handshake
    Hello,
    Welcome,
    Reject,

    // Input events (client → server)
    SpawnAgent,
    SendMessage,

    // Output events (server → client)
    AgentStart,
    ChatEvent,
    AgentError,
}
```

### Input payloads

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnAgentPayload {
    pub name: String,
    pub parent_agent_id: Option<AgentId>,
    pub project_id: Option<ProjectId>,
    pub params: SpawnAgentParams,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnAgentParams {
    New {
        workspace_roots: Vec<String>,
        prompt: String,
        backend_kind: BackendKind,
        cost_hint: Option<SpawnCostHint>,
    },
    Resume {
        session_id: SessionId,
        prompt: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum SpawnCostHint {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessagePayload {
    pub message: String,
    pub images: Option<Vec<ImageData>>,
    pub origin: Option<MessageOrigin>,
    pub tool_response: Option<SendMessageToolResponse>,
}
```

### Output payloads

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStartPayload {
    pub agent_id: AgentId,
    pub name: String,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub parent_agent_id: Option<AgentId>,
    pub session_id: Option<SessionId>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentErrorPayload {
    pub agent_id: AgentId,
    pub code: AgentErrorCode,
    pub message: String,
    pub fatal: bool,
}
```

### ChatEvent and all referenced types

Minimal subset of the old protocol's `ChatEvent` enum — only the variants
needed for core agent interaction. More variants will be added as needed.
Data types are carried forward from the old protocol (minus `ts_rs`/
`VariantNames` derives).

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum ChatEvent {
    MessageAdded(ChatMessage),
    MessageMetadataUpdated(MessageMetadataUpdateData),
    TypingStatusChanged(bool),
    StreamStart(StreamStartData),
    StreamDelta(StreamTextDeltaData),
    StreamReasoningDelta(StreamTextDeltaData),
    StreamEnd(StreamEndData),
    ToolRequest(ToolRequest),
    ToolExecutionCompleted(ToolExecutionCompletedData),
    TaskUpdate(TaskList),
    OperationCancelled(OperationCancelledData),
    RetryAttempt(RetryAttemptData),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatMessageId(pub String);

// ── Message types ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MessageSender {
    User,
    System,
    Warning,
    Error,
    Assistant { agent: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub message_id: Option<ChatMessageId>,
    pub timestamp: u64,
    pub sender: MessageSender,
    pub content: String,
    pub reasoning: Option<ReasoningData>,
    pub tool_calls: Vec<ToolUseData>,
    pub model_info: Option<ModelInfo>,
    pub token_usage: Option<TokenUsage>,
    pub turn_token_usage: Option<TurnTokenUsage>,
    pub context_breakdown: Option<ContextBreakdown>,
    pub images: Option<Vec<ImageData>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageMetadataUpdateData {
    pub message_id: ChatMessageId,
    pub model_info: Option<ModelInfo>,
    pub token_usage: Option<TokenUsage>,
    pub turn_token_usage: Option<TurnTokenUsage>,
    pub context_breakdown: Option<ContextBreakdown>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningData {
    pub text: String,
    pub tokens: Option<u64>,
    pub signature: Option<String>,
    pub blob: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUseData {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_prompt_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnTokenUsage {
    Known {
        this_turn: Box<TokenUsage>,
        agent_total: Box<TokenUsage>,
    },
    Unavailable { reason: TokenUsageUnavailableReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenUsageUnavailableReason {
    BackendDidNotReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBreakdown {
    pub system_prompt_bytes: u64,
    pub tool_io_bytes: u64,
    pub conversation_history_bytes: u64,
    pub reasoning_bytes: u64,
    pub context_injection_bytes: u64,
    pub input_tokens: u64,
    pub context_window: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageData {
    pub media_type: String,
    pub data: String,
}

// ── Stream event data ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamStartData {
    pub message_id: Option<String>,
    pub agent: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamTextDeltaData {
    pub message_id: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEndData {
    pub message: ChatMessage,
}

// ── Tool types ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRequest {
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_type: ToolRequestType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ToolRequestType {
    ModifyFile {
        file_path: String,
        before: String,
        after: String,
    },
    RunCommand {
        command: String,
        working_directory: String,
    },
    ReadFiles {
        file_paths: Vec<String>,
    },
    SearchTypes {
        language: String,
        workspace_root: String,
        type_name: String,
    },
    GetTypeDocs {
        language: String,
        workspace_root: String,
        type_path: String,
    },
    AskUserQuestion {
        questions: Vec<AskUserQuestion>,
    },
    ExitPlanMode {
        plan: Option<String>,
        plan_path: Option<String>,
    },
    Other {
        args: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionCompletedData {
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_result: ToolExecutionResult,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ToolExecutionResult {
    ModifyFile {
        lines_added: u64,
        lines_removed: u64,
    },
    RunCommand {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    ReadFiles {
        files: Vec<FileInfo>,
    },
    SearchTypes {
        types: Vec<String>,
    },
    GetTypeDocs {
        documentation: String,
    },
    Error {
        short_message: String,
        detailed_message: String,
    },
    Other {
        result: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub bytes: u64,
}

// ── Other event data ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationCancelledData {
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryAttemptData {
    pub attempt: u64,
    pub max_retries: u64,
    pub error: String,
    pub backoff_ms: u64,
}

// ── Task types ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub description: String,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskList {
    pub title: String,
    pub tasks: Vec<Task>,
}
```

`ChatMessage.token_usage` remains the backend-normalized token usage for this
one assistant turn. The server agent actor owns the running per-agent
cumulative total. It stamps `turn_token_usage` on assistant turn-end messages
and on `MessageMetadataUpdated` patches as either `Known { this_turn,
agent_total }` or `Unavailable { BackendDidNotReport }`; clients must not infer
zero when a backend did not report usage. `AgentActivityStats.token_usage` is
the same `agent_total` snapshot so reconnecting clients can render the current
total without waiting for another turn.

Task-level token totals are server-owned, best-effort observations. The host
emits `TaskTokenUsagePayload` updates through its existing accounting worker.
Fresh accounting never gates initial agent inventory or lifecycle cleanup;
connecting eager subscribers wake that same worker after `HostBootstrap`.
The optional `HostBootstrapPayload.task_token_usages` field remains compatible
on the wire; absent observations are not measured zeroes.
A rollup is keyed by the active root
agent/session and sums that root plus descendants from explicit
`parent_agent_id` relationships. Each agent contributes its strict-self total
once; parent totals do not absorb sub-agent totals. Missing child usage is
reported as `partial`/`unavailable` with a typed reason instead of being
coerced to zero. If every row in an aggregate is unavailable, the aggregate
status is `unavailable` and split fields such as input/output tokens are omitted
rather than emitted as real zeroes. Breakdown entries are agent rows and always
carry an `agent_id`; a live agent that cannot answer its usage snapshot remains
in the tree as `AgentUnavailable`. Closed descendants are retained in the live
host's rollup from their last server snapshot. Persisting that
closed-descendant breakdown across a host restart needs a fuller per-agent usage
store; the existing session store only has a total token count and not enough
identity/model detail for this payload.

The supervisor's automatic-compaction gate uses a separate, narrower value:
the latest completed assistant turn's `ContextBreakdown.input_tokens`. A later
`MessageMetadataUpdated` patch replaces that value only when its `message_id`
matches the latest completed assistant message. A newer assistant completion
without a context breakdown makes current-context usage unavailable; the
server does not reuse an older turn or substitute per-request/per-turn token
usage, cumulative agent activity totals, or root-plus-descendant task rollups.

The supervisor uses a private three-way verdict. `Done` means the requested
work is truly complete and no user response is needed. `AwaitingUser` covers
feedback, clarification, approval, a choice or decision, and a plan or
proposal presented for review. `Continue` means executable work remains and
causes a visible supervisor follow-up. `Done` and `AwaitingUser` both settle
the turn, and automatic compaction keys on that settled state rather than on
which of the two it was: compaction relieves context pressure, which a turn
that ends by asking the user a question builds up exactly like one that ends
by finishing the work.

`TypingStatusChanged` remains authoritative for active versus idle. Separately,
the server's monotonic `activity_counter` identifies inactivity generations:
accepted input and backend activity advance it, invalidating an old debounce,
verdict, or compaction intent even when a watch notification coalesces a rapid
active-to-idle cycle. Each agent actor owns its own supervision state: it
records `idle_since` at the idle transition, waits the three-second verdict
debounce, and judges that generation once. Because the actor sees its own
backend events, the stall clock measures real activity directly rather than
inferring it from a status watch that stream deltas never reach, and a verdict
result is validated by comparing one activity counter instead of re-reading the
conversation, the session record, and the settings. A settled verdict is
retained while the actor waits; expiry performs only cheap local checks, not a
second paid verdict call. A late `MessageMetadataUpdated` patch counts as activity, so one
arriving after idle begins restarts the interval and can trigger a fresh
verdict; patches within the debounce coalesce into that generation.

Each verdict task makes one paid call. A failed start, stream, timeout, or
invalid verdict enters scheduler-owned `RetryPending` rather than retrying
immediately. `retry_attempts` is the number of additional delayed calls:
default 1 means at most two total calls, valid values are `0..=5`, and the
maximum is six total. Delays after successive failures are 30, 60, 120, 240,
and 480 seconds; exhaustion becomes `Dormant`. Activity starts a new generation
with a fresh budget. Disabling clears retry state, re-enabling observes idle
agents with a fresh interval and budget, and restart persists none of it.
Lowering the limit can exhaust a pending retry immediately; raising it
preserves attempts and the existing due time. Auto-compaction settings do not
reset classification retries. Transient failures remain structured server
logs while another delayed attempt is pending. Once actual failure-backed
attempts are exhausted, including when a live retry-limit reduction
terminalizes a failure-backed pending retry, the affected agent's chat gets one
warning for that activity generation:

> Supervisor could not verify whether this task was complete after N attempts
> and has stopped retrying. Send a follow-up message if you want the agent to
> continue.

The singular form says `1 attempt`. The count is the typed number of started
attempts; neither raw backend errors nor coarse failure kinds enter chat.
Settings-fingerprint invalidation and settings-only exhaustion remain silent.
The actor appends the warning as it lands the exhausting result, so there is no
mailbox boundary to re-check and no dedupe counter to keep: the generation it
belongs to is the one it is holding.
New activity can therefore warn once for its new generation, while activity,
disable, settings, queue, and close races reject stale appends. The warning is
recorded before live broadcast and replays through actor-lifetime attachment
and paged history. It is not injected into backend or supervisor context and
does not advance the activity counter. It is not stored across host restart or
saved-session reopen, and a close race has no global fallback notification.

Failure-backed exhaustion first enters a terminal scheduler phase with no
deadline, so an actor eligibility or close race cannot spin an immediate retry
while the warning gate is pending. If the retry limit is raised before the
actor's final live-settings sample, the stale warning is rejected and the
generation resumes `RetryPending` at the normal backoff deadline already
computed from its last failure; the edit never creates an immediate retry. A
settings edit ordered after that sample does not rewrite the warning that was
true at the boundary or resurrect the now-Dormant generation. New real
activity is the normal way to start another generation after a warning.

The scheduler tracks the one spawned verdict task independently from agent
phases. Activity or disable/re-enable may replace that task's old phase, but
verdict deadlines remain suppressed until the task releases its permit and its
completion or abort event is dequeued. This prevents a fresh past-due phase
from spinning while an older generation still owns the call slot. Attempt
counting occurs only after the agent actor authorizes the expected activity
counter and live verdict-settings fingerprint at one mailbox boundary.
Activity or verdict-relevant settings ordered before that boundary rearm for
free; changes ordered after authorization retain the spent attempt.

A failed Codex turn that emits a warning, authoritative idle status, and a
nonfatal error remains eligible for supervision. Startup and disabled-to-
enabled transitions observe already-idle eligible agents, so no active-to-idle
edge must be replayed. There is deliberately no backend circuit breaker until
failure scope can distinguish backend-wide outages from agent-specific parse,
credential, or configuration errors. During a sustained outage affecting `N`
unchanged idle agents, paid calls are therefore finite but `O(N)`: at most
`2N` by default or `6N` at the configured maximum, serialized to one in flight
per host.

A session reopened from history replays its transcript, including the user side
of it, so a restored agent settles into idle looking exactly like one that just
finished a turn. The agent actor marks that state — set when a resumed agent
starts and cleared by its first live turn — and the scheduler parks such an
agent in a distinct restore-deferred phase with no deadline. Judging replayed
history is opt-in through `supervise_restored_agents`, which defaults off
because reopening a session to read it should not spend a verdict or deliver a
follow-up. Enabling it live arms exactly the agents waiting in that phase, from
the edit rather than from their original restore instant, and disabling it again
does not retract an agent already armed. Any real turn on a restored agent makes
it ordinary: the gate applies to replayed history, never to work the agent did
under observation.

Interrupting a stalled turn is a separate, also opt-in control:
`stall_timeout_enabled` with `stall_timeout_seconds` (`1..=86_400`, default
1800). The clock measures *silence*, not turn length — every live backend event
restarts it, so a slow but working agent is never cut off, and a legitimately
long turn is only interrupted once it produces nothing at all for the whole
window. Waiting on a plan approval pauses the clock outright, since waiting on a
person is not stalling.

The agent actor owns the stall decision because it is the only place that sees
every backend event: stream deltas are progress but never reach the status
watch, so a scheduler-side clock would run early. The scheduler's deadline is
therefore a prompt to re-evaluate, and the actor answers with the interrupt, a
"not yet" carrying the remaining time, or a rejection. A "not yet" only raises
the scheduler's floor for the next question; it never moves the observed
progress instant, so a live timeout edit still recomputes from real activity.
Interrupts spend no paid call, so they are not gated on the verdict slot, carry
no attempt cost, and one is issued at most once per window — a backend that
swallows the first gets another a full window later rather than a tight loop.

The interrupt is checked against the kick budget *before* it fires: cutting a
turn short with no follow-up left to send would destroy work and offer nothing
back. The actor records one visible warning card attributing the cancel to the
supervisor before interrupting:

> [Tyde Supervisor] Interrupted this turn after no progress for N minutes. The
> supervisor is deciding how to make progress.

That card is the only place the distinction lives, deliberately: the supervision
context is a projection of the event log, so a scheduler restart cannot desync
it. The reader treats the card as excusing exactly the one cancel it precedes —
a user cancel still suppresses supervision, a second cancel still counts, and
any new message closes the window — and reports the judged turn as truncated so
the verdict prompt asks for a smaller concrete step or a different approach
instead of a repeat of what stalled. Any later input, a real message or a
supervisor kick, clears that truncation flag, so the follow-up turn is judged as
ordinary work.

Automatic compaction requires all four live conditions: the supervisor and
auto-compact setting are enabled; the generation has settled (judged `Done` or
`AwaitingUser`, or exhausted its verdict attempts); the full inactivity delay
has elapsed; and the latest
completed assistant turn has known current-context input tokens strictly
greater than the configured threshold. The delay defaults to 300 seconds and
accepts `1..=86_400` whole seconds. The threshold defaults to 200,000 tokens,
so exactly 200,000 does not qualify. A threshold of 0 removes the positive
minimum but still requires a reported value. Unavailable current context has
no fallback to older, cumulative, or task usage and is skipped with a distinct
log reason. Manual compaction is unaffected.

Delay, threshold, and auto-compact changes apply live to an already settled
classification and preserve the original `idle_since`; settled classifications
are not re-judged for those edits. Changing verdict-relevant settings while a
verdict is in flight rejects the old result but retains that started call in
the generation's budget and uses the normal delayed retry policy.
Auto-compaction-only edits do not invalidate classification. Disabling the
supervisor stops the actor's supervision deadlines; enabling it begins a fresh
interval. A host or agent restart likewise begins with a fresh `idle_since` and
persists none of the generation, phase, verdict, or deadline.

At expiry the actor evaluates the context-pressure gate against its own live
state and, if it passes, asks the host to perform the compaction. The decision
is the actor's because it is the only place that knows its context size,
whether input is queued, and whether it is closing; the execution is the
host's because a legacy compaction rotates the agent into a replacement and
only the host owns that registry. Rotation and post-compaction bootstrap
guards still apply.

Native context-compaction availability is capability-based, never inferred
from an external backend version. Claude advertises its `compact` command
during initialization. Codex and Hermes probe their namespaced methods on
request and cache a structured method-absence response for later routing.
Provider version strings remain diagnostic metadata only; missing, future,
prerelease, development, or malformed identities cannot disable a native
probe. Claude preserves the trimmed raw provider version line, including any
product suffix, rather than treating an extracted semver as capability
evidence.

Compaction selects one route when accepting the request and keeps that route
through deferred retries. A backend advertising native
compaction uses native compaction only: non-dispatch, rejection, provider
errors, and uncertain outcomes are reported as failures and never start
built-in compaction. The protocol retains the historical `native_preferred`
wire spelling for compatibility; its route is now `NativeOnly`.

Built-in compaction is selected directly for backends advertising unavailable
manual compaction or automatic-only compaction, subject to routing policy and
an authoritative transcript. It does not attempt native compaction first.
Supervisor requests remain prohibited from using built-in compaction for an
automatic-only backend. Preparation persists `FallbackPreparing` with method
`InlineFallback` before launching the summarizer and retains the input barrier
until the operation finishes.

The implementation guarantees only that compaction **starts no earlier than**
the configured inactivity delay. This repository defines no provider cache
TTL, and the 300-second default cannot guarantee that compaction starts or
finishes before an external five-minute cache expires. If cache preservation
becomes a hard SLA, product must provide a documented backend TTL and measured
headroom below it rather than inventing a margin here.

Warning cards, including the supervisor-exhaustion warning, predate dedicated
live-region semantics. Adding a polite `role="status"` and a Warning-specific
accessible label remains a recommended cross-cutting accessibility follow-up;
this behavior does not change markup for existing warning sources.

---

## 7. Backends

Agents are backed by a **backend** — the actual coding agent process that does
the work. The `Backend` trait is the abstraction boundary between the agent actor
and the underlying implementation. Each `BackendKind` variant maps to a concrete
backend type.

### The Backend trait

```rust
pub struct BackendSpawnConfig {
    pub cost_hint: Option<SpawnCostHint>,
}

pub trait Backend: Send + 'static {
    fn spawn(
        workspace_roots: Vec<String>,
        initial_prompt: String,
        config: BackendSpawnConfig,
    ) -> impl Future<Output = Result<(Self, EventStream), String>> + Send
    where
        Self: Sized;

    fn send(&self, input: AgentInput) -> impl Future<Output = bool> + Send;
}
```

- `BackendSpawnConfig.cost_hint` — backend-agnostic startup hint. Real backends
  may map this to a cheaper model, lower reasoning effort, or both.
- `spawn(workspace_roots, initial_prompt, config)` — static constructor.
  Creates a new session and returns a handle (`Self`) for sending input and an
  `EventStream` for reading output. True duplex — send and receive are
  independent.
- `send(&self, input)` — send an `AgentInput` to the backend. Returns `false`
  if the backend has terminated and can't accept input.
- Backends are **not object-safe** — the agent actor knows the concrete type at
  compile time. The trait uses `impl Future` (not `async fn` in trait) by
  design.

The trait has since grown beyond this minimal sketch. In addition to
`session_id()` / `resume()` / `list_sessions()` from `05-session-resume.md`, it
exposes `interrupt(&self) -> bool` (cooperative cancel of the active turn,
returns `false` if unsupported) and `shutdown(self)` (hard teardown).
`interrupt_and_send(&self, payload)` replaces the running turn with a new
message as one operation. A provider that can start its own work between an
interrupt and a later send must override it, or that work answers first; the
default interrupts and hands the message back for the actor to send at idle.
The agent actor type-erases these through a `BackendSender` so the actor loop can drive
any concrete backend.

### EventStream

Separate type for reading `ChatEvent`s from the backend:

```rust
pub struct EventStream {
    rx: mpsc::Receiver<ChatEvent>,
}

impl EventStream {
    pub async fn recv(&mut self) -> Option<ChatEvent> { ... }
}
```

Returns `None` when the backend has terminated. The agent actor owns the
`EventStream` and reads from it independently of sending input through the
`Backend` handle.

### AgentInput

The typed input enum — the contract between the connection/host layer and the
agent actor. This is an internal type, not a wire protocol type.

```rust
pub enum AgentInput {
    SendMessage(SendMessagePayload),
}
```

`AgentInput` models *content* sent to the backend. Out-of-band control such as
interrupt is **not** an `AgentInput` variant — it is a separate `Backend`
capability (`interrupt()`), dispatched to the agent actor as
`AgentCommand::Interrupt`. See `22-claude-persistent-process.md` for how the
Claude backend implements interrupt as a cooperative control_request over a
long-lived process.

### BackendKind dispatch

The protocol carries both `BackendKind` and the optional `SpawnCostHint`, so
the host/registry can choose a concrete backend and pass the startup hint
through unchanged.

Today, the host-backed integration path still uses `MockBackend` for protocol
tests and development fixtures. The direct backend wrappers used by
`tests/tests/backend.rs` already honor `BackendSpawnConfig.cost_hint`, so the
wire shape is in place and the mapping logic is backend-specific.

### MockBackend

The test/development backend. For each input message, it emits a deterministic
`StreamStart` → `StreamDelta` → `StreamEnd` turn. No network calls, no
subprocess. Useful for integration tests and UI development without a real
coding agent.

### Real backends

Real backends spawn or connect to the respective CLI/tool process, translate
backend output into `ChatEvent`s, and implement the same `Backend` trait. Each
may map `SpawnCostHint` differently:

- `Claude`: lower or higher model family (`haiku` / `sonnet` / `opus`)
- `Codex`: lower or higher reasoning effort, and eventually model overrides
- `Antigravity`: exact `agy models` labels and native `agy --conversation=<UUID>`
  resume for sessions whose ID is the Antigravity conversation UUID
- `Hermes`: native `tui_gateway.entry` JSON-RPC over stdio; Tyde maps gateway
  events directly to `ChatEvent` and does not use ACP, the dashboard
  WebSocket, PTY/xterm, or ANSI parsing
- `Acp`: any Agent Client Protocol agent over stdio. Capabilities are
  negotiated from the `initialize` response rather than assumed —
  `agentCapabilities.loadSession` gates resume, `promptCapabilities.image`
  gates image input, and `agentCapabilities.sessionCapabilities.list` gates
  `session/list` — and an agent advertising `authMethods` is authenticated
  before `session/new`. `messageId` is optional in ACP, so an agent that omits
  it gets a deterministic server-generated message identity instead of having
  its output dropped.

  Session enumeration prefers the spec: an agent advertising
  `sessionCapabilities.list` is listed with `session/list`, following
  `nextCursor` and filtering by `cwd`, so it needs no adapter code to be
  resumable. Adapters cover only agents that list out of band — Kiro reads its
  own JSON session files on the server and advertises nothing.
- Others: backend-specific model selection where supported

### Key design decisions

- **Backend doesn't know about `StreamPath` or instance IDs.** It just produces
  `ChatEvent`s. The Host stamps streams per subscriber.
- **Backend doesn't receive `BackendKind` as a parameter.** A `MockBackend`
  knows it's mock, a `ClaudeBackend` knows it's Claude. The kind is metadata in
  `AgentStartPayload`, not something passed to the backend.
- **Backend startup policy lives in `BackendSpawnConfig`.** Shared knobs like
  `cost_hint` belong in an explicit config object, not by overloading the
  prompt or `BackendKind`.
- **Backend doesn't receive the agent name.** That's metadata in
  `AgentStartPayload`, not the backend's concern.
- **The trait uses `impl Future`** (not `async fn` in trait) because backends
  are not object-safe by design. The agent actor knows the concrete type.

---

## 8. Agent Lifecycle

### Creation

```
Client                          Server
  │                               │
  │─── SpawnAgent ───────────────→│  (on /host/<uuid>)
  │    { workspace_roots,         │
  │      prompt, backend_kind,    │
  │      name }                   │
  │                               │
  │                               │  Server allocates agent_id and instance_id,
  │                               │  creates /agent/<agent_id>/<instance_id>,
  │                               │  then starts backend subprocess and sends
  │                               │  initial prompt.
  │                               │
  │←── AgentStart ───────────────│  (on /agent/<agent_id>/<instance_id>, seq 0)
  │    { agent_id, name,          │
  │      backend_kind, ... }      │
  │                               │
  │←── ChatEvent ────────────────│  (seq 1)
  │    { kind: "StreamStart",     │
  │      data: { agent: "..." }}  │
  │                               │
```

The client now knows the agent exists and its stream URL. It renders events
from `/agent/<agent_id>/<instance_id>`. The `StreamStart` event signals the
agent is thinking.

**Stream allocation ordering:** The server MUST allocate the agent stream
(`/agent/<agent_id>/<instance_id>`) before attempting backend startup. If
backend startup fails, the error events are delivered on this already-allocated
stream. The stream is never allocated lazily.

If startup fails, the client sees the agent stream open with:
1. `AgentStart { ... }` (seq 0 — always emitted)
2. `AgentError { fatal: true, code: backend_failed, ... }` (stream is dead)

### Streaming a response turn

```
  │←── ChatEvent ────────────────│
  │    { kind: "StreamStart",     │
  │      data: { agent: "...",    │
  │        model: "claude-..." }} │
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamDelta",     │
  │      data: { text: "Let " }} │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamDelta",     │
  │      data: { text: "me " }}  │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamDelta",     │
  │      data: { text: "look." }}│
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "ToolRequest",     │
  │      data: { tool_call_id:   │
  │        "tc_1", ... }}         │
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "ToolExecution-    │
  │      Completed", data: {     │
  │        tool_call_id: "tc_1", │
  │        ... }}                 │
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamDelta",     │
  │      data: { text: "Based "}}│
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamEnd",       │
  │      data: { message: ... }} │
  │                               │
```

A single response turn goes: `StreamStart` → N × (`StreamDelta` |
`StreamReasoningDelta` | `ToolRequest` | `ToolExecutionCompleted`) →
`StreamEnd`. The `StreamStart`/`StreamEnd` bookends delineate turn boundaries.
Sequence numbers provide ordering. One active turn at a time per agent stream.
Every published stream closes exactly once. A provider identity reserved but
never published is not a stream and is cleared on cancellation without a
fabricated `StreamEnd`.

The agent may produce multiple turns if it's working autonomously (each turn is
a complete `StreamStart`...`StreamEnd` cycle).

### State transitions during a turn

Agent activity state is signaled exclusively by `TypingStatusChanged(bool)`:

- **Agent starts working** → `ChatEvent(TypingStatusChanged(true))` — emitted
  by the backend before the first `StreamStart` of an agentic loop.
- **Agent finishes all work** → `ChatEvent(TypingStatusChanged(false))` —
  emitted when the backend is truly idle (after the final `StreamEnd`, after
  all tool execution completes). This does NOT fire between turns in an
  agentic loop — only when the agent is done.
- **Agent hits fatal error** → `AgentError { fatal: true }` (stream is dead,
  no further events)

`TypingStatusChanged` is the **exclusive** source of truth for whether the
agent is actively working. The frontend MUST use this event (not
`StreamStart`/`StreamEnd`) to drive the shimmer, typing indicator, and button
state. `StreamStart`/`StreamEnd` delineate individual LLM turns within the
agentic loop but do NOT indicate overall agent activity.

### Follow-up messages

```
  │─── SendMessage ──────────────→│  (on /agent/<agent_id>/<instance_id>)
  │    { message: "Now refactor" }│
  │                               │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamStart" ... }│
  │    ...                        │
  │←── ChatEvent ────────────────│
  │    { kind: "StreamEnd" ... }  │
  │                               │
```

### Termination

On fatal error:

```
  │←── AgentError ───────────────│
  │    { code: backend_failed,    │
  │      message: "...",          │
  │      fatal: true }            │
  │                               │
```

After `AgentError { fatal: true }`, the stream is dead. No further events on
either side. There is no terminal status event — the fatal error *is* the
terminal event.

### Multiple turns (autonomous work)

When an agent works autonomously (tool use → reasoning → more tool use), the
server emits multiple `StreamStart`...`StreamEnd` cycles on the same stream,
all wrapped in `ChatEvent` frames.

```
  │←── ChatEvent (StreamStart) ──│  Turn 1 (agent is thinking)
  │←── ChatEvent (StreamDelta) ──│
  │←── ChatEvent (ToolRequest) ──│
  │←── ChatEvent (ToolExec...) ──│
  │←── ChatEvent (StreamEnd) ────│
  │                               │
  │←── ChatEvent (StreamStart) ──│  Turn 2 (agent is thinking)
  │←── ChatEvent (StreamDelta) ──│
  │←── ChatEvent (StreamEnd) ────│  Final assistant item complete
  │←── ChatEvent (Typing(false)) │  Done, agent idle
  │                               │
```

### Multi-frontend replay

```
Frontend A                      Server                      Frontend B
  │                               │                               │
  │─── SpawnAgent ───────────────→│                               │
  │←── AgentStart ───────────────│                               │
  │←── ChatEvent(StreamStart) ───│                               │
  │←── ChatEvent(StreamDelta) ───│                               │
  │←── ChatEvent(StreamEnd) ─────│                               │
  │                               │                               │
  │                               │  Frontend B connects, server  │
  │                               │  allocates new instance_id    │
  │                               │                               │
  │                               │──── AgentStart ──────────────→│  (replay, seq 0)
  │                               │──── ChatEvent(MessageAdded) ─→│  (compact replay)
  │                               │                               │
  │─── SendMessage ──────────────→│                               │
  │←── ChatEvent(StreamStart) ───│──── ChatEvent(StreamStart) ──→│  (live)
  │    ...                        │    ...                        │
```

Both frontends see identical logical agent state. Frontend B's compact replay
has fresh sequence numbers starting at 0 on its own instance stream.

---

## 9. What Changes in Server and Client Crates

### protocol crate

- Add all types from section 6 to `types.rs`.
- Add new `FrameKind` variants.
- Update `FrameKind::Display` impl.

### server crate

- **Agent actor.** Each agent runs as a single tokio task (actor pattern per
  philosophy). The actor owns: the backend subprocess handle, the agent's
  state, and the canonical replay log for that agent. It receives messages via
  an `mpsc` channel from the connection handler.
- **Replay log.** Each agent actor maintains an ordered semantic replay log
  (`AgentStart`, durable `ChatEvent` state, and `AgentError` frames) emitted
  since creation. Granular `StreamDelta` and `StreamReasoningDelta` frames are
  broadcast live but not buffered forever after the stream completes. The same
  actor-level rule applies to resumed sessions: if a backend re-emits
  historical work as streaming events during resume, those events are compacted
  into the replay log before later subscribers see them.
- **Agent registry.** A registry mapping
  `AgentId → mpsc::Sender<AgentCommand>` so the connection handler can route
  `SendMessage` events to the right agent actor.
- **Subscriber management.** Each agent tracks its active subscribers (one per
  connected frontend). When a new subscriber connects, the agent replays its
  compact replay log on the new instance stream, then adds the subscriber to the
  live fanout list.
- **Connection handler changes:**
  - After handshake, enter a message dispatch loop that reads envelopes and
    routes them based on `kind`:
    - `SpawnAgent` → create a new agent actor, register it, allocate the
      instance stream, send the `AgentStart` event (seq 0).
    - `SendMessage` → look up the agent by stream path, forward to its actor.
  - The connection handler also multiplexes outgoing events from all agent
    actors onto the single wire (agents send events via an `mpsc` channel back
    to the connection handler, which writes them as envelopes).
- **Outgoing sequence tracking.** The connection handler tracks per-stream
  outgoing sequence numbers and stamps them on envelopes before writing.
  Instance streams have independent sequence counters.
- **Fail fast** on protocol violations (kind/stream mismatch, unexpected
  frame kinds).

### client crate

- **Post-handshake event loop.** After `connect()`, the client needs to read
  envelopes in a loop and dispatch them. The client library should expose an
  event stream (e.g. `async fn next_event() -> Event`) rather than raw
  envelopes.
- **Sending input events.** Helper methods like `spawn_agent(payload)` and
  `send_message(stream, text)` that construct and send the right envelopes
  with correct sequence numbers.
- **Agent stream tracking.** The client tracks which agent streams exist (from
  `AgentStart` events) and validates incoming sequence numbers per-stream.

### tests crate

- The `Fixture` needs to evolve: the server side must run a full message loop
  (not just handshake), and the fixture should expose helpers for sending
  input events and collecting output events.
- New test cases:
  - Spawn an agent → receive `AgentStart` (seq 0) on the new stream.
  - Send a message → receive `ChatEvent(StreamStart)`...
    `ChatEvent(StreamEnd)` cycle.
  - Fatal error → receive `AgentError(fatal: true)`, then no more events.
  - Sequence number validation across interleaved `/host/*` and multiple
    `/agent/*` streams.
  - Multi-frontend replay: two clients connect, second client receives compact
    replay (starting with `AgentStart` at seq 0) with fresh sequence numbers,
    then both receive identical live events.

---

## 10. Decisions and Rationale

### Why `ChatEvent` as a single FrameKind instead of individual variants?

The `ChatEvent` enum is battle-tested from the old protocol. It exactly matches
what backends actually emit. Decomposing it into individual `FrameKind` variants
would create a second representation of the same event taxonomy — two enums
that must stay in sync, with translation code between them. One `FrameKind`
variant wrapping the existing enum is simpler, has zero translation overhead,
and is immediately compatible with all existing backend event handling code.

### Why no `TurnId`?

Sequence numbers already provide strict ordering. `StreamStart`/`StreamEnd`
bookends are sufficient to delineate turn boundaries — the client knows a turn
started when it sees `StreamStart` and ended when it sees `StreamEnd`. Adding a
`TurnId` to every event within a turn is redundant with this structural
guarantee and adds a field that must be generated, propagated, and validated for
no additional information.

### Why `TypingStatusChanged` instead of deriving state from `StreamStart`/`StreamEnd`?

An agentic loop may have multiple `StreamStart`/`StreamEnd` cycles
(LLM turn → tool execution → next LLM turn). If the frontend derived typing
state from these bookends, the shimmer would flicker off between turns while
tools execute. `TypingStatusChanged(bool)` is emitted once at the start of
the loop (`true`) and once at the very end (`false`), giving the frontend a
single, stable signal for the entire duration the agent is working. Backends
own this signal because only the backend knows when the agentic loop is truly
complete.

### Why `/agent/<agent_id>/<instance_id>` instead of `/agent/<agent_id>`?

Multiple frontends can connect to the same server simultaneously. Each needs
its own stream with independent sequence numbers (per the wire protocol spec).
The `instance_id` is the per-subscriber discriminator. The `agent_id` is the
persistent identity used for addressing the agent across connections.

### Why not `spawn_agent` on the agent stream?

The agent doesn't exist yet. The client can't address a stream that doesn't
have a UUID. The `SpawnAgent` event goes on the host stream (which already
exists from handshake). The server responds on the *new* agent stream.

### Why `AgentStart` as a one-shot birth certificate?

`AgentStart` carries immutable metadata (name, backend_kind, workspace_roots)
and is emitted exactly once per stream at seq 0. It is not a state change
event. This is simpler than a combined status/metadata payload that also carries
mutable state — the birth certificate never changes, so the client never has to
diff or merge it. Runtime state changes flow through `ChatEvent` like all other
chat events.

### Why no `agent_id` in `ChatEvent` payloads?

The stream path `/agent/<agent_id>/<instance_id>` carries the agent identity.
Duplicating it in every `StreamDelta` payload is redundant and violates "one
source of truth." Only `AgentStartPayload` (the birth certificate) and
`AgentErrorPayload` (standalone error context) carry `agent_id`.

### Why `AgentErrorCode` enum?

Strong typing over strings. Variants include `BackendFailed`, `Internal`, and
`Unsupported`; add new variants when error scenarios are implemented, not
preemptively.

### What about `interrupt_agent` / `cancel_agent` / `terminate_agent`?

Implemented. Interrupt is a first-class capability:
`FrameKind::Interrupt` + `InterruptPayload` on the agent stream → host/router →
`AgentCommand::Interrupt` → `Backend::interrupt()`, which reports an
`InterruptOutcome`. Each backend maps it onto its native cancel
(`SessionCommand::CancelConversation`). The wire-visible result is an
`OperationCancelled` `ChatEvent` followed by `TypingStatusChanged(false)`. See
`22-claude-persistent-process.md` for the Claude backend's interrupt
implementation. Hard termination (`CloseAgent` / `shutdown`) is separate.

### What about `reasoning` deltas?

Already handled — `ChatEvent::StreamReasoningDelta` is part of the carried-
forward `ChatEvent` enum.


## Message provenance and Tyde permissions

The server projects input provenance into `MessageSender` before publishing
or saving a chat event. Human input remains `User`; delegated messages carry
`MessageOrigin::Agent` with the sender's identity and render as
`MessageSender::Agent`. Tyde-owned notices, including workbench entry and
restart continuations, render as `System`. Replay preserves the same typed
classification; the UI never classifies messages by their text.

`SetAgentTydePermissions` selects `Agent`, `Orchestrator`, or `Root`. The actor
persists the role with the session and emits `AgentTydePermissionsChanged`;
`AgentStart` and `NewAgent` carry current state for eager and lazy clients.
The header offers an icon-only, monochrome menu titled **Tyde permissions**.
The sidebar renders the same role icon without policy prose or badges.

All roles may install and edit skills and refresh the skill index. These
operations are not Tyde configuration changes, even through `tyde-config`.
Read-only restrictions still apply. Deleting a skill remains a Root action.

- **Agent:** control own sub-agents, not peers or parents. Finish the task so
  the parent can read or await results instead of unsolicited status updates.
- **Tyde Orchestrator:** control any agent and add new steering, agent presets,
  or review aspects for self-improvement. Never edit or remove existing
  configuration, or change remote access, authentication, or host pairing.
- **Root:** use every Tyde control, including editing and removing existing
  configuration, when carrying out the human's request.

New agents default to Agent, including human-created roots, agent-created
parentless roots, and children of Root. Selecting the built-in Tyde Operator
as a new human chat explicitly starts Root. Saved roles survive resume.
Role assignment is separate from creation provenance and parent ownership.
The MCP configuration surface reports the current role from the server and
returns its guidance with tool results. Injected startup MCP credentials bind
those reports and message attribution to the actual caller, not a supplied
sender name. The external Operator controller retains its existing authority.

These are **soft behavioral roles**, not an OS security sandbox. Existing
lifecycle, credential, swarm, and child-scope contracts still apply; an
explicit Orchestrator or Root may use global agent-control from a child.
Roles do not block incoming messages, prune queues, disable supervision, or
cancel running work. Changing a role does not inject a chat message, steer a
turn, write a steering entry, or modify AGENTS.md. The model reads current
role guidance through MCP before taking Tyde actions; API access outside this
surface can bypass an advisory role. The earlier human-only lock prototype
was replaced by this design, not retained as an additional security control.
