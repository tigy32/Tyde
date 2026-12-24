//! The single stateful boundary between backend events and Tyde chat events.
//!
//! Backends provide provider data; this emitter owns response presentation
//! identities, tool ownership, ordering, and terminal state. Illegal backend
//! transitions are contained without fabricating messages or tool calls, and
//! reported as an Error message when the turn ends.
//!
//! Containment used to be release-only; debug builds panicked instead. That
//! panic fired while the state mutex guard was held, which poisoned the mutex
//! and turned every later call into a panic, and it fired on whichever tokio
//! task the backend happened to be on, where tokio swallowed it. A debug build
//! therefore did not fail loudly on a violation — it silently stopped emitting.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use protocol::{
    ChatEvent, ChatMessageId, ContextBreakdown, ImageData, MessageMetadataUpdateData,
    MessageTokenUsage, ModelInfo, ModelRequestTokenUsage, ReasoningData, StreamEndData,
    StreamStartData, StreamTextDeltaData, TaskList, ToolExecutionCompletedData, ToolExecutionMode,
    ToolExecutionOutcome, ToolProgressData, ToolRequest, ToolRequestType, ToolUseData,
};

pub struct TurnEmitter {
    inner: std::sync::Mutex<TurnEmitterState>,
}

struct TurnEmitterState {
    tx: mpsc::UnboundedSender<Value>,
    agent: String,
    surface_protocol_violations: bool,
    typing_active: bool,
    goal_status: Option<protocol::GoalStatus>,
    current_response: Option<OpenResponse>,
    declared_tools: HashMap<String, DeclaredTool>,
    open_tool_requests: IndexMap<String, EmittedToolRequest>,
    completed_tool_requests: HashMap<String, CompletedToolRequest>,
    retired_tool_call_ids: IndexMap<String, CompletedToolRequest>,
    violations: Vec<String>,
}

const RETIRED_TOOL_CALL_LEDGER_CAP: usize = 1024;

struct EmittedToolRequest {
    tool_type: ToolRequestType,
    execution_mode: ToolExecutionMode,
    progress_owner: Option<Weak<str>>,
}

struct CompletedToolRequest {
    tool_type: ToolRequestType,
    outcome: ToolExecutionOutcome,
    progress_owner: Option<Weak<str>>,
}

#[derive(Clone)]
struct DeclaredTool {
    owner: ChatMessageId,
    declaration: ToolUseData,
}

#[derive(Clone, Copy)]
pub struct AgentName<'a>(pub &'a str);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHandle {
    token: String,
    message_id: ChatMessageId,
}

impl ResponseHandle {
    pub(crate) fn message_id(&self) -> ChatMessageId {
        self.message_id.clone()
    }
}

struct OpenResponse {
    handle: ResponseHandle,
    message_id: ChatMessageId,
    model: Option<String>,
    content: String,
    reasoning: String,
    /// Where `stream_start` was called. A response left open at the end of a
    /// turn is reported to the user, and until this was recorded the report
    /// named no call site at all — `codex.rs` alone opens responses from eleven
    /// of them, so the report could not be acted on.
    opened_at: &'static std::panic::Location<'static>,
}

#[derive(Default)]
pub struct StreamEndPayload {
    pub content: String,
    pub model_info: Option<ModelInfo>,
    pub token_usage: Option<MessageTokenUsage>,
    pub reasoning: Option<ReasoningData>,
    pub tool_calls: Vec<ToolUseData>,
    pub context_breakdown: Option<ContextBreakdown>,
    pub images: Vec<ImageData>,
}

pub struct AssistantMessagePayload {
    pub message_id: Option<ChatMessageId>,
    pub content: String,
    pub reasoning: Option<ReasoningData>,
    pub tool_calls: Vec<ToolUseData>,
    pub model_info: Option<ModelInfo>,
    pub token_usage: Option<MessageTokenUsage>,
    pub context_breakdown: Option<ContextBreakdown>,
    pub images: Vec<ImageData>,
}

pub struct RetryAttemptPayload<'a> {
    pub attempt: u64,
    pub max_retries: u64,
    pub error: &'a str,
    pub backoff_ms: u64,
}

impl TurnEmitter {
    pub fn new(tx: mpsc::UnboundedSender<Value>) -> Self {
        Self::new_for_agent(tx, AgentName("assistant"))
    }

    pub fn new_for_agent(tx: mpsc::UnboundedSender<Value>, agent: AgentName<'_>) -> Self {
        let surface_protocol_violations =
            crate::host_release_version().is_some_and(|version| version.is_prerelease());
        Self::new_for_agent_with_protocol_violation_policy(tx, agent, surface_protocol_violations)
    }

    fn new_for_agent_with_protocol_violation_policy(
        tx: mpsc::UnboundedSender<Value>,
        agent: AgentName<'_>,
        surface_protocol_violations: bool,
    ) -> Self {
        Self {
            inner: std::sync::Mutex::new(TurnEmitterState {
                tx,
                agent: agent.0.to_owned(),
                surface_protocol_violations,
                typing_active: false,
                goal_status: None,
                current_response: None,
                declared_tools: HashMap::new(),
                open_tool_requests: IndexMap::new(),
                completed_tool_requests: HashMap::new(),
                retired_tool_call_ids: IndexMap::new(),
                violations: Vec::new(),
            }),
        }
    }

    #[track_caller]
    pub fn stream_start(&self, model: Option<&str>) -> ResponseHandle {
        self.lock()
            .stream_start(model, std::panic::Location::caller())
    }

    pub fn stream_delta(&self, response: &ResponseHandle, text: &str) {
        if text.is_empty() {
            return;
        }
        self.lock().stream_delta(response, text);
    }

    pub fn stream_reasoning_delta(&self, response: &ResponseHandle, text: &str) {
        if text.is_empty() {
            return;
        }
        self.lock().stream_reasoning_delta(response, text);
    }

    pub fn stream_end(&self, response: ResponseHandle, payload: StreamEndPayload) {
        self.lock().stream_end(&response, payload);
    }

    /// Declares tool calls on a response that is still streaming, so their cards
    /// appear while the tools run rather than when the response closes. A
    /// backend whose response boundary only arrives *after* its tools have
    /// finished — Codex, whose boundary is a `tokenUsage` change — would
    /// otherwise leave every card invisible for the duration of the command.
    ///
    /// The same declarations must still be passed to `stream_end`; that is what
    /// records them on the persisted message.
    pub fn declare_streaming_tools(
        &self,
        response: &ResponseHandle,
        declarations: Vec<ToolUseData>,
    ) {
        self.lock().declare_streaming_tools(response, declarations);
    }

