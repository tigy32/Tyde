use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use protocol::{
    AgentId, ChatEvent, ChatMessage, ChatMessageId, CompactionMethod, CompactionMetrics,
    CompactionTrigger, MessageMetadataUpdateData, MessageSender, MessageTokenUsage, ModelInfo,
    OperationCancelledData, OrchestrationAgentOrigin, OrchestrationAgentType, OrchestrationEvent,
    OrchestrationId, OrchestrationPayload, SessionId, StreamEndData, StreamStartData,
    StreamTextDeltaData, TokenUsage, ToolExecutionCompletedData, ToolExecutionOutcome,
    ToolExecutionResult, ToolProgressData, ToolRequest, ToolRequestType,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::backend::agent_control_progress::{await_progress_data_for_tool, tyde_tool_result};
use crate::backend::compaction::stable_observation_id;
use crate::backend::{
    BackendCompactionEvent, BackendCompactionObservationSource, BackendEvent,
    BackendObservedCompaction, StartupMcpServer, StartupMcpTransport,
};
use crate::sub_agent::{SubAgentEmitter, SubAgentHandle};

use super::script::{
    AbandonedResponse, MockAgentControlAwait, MockChildLifecycle, MockNativeChild,
    MockNativeChildUsage, RunningCommandShape,
};
use super::{MOCK_MODEL, now_ms};

#[derive(Clone)]
pub(super) struct MockEventSender {
    tx: mpsc::UnboundedSender<BackendEvent>,
    active_turn: Arc<AtomicBool>,
    open_work: Arc<std::sync::Mutex<MockOpenWork>>,
}

#[derive(Clone)]
pub(super) struct WeakMockEventSender {
    tx: mpsc::WeakUnboundedSender<BackendEvent>,
    active_turn: Arc<AtomicBool>,
    open_work: Arc<std::sync::Mutex<MockOpenWork>>,
}

/// What the scripted stream has opened and not yet ended, so an orderly
/// shutdown can settle it the way the real backends' turn emitter does.
#[derive(Default)]
struct MockOpenWork {
    response: Option<MockOpenResponse>,
    tools: Vec<String>,
}

struct MockOpenResponse {
    message_id: ChatMessageId,
    agent: String,
    model: Option<String>,
    content: String,
    reasoning: String,
    declarations: Vec<protocol::ToolUseData>,
}

impl MockEventSender {
    pub(super) fn new(tx: mpsc::UnboundedSender<BackendEvent>) -> Self {
        Self {
            tx,
            active_turn: Arc::new(AtomicBool::new(false)),
            open_work: Arc::default(),
        }
    }

    pub(super) fn downgrade(&self) -> WeakMockEventSender {
        WeakMockEventSender {
            tx: self.tx.downgrade(),
            active_turn: Arc::clone(&self.active_turn),
            open_work: Arc::clone(&self.open_work),
        }
    }

    pub(super) fn send_event(&self, event: BackendEvent) -> bool {
        if let BackendEvent::Chat(chat) = &event {
            self.track_open_work(chat);
        }
        self.tx.send(event).is_ok()
    }

    fn track_open_work(&self, event: &ChatEvent) {
        let mut open = self
            .open_work
            .lock()
            .expect("mock open work mutex poisoned");
        match event {
            ChatEvent::TypingStatusChanged(active) => {
                self.active_turn.store(*active, Ordering::SeqCst);
            }
            ChatEvent::StreamStart(start) => {
                open.response = Some(MockOpenResponse {
                    message_id: ChatMessageId(Uuid::new_v4().to_string()),
                    agent: start.agent.clone(),
                    model: start.model.clone(),
                    content: String::new(),
                    reasoning: String::new(),
                    declarations: Vec::new(),
                });
            }
            ChatEvent::StreamDelta(delta) => {
                if let Some(response) = open.response.as_mut() {
                    response.content.push_str(&delta.text);
                }
            }
            ChatEvent::StreamReasoningDelta(delta) => {
                if let Some(response) = open.response.as_mut() {
                    response.reasoning.push_str(&delta.text);
                }
            }
            ChatEvent::StreamEnd(_) => open.response = None,
            ChatEvent::OperationCancelled(_) => *open = MockOpenWork::default(),
            ChatEvent::ToolRequest(request) => {
                if let Some(response) = open.response.as_mut() {
                    response.declarations.push(protocol::ToolUseData {
                        tool_call_id: request.tool_call_id.clone(),
                        name: request.tool_name.clone(),
                        arguments: json!({}),
                        content_offset: Some(response.content.chars().count() as u32),
                    });
                }
                open.tools.push(request.tool_call_id.clone());
            }
            ChatEvent::ToolExecutionCompleted(completed) => {
                open.tools.retain(|id| id != &completed.tool_call_id);
            }
            _ => {}
        }
    }

    /// The backend contract for a deliberate close: publish the partial
    /// response under its own identity, cancel its open tools, and end the
    /// turn it was in.
    pub(super) fn close(&self, message: &str) {
        let (response, tools) = {
            let mut open = self
                .open_work
                .lock()
                .expect("mock open work mutex poisoned");
            (open.response.take(), std::mem::take(&mut open.tools))
        };
        let active = self.is_active() || response.is_some() || !tools.is_empty();
        if let Some(response) = response
            && !(response.content.is_empty()
                && response.reasoning.is_empty()
                && response.declarations.is_empty())
        {
            self.send_event(stream_end(ChatMessage {
                inline_images: Vec::new(),
                sender: MessageSender::Assistant {
                    agent: response.agent,
                },
                reasoning: (!response.reasoning.is_empty()).then_some(protocol::ReasoningData {
                    text: response.reasoning,
                    tokens: None,
                    signature: None,
                    blob: None,
                }),
                model_info: response.model.map(|model| ModelInfo { model }),
                tool_calls: response.declarations,
                ..mock_assistant_message(Some(response.message_id), response.content)
            }));
        }
        for tool_call_id in tools {
            self.send_event(tool_completed(ToolExecutionCompletedData {
                tool_call_id,
                outcome: ToolExecutionOutcome::Cancelled {
                    message: message.to_owned(),
                },
            }));
        }
        if active {
            self.send_event(cancelled(message.to_owned()));
            self.send_event(typing(false));
        }
    }

    pub(super) fn send_compaction(&self, event: BackendCompactionEvent) -> bool {
        self.send_event(BackendEvent::Compaction(event))
    }

    pub(super) fn is_active(&self) -> bool {
        self.active_turn.load(Ordering::SeqCst)
    }
}

impl WeakMockEventSender {
    pub(super) fn upgrade(&self) -> Option<MockEventSender> {
        Some(MockEventSender {
            tx: self.tx.upgrade()?,
            active_turn: Arc::clone(&self.active_turn),
            open_work: Arc::clone(&self.open_work),
        })
    }
}

fn chat(event: ChatEvent) -> BackendEvent {
    BackendEvent::Chat(event)
}

pub(super) fn typing(active: bool) -> BackendEvent {
    chat(ChatEvent::TypingStatusChanged(active))
}

pub(super) fn stream_start(agent: &str, model: Option<String>) -> BackendEvent {
    chat(ChatEvent::StreamStart(StreamStartData {
        agent: agent.to_owned(),
        model,
    }))
}

pub(super) fn stream_delta(text: String) -> BackendEvent {
    chat(ChatEvent::StreamDelta(StreamTextDeltaData { text }))
}

pub(super) fn stream_end(message: ChatMessage) -> BackendEvent {
    chat(ChatEvent::StreamEnd(StreamEndData { message }))
}

pub(super) fn message_added(message: ChatMessage) -> BackendEvent {
    chat(ChatEvent::MessageAdded(message))
}

pub(super) fn cancelled(message: String) -> BackendEvent {
    chat(ChatEvent::OperationCancelled(OperationCancelledData {
        message,
    }))
}

pub(super) fn metadata_update(data: MessageMetadataUpdateData) -> BackendEvent {
    chat(ChatEvent::MessageMetadataUpdated(data))
}

pub(super) fn tool_request(request: ToolRequest) -> BackendEvent {
    chat(ChatEvent::ToolRequest(request))
}

pub(super) fn tool_completed(data: ToolExecutionCompletedData) -> BackendEvent {
    chat(ChatEvent::ToolExecutionCompleted(data))
}

pub(super) fn tool_progress(progress: ToolProgressData) -> BackendEvent {
    chat(ChatEvent::ToolProgress(progress))
}

pub(super) fn empty_agent_control_output_frames() -> Vec<BackendEvent> {
    let empty_output_message_id = ChatMessageId(Uuid::new_v4().to_string());
    vec![
        typing(true),
        stream_start("mock", None),
        stream_end(ChatMessage {
            reasoning: Some(protocol::ReasoningData {
                text: "hidden reasoning".to_owned(),
                tokens: None,
                signature: None,
                blob: None,
            }),
            model_info: None,
            ..mock_assistant_message(Some(empty_output_message_id), String::new())
        }),
        typing(false),
    ]
}

pub(super) fn orchestration_frames() -> Vec<BackendEvent> {
    vec![
        chat(ChatEvent::Orchestration(OrchestrationEvent {
            agent_id: OrchestrationId("mock-root".to_owned()),
            agent_type: OrchestrationAgentType("swarm".to_owned()),
            payload: OrchestrationPayload::AgentStarted {
                parent_agent_id: None,
                task_preview: "mock orchestration".to_owned(),
                origin: OrchestrationAgentOrigin::Root,
                depth: 1,
                interactive: true,
                model: None,
            },
        })),
        typing(false),
    ]
}

pub(super) fn mock_assistant_message(
    message_id: Option<ChatMessageId>,
    content: String,
) -> ChatMessage {
    ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id,
        timestamp: now_ms(),
        sender: MessageSender::Assistant {
            agent: "mock".to_owned(),
        },
        content,
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: Some(ModelInfo {
            model: MOCK_MODEL.to_owned(),
        }),
        token_usage: None,
        context_breakdown: None,
        images: None,
    }
}