    pub fn tool_request(&self, tool_call_id: &str, tool_type: ToolRequestType) -> bool {
        self.lock().tool_request(tool_call_id, tool_type)
    }

    /// A plan approval the host asks for on its own, with no assistant response
    /// declaring it — Grok re-asks one its previous process left unanswered as
    /// soon as `session/load` finishes.
    pub fn interjected_plan_approval_request(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        tool_type: ToolRequestType,
    ) -> bool {
        self.lock()
            .interjected_plan_approval_request(tool_call_id, tool_name, tool_type)
    }

    pub fn tool_completed(&self, tool_call_id: &str, outcome: ToolExecutionOutcome) {
        self.lock().tool_completed(tool_call_id, outcome);
    }

    pub(crate) fn has_pending_tool_request(&self, tool_call_id: &str) -> bool {
        self.lock().is_tool_pending(tool_call_id)
    }

    /// A live background owner can publish progress long after its launch
    /// completes. Its request enters the bounded ledger only after release.
    pub(crate) fn retain_tool_progress(&self, id: &str) -> Option<Arc<str>> {
        let mut state = self.lock();
        if let Some(request) = state.retired_tool_call_ids.shift_remove(id) {
            state.completed_tool_requests.insert(id.to_owned(), request);
        }
        let owner = if let Some(request) = state.open_tool_requests.get_mut(id) {
            &mut request.progress_owner
        } else {
            &mut state.completed_tool_requests.get_mut(id)?.progress_owner
        };
        if let Some(existing) = owner.as_ref().and_then(Weak::upgrade) {
            return Some(existing);
        }
        let handle = Arc::from(id);
        *owner = Some(Arc::downgrade(&handle));
        Some(handle)
    }

    pub(crate) fn has_known_tool_request(&self, tool_call_id: &str) -> bool {
        let state = self.lock();
        state.is_tool_pending(tool_call_id)
            || state.completed_tool_requests.contains_key(tool_call_id)
            || state.retired_tool_call_ids.contains_key(tool_call_id)
    }

    pub(crate) fn has_pending_background_tools(&self) -> bool {
        self.lock()
            .open_tool_requests
            .values()
            .any(|request| request.execution_mode == ToolExecutionMode::Background)
    }

    pub(crate) fn is_tool_background(&self, tool_call_id: &str) -> bool {
        self.lock()
            .open_tool_requests
            .get(tool_call_id)
            .is_some_and(|request| request.execution_mode == ToolExecutionMode::Background)
    }

    pub(crate) fn tool_request_name(&self, tool_call_id: &str) -> Option<String> {
        let state = self.lock();
        state
            .declared_tools
            .get(tool_call_id)
            .map(|declaration| declaration.declaration.name.clone())
    }

    pub(crate) fn tool_request_command(&self, tool_call_id: &str) -> Option<String> {
        let state = self.lock();
        let request = state.open_tool_requests.get(tool_call_id)?;
        let command = match &request.tool_type {
            ToolRequestType::RunCommand { command, .. } => Some(command.as_str()),
            _ => None,
        };
        command
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .map(str::to_owned)
    }

    pub fn fail_pending_tool(&self, tool_call_id: &str, error: &str) -> bool {
        let mut state = self.lock();
        if !state.is_tool_pending(tool_call_id) {
            return false;
        }
        state.emit_tool_completion(
            tool_call_id,
            ToolExecutionOutcome::Failed {
                message: "Tool execution failed".to_owned(),
                details: Some(error.to_owned()),
                normalization_failure: None,
                result: None,
            },
        );
        true
    }

    pub fn cancel_pending_tool(&self, tool_call_id: &str, message: &str) -> bool {
        let mut state = self.lock();
        if !state.is_tool_pending(tool_call_id) {
            return false;
        }
        state.cancel_open_tool(tool_call_id, message);
        true
    }

    /// Open foreground machine work that must finish before terminal idle.
    /// Human-response cards remain answerable after the provider stops typing.
    pub fn open_foreground_tool_ids(&self) -> Vec<String> {
        self.lock()
            .open_tool_requests
            .iter()
            .filter(|(_, request)| {
                request.execution_mode == ToolExecutionMode::Foreground
                    && !awaits_user_response(&request.tool_type)
            })
            .map(|(tool_call_id, _)| tool_call_id.clone())
            .collect()
    }

    pub fn cancel_pending_foreground_tools(&self, message: &str) {
        self.cancel_pending_foreground_tools_except(message, &[]);
    }

    pub(crate) fn cancel_pending_foreground_tools_except(&self, message: &str, spared: &[String]) {
        let mut state = self.lock();
        let pending = state
            .open_tool_requests
            .iter()
            .filter(|(tool_call_id, request)| {
                request.execution_mode == ToolExecutionMode::Foreground
                    && !spared.contains(tool_call_id)
            })
            .map(|(tool_call_id, _)| tool_call_id.clone())
            .collect::<Vec<_>>();
        for tool_call_id in pending {
            state.cancel_open_tool(&tool_call_id, message);
        }
    }

    pub fn tool_progress(&self, data: &protocol::ToolProgressData) {
        if data.tool_call_id.trim().is_empty() {
            self.lock()
                .violation("empty_tool_call_id", "tool progress carried an empty id");
            return;
        }
        self.lock().send_tool_progress(data);
    }

    pub fn operation_cancelled(&self, message: &str) {
        self.lock().abort(message);
    }

    pub fn interrupt_acknowledged(&self, message: &str) {
        self.lock().abort(message);
    }

    pub(crate) fn close(&self, message: &str) {
        let mut state = self.lock();
        state.close(message);
        let (replacement, receiver) = mpsc::unbounded_channel();
        drop(receiver);
        state.tx = replacement;
    }

    pub fn user_message(
        &self,
        content: &str,
        images: Option<Vec<ImageData>>,
        origin: Option<protocol::MessageOrigin>,
    ) {
        let mut state = self.lock();
        state.send_chat(ChatEvent::MessageAdded(protocol::ChatMessage {
            inline_images: Vec::new(),
            origin,
            message_id: None,
            timestamp: now_ms(),
            sender: protocol::MessageSender::User,
            content: content.to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images,
        }));
    }

    pub fn system_message(&self, content: &str) {
        let mut state = self.lock();
        state.send_chat(ChatEvent::MessageAdded(simple_message(
            protocol::MessageSender::System,
            content,
        )));
    }

    pub fn warning_message(&self, content: &str) {
        let mut state = self.lock();
        state.send_chat(ChatEvent::MessageAdded(simple_message(
            protocol::MessageSender::Warning,
            content,
        )));
    }

    pub fn error_message(&self, content: &str) {
        let mut state = self.lock();
        state.send_chat(ChatEvent::MessageAdded(simple_message(
            protocol::MessageSender::Error,
            content,
        )));
    }

    pub fn replay_assistant_message(&self, payload: AssistantMessagePayload) {
        self.lock().assistant_message(payload);
    }

    pub fn message_metadata_updated(&self, update: MessageMetadataUpdateData) {
        self.lock().message_metadata_updated(update);
    }

    pub fn model_request_token_usage(&self, usage: &ModelRequestTokenUsage) {
        let data = serde_json::to_value(usage).expect("model request token usage must serialize");
        self.lock().send(json!({
            "kind": "ModelRequestTokenUsage",
            "data": data,
        }));
    }

    pub fn total_only_token_usage(&self, total_tokens: u64) {
        self.lock().send(json!({
            "kind": "TotalOnlyTokenUsage",
            "data": { "total_tokens": total_tokens },
        }));
    }

    pub(crate) fn resume_replay_complete(&self) {
        self.lock().send(json!({ "kind": "ResumeReplayComplete" }));
    }

    pub(crate) fn compaction_event(&self, event: &super::compaction::BackendCompactionEvent) {
        let data = serde_json::to_value(event).expect("backend compaction event must serialize");
        self.lock().send(json!({
            "kind": "BackendCompaction",
            "data": data,
        }));
    }

    pub(crate) fn is_typing(&self) -> bool {
        self.lock().typing_active
    }

    #[track_caller]
    pub fn typing_status_changed(&self, typing: bool) {
        let idle_caller = std::panic::Location::caller();
        let mut state = self.lock();
        if typing == state.typing_active {
            return;
        }
        if !typing {
            // Both ends of the report matter: which terminal path declared the
            // turn over, and which `stream_start` opened the response it walked
            // away from. The volume says whether real output was at stake or
            // only an empty shell.
            if let Some(open) = state.current_response.take() {
                let detail = state.end_open_response_at_idle(open, idle_caller);
                state.violation("idle_with_open_response", detail);
            }
            let foreground_tools = state
                .open_tool_requests
                .iter()
                .filter(|(_, request)| {
                    request.execution_mode == ToolExecutionMode::Foreground
                        && !awaits_user_response(&request.tool_type)
                })
                .map(|(tool_call_id, _)| tool_call_id.clone())
                .collect::<Vec<_>>();
            if let Some(tool_call_id) = foreground_tools.first() {
                state.violation(
                    "idle_with_foreground_tool",
                    format!("typing ended while foreground tool '{tool_call_id}' was still open"),
                );
            }
            for tool_call_id in foreground_tools {
                state.cancel_open_tool(
                    &tool_call_id,
                    "Backend became idle before tool execution completed",
                );
            }
            state.retire_completed_tools();
            state.report_violations();
        }
        state.send_chat(ChatEvent::TypingStatusChanged(typing));
        state.typing_active = typing;
    }

    pub fn goal_changed(&self, goal: Option<protocol::NativeGoal>) {
        let mut state = self.lock();
        if let Some(goal) = &goal
            && goal.status == protocol::GoalStatus::Complete
            && state
                .goal_status
                .is_some_and(|previous| previous != protocol::GoalStatus::Complete)
        {
            state.send_chat(ChatEvent::GoalCompleted(goal.clone()));
        }
        state.goal_status = goal.as_ref().map(|goal| goal.status);
        state.send_chat(ChatEvent::GoalChanged(goal));
    }

    pub fn goal_capabilities(&self, capabilities: protocol::GoalCapabilities) {
        self.lock()
            .send_chat(ChatEvent::GoalCapabilities(capabilities));
    }

    pub fn slash_commands(&self, catalog: protocol::SlashCommandCatalog) {
        self.lock()
            .send_chat(ChatEvent::SlashCommandsChanged(catalog));
    }

    pub fn task_update(&self, tasks: &TaskList) {
        self.lock().send_chat(ChatEvent::TaskUpdate(tasks.clone()));
    }

    pub fn retry_sequence(&self, sequence: protocol::RetrySequence) {
        self.lock()
            .send_chat(ChatEvent::RetrySequenceUpdated(sequence));
    }

    pub fn diagnostic_message(
        &self,
        mut message: protocol::ChatMessage,
    ) -> protocol::ChatMessageId {
        let id = protocol::ChatMessageId(Uuid::new_v4().to_string());
        message.message_id = Some(id.clone());
        self.lock().send_chat(ChatEvent::MessageAdded(message));
        id
    }

    pub fn identified_retry_attempt(
        &self,
        payload: RetryAttemptPayload<'_>,
    ) -> protocol::RetryAttemptId {
        let id = protocol::RetryAttemptId(Uuid::new_v4().to_string());
        self.lock()
            .send_chat(ChatEvent::RetryAttempt(protocol::RetryAttemptData {
                id: Some(id.clone()),
                attempt: payload.attempt,
                max_retries: payload.max_retries,
                error: payload.error.to_owned(),
                backoff_ms: payload.backoff_ms,
            }));
        id
    }

    pub fn retry_attempt(&self, payload: RetryAttemptPayload<'_>) {
        self.lock()
            .send_chat(ChatEvent::RetryAttempt(protocol::RetryAttemptData {
                id: None,
                attempt: payload.attempt,
                max_retries: payload.max_retries,
                error: payload.error.to_owned(),
                backoff_ms: payload.backoff_ms,
            }));
    }

    pub fn session_started(&self, session_id: &str) {
        self.lock().send(json!({
            "kind": "SessionStarted",
            "data": { "session_id": session_id },
        }));
    }

    pub fn backend_error(&self, message: &str) {
        self.lock().send(json!({
            "kind": "Error",
            "data": message,
        }));
    }

    pub fn conversation_cleared(&self) {
        let mut state = self.lock();
        state.reset_turn_state();
        state.typing_active = false;
        state.open_tool_requests.clear();
        state.declared_tools.clear();
        state.completed_tool_requests.clear();
        state.retired_tool_call_ids.clear();
        state.send(json!({ "kind": "ConversationCleared" }));
    }

    pub fn settings(&self, data: Value) {
        self.lock().send(json!({
            "kind": "Settings",
            "data": data,
        }));
    }

    pub fn sessions_list(&self, sessions: Vec<Value>) {
        self.lock().send(json!({
            "kind": "SessionsList",
            "data": { "sessions": sessions },
        }));
    }

    pub fn profiles_list(&self, profiles: Vec<Value>) {
        self.lock().send(json!({
            "kind": "ProfilesList",
            "data": { "profiles": profiles },
        }));
    }

    pub fn module_schemas(&self, schemas: Vec<Value>) {
        self.lock().send(json!({
            "kind": "ModuleSchemas",
            "data": { "schemas": schemas },
        }));
    }