pub(super) fn user_bubble(message: &str, origin: Option<protocol::MessageOrigin>) -> BackendEvent {
    message_added(ChatMessage {
        inline_images: Vec::new(),
        origin,
        message_id: Some(ChatMessageId(Uuid::new_v4().to_string())),
        timestamp: now_ms(),
        sender: MessageSender::User,
        content: message.to_owned(),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

pub(super) fn error_card(message: &str) -> BackendEvent {
    card(MessageSender::Error, message)
}

pub(super) fn warning_card(message: &str) -> BackendEvent {
    card(MessageSender::Warning, message)
}

fn card(sender: MessageSender, message: &str) -> BackendEvent {
    message_added(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender,
        content: message.to_owned(),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

pub(super) fn emit_error_card(events_tx: &MockEventSender, message: &str) {
    let _ = events_tx.send_event(error_card(message));
}

pub(super) fn compaction_observation(
    session_id: &SessionId,
    prompt_index: usize,
    trigger: CompactionTrigger,
    method: CompactionMethod,
) -> BackendEvent {
    let event_id = format!("prompt-{prompt_index}-compact");
    BackendEvent::Compaction(BackendCompactionEvent::Observed(Box::new(
        BackendObservedCompaction {
            observation_id: stable_observation_id("mock", &session_id.0, &event_id),
            trigger,
            method,
            provider_session_id: Some(session_id.clone()),
            metrics: CompactionMetrics {
                before_tokens: Some(12_000),
                after_tokens: Some(3_000),
                ..CompactionMetrics::default()
            },
            source: BackendCompactionObservationSource::MockEvent { event_id },
            user_focus: None,
        },
    )))
}

pub(super) fn compact_turn_frames(
    session_id: &SessionId,
    prompt_index: usize,
    prompt: &str,
) -> Vec<BackendEvent> {
    let message_id = ChatMessageId(Uuid::new_v4().to_string());
    vec![
        typing(true),
        user_bubble(prompt, None),
        stream_start("mock", Some(MOCK_MODEL.to_owned())),
        compaction_observation(
            session_id,
            prompt_index,
            CompactionTrigger::UserTyped,
            CompactionMethod::NativeTextCommand,
        ),
        stream_end(ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(message_id),
            timestamp: now_ms(),
            sender: MessageSender::Assistant {
                agent: "mock".to_owned(),
            },
            content: String::new(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: Some(ModelInfo {
                model: MOCK_MODEL.to_owned(),
            }),
            token_usage: None,
            context_breakdown: None,
            images: None,
        }),
        typing(false),
    ]
}

pub(super) fn mock_turn_token_usage() -> TokenUsage {
    TokenUsage {
        input_tokens: 1250,
        output_tokens: 340,
        total_tokens: 1590,
        cached_prompt_tokens: Some(800),
        cache_creation_input_tokens: Some(50),
        reasoning_tokens: Some(120),
    }
}

pub(super) fn agent_control_send_message_frames(
    agent_id: AgentId,
    message: String,
    interrupt: bool,
) -> Vec<BackendEvent> {
    let tool_call_id = format!("mock-agent-control-send-message-{}", Uuid::new_v4());
    let response_text = "mock agent-control message delivered".to_owned();

    vec![
        typing(true),
        stream_start("mock", Some(MOCK_MODEL.to_owned())),
        tool_request(ToolRequest {
            tool_call_id: tool_call_id.clone(),
            tool_name: "tyde_send_agent_message".to_owned(),
            tool_type: ToolRequestType::TydeSendAgentMessage {
                agent_id,
                message,
                interrupt,
            },
        }),
        tool_completed(ToolExecutionCompletedData {
            tool_call_id,
            outcome: ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::TydeSendAgentMessage,
            },
        }),
        stream_delta(response_text.clone()),
        stream_end(mock_assistant_message(None, response_text)),
        typing(false),
    ]
}

pub(super) fn exit_plan_mode_request_frames(
    stream_end_before_request: bool,
    tool_call_id: &str,
    plan: &str,
    plan_path: &str,
) -> Vec<BackendEvent> {
    const WAITING_TEXT: &str = "mock ExitPlanMode waiting for approval";
    let mut frames = vec![typing(true)];
    if stream_end_before_request {
        let message_id = Some(Uuid::new_v4().to_string());
        frames.push(stream_start("mock", Some(MOCK_MODEL.to_owned())));
        frames.push(stream_delta(WAITING_TEXT.to_owned()));
        frames.push(stream_end(mock_assistant_message(
            message_id.map(ChatMessageId),
            WAITING_TEXT.to_owned(),
        )));
    } else {
        frames.push(message_added(mock_assistant_message(
            Some(ChatMessageId(Uuid::new_v4().to_string())),
            WAITING_TEXT.to_owned(),
        )));
    }
    frames.push(tool_request(ToolRequest {
        tool_call_id: tool_call_id.to_owned(),
        tool_name: "exit_plan_mode".to_owned(),
        tool_type: ToolRequestType::ExitPlanMode {
            plan: Some(plan.to_owned()),
            plan_path: Some(plan_path.to_owned()),
        },
    }));
    frames.push(typing(false));
    frames
}

pub(super) fn exit_plan_mode_completion(
    tool_call_id: &str,
    decision: protocol::ExitPlanModeDecision,
    feedback: Option<String>,
) -> (BackendEvent, String) {
    let approved = decision == protocol::ExitPlanModeDecision::Approve;
    let message = if approved {
        "mock ExitPlanMode approved".to_owned()
    } else {
        format!(
            "mock ExitPlanMode rejected: {}",
            feedback.as_deref().unwrap_or("Plan rejected by user.")
        )
    };

    let completion = tool_completed(ToolExecutionCompletedData {
        tool_call_id: tool_call_id.to_owned(),
        outcome: ToolExecutionOutcome::Succeeded {
            result: ToolExecutionResult::ExitPlanMode {
                decision,
                feedback,
                plan: None,
                plan_path: None,
            },
        },
    });
    (completion, message)
}

pub(super) fn mcp_tool_frames(tool_call_id: &str, tool_name: &str) -> Vec<BackendEvent> {
    vec![
        tool_request(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            tool_type: ToolRequestType::Other { args: json!({}) },
        }),
        tool_completed(ToolExecutionCompletedData {
            tool_call_id: tool_call_id.to_owned(),
            outcome: ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::Other { result: json!({}) },
            },
        }),
    ]
}

pub(super) fn codex_internal_error_tail_frames() -> Vec<BackendEvent> {
    const TOOL_CALL_ID: &str = "mock-codex-successful-tool";
    vec![
        typing(true),
        tool_request(ToolRequest {
            tool_call_id: TOOL_CALL_ID.to_owned(),
            tool_name: "run_command".to_owned(),
            tool_type: ToolRequestType::RunCommand {
                command: "printf done".to_owned(),
                working_directory: "/tmp/test".to_owned(),
            },
        }),
        tool_completed(ToolExecutionCompletedData {
            tool_call_id: TOOL_CALL_ID.to_owned(),
            outcome: ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::RunCommand {
                    exit_code: 0,
                    stdout: "done".to_owned(),
                    stderr: String::new(),
                },
            },
        }),
        warning_card("Codex warning: Internal server error"),
        typing(false),
        error_card("Internal server error"),
    ]
}

/// A background tool call that is running and has not been collected: the
/// request, then a background-mode progress snapshot with no completion. This
/// is the shape a background `Bash` leaves behind — the task keeps running
/// while the agent itself goes idle, so nothing further arrives on the stream
/// until it finishes.
pub(super) fn background_task_started_frames(
    tool_call_id: &str,
    cancellable: bool,
) -> Vec<BackendEvent> {
    vec![
        tool_request(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name: "run_command".to_owned(),
            tool_type: ToolRequestType::RunCommand {
                command: "mock background command".to_owned(),
                working_directory: "/tmp/test".to_owned(),
            },
        }),
        tool_progress(ToolProgressData {
            tool_call_id: tool_call_id.to_owned(),
            execution_mode: protocol::ToolExecutionMode::Background,
            cancellable,
            update: protocol::ToolProgressUpdate::Other {
                payload: json!({ "status": "running" }),
            },
        }),
    ]
}

pub(super) fn background_task_finished_frames(tool_call_id: &str) -> Vec<BackendEvent> {
    vec![tool_completed(ToolExecutionCompletedData {
        tool_call_id: tool_call_id.to_owned(),
        outcome: ToolExecutionOutcome::Succeeded {
            result: ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "mock background command finished".to_owned(),
                stderr: String::new(),
            },
        },
    })]
}

/// A command the model handed off to run that the backend never reports
/// finishing, in each order a provider can report it relative to the response
/// that issued it.
pub(super) fn running_command_frames(
    tool_call_id: &str,
    shape: RunningCommandShape,
) -> Vec<BackendEvent> {
    const TEXT: &str = "mock running a long command";
    let request = tool_request(ToolRequest {
        tool_call_id: tool_call_id.to_owned(),
        tool_name: "run_command".to_owned(),
        tool_type: ToolRequestType::RunCommand {
            command: "mock long-running command".to_owned(),
            working_directory: "/tmp/test".to_owned(),
        },
    });
    let end = stream_end(mock_assistant_message(
        Some(ChatMessageId(Uuid::new_v4().to_string())),
        TEXT.to_owned(),
    ));
    let mut frames = vec![
        typing(true),
        stream_start("mock", Some(MOCK_MODEL.to_owned())),
        stream_delta(TEXT.to_owned()),
    ];
    match shape {
        RunningCommandShape::RequestAfterResponse => frames.extend([end, request]),
        RunningCommandShape::RequestInsideEndedResponse => frames.extend([request, end]),
        RunningCommandShape::RequestInsideOpenResponse => frames.push(request),
    }
    frames
}