    pub fn models_list(&self, models: Vec<Value>) {
        self.lock().send(json!({
            "kind": "ModelsList",
            "data": { "models": models },
        }));
    }

    pub fn subprocess_stderr(&self, line: &str) {
        self.lock().send(json!({
            "kind": "SubprocessStderr",
            "data": line,
        }));
    }

    pub fn subprocess_exit(&self, exit_code: Option<i32>) {
        self.lock().send(json!({
            "kind": "SubprocessExit",
            "data": { "exit_code": exit_code },
        }));
    }

    pub fn is_stream_open(&self) -> bool {
        self.lock().current_response.is_some()
    }

    /// The response this turn is streaming into, opening one if none is.
    ///
    /// Response lifetime belongs to the emitter: it retires the open response at
    /// `stream_end`, and drops it if the turn goes idle while it is still open.
    /// A backend that keeps its own `Option<ResponseHandle>` is caching state it
    /// does not own, and every write through a copy the emitter has since
    /// retired is rejected without the backend being told. Measured on Codex: a
    /// turn went idle with a response still open, and the next turn's entire
    /// answer arrived as 71 rejected deltas and a rejected `stream_end` — the
    /// user got an error banner where their reply should have been. Ask the
    /// owner rather than keeping a copy of what it owns.
    #[track_caller]
    pub fn ensure_open_response(&self, model: Option<&str>) -> ResponseHandle {
        let caller = std::panic::Location::caller();
        let mut state = self.lock();
        if let Some(open) = state.current_response.as_ref() {
            return open.handle.clone();
        }
        state.stream_start(model, caller)
    }