/// Commands a response issued before the backend dropped that response
/// without ending it: one still running, one the backend reports finishing.
/// `Interrupted` ends the turn with a failed-tool completion and backend idle,
/// `Replaced` opens the next response before reporting the finish.
pub(super) fn abandoned_response_command_frames(
    running_id: &str,
    finished_id: &str,
    abandon: AbandonedResponse,
) -> Vec<BackendEvent> {
    let command = |tool_call_id: &str| {
        tool_request(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name: "run_command".to_owned(),
            tool_type: ToolRequestType::RunCommand {
                command: "mock abandoned command".to_owned(),
                working_directory: "/tmp/test".to_owned(),
            },
        })
    };
    let mut frames = vec![
        typing(true),
        stream_start("mock", Some(MOCK_MODEL.to_owned())),
        stream_delta("mock abandoned response".to_owned()),
        command(running_id),
        command(finished_id),
    ];
    match abandon {
        AbandonedResponse::Interrupted => frames.extend([tool_completed(ToolExecutionCompletedData {
            tool_call_id: finished_id.to_owned(),
            outcome: ToolExecutionOutcome::Failed {
                message: "Tool execution was interrupted".to_owned(),
                details: Some("Claude history did not contain a tool_result before the conversation advanced; treating the tool as interrupted.".to_owned()),
                normalization_failure: None,
                result: None,
            },
        }), typing(false)]),
        AbandonedResponse::Replaced => frames.extend([
            stream_start("mock", Some(MOCK_MODEL.to_owned())),
            tool_completed(ToolExecutionCompletedData {
                tool_call_id: finished_id.to_owned(),
                outcome: ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::RunCommand {
                        exit_code: 0,
                        stdout: "mock abandoned command finished".to_owned(),
                        stderr: String::new(),
                    },
                },
            }),
            stream_delta("mock replacement response".to_owned()),
            stream_end(mock_assistant_message(
                Some(ChatMessageId(Uuid::new_v4().to_string())),
                "mock replacement response".to_owned(),
            )),
            typing(false),
        ]),
    }
    frames
}