    /// The response this turn is streaming into, or `None` if none is open.
    ///
    /// The read for a caller that is about to *close* a response. Unlike
    /// [`Self::ensure_open_response`] it never mints one, because opening a
    /// response only to end it publishes an empty message to the user.
    pub fn open_response(&self) -> Option<ResponseHandle> {
        self.lock()
            .current_response
            .as_ref()
            .map(|open| open.handle.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TurnEmitterState> {
        self.inner.lock().expect("TurnEmitter mutex poisoned")
    }
}

impl TurnEmitterState {
    fn send(&self, event: Value) {
        let _ = self.tx.send(event);
    }

    fn send_chat(&mut self, event: ChatEvent) {
        match serde_json::to_value(event) {
            Ok(event) => self.send(event),
            Err(error) => self.violation(
                "chat_event_serialization",
                format!("failed to serialize a typed chat event: {error}"),
            ),
        }
    }

    fn violation(&mut self, code: &'static str, detail: impl std::fmt::Display) {
        let detail = detail.to_string();
        tracing::error!(
            violation = code,
            detail,
            "Backend event transition violated the chat protocol"
        );
        self.violations.push(format!("[{code}] {detail}"));
    }

    /// Emitted before the turn's `TypingStatusChanged(false)` so it lands inside
    /// the turn that produced it.
    fn report_violations(&mut self) {
        if self.violations.is_empty() {
            return;
        }
        let violations = std::mem::take(&mut self.violations);
        if !self.surface_protocol_violations {
            tracing::debug!(
                count = violations.len(),
                "Suppressing user-facing protocol violation report for a stable build"
            );
            return;
        }
        let total = violations.len();
        // A wedged response repeats one violation per delta — 71 identical lines
        // in a real report. The count is the information; the repetition only
        // buries the other entries, which are the ones that say what happened.
        let mut runs: Vec<(String, usize)> = Vec::new();
        for violation in violations {
            match runs.last_mut() {
                Some((seen, count)) if *seen == violation => *count += 1,
                _ => runs.push((violation, 1)),
            }
        }
        let reported = runs
            .into_iter()
            .map(|(violation, count)| match count {
                1 => violation,
                count => format!("{violation} (x{count})"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let content = format!(
            "The backend sent {total} malformed event(s) during this turn, so the conversation \
             above may be missing tool cards or responses:\n{reported}"
        );
        self.send_chat(ChatEvent::MessageAdded(simple_message(
            protocol::MessageSender::Error,
            &content,
        )));
    }

    fn stream_start(
        &mut self,
        model: Option<&str>,
        caller: &'static std::panic::Location<'static>,
    ) -> ResponseHandle {
        tracing::debug!(
            agent = self.agent.as_str(),
            caller = %caller,
            "Opening a backend response"
        );
        if let Some((response, previous_caller)) = self
            .current_response
            .as_ref()
            .map(|response| (response.handle.clone(), response.opened_at))
        {
            self.violation(
                "overlapping_response",
                format!(
                    "a response started at {caller} while the response opened at \
                     {previous_caller} was still open"
                ),
            );
            self.discard_open_response(&response);
        }

        let message_id = ChatMessageId(Uuid::new_v4().to_string());
        let response = ResponseHandle {
            token: Uuid::new_v4().to_string(),
            message_id: message_id.clone(),
        };
        self.current_response = Some(OpenResponse {
            handle: response.clone(),
            message_id,
            model: model.map(str::to_owned),
            content: String::new(),
            reasoning: String::new(),
            opened_at: caller,
        });
        self.send_chat(ChatEvent::StreamStart(StreamStartData {
            agent: self.agent.clone(),
            model: model.map(str::to_owned),
        }));
        response
    }

    fn stream_delta(&mut self, response: &ResponseHandle, text: &str) {
        if !self.accept_ordered_response_event(response, "response_delta") {
            return;
        }
        self.current_response
            .as_mut()
            .expect("validated open response")
            .content
            .push_str(text);
        self.send_chat(ChatEvent::StreamDelta(StreamTextDeltaData {
            text: text.to_owned(),
        }));
    }

    fn stream_reasoning_delta(&mut self, response: &ResponseHandle, text: &str) {
        if !self.accept_ordered_response_event(response, "response_reasoning_delta") {
            return;
        }
        self.current_response
            .as_mut()
            .expect("validated open response")
            .reasoning
            .push_str(text);
        self.send_chat(ChatEvent::StreamReasoningDelta(StreamTextDeltaData {
            text: text.to_owned(),
        }));
    }

    fn stream_end(&mut self, response: &ResponseHandle, payload: StreamEndPayload) {
        if !self.accept_ordered_response_event(response, "response_end") {
            return;
        }
        let response = self
            .current_response
            .take()
            .expect("validated open response");
        let mut message = self.build_stream_end_message(payload, response);
        let owner = message
            .message_id
            .clone()
            .expect("stream response has a presentation id");
        message.tool_calls = self.sanitize_tool_declarations(
            owner,
            message.content.chars().count() as u64,
            std::mem::take(&mut message.tool_calls),
        );
        self.send_chat(ChatEvent::StreamEnd(StreamEndData { message }));
    }

    fn declare_streaming_tools(
        &mut self,
        response: &ResponseHandle,
        declarations: Vec<ToolUseData>,
    ) {
        if !self.accept_ordered_response_event(response, "streaming_tool_declaration") {
            return;
        }
        let open = self
            .current_response
            .as_ref()
            .expect("validated open response");
        let owner = open.message_id.clone();
        let content_len = open.content.chars().count() as u64;
        self.sanitize_tool_declarations(owner, content_len, declarations);
    }

    /// The client drops the live bubble on idle and history holds one message
    /// per `StreamEnd`, so a response left open when the turn ends would be
    /// text the user watched arrive and then lost. Publish what streamed; only
    /// an empty shell is dropped, because an empty bubble is its own defect.
    fn end_open_response_at_idle(
        &mut self,
        open: OpenResponse,
        idle_caller: &'static std::panic::Location<'static>,
    ) -> String {
        let opened_at = open.opened_at;
        match self.publish_open_response(open) {
            None => format!(
                "typing ended at {idle_caller} before the response opened at {opened_at} reached \
                 StreamEnd, discarding the empty shell"
            ),
            Some((content_len, reasoning_len, declared_len)) => format!(
                "typing ended at {idle_caller} before the response opened at {opened_at} reached \
                 StreamEnd, publishing {content_len} characters of content, {reasoning_len} of \
                 reasoning and {declared_len} declared tool calls as-is"
            ),
        }
    }

    /// Ends an interrupted response under the identity it streamed with,
    /// carrying its content, reasoning and declared tools. Returns the
    /// published volume, or `None` when only an empty shell was dropped.
    fn publish_open_response(&mut self, open: OpenResponse) -> Option<(usize, usize, usize)> {
        let owner = open.message_id.clone();
        let declared = self
            .declared_tools
            .values()
            .filter(|tool| tool.owner == owner)
            .map(|tool| tool.declaration.clone())
            .collect::<Vec<_>>();
        let content_len = open.content.chars().count();
        let reasoning_len = open.reasoning.chars().count();
        if content_len == 0 && reasoning_len == 0 && declared.is_empty() {
            return None;
        }
        let mut message = self.build_stream_end_message(StreamEndPayload::default(), open);
        message.tool_calls = self.sanitize_tool_declarations(owner, content_len as u64, declared);
        let declared_len = message.tool_calls.len();
        self.send_chat(ChatEvent::StreamEnd(StreamEndData { message }));
        Some((content_len, reasoning_len, declared_len))
    }

    fn discard_open_response(&mut self, response: &ResponseHandle) {
        if self
            .current_response
            .as_ref()
            .is_some_and(|open| &open.handle == response)
        {
            self.current_response = None;
        }
    }

    fn accept_ordered_response_event(
        &mut self,
        response: &ResponseHandle,
        event: &'static str,
    ) -> bool {
        let Some(open) = &self.current_response else {
            self.violation(event, "event arrived while no response was open");
            return false;
        };
        if &open.handle != response {
            self.violation(event, "event used a stale or foreign response handle");
            return false;
        }
        true
    }

    fn build_stream_end_message(
        &self,
        mut payload: StreamEndPayload,
        response: OpenResponse,
    ) -> protocol::ChatMessage {
        if payload.content.is_empty() {
            payload.content = response.content;
        }
        let reasoning = payload.reasoning.or_else(|| {
            (!response.reasoning.is_empty()).then_some(ReasoningData {
                text: response.reasoning,
                tokens: None,
                signature: None,
                blob: None,
            })
        });
        let model_info = payload
            .model_info
            .or_else(|| response.model.map(|model| ModelInfo { model }));

        protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(response.message_id),
            timestamp: now_ms(),
            sender: protocol::MessageSender::Assistant {
                agent: self.agent.clone(),
            },
            content: payload.content,
            reasoning,
            tool_calls: payload.tool_calls,
            model_info,
            token_usage: payload.token_usage,
            context_breakdown: payload.context_breakdown,
            images: (!payload.images.is_empty()).then_some(payload.images),
        }
    }

    fn assistant_message(&mut self, mut payload: AssistantMessagePayload) {
        let message_id = match payload.message_id.take() {
            Some(message_id) if !message_id.0.trim().is_empty() => message_id,
            Some(_) => {
                self.violation(
                    "empty_assistant_message_id",
                    "assistant replay carried an empty presentation id",
                );
                ChatMessageId(Uuid::new_v4().to_string())
            }
            None => ChatMessageId(Uuid::new_v4().to_string()),
        };
        let mut message = self.build_assistant_message(payload, message_id.clone());
        message.tool_calls = self.sanitize_tool_declarations(
            message_id,
            message.content.chars().count() as u64,
            std::mem::take(&mut message.tool_calls),
        );
        self.send_chat(ChatEvent::MessageAdded(message));
    }

    fn build_assistant_message(
        &self,
        payload: AssistantMessagePayload,
        message_id: ChatMessageId,
    ) -> protocol::ChatMessage {
        protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(message_id),
            timestamp: now_ms(),
            sender: protocol::MessageSender::Assistant {
                agent: self.agent.clone(),
            },
            content: payload.content,
            reasoning: payload.reasoning,
            tool_calls: payload.tool_calls,
            model_info: payload.model_info,
            token_usage: payload.token_usage,
            context_breakdown: payload.context_breakdown,
            images: (!payload.images.is_empty()).then_some(payload.images),
        }
    }

    fn sanitize_tool_declarations(
        &mut self,
        owner: ChatMessageId,
        content_len: u64,
        declarations: Vec<ToolUseData>,
    ) -> Vec<ToolUseData> {
        let mut accepted = Vec::with_capacity(declarations.len());
        for mut declaration in declarations {
            if declaration.tool_call_id.trim().is_empty() {
                self.violation(
                    "empty_tool_call_id",
                    "response declared a tool call with an empty id",
                );
                continue;
            }
            if declaration
                .content_offset
                .is_some_and(|offset| u64::from(offset) > content_len)
            {
                self.violation(
                    "invalid_tool_content_offset",
                    format!(
                        "tool '{}' declared an offset beyond its response content",
                        declaration.tool_call_id
                    ),
                );
                declaration.content_offset = None;
            }
            let tool_call_id = declaration.tool_call_id.clone();
            if let Some(existing) = self.declared_tools.get(&tool_call_id) {
                if existing.owner == owner
                    && existing.declaration.name == declaration.name
                    && existing.declaration.arguments == declaration.arguments
                    && existing.declaration.content_offset == declaration.content_offset
                {
                    // Already registered by `declare_streaming_tools`, which is how
                    // the card appeared while the tool ran. It still has to reach
                    // the persisted message, or the call survives only in the live
                    // view and vanishes when history is replayed.
                    accepted.push(declaration);
                    continue;
                }
                tracing::error!(
                    tool_call_id,
                    existing_owner = existing.owner.0,
                    incoming_owner = owner.0,
                    name_changed = existing.declaration.name != declaration.name,
                    arguments_changed = existing.declaration.arguments != declaration.arguments,
                    offset_changed =
                        existing.declaration.content_offset != declaration.content_offset,
                    "Conflicting tool declaration ownership or data"
                );
                self.violation(
                    "conflicting_tool_declaration",
                    format!(
                        "tool call '{tool_call_id}' was declared more than once with different data"
                    ),
                );
                continue;
            }
            if self.completed_tool_requests.contains_key(&tool_call_id)
                || self.retired_tool_call_ids.contains_key(&tool_call_id)
            {
                self.violation(
                    "reused_tool_call_id",
                    format!("completed tool call id '{tool_call_id}' was declared again"),
                );
                continue;
            }
            self.declared_tools.insert(
                tool_call_id,
                DeclaredTool {
                    owner: owner.clone(),
                    declaration: declaration.clone(),
                },
            );
            accepted.push(declaration);
        }
        accepted
    }

    fn message_metadata_updated(&mut self, update: MessageMetadataUpdateData) {
        if update.message_id.0.trim().is_empty() {
            self.violation(
                "empty_message_metadata_id",
                "message metadata carried an empty presentation id",
            );
            return;
        }
        if update.model_info.is_none()
            && update.token_usage.is_none()
            && update.context_breakdown.is_none()
        {
            return;
        }
        self.send_chat(ChatEvent::MessageMetadataUpdated(update));
    }

    fn tool_request(&mut self, tool_call_id: &str, tool_type: ToolRequestType) -> bool {
        if tool_call_id.trim().is_empty() {
            self.violation("empty_tool_call_id", "tool request carried an empty id");
            return false;
        }
        if let Some(existing) = self
            .completed_tool_requests
            .get(tool_call_id)
            .or_else(|| self.retired_tool_call_ids.get(tool_call_id))
        {
            if existing.tool_type != tool_type {
                self.violation(
                    "conflicting_duplicate_request",
                    format!("completed tool request '{tool_call_id}' was repeated with different executable data"),
                );
            }
            return false;
        }
        if !self.declared_tools.contains_key(tool_call_id) {
            self.violation(
                "undeclared_tool_request",
                format!("tool request '{tool_call_id}' was not declared by an assistant response"),
            );
            return false;
        }
        if let Some(existing) = self.open_tool_requests.get(tool_call_id) {
            if existing.tool_type == tool_type {
                return true;
            }
            self.violation(
                "conflicting_tool_request",
                format!(
                    "tool request '{tool_call_id}' was repeated with different executable data"
                ),
            );
            return false;
        }
        self.open_tool_requests.insert(
            tool_call_id.to_owned(),
            EmittedToolRequest {
                tool_type: tool_type.clone(),
                execution_mode: ToolExecutionMode::Foreground,
                progress_owner: None,
            },
        );
        let tool_name = self
            .declared_tools
            .get(tool_call_id)
            .expect("validated declared tool")
            .declaration
            .name
            .clone();
        self.send_chat(ChatEvent::ToolRequest(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name,
            tool_type,
        }));
        true
    }

    fn interjected_plan_approval_request(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        tool_type: ToolRequestType,
    ) -> bool {
        if !matches!(tool_type, ToolRequestType::ExitPlanMode { .. }) {
            self.violation(
                "interjected_non_plan_request",
                format!("only a plan approval may be requested without a declaration; '{tool_call_id}' was not one"),
            );
            return false;
        }
        if tool_call_id.trim().is_empty() {
            self.violation("empty_tool_call_id", "tool request carried an empty id");
            return false;
        }
        if self.declared_tools.contains_key(tool_call_id)
            || self.open_tool_requests.contains_key(tool_call_id)
            || self.completed_tool_requests.contains_key(tool_call_id)
            || self.retired_tool_call_ids.contains_key(tool_call_id)
        {
            self.violation(
                "reused_tool_call_id",
                format!("interjected plan approval reused tool call id '{tool_call_id}'"),
            );
            return false;
        }
        self.open_tool_requests.insert(
            tool_call_id.to_owned(),
            EmittedToolRequest {
                tool_type: tool_type.clone(),
                execution_mode: ToolExecutionMode::Foreground,
                progress_owner: None,
            },
        );
        self.send_chat(ChatEvent::ToolRequest(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            tool_type,
        }));
        true
    }

    fn tool_completed(&mut self, tool_call_id: &str, outcome: ToolExecutionOutcome) {
        if let Some(existing) = self.completed_tool_requests.get(tool_call_id) {
            if existing.outcome != outcome {
                self.violation(
                    "conflicting_duplicate_completion",
                    format!(
                        "tool '{tool_call_id}' completed twice with different outcomes: first={:?}, second={outcome:?}",
                        existing.outcome
                    ),
                );
            }
            return;
        }
        if let Some(existing) = self.retired_tool_call_ids.get(tool_call_id) {
            if existing.outcome != outcome {
                self.violation(
                    "conflicting_late_completion",
                    format!(
                        "retired tool '{tool_call_id}' changed outcome from {:?} to {outcome:?}",
                        existing.outcome
                    ),
                );
            }
            return;
        }
        if !self.open_tool_requests.contains_key(tool_call_id) {
            self.violation(
                "completion_without_request",
                format!("tool completion '{tool_call_id}' had no open request"),
            );
            return;
        }
        self.emit_tool_completion(tool_call_id, outcome);
    }

    fn send_tool_progress(&mut self, data: &ToolProgressData) {
        let Some(request) = self.open_tool_requests.get_mut(&data.tool_call_id) else {
            let finished = self
                .completed_tool_requests
                .contains_key(&data.tool_call_id)
                || self.retired_tool_call_ids.contains_key(&data.tool_call_id);
            if !finished {
                self.violation(
                    "progress_without_request",
                    format!("tool progress '{}' had no open request", data.tool_call_id),
                );
            } else if data.execution_mode == ToolExecutionMode::Background {
                // Backgrounded work outlives the call that launched it: the tool
                // returns a handle as soon as the work is handed off, so every
                // later report — including the one saying it finished — arrives
                // after the card closed. Dropping those freezes the card on its
                // first snapshot for good.
                self.send_chat(ChatEvent::ToolProgress(data.clone()));
            } else {
                self.violation(
                    "progress_after_completion",
                    format!(
                        "tool progress followed completion for '{}'",
                        data.tool_call_id
                    ),
                );
            }
            return;
        };
        if request.execution_mode == ToolExecutionMode::Background
            && data.execution_mode == ToolExecutionMode::Foreground
        {
            self.violation(
                "background_tool_returned_to_foreground",
                format!(
                    "tool '{}' moved from background back to foreground",
                    data.tool_call_id
                ),
            );
            return;
        }
        if data.execution_mode == ToolExecutionMode::Background {
            request.execution_mode = ToolExecutionMode::Background;
        }
        self.send_chat(ChatEvent::ToolProgress(data.clone()));
    }

    fn emit_tool_completion(&mut self, tool_call_id: &str, outcome: ToolExecutionOutcome) {
        let request = self
            .open_tool_requests
            .shift_remove(tool_call_id)
            .expect("validated open tool request");
        self.completed_tool_requests.insert(
            tool_call_id.to_owned(),
            CompletedToolRequest {
                tool_type: request.tool_type,
                outcome: outcome.clone(),
                progress_owner: request.progress_owner,
            },
        );
        // The declaration outlives the completion on purpose. A tool declared on
        // a still-open response can finish before that response closes, and
        // `stream_end` has to re-declare it to record the call on the persisted
        // message. Dropping it here made that re-declaration look like a reused
        // id, so the message ended up declaring nothing.
        self.send_chat(ChatEvent::ToolExecutionCompleted(
            ToolExecutionCompletedData {
                tool_call_id: tool_call_id.to_owned(),
                outcome,
            },
        ));
    }

    fn abort(&mut self, cancellation_message: &str) {
        if let Some(response) = self
            .current_response
            .as_ref()
            .map(|response| response.handle.clone())
        {
            self.discard_open_response(&response);
        }
        self.complete_pending_tools_as_cancelled("Tool execution was cancelled by user");
        self.send_chat(ChatEvent::OperationCancelled(
            protocol::OperationCancelledData {
                message: cancellation_message.to_owned(),
            },
        ));
        self.report_violations();
        self.send_chat(ChatEvent::TypingStatusChanged(false));
        self.typing_active = false;
        self.reset_turn_state();
    }

    fn close(&mut self, message: &str) {
        let foreground_active = self.current_response.is_some()
            || self.typing_active
            || self
                .open_tool_requests
                .values()
                .any(|request| request.execution_mode == ToolExecutionMode::Foreground);
        // A closed session's partial response is still the provider's output:
        // publish it under its own identity before cancelling its tools.
        if let Some(open) = self.current_response.take() {
            self.publish_open_response(open);
        }
        self.complete_pending_tools_as_cancelled(message);
        let background = self
            .open_tool_requests
            .iter()
            .filter(|(_, request)| request.execution_mode == ToolExecutionMode::Background)
            .map(|(tool_call_id, _)| tool_call_id.clone())
            .collect::<Vec<_>>();
        for tool_call_id in background {
            self.cancel_open_tool(&tool_call_id, message);
        }
        // Outside the `foreground_active` branch: closing an idle agent is the
        // one path where violations recorded after the last turn ended would
        // otherwise never be reported at all.
        self.report_violations();
        if foreground_active {
            self.send_chat(ChatEvent::OperationCancelled(
                protocol::OperationCancelledData {
                    message: message.to_owned(),
                },
            ));
            self.send_chat(ChatEvent::TypingStatusChanged(false));
            self.typing_active = false;
        }
        self.reset_turn_state();
    }

    fn complete_pending_tools_as_cancelled(&mut self, detailed_message: &str) {
        let pending = self
            .open_tool_requests
            .iter()
            .filter(|(_, request)| request.execution_mode == ToolExecutionMode::Foreground)
            .map(|(tool_call_id, _)| tool_call_id.clone())
            .collect::<Vec<_>>();
        for tool_call_id in pending {
            self.cancel_open_tool(&tool_call_id, detailed_message);
        }
    }

    fn cancel_open_tool(&mut self, tool_call_id: &str, message: &str) {
        self.emit_tool_completion(
            tool_call_id,
            ToolExecutionOutcome::Cancelled {
                message: message.to_owned(),
            },
        );
    }

    fn is_tool_pending(&self, tool_call_id: &str) -> bool {
        self.open_tool_requests.contains_key(tool_call_id)
    }

    fn reset_turn_state(&mut self) {
        self.current_response = None;
        self.retire_completed_tools();
        self.declared_tools
            .retain(|tool_call_id, _| self.open_tool_requests.contains_key(tool_call_id));
    }

    fn retire_completed_tools(&mut self) {
        let completed = self.completed_tool_requests.extract_if(|_, request| {
            request
                .progress_owner
                .as_ref()
                .is_none_or(|owner| owner.strong_count() == 0)
        });
        for (tool_call_id, outcome) in completed {
            self.retired_tool_call_ids.insert(tool_call_id, outcome);
        }
        while self.retired_tool_call_ids.len() > RETIRED_TOOL_CALL_LEDGER_CAP {
            self.retired_tool_call_ids.shift_remove_index(0);
        }
    }
}

/// Is this tool waiting on a human rather than on the machine?
///
/// A question or a plan approval is the one kind of foreground tool that is
/// *supposed* to still be open when the turn goes idle: the turn ends precisely
/// so the user can act on the card. Treating that as a stuck tool cancels the
/// card the user was asked to answer, and the answer that arrives afterwards is
/// then rejected as a completion for an id this emitter has already retired —
/// leaving the provider blocked on a response that can no longer be sent.
fn awaits_user_response(tool_type: &ToolRequestType) -> bool {
    matches!(
        tool_type,
        ToolRequestType::AskUserQuestion { .. } | ToolRequestType::ExitPlanMode { .. }
    )
}

fn simple_message(sender: protocol::MessageSender, content: &str) -> protocol::ChatMessage {
    protocol::ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender,
        content: content.to_owned(),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    }
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emitter() -> (TurnEmitter, mpsc::UnboundedReceiver<Value>) {
        emitter_with_protocol_violation_policy(true)
    }