pub(super) fn failed_tool_frames(tool_call_id: &str) -> Vec<BackendEvent> {
    vec![
        typing(true),
        stream_start("mock", Some(MOCK_MODEL.to_owned())),
        tool_request(ToolRequest {
            tool_call_id: tool_call_id.to_owned(),
            tool_name: "run_command".to_owned(),
            tool_type: ToolRequestType::RunCommand {
                command: "mock interrupted command".to_owned(),
                working_directory: "/tmp/test".to_owned(),
            },
        }),
        tool_completed(ToolExecutionCompletedData {
            tool_call_id: tool_call_id.to_owned(),
            outcome: ToolExecutionOutcome::Failed {
                message: "Tool execution was interrupted".to_owned(),
                details: Some("Claude history did not contain a tool_result before the conversation advanced; treating the tool as interrupted.".to_owned()),
                normalization_failure: None,
                result: None,
            },
        }),
    ]
}

pub(super) async fn spawn_native_child(
    events_tx: &MockEventSender,
    subagent_emitter: Option<&Arc<dyn SubAgentEmitter>>,
    active_subagents: &mut Vec<SubAgentHandle>,
    child: MockNativeChild,
) {
    let live = child.lifecycle == MockChildLifecycle::LiveUntilInterrupt;

    let emitter = subagent_emitter
        .expect("mock native child requires a sub-agent emitter in the spawn config")
        .clone();
    let tool_use_id = if live {
        format!("mock-live-tool-use-{}", Uuid::new_v4())
    } else {
        format!("mock-tool-use-{}", Uuid::new_v4())
    };
    if child.lifecycle == MockChildLifecycle::PublishAfterGate
        && let Some(gate) = &child.registration_gate
    {
        gate.wait().await;
    }
    let _ = events_tx.send_event(tool_request(ToolRequest {
        tool_call_id: tool_use_id.clone(),
        tool_name: "Task".to_owned(),
        tool_type: ToolRequestType::AgentSpawn {
            prompt: Some(child.prompt.clone()),
            name: Some(child.name.clone()),
            execution_mode: protocol::AgentExecutionMode::Background,
        },
    }));

    if matches!(
        child.lifecycle,
        MockChildLifecycle::ReportBeforeRegistration | MockChildLifecycle::PublishAfterGate
    ) {
        let _ = events_tx.send_event(tool_completed(ToolExecutionCompletedData {
            tool_call_id: tool_use_id.clone(),
            outcome: ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::Other {
                    result: json!({"status": "completed"}),
                },
            },
        }));
    }
    if child.lifecycle != MockChildLifecycle::PublishAfterGate
        && let Some(gate) = &child.registration_gate
    {
        gate.wait().await;
    }
    let handle = match emitter
        .on_subagent_spawned(
            tool_use_id.clone(),
            child.name.clone(),
            child.prompt.clone(),
            "mock".to_owned(),
            Some(SessionId(Uuid::new_v4().to_string())),
        )
        .await
    {
        Ok(handle) => handle,
        Err(error) => {
            if live {
                tracing::error!(%error, "mock live native child relay registration failed");
            } else {
                tracing::error!(%error, "mock native child relay registration failed");
            }
            return;
        }
    };

    let total = match child.usage {
        MockNativeChildUsage::Split => None,
        MockNativeChildUsage::TotalOnly(total) | MockNativeChildUsage::SplitWithTotal(total) => {
            Some(total)
        }
        MockNativeChildUsage::MixedOptionalWithEqualTotal => Some(363),
    };
    if let Some(total) = total {
        let _ = handle.total_usage_tx.send(total);
    }
    match child.lifecycle {
        MockChildLifecycle::LiveUntilInterrupt => {
            if child.emit_timing_tool {
                emit_native_child_turn(&handle.event_tx, &child.prompt, 250, 80, true);
                let _ = handle.event_tx.send(ChatEvent::ToolRequest(ToolRequest {
                    tool_call_id: "native-running-timing".to_owned(),
                    tool_name: "run_command".to_owned(),
                    tool_type: ToolRequestType::RunCommand {
                        command: "printf native-running-observation".to_owned(),
                        working_directory: "/tmp/test".to_owned(),
                    },
                }));
            }
            emit_live_native_child_stream(&handle);
            active_subagents.push(handle);
        }
        MockChildLifecycle::CompleteAndRetain
        | MockChildLifecycle::ReportAndRetain
        | MockChildLifecycle::ReportBeforeRegistration
        | MockChildLifecycle::PublishAfterGate => {
            emit_native_child_turn(
                &handle.event_tx,
                &child.prompt,
                250,
                80,
                !matches!(child.usage, MockNativeChildUsage::TotalOnly(_)),
            );
            if matches!(
                child.usage,
                MockNativeChildUsage::MixedOptionalWithEqualTotal
            ) {
                emit_native_child_turn_with_usage(
                    &handle.event_tx,
                    &child.prompt,
                    Some(TokenUsage {
                        input_tokens: 25,
                        output_tokens: 8,
                        total_tokens: 33,
                        ..Default::default()
                    }),
                );
            }
            if child.emit_timing_tool {
                let _ = handle.event_tx.send(ChatEvent::ToolRequest(ToolRequest {
                    tool_call_id: "native-timing-fixture".to_owned(),
                    tool_name: "run_command".to_owned(),
                    tool_type: ToolRequestType::RunCommand {
                        command: "printf native-observation".to_owned(),
                        working_directory: "/tmp/test".to_owned(),
                    },
                }));
                let _ = handle.event_tx.send(ChatEvent::ToolExecutionCompleted(
                    ToolExecutionCompletedData {
                        tool_call_id: "native-timing-fixture".to_owned(),
                        outcome: ToolExecutionOutcome::Succeeded {
                            result: ToolExecutionResult::Other {
                                result: json!({"fixture":true}),
                            },
                        },
                    },
                ));
            }
            if let Some(grandchild) = &child.grandchild {
                let grandchild_tool_id = format!("mock-grandchild-tool-use-{}", Uuid::new_v4());
                let _ = handle.event_tx.send(ChatEvent::ToolRequest(ToolRequest {
                    tool_call_id: grandchild_tool_id.clone(),
                    tool_name: "Task".to_owned(),
                    tool_type: ToolRequestType::AgentSpawn {
                        prompt: Some(grandchild.prompt.clone()),
                        name: Some(grandchild.name.clone()),
                        execution_mode: protocol::AgentExecutionMode::Background,
                    },
                }));
                let child_emitter = handle
                    .subagent_emitter
                    .as_ref()
                    .expect("mock native grandchild requires the returned child-scoped emitter");
                let grandchild_handle = child_emitter
                    .on_subagent_spawned(
                        grandchild_tool_id.clone(),
                        grandchild.name.clone(),
                        grandchild.prompt.clone(),
                        "mock".to_owned(),
                        Some(SessionId(Uuid::new_v4().to_string())),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("mock native grandchild registration failed"));
                emit_native_child_turn(
                    &grandchild_handle.event_tx,
                    &grandchild.prompt,
                    25,
                    8,
                    true,
                );
                let _ = handle.event_tx.send(native_child_link(
                    &grandchild_tool_id,
                    &grandchild_handle,
                    &grandchild.name,
                ));
                let _ = events_tx.send_event(BackendEvent::Chat(native_child_link(
                    &tool_use_id,
                    &handle,
                    &child.name,
                )));
                active_subagents.push(grandchild_handle);
            }
            if matches!(
                child.lifecycle,
                MockChildLifecycle::ReportAndRetain
                    | MockChildLifecycle::ReportBeforeRegistration
                    | MockChildLifecycle::PublishAfterGate
            ) {
                let _ = events_tx.send_event(BackendEvent::Chat(native_child_link(
                    &tool_use_id,
                    &handle,
                    &child.name,
                )));
                if child.lifecycle == MockChildLifecycle::ReportAndRetain {
                    let _ = events_tx.send_event(tool_completed(ToolExecutionCompletedData {
                        tool_call_id: tool_use_id.clone(),
                        outcome: ToolExecutionOutcome::Succeeded {
                            result: ToolExecutionResult::Other {
                                result: json!({"status": "completed"}),
                            },
                        },
                    }));
                }
            }
            active_subagents.push(handle);
        }
        MockChildLifecycle::CompleteAndDrop => {
            emit_native_child_turn(
                &handle.event_tx,
                &child.prompt,
                250,
                80,
                !matches!(child.usage, MockNativeChildUsage::TotalOnly(_)),
            );
            // Dropping the handle closes event_tx, so the relay actor sees
            // events.recv() == None and must park instead of exiting.
            drop(handle);
        }
    }
}

fn native_child_link(tool_call_id: &str, child: &SubAgentHandle, name: &str) -> ChatEvent {
    ChatEvent::ToolProgress(ToolProgressData {
        tool_call_id: tool_call_id.to_owned(),
        execution_mode: protocol::ToolExecutionMode::Background,
        cancellable: false,
        update: protocol::ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
            backend_kind: None,
            agent_id: child.agent_id.clone(),
            agent_name: name.to_owned(),
            last_tool_name: None,
            tool_calls: 0,
            completed: true,
            status: protocol::SubAgentProgressStatus::Completed,
        }),
    })
}

fn live_native_child_message_id(handle: &SubAgentHandle) -> String {
    format!("mock-live-{}", handle.agent_id.0)
}

const LIVE_NATIVE_CHILD_TEXT: &str = "mock live native child working";
const LIVE_NATIVE_CHILD_AGENT: &str = "mock-live-native-child";

fn emit_live_native_child_stream(handle: &SubAgentHandle) {
    let _ = handle.event_tx.send(ChatEvent::TypingStatusChanged(true));
    let _ = handle
        .event_tx
        .send(ChatEvent::StreamStart(StreamStartData {
            agent: LIVE_NATIVE_CHILD_AGENT.to_owned(),
            model: Some(MOCK_MODEL.to_owned()),
        }));
    let _ = handle
        .event_tx
        .send(ChatEvent::StreamDelta(StreamTextDeltaData {
            text: LIVE_NATIVE_CHILD_TEXT.to_owned(),
        }));
}

pub(super) fn cancel_live_native_children(active_subagents: &[SubAgentHandle]) {
    for child in active_subagents {
        let _ = child.event_tx.send(ChatEvent::StreamEnd(StreamEndData {
            message: ChatMessage {
                inline_images: Vec::new(),
                origin: None,
                message_id: Some(ChatMessageId(live_native_child_message_id(child))),
                timestamp: now_ms(),
                sender: MessageSender::Assistant {
                    agent: LIVE_NATIVE_CHILD_AGENT.to_owned(),
                },
                content: LIVE_NATIVE_CHILD_TEXT.to_owned(),
                reasoning: None,
                tool_calls: Vec::new(),
                model_info: Some(ModelInfo {
                    model: MOCK_MODEL.to_owned(),
                }),
                token_usage: None,
                context_breakdown: None,
                images: None,
            },
        }));
        let _ = child
            .event_tx
            .send(ChatEvent::OperationCancelled(OperationCancelledData {
                message: "Parent agent turn ended before the sub-agent completed".to_owned(),
            }));
    }
}