    fn emitter_with_protocol_violation_policy(
        surface_protocol_violations: bool,
    ) -> (TurnEmitter, mpsc::UnboundedReceiver<Value>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            TurnEmitter::new_for_agent_with_protocol_violation_policy(
                tx,
                AgentName("assistant"),
                surface_protocol_violations,
            ),
            rx,
        )
    }

    /// Everything the emitter put on the wire, in order.
    fn drain(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// The violation report the user actually sees, drained from the wire.
    fn reports(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<String> {
        reports_in(&drain(rx))
    }

    fn reports_in(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| {
                (event.get("kind").and_then(Value::as_str) == Some("MessageAdded"))
                    .then(|| event.pointer("/data/content").and_then(Value::as_str))
                    .flatten()
                    .filter(|content| content.starts_with("The backend sent"))
                    .map(str::to_owned)
            })
            .collect()
    }

    #[test]
    fn an_abandoned_response_names_where_it_opened_where_it_ended_and_keeps_what_streamed() {
        let (emitter, mut rx) = emitter();
        emitter.typing_status_changed(true);
        let opened_at = line!() + 1;
        let response = emitter.stream_start(Some("test-model"));
        emitter.stream_delta(&response, "twelve chars");
        emitter.stream_reasoning_delta(&response, "abc");
        let ended_at = line!() + 1;
        emitter.typing_status_changed(false);

        let events = drain(&mut rx);
        let reports = reports_in(&events);
        assert_eq!(reports.len(), 1, "expected one report, got {reports:?}");
        let report = &reports[0];
        assert!(
            report.contains("[idle_with_open_response]"),
            "report lost its violation code: {report}"
        );
        assert!(
            report.contains(&format!("turn_emitter.rs:{opened_at}:")),
            "report does not name the stream_start call site: {report}"
        );
        assert!(
            report.contains(&format!("turn_emitter.rs:{ended_at}:")),
            "report does not name the terminal call site: {report}"
        );
        assert!(
            report.contains(
                "publishing 12 characters of content, 3 of reasoning and 0 declared tool calls as-is"
            ),
            "report does not say what was kept: {report}"
        );

        // The text the user watched stream in must reach the transcript: one
        // StreamEnd carrying it, closed before the turn is declared idle.
        let kinds = events
            .iter()
            .filter_map(|event| event.get("kind").and_then(Value::as_str))
            .collect::<Vec<_>>();
        let ends = kinds.iter().filter(|kind| **kind == "StreamEnd").count();
        assert_eq!(ends, 1, "expected exactly one StreamEnd: {kinds:?}");
        let end_index = kinds.iter().position(|kind| *kind == "StreamEnd").unwrap();
        let idle_index = kinds
            .iter()
            .rposition(|kind| *kind == "TypingStatusChanged")
            .unwrap();
        assert!(
            end_index < idle_index,
            "the response must close before the turn goes idle: {kinds:?}"
        );
        let end = &events[end_index];
        assert_eq!(
            end.pointer("/data/message/content").and_then(Value::as_str),
            Some("twelve chars"),
            "StreamEnd lost the streamed content: {end}"
        );
        assert_eq!(
            end.pointer("/data/message/reasoning/text")
                .and_then(Value::as_str),
            Some("abc"),
            "StreamEnd lost the streamed reasoning: {end}"
        );

        // An open response with nothing in it is an empty bubble, not content
        // to keep: the shell is dropped and the report says so.
        emitter.typing_status_changed(true);
        let _empty = emitter.stream_start(Some("test-model"));
        emitter.typing_status_changed(false);
        let events = drain(&mut rx);
        let reports = reports_in(&events);
        assert_eq!(reports.len(), 1, "expected one report, got {reports:?}");
        assert!(
            reports[0].contains("discarding the empty shell"),
            "report does not say the shell was dropped: {}",
            reports[0]
        );
        assert!(
            events
                .iter()
                .all(|event| event.get("kind").and_then(Value::as_str) != Some("StreamEnd")),
            "an empty shell must not publish a message: {events:?}"
        );
    }

    /// The wedge, stated as the property that makes it impossible: after a turn
    /// abandons a response, the next turn asking the owner where to stream must
    /// never be handed the abandoned one. Writing there is rejected event by
    /// event, which is how a real session lost an entire answer.
    #[test]
    fn the_turn_after_an_abandoned_response_streams_into_a_fresh_one() {
        let (emitter, mut rx) = emitter();
        emitter.typing_status_changed(true);
        let abandoned = emitter.stream_start(Some("test-model"));
        emitter.typing_status_changed(false);

        emitter.typing_status_changed(true);
        let next = emitter.ensure_open_response(Some("test-model"));
        assert_ne!(
            next, abandoned,
            "the owner handed back a response it had already thrown away"
        );
        emitter.stream_delta(&next, "the answer");
        emitter.stream_end(next, StreamEndPayload::default());
        emitter.typing_status_changed(false);

        let reports = reports(&mut rx);
        assert!(
            reports
                .iter()
                .all(|report| !report.contains("[response_delta]")),
            "the next turn's content was rejected instead of reaching the user: {reports:?}"
        );
    }

    #[test]
    fn a_closed_response_is_never_handed_back_for_more_content() {
        let (emitter, _rx) = emitter();
        emitter.typing_status_changed(true);
        let closed = emitter.stream_start(Some("test-model"));
        emitter.stream_end(closed.clone(), StreamEndPayload::default());
        assert_ne!(
            emitter.ensure_open_response(Some("test-model")),
            closed,
            "a closed response rejects every further delta"
        );
    }

    /// A caller about to *end* a response must not be able to mint one, or a
    /// turn with nothing to say publishes an empty message to the user.
    #[test]
    fn asking_for_the_open_response_never_opens_one() {
        let (emitter, mut rx) = emitter();
        emitter.typing_status_changed(true);
        assert!(emitter.open_response().is_none());
        emitter.typing_status_changed(false);
        assert!(
            reports(&mut rx).is_empty(),
            "asking for the open response opened one, then abandoned it"
        );
    }

    /// The shape a real Codex session produced: a turn abandoned a response,
    /// the backend kept its handle, and the next turn's whole answer arrived
    /// through it. Every event is still counted and the one-off entries stay
    /// legible instead of being buried under the repeats.
    #[test]
    fn a_wedged_response_reports_every_event_without_repeating_itself() {
        let (emitter, mut rx) = emitter();
        emitter.typing_status_changed(true);
        let stale = emitter.stream_start(Some("test-model"));
        emitter.typing_status_changed(false);
        let _ = reports(&mut rx);

        emitter.typing_status_changed(true);
        for _ in 0..71 {
            emitter.stream_delta(&stale, "x");
        }
        emitter.stream_end(stale, StreamEndPayload::default());
        emitter.typing_status_changed(false);

        let reports = reports(&mut rx);
        assert_eq!(reports.len(), 1, "expected one report, got {reports:?}");
        let report = &reports[0];
        assert!(
            report.starts_with("The backend sent 72 malformed event(s)"),
            "the total must survive collapsing: {report}"
        );
        assert!(
            report.contains("(x71)"),
            "the repeated delta rejection must carry its count: {report}"
        );
        assert!(
            report.contains("[response_end]"),
            "the single end rejection must not be buried: {report}"
        );
        assert_eq!(
            report.lines().count(),
            3,
            "expected a header and two distinct entries: {report}"
        );
    }
}