pub(super) fn idle_live_native_children(active_subagents: &[SubAgentHandle]) {
    for child in active_subagents {
        let _ = child.event_tx.send(ChatEvent::TypingStatusChanged(false));
    }
}

fn emit_native_child_turn(
    event_tx: &mpsc::UnboundedSender<ChatEvent>,
    prompt: &str,
    input_tokens: u64,
    output_tokens: u64,
    report_split: bool,
) {
    emit_native_child_turn_with_usage(
        event_tx,
        prompt,
        report_split.then_some(TokenUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
            cached_prompt_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
            reasoning_tokens: Some(0),
        }),
    );
}

fn emit_native_child_turn_with_usage(
    event_tx: &mpsc::UnboundedSender<ChatEvent>,
    prompt: &str,
    usage: Option<TokenUsage>,
) {
    let message_id = Some(Uuid::new_v4().to_string());
    let response_text = format!("mock native child response to: {prompt}");

    let _ = event_tx.send(ChatEvent::TypingStatusChanged(true));
    let _ = event_tx.send(ChatEvent::StreamStart(StreamStartData {
        agent: "mock-native-child".to_owned(),
        model: Some(MOCK_MODEL.to_owned()),
    }));
    let _ = event_tx.send(ChatEvent::StreamDelta(StreamTextDeltaData {
        text: response_text.clone(),
    }));
    let _ = event_tx.send(ChatEvent::StreamEnd(StreamEndData {
        message: ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: message_id.map(ChatMessageId),
            timestamp: now_ms(),
            sender: MessageSender::Assistant {
                agent: "mock-native-child".to_owned(),
            },
            content: response_text,
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: Some(ModelInfo {
                model: MOCK_MODEL.to_owned(),
            }),
            token_usage: usage
                .map(|usage| MessageTokenUsage::request_and_turn_known(usage.clone(), usage)),
            context_breakdown: None,
            images: None,
        },
    }));
    let _ = event_tx.send(ChatEvent::TypingStatusChanged(false));
}

#[derive(Clone)]
pub(super) struct MockAgentControlAwaitMcp {
    url: String,
    authorization: Option<String>,
}

pub(super) fn startup_http_mcp(
    startup_mcp_servers: &[StartupMcpServer],
    name: &str,
) -> Option<MockAgentControlAwaitMcp> {
    startup_mcp_servers
        .iter()
        .find(|server| server.name == name)
        .and_then(|server| match &server.transport {
            StartupMcpTransport::Http { url, headers, .. } => Some(MockAgentControlAwaitMcp {
                url: url.clone(),
                authorization: headers
                    .get(axum::http::header::AUTHORIZATION.as_str())
                    .cloned(),
            }),
            StartupMcpTransport::Stdio { .. } => None,
        })
}

pub(super) async fn agent_control_await(
    events_tx: &MockEventSender,
    config: Option<&MockAgentControlAwaitMcp>,
    step: MockAgentControlAwait,
) -> bool {
    let MockAgentControlAwait {
        message_id,
        agent_ids,
    } = step;
    let tool_call_id = format!("mock-agent-control-await-{}", Uuid::new_v4());
    let tool_name = "tyde_await_agents";
    let typed_agent_ids = agent_ids.iter().cloned().map(AgentId).collect::<Vec<_>>();
    let arguments = json!({ "agent_ids": agent_ids.clone() });

    if !events_tx.send_event(tool_request(ToolRequest {
        tool_call_id: tool_call_id.clone(),
        tool_name: tool_name.to_owned(),
        tool_type: ToolRequestType::TydeAwaitAgents {
            agent_ids: typed_agent_ids,
        },
    })) {
        return false;
    }
    if let Some(progress) = await_progress_data_for_tool(&tool_call_id, tool_name, &arguments)
        && !events_tx.send_event(tool_progress(progress))
    {
        return false;
    }

    let result = match config {
        Some(config) => call_agent_control_await_mcp(config, &agent_ids).await,
        None => Err("mock backend has no tyde-agent-await MCP server".to_owned()),
    };
    let (outcome, response_text) = match result {
        Ok(body) => match tyde_tool_result(tool_name, &body) {
            Ok(Some(tool_result)) => (
                ToolExecutionOutcome::Succeeded {
                    result: tool_result,
                },
                format!("mock agent-control await completed: {body}"),
            ),
            Ok(None) => unreachable!("canonical await tool must normalize"),
            Err(error) => (
                ToolExecutionOutcome::Failed {
                    message: "tyde_await_agents result normalization failed".to_owned(),
                    details: Some(error.to_string()),
                    normalization_failure: Some(error.normalization_failure),
                    result: None,
                },
                format!("mock agent-control await normalization failed: {error}"),
            ),
        },
        Err(error) => (
            ToolExecutionOutcome::Failed {
                message: "tyde_await_agents failed".to_owned(),
                details: Some(error.clone()),
                normalization_failure: None,
                result: None,
            },
            format!("mock agent-control await failed: {error}"),
        ),
    };

    if !events_tx.send_event(tool_completed(ToolExecutionCompletedData {
        tool_call_id,
        outcome,
    })) {
        return false;
    }
    if !events_tx.send_event(stream_delta(response_text.clone())) {
        return false;
    }
    events_tx.send_event(stream_end(mock_assistant_message(
        message_id.map(ChatMessageId),
        response_text,
    )))
}

pub(super) async fn tyde_permissions(
    events: &MockEventSender,
    config: Option<&MockAgentControlAwaitMcp>,
) -> bool {
    let result = async {
        let config = config.ok_or_else(|| "startup config MCP missing".to_owned())?;
        let response = post_mcp_json(
            config,
            &json!({"jsonrpc":"2.0", "id":"mock-role", "method":"tools/call",
            "params":{"name":"tyde_config_get_permissions","arguments":{}}}),
        )
        .await?;
        if response.pointer("/result/isError").and_then(Value::as_bool) != Some(false) {
            return Err("startup config permission call rejected".to_owned());
        }
        let text = response
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| "startup config permission result missing".to_owned())?;
        serde_json::from_str::<Value>(text)
            .map_err(|_| "startup config permission result invalid".to_owned())
    }
    .await;
    let body = match result {
        Ok(value) => value,
        Err(error) => json!({"error":error}),
    };
    let text = body.to_string();
    events.send_event(stream_start("mock", Some(MOCK_MODEL.to_owned())))
        && events.send_event(stream_delta(text.clone()))
        && events.send_event(stream_end(mock_assistant_message(
            Some(ChatMessageId(Uuid::new_v4().to_string())),
            text,
        )))
}

pub(super) async fn tychat_send(config: Option<&MockAgentControlAwaitMcp>, text: String) {
    let Some(config) = config else {
        tracing::error!("mock backend has no tyde-tychat MCP server");
        return;
    };
    let result = post_mcp_json(
        config,
        &json!({
            "jsonrpc": "2.0",
            "id": "mock-tychat-send",
            "method": "tools/call",
            "params": {
                "name": "tychat_send_message",
                "arguments": { "text": text }
            }
        }),
    )
    .await;
    match result {
        Ok(response)
            if response.pointer("/result/isError").and_then(Value::as_bool) == Some(false) => {}
        Ok(response) => tracing::error!("mock tychat_send_message failed: {response}"),
        Err(error) => tracing::error!("mock tychat_send_message failed: {error}"),
    }
}

async fn call_agent_control_await_mcp(
    config: &MockAgentControlAwaitMcp,
    agent_ids: &[String],
) -> Result<Value, String> {
    let response = post_mcp_json(
        config,
        &json!({
            "jsonrpc": "2.0",
            "id": "mock-agent-control-await",
            "method": "tools/call",
            "params": {
                "name": "tyde_await_agents",
                "arguments": {
                    "agent_ids": agent_ids,
                }
            }
        }),
    )
    .await?;
    let result = response
        .get("result")
        .ok_or_else(|| format!("MCP response missing result: {response}"))?;
    let is_error = result
        .get("isError")
        .or_else(|| result.get("is_error"))
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("MCP result missing isError: {response}"))?;
    if is_error {
        return Err(format!("MCP tool call failed: {response}"));
    }
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|entry| entry.get("text"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("MCP response missing content text: {response}"))?;
    serde_json::from_str(text).map_err(|err| format!("failed to parse MCP result JSON: {err}"))
}

async fn post_mcp_json(config: &MockAgentControlAwaitMcp, body: &Value) -> Result<Value, String> {
    let (addr, target) = parse_http_url(&config.url)?;
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|err| format!("connect {addr} failed: {err}"))?;
    let body_bytes =
        serde_json::to_vec(body).map_err(|err| format!("serialize MCP request failed: {err}"))?;
    let authorization = config
        .authorization
        .as_ref()
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST {target} HTTP/1.1\r\nHost: {addr}\r\n{authorization}Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|err| format!("write MCP HTTP headers failed: {err}"))?;
    stream
        .write_all(&body_bytes)
        .await
        .map_err(|err| format!("write MCP HTTP body failed: {err}"))?;
    stream
        .flush()
        .await
        .map_err(|err| format!("flush MCP HTTP request failed: {err}"))?;

    let mut response_bytes = Vec::new();
    stream
        .read_to_end(&mut response_bytes)
        .await
        .map_err(|err| format!("read MCP HTTP response failed: {err}"))?;
    let header_end = response_bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "MCP HTTP response missing header terminator".to_owned())?;
    let header = std::str::from_utf8(&response_bytes[..header_end])
        .map_err(|err| format!("MCP HTTP response header was not UTF-8: {err}"))?;
    if !header.starts_with("HTTP/1.1 200") {
        return Err(format!("unexpected MCP HTTP response header: {header}"));
    }
    let response_body = std::str::from_utf8(&response_bytes[header_end + 4..])
        .map_err(|err| format!("MCP HTTP response body was not UTF-8: {err}"))?;
    let json_str = response_body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .ok_or_else(|| format!("no SSE data line in MCP response body: {response_body}"))?;
    serde_json::from_str(json_str)
        .map_err(|err| format!("failed to parse MCP SSE JSON response: {err}"))
}

fn parse_http_url(url: &str) -> Result<(&str, &str), String> {
    let without_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// URL, got {url}"))?;
    let slash = without_scheme
        .find('/')
        .ok_or_else(|| format!("expected path in URL {url}"))?;
    Ok((&without_scheme[..slash], &without_scheme[slash..]))
}
