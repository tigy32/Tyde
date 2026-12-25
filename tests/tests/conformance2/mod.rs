mod control;
mod live_narrative;
pub use live_narrative::*;

use protocol::{
    AgentInput, AskUserQuestion, BackendKind, ChatEvent, ChatMessage, ChatMessageId,
    MessageMetadataUpdateData, MessageSender, MessageTokenUsage, ModelRequestTokenUsage,
    SendMessagePayload, SendMessageToolResponse, SessionId, SessionSettingValue,
    SessionSettingsValues, TaskList, ToolExecutionCompletedData, ToolExecutionOutcome,
    ToolExecutionResult, ToolRequest, ToolRequestType, ToolUseData,
};
use server::backend::{
    Backend, BackendEvent, BackendRestartCancel, BackendRestartOutcome, BackendSessionRelocation,
    BackendSpawnConfig, EventStream, SendOutcome, SteerOutcome, restart_backend_session,
    shut_down_until_exited,
};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;
use tyde_agent_adapter::BackendCapability;

pub const SCRATCH_DIR: &str = "scratch";

pub enum NativeQuestionProfile {
    Default,
    Plan,
}

pub async fn real_control_native_policy_child<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var_os("TYDE_CONTROL_NATIVE_POLICY_PROOF").is_some() {
        return true;
    }
    let script = host.workspace().join("control_native_policy.py");
    std::fs::write(&script, include_str!("pending_settlement_proxy.py"))
        .expect("write isolated native policy fixture");
    let status = tokio::process::Command::new("python3")
        .arg(script)
        .arg("--native-policy-profile")
        .arg(std::env::current_exe().expect("conformance executable"))
        .arg(&host.test_name)
        .status()
        .await
        .expect("run isolated real native policy profile");
    assert!(
        status.success(),
        "real native control-policy profile failed"
    );
    false
}

pub async fn real_native_question_profile_child<B: Backend>(
    host: &Harness<B>,
    mode: NativeQuestionProfile,
) {
    if std::env::var_os("TYDE_BLOCKING_QUESTION_PROOF").is_some() {
        return;
    }
    let script = host.workspace().join("blocking_question_profile.py");
    std::fs::write(&script, include_str!("blocking_question_profile.py"))
        .expect("write real provider blocking-question profile");
    let status = tokio::process::Command::new("python3")
        .arg(script)
        .arg(std::env::current_exe().expect("conformance executable"))
        .arg(&host.test_name)
        .arg(match mode {
            NativeQuestionProfile::Default => "default",
            NativeQuestionProfile::Plan => "plan",
        })
        .status()
        .await
        .expect("run real provider blocking-question profile");
    assert!(status.success(), "real blocking-question profile failed");
}

pub async fn real_resume_start_race_child<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var_os("TYDE_RESUME_RACE_PROOF").is_some() {
        return true;
    }
    let script = host.workspace().join("resume_proxy.py");
    std::fs::write(&script, include_str!("resume_proxy.py"))
        .expect("write real provider resume-race fixture");
    let status = tokio::process::Command::new("python3")
        .arg(script)
        .arg(std::env::current_exe().expect("conformance executable"))
        .arg(&host.test_name)
        .arg(super::spawn_tool_backend_name(host.backend()))
        .status()
        .await
        .expect("run isolated real-provider resume race");
    assert!(
        status.success(),
        "real-provider resume race failed; see the retained fixture diagnostics"
    );
    false
}

pub async fn real_answer_completion_race_child<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var_os("TYDE_ANSWER_COMPLETION_PROOF").is_some() {
        return true;
    }
    let script = host.workspace().join("completion_proxy.py");
    std::fs::write(&script, include_str!("completion_proxy.py"))
        .expect("write real provider completion-race fixture");
    let status = tokio::process::Command::new("python3")
        .arg(script)
        .arg(std::env::current_exe().expect("conformance executable"))
        .arg(&host.test_name)
        .status()
        .await
        .expect("run isolated real-provider completion race");
    assert!(
        status.success(),
        "real-provider completion race failed; see retained fixture diagnostics"
    );
    false
}

pub async fn real_stream_disconnect_child<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var_os("TYDE_REAL_STREAM_FAULT_MARKER").is_some() {
        return true;
    }
    let script = host.workspace().join("retry_proxy.py");
    std::fs::write(&script, include_str!("retry_proxy.py"))
        .expect("write real provider stream-disconnect fixture");
    let status = tokio::process::Command::new("python3")
        .arg(script)
        .arg(std::env::current_exe().expect("conformance executable"))
        .arg(&host.test_name)
        .status()
        .await
        .expect("run isolated real-provider disconnect scenario");
    assert!(
        status.success(),
        "real-provider disconnect scenario failed; see the retained fixture diagnostics"
    );
    false
}

pub struct Turn {
    pub backend: BackendKind,
    pub capabilities: tyde_agent_adapter::BackendCapabilities,
    pub expected_models: Vec<String>,
    pub prompt: String,
    pub events: Vec<ChatEvent>,
    pub model_requests: Vec<ModelRequestTokenUsage>,
    pub context_usage_event_positions: Vec<usize>,
}

impl Turn {
    pub fn push_event(&mut self, event: ChatEvent) {
        self.events.push(event);
    }

    pub fn model_requests(&self) -> &[ModelRequestTokenUsage] {
        &self.model_requests
    }

    pub fn backend(&self) -> BackendKind {
        self.backend
    }

    /// Whether the backend that produced this turn claims a capability.
    ///
    /// Mirrors `Harness::declares` for assertions that run without a
    /// host in hand, so a check can gate on a declaration rather than on
    /// whether the data it wanted happens to be present. Gating on the data is
    /// how an assertion excuses itself from the very defect it exists to catch.
    pub fn declares(&self, capability: BackendCapability) -> bool {
        self.capabilities.contains(capability)
    }

    pub fn events(&self) -> &[ChatEvent] {
        &self.events
    }

    pub fn user_messages(&self) -> impl Iterator<Item = &ChatMessage> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::User) => {
                Some(message)
            }
            _ => None,
        })
    }

    /// Prefix for this turn's assertion failures. Not an identity — it names the
    /// turn by what it asked for, which an index into the conversation could not.
    pub fn label(&self) -> String {
        format!(
            "{:?} turn ({} prompt characters)",
            self.backend,
            self.prompt.chars().count()
        )
    }

    pub fn tool_requests(&self) -> impl Iterator<Item = &ToolRequest> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::ToolRequest(request) => Some(request),
            _ => None,
        })
    }

    /// The assistant messages the client materialized, in stream order.
    ///
    /// Each one is supposed to be exactly one provider response, and its
    /// `tool_calls` are the calls that response issued — the client's only
    /// handle on which response a tool card belongs to.
    pub fn assistant_messages(&self) -> impl Iterator<Item = &ChatMessage> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::StreamEnd(end) => Some(&end.message),
            _ => None,
        })
    }

    pub fn tool_completions(&self) -> impl Iterator<Item = &ToolExecutionCompletedData> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::ToolExecutionCompleted(completion) => Some(completion),
            _ => None,
        })
    }

    /// Every tool call an assistant response declared, in stream order.
    ///
    /// [`Turn::tool_requests`] carries Tyde's *normalized* executable form,
    /// which deliberately drops the provider's own tool name — a `ToolRequest`
    /// says "run this command", not "the model called `mcp__probe__record`".
    /// The declaration is the only place the provider name and the raw
    /// arguments survive, so anything asserting on which tool the model picked
    /// or what it passed has to read them from here.
    pub fn tool_declarations(&self) -> impl Iterator<Item = &ToolUseData> {
        self.events
            .iter()
            .filter_map(|event| match event {
                ChatEvent::StreamEnd(end) => Some(&end.message.tool_calls),
                ChatEvent::MessageAdded(message) => Some(&message.tool_calls),
                _ => None,
            })
            .flatten()
    }

    /// The provider tool name behind a request, or `None` if no response in the
    /// turn declared it. `assert_every_request_was_declared` is what turns that
    /// `None` into a failure; callers here can assume a declared request.
    pub fn declared_name(&self, tool_call_id: &str) -> Option<&str> {
        self.tool_declarations()
            .find(|call| call.tool_call_id == tool_call_id)
            .map(|call| call.name.as_str())
    }

    /// Failure-message material. Nothing asserts on it.
    pub fn tool_request_names(&self) -> Vec<String> {
        self.tool_requests()
            .map(|request| format!("{}({})", tool_kind(request), request.tool_call_id))
            .collect()
    }

    /// Failure-message material. Nothing asserts on it — the outcome is
    /// summarised rather than `Debug`-printed because the full result payload
    /// buries the one thing that matters, which tool produced what.
    pub fn completion_summaries(&self) -> Vec<String> {
        self.tool_completions()
            .map(|completion| {
                let outcome = match &completion.outcome {
                    ToolExecutionOutcome::Succeeded { result } => {
                        format!("ok:{}", result_kind(result))
                    }
                    ToolExecutionOutcome::Failed { message, .. } => format!("failed:{message}"),
                    ToolExecutionOutcome::Cancelled { message } => format!("cancelled:{message}"),
                };
                format!("{}=>{outcome}", completion.tool_call_id)
            })
            .collect()
    }

    /// Everything the turn streamed, whether or not it became a message.
    ///
    /// [`Turn::final_text`] reads the assembled `StreamEnd`, which a cancelled
    /// turn is required *not* to produce: the partial deltas of an aborted
    /// response never become a message. This is the only view of what the user
    /// actually watched appear.
    pub fn streamed_text(&self) -> String {
        self.events
            .iter()
            .filter_map(|event| match event {
                ChatEvent::StreamDelta(delta) => Some(delta.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The text the user ends up looking at. Falls back to accumulated deltas
    /// for backends whose `StreamEnd` omits the assembled content.
    pub fn final_text(&self) -> String {
        let mut streamed = String::new();
        let mut last_final = String::new();
        for event in &self.events {
            match event {
                ChatEvent::StreamStart(_) => streamed.clear(),
                ChatEvent::StreamDelta(delta) => streamed.push_str(&delta.text),
                ChatEvent::StreamEnd(end) => {
                    let content = if end.message.content.trim().is_empty() {
                        streamed.trim().to_owned()
                    } else {
                        end.message.content.clone()
                    };
                    if !content.trim().is_empty() {
                        last_final = content;
                    }
                }
                _ => {}
            }
        }
        last_final
    }

    /// Late metadata applied on top of what `StreamEnd` carried, one entry per
    /// response that ended up with a value.
    ///
    /// Reading `StreamEnd` alone would miss every backend that reports usage
    /// after the response is assembled, which is the ordinary case rather than
    /// the exception: a provider knows its output count once the request
    /// finishes, not while it is still streaming.
    fn merged_metadata<T: Clone>(
        &self,
        on_message: impl Fn(&ChatMessage) -> Option<&T>,
        on_update: impl Fn(&MessageMetadataUpdateData) -> Option<&T>,
    ) -> Vec<T> {
        let mut responses: Vec<(Option<ChatMessageId>, Option<T>)> = Vec::new();
        for event in &self.events {
            match event {
                ChatEvent::StreamEnd(end) => responses.push((
                    end.message.message_id.clone(),
                    on_message(&end.message).cloned(),
                )),
                ChatEvent::MessageMetadataUpdated(update) => {
                    if let Some(value) = on_update(update)
                        && let Some(slot) = responses
                            .iter_mut()
                            .find(|(id, _)| id.as_ref() == Some(&update.message_id))
                    {
                        slot.1 = Some(value.clone());
                    }
                }
                _ => {}
            }
        }
        responses
            .into_iter()
            .filter_map(|(_, value)| value)
            .collect()
    }

    /// Token usage per provider response, as the client finally holds it.
    pub fn reported_usage(&self) -> Vec<MessageTokenUsage> {
        self.merged_metadata(
            |message| message.token_usage.as_ref(),
            |update| update.token_usage.as_ref(),
        )
    }

    /// Every task list this turn pushed, in order.
    pub fn task_updates(&self) -> impl Iterator<Item = &TaskList> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::TaskUpdate(list) => Some(list),
            _ => None,
        })
    }
}

pub fn tool_kind(request: &ToolRequest) -> &'static str {
    use protocol::ToolRequestType as T;
    match request.tool_type {
        T::ModifyFile { .. } => "modify_file",
        T::RunCommand { .. } => "run_command",
        T::ReadFiles { .. } => "read_files",
        T::SearchTypes { .. } => "search_types",
        T::GetTypeDocs { .. } => "get_type_docs",
        T::AskUserQuestion { .. } => "ask_user_question",
        T::ExitPlanMode { .. } => "exit_plan_mode",
        T::AgentSpawn { .. } => "agent_spawn",
        T::GenerateImage { .. } => "generate_image",
        T::WebSearch { .. } => "web_search",
        T::ViewImage { .. } => "view_image",
        T::Sleep { .. } => "sleep",
        T::TydeSendAgentMessage { .. } => "tyde_send_agent_message",
        T::TydeAwaitAgents { .. } => "tyde_await_agents",
        T::Other { .. } => "other",
    }
}

fn result_kind(result: &ToolExecutionResult) -> &'static str {
    use ToolExecutionResult as R;
    match result {
        ToolExecutionResult::AskUserQuestion { .. } => "AskUserQuestion",
        R::ModifyFile { .. } => "modify_file",
        R::RunCommand { .. } => "run_command",
        R::ReadFiles { .. } => "read_files",
        R::SearchTypes { .. } => "search_types",
        R::GetTypeDocs { .. } => "get_type_docs",
        R::TydeSendAgentMessage => "tyde_send_agent_message",
        R::TydeAwaitAgents { .. } => "tyde_await_agents",
        R::GenerateImage { .. } => "generate_image",
        R::WebSearch => "web_search",
        R::ViewImage { .. } => "view_image",
        R::Sleep => "sleep",
        R::NativeContent { .. } => "native_content",
        R::Other { .. } => "other",
        R::ExitPlanMode { .. } => "exit_plan_mode",
    }
}

fn init_workspace_repo(workspace: &Path) {
    for args in [
        ["init", "-q", "-b", "main"].as_slice(),
        ["config", "user.email", "conformance@tyde.test"].as_slice(),
        ["config", "user.name", "Tyde Conformance"].as_slice(),
        ["add", "-A"].as_slice(),
        ["commit", "-q", "-m", "conformance workspace"].as_slice(),
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(workspace)
            .output()
            .unwrap_or_else(|err| panic!("run git {args:?}: {err}"));
        assert!(
            output.status.success(),
            "git {args:?} failed seeding the conformance workspace: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

pub fn authorize_paid_run() {
    assert_eq!(
        std::env::var("TYDE_RUN_REAL_AI_TESTS").ok().as_deref(),
        Some("1"),
        "real backend conformance requires TYDE_RUN_REAL_AI_TESTS=1"
    );
}

pub fn backend_selected(name: &str) -> bool {
    let selection = std::env::var("TYDE_REAL_BACKENDS")
        .expect("set TYDE_REAL_BACKENDS to the backends intended for this run");
    let selected: Vec<_> = selection.split(',').map(str::trim).collect();
    assert!(
        !selected.is_empty()
            && selected.iter().all(|kind| [
                "claude",
                "codex",
                "hermes",
                "antigravity",
                "kiro",
                "grok",
                "bob",
                "opencode",
                "muse"
            ]
            .contains(kind)),
        "invalid TYDE_REAL_BACKENDS={selection:?}"
    );
    selected.contains(&name)
}

pub struct Profile {
    pub expected_models: Vec<String>,
    pub settings: SessionSettingsValues,
}

impl Profile {
    pub fn new(models: &[&str], settings: &[(&str, &str)]) -> Self {
        Self {
            expected_models: models.iter().map(|value| (*value).to_owned()).collect(),
            settings: SessionSettingsValues(
                settings
                    .iter()
                    .map(|(key, value)| {
                        (
                            (*key).to_owned(),
                            SessionSettingValue::String((*value).to_owned()),
                        )
                    })
                    .collect(),
            ),
        }
    }

    pub fn claude() -> Self {
        match std::env::var("TYDE_CLAUDE_TEST_MODEL") {
            Ok(model) => {
                assert!(
                    !model.trim().is_empty(),
                    "explicit Claude test model is empty"
                );
                Self::new(&[&model], &[("model", &model), ("effort", "low")])
            }
            Err(std::env::VarError::NotPresent) => Self::new(
                &[
                    "haiku",
                    "claude-haiku-5-5",
                    "claude-haiku-4-5-20251001",
                    "anthropic/claude-haiku-4.5",
                ],
                &[("model", "haiku"), ("effort", "low")],
            ),
            Err(error) => panic!("invalid explicit Claude test model: {error}"),
        }
    }

    pub fn codex() -> Self {
        let model =
            std::env::var("TYDE_CODEX_TEST_MODEL").unwrap_or_else(|_| "gpt-5.6-luna".to_owned());
        Self::new(&[&model], &[("model", &model), ("reasoning_effort", "low")])
    }

    pub fn hermes() -> Self {
        if let Ok(profile) = std::env::var("TYDE_HERMES_TEST_PROFILE") {
            return Self::new(&[], &[("profile", &profile)]);
        }
        let provider =
            std::env::var("TYDE_HERMES_TEST_PROVIDER").unwrap_or_else(|_| "openrouter".to_owned());
        let model = std::env::var("TYDE_HERMES_TEST_MODEL")
            .unwrap_or_else(|_| "deepseek/deepseek-v4-flash-0731".to_owned());
        let reasoning =
            std::env::var("TYDE_HERMES_TEST_REASONING").unwrap_or_else(|_| "low".to_owned());
        let selected = serde_json::json!({"model": model, "provider": provider}).to_string();
        Self::new(
            &[],
            &[("model", &selected), ("reasoning_effort", &reasoning)],
        )
    }
}

pub struct Agent {
    pub session_id: SessionId,
    pub replayed_history: Vec<ChatEvent>,
    pub replayed_model_requests: Vec<ModelRequestTokenUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NativeReceipt {
    AdapterBackgroundWake,
    NativeInputQueued,
    Narrative,
    ToolCompletion,
    ControlStartPending,
    NativeTurnCompleted,
    NativeCodeCellFailed,
}

thread_local! {
    pub(super) static NARRATIVE_RECEIPTS: std::cell::RefCell<Option<tokio::sync::mpsc::UnboundedSender<NativeReceipt>>> = const { std::cell::RefCell::new(None) };
}

const DISPATCH_RECEIPT_TARGET: &str = "tyde_codex_dispatch_receipt";

struct NarrativeReceiptCapture;
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for NarrativeReceiptCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Receipt(Option<NativeReceipt>);
        impl tracing::field::Visit for Receipt {
            fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                if field.name() == "claude_cancel_prompt_written" && !value {
                    self.0 = Some(NativeReceipt::ControlStartPending);
                } else if value {
                    self.0 = match field.name() {
                        "native_input_queued" => Some(NativeReceipt::NativeInputQueued),
                        "adapter_background_wake" => Some(NativeReceipt::AdapterBackgroundWake),
                        "codex_native_code_cell_failed_received" => {
                            Some(NativeReceipt::NativeCodeCellFailed)
                        }
                        "codex_native_turn_completed_received" => {
                            Some(NativeReceipt::NativeTurnCompleted)
                        }
                        "codex_narrative_delta_processed" => Some(NativeReceipt::Narrative),
                        "codex_tool_completion_processed" => Some(NativeReceipt::ToolCompletion),
                        "codex_control_start_pending" => Some(NativeReceipt::ControlStartPending),
                        _ => self.0,
                    };
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut receipt = Receipt(None);
        event.record(&mut receipt);
        if let Some(receipt) = receipt.0 {
            NARRATIVE_RECEIPTS.with(|sender| {
                if let Some(sender) = sender.borrow().as_ref() {
                    let _ = sender.send(receipt);
                }
            });
        }
    }
}

const TURN_EMITTER_TARGET: &str = "server::backend::turn_emitter";

thread_local! {
    static PROTOCOL_VIOLATIONS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Each scenario runs on its own thread with a current-thread runtime, so the
/// violations its backend tasks record land in that thread's list. Only the
/// violation code is kept; details can carry session identifiers.
struct ProtocolViolationCapture;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ProtocolViolationCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct ViolationCode(Option<String>);
        impl tracing::field::Visit for ViolationCode {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "violation" {
                    self.0 = Some(value.to_owned());
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message"
                    && format!("{value:?}") == "Codex rollout trace reader stopped"
                {
                    self.0 = Some("codex_rollout_ownership_unavailable".to_owned());
                }
            }
        }
        let mut code = ViolationCode(None);
        event.record(&mut code);
        if let Some(code) = code.0 {
            PROTOCOL_VIOLATIONS.with(|violations| violations.borrow_mut().push(code));
        }
    }
}

pub struct Harness<B: Backend> {
    backend: Option<B>,
    events: Option<EventStream>,
    workspace: tempfile::TempDir,
    profile: Profile,
    workbench: Option<(
        tempfile::TempDir,
        protocol::WorkbenchEnvironment,
        std::path::PathBuf,
    )>,
    bubblewrap_siblings: Vec<(protocol::WorkbenchEnvironment, std::path::PathBuf)>,
    pub config: BackendSpawnConfig,
    pub test_name: String,
    pub observer: std::sync::Arc<Observer>,
    last_session_id: Option<SessionId>,
    control: Option<(
        std::sync::Arc<control::ControlService<B>>,
        tokio::task::JoinHandle<()>,
    )>,
}

impl<B: Backend> Harness<B> {
    pub fn backend_ref(&self) -> &B {
        self.backend.as_ref().expect("backend is running")
    }

    pub fn new(profile: Profile, test_name: &str) -> Self {
        {
            use tracing_subscriber::Layer;
            use tracing_subscriber::layer::SubscriberExt;
            use tracing_subscriber::util::SubscriberInitExt;
            let _ = tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_test_writer()
                        .with_filter(tracing_subscriber::EnvFilter::from_default_env()),
                )
                .with(
                    ProtocolViolationCapture.with_filter(
                        tracing_subscriber::filter::Targets::new()
                            .with_target(TURN_EMITTER_TARGET, tracing::Level::ERROR)
                            .with_target("server::backend::codex", tracing::Level::ERROR),
                    ),
                )
                .with(
                    NarrativeReceiptCapture.with_filter(
                        tracing_subscriber::filter::Targets::new()
                            .with_target(DISPATCH_RECEIPT_TARGET, tracing::Level::DEBUG)
                            .with_target("tyde_claude_dispatch_receipt", tracing::Level::DEBUG)
                            .with_target("tyde_muse_dispatch_receipt", tracing::Level::DEBUG),
                    ),
                )
                .try_init();
        }
        let workspace = tempfile::Builder::new()
            .prefix("tyde-conformance2-")
            .tempdir_in("/tmp")
            .expect("create conformance workspace");
        std::fs::write(
            workspace.path().join("README.txt"),
            "tyde conformance workspace",
        )
        .expect("seed workspace");
        std::fs::create_dir(workspace.path().join(SCRATCH_DIR)).expect("seed scratch directory");
        std::fs::write(
            workspace.path().join(SCRATCH_DIR).join("notes.txt"),
            "scratch",
        )
        .expect("seed scratch file");
        init_workspace_repo(workspace.path());
        let mut config = BackendSpawnConfig::default();
        config.session_settings = Some(profile.settings.clone());
        let observer = std::sync::Arc::new(Observer::default());
        config.subagent_emitter = Some(observer.clone());
        Self {
            backend: None,
            events: None,
            workspace,
            profile,
            workbench: None,
            bubblewrap_siblings: Vec::new(),
            config,
            test_name: test_name.to_owned(),
            observer,
            last_session_id: None,
            control: None,
        }
    }

    pub async fn install_agent_control(&mut self) {
        self.install_control_tools(false).await;
    }

    pub fn hold_agent_awaits(&self) -> tokio::sync::watch::Sender<bool> {
        let held = self
            .control
            .as_ref()
            .expect("agent control fixture")
            .0
            .await_held
            .clone();
        held.send_replace(true);
        held
    }

    pub async fn wait_for_agent_awaits(&self, count: u64) {
        self.control
            .as_ref()
            .expect("agent control fixture")
            .0
            .await_started
            .subscribe()
            .wait_for(|entered| *entered >= count)
            .await
            .expect("MCP await admission observation");
    }

    pub async fn start_await_child(&self) -> (protocol::AgentId, Turn) {
        let service = &self.control.as_ref().expect("agent control fixture").0;
        let mut changed = service.subscribe_changes();
        let index = service.children.lock().expect("children").len();
        let prompt = super::launch_prompt();
        service
            .spawn(
                service.root_id.clone(),
                serde_json::json!({
                    "workspace_roots": self.workspace_roots(),
                    "backend_kind": self.backend(),
                    "prompt": prompt,
                    "name": "await-child",
                }),
            )
            .await
            .expect("start a real await child through Backend");
        loop {
            {
                let children = service.children.lock().expect("children");
                let child = &children[index];
                assert!(child.failure.is_none(), "real await child backend failed");
                if child.idle {
                    let mut turn = self.turn(&prompt);
                    turn.events = child.events.clone();
                    turn.model_requests = child.requests.clone();
                    super::assert_ready_handshake(&turn);
                    return (child.launch.agent_id.clone(), turn);
                }
            }
            changed
                .changed()
                .await
                .expect("real child lifecycle observation");
        }
    }

    /// Agent control plus the Tychat agent's `tyde-tychat` messaging tool.
    pub async fn install_tychat_tools(&mut self) {
        self.install_control_tools(true).await;
    }

    async fn install_control_tools(&mut self, tychat: bool) {
        assert!(
            self.backend.is_none(),
            "install MCP tools before starting a backend"
        );
        let (service, task) = control::ControlService::start(self.config.clone()).await;
        service.configure(&service.root_id, &mut self.config, tychat);
        self.control = Some((service, task));
    }

    pub fn tychat_messages(&self) -> Vec<String> {
        self.control
            .as_ref()
            .expect("tychat MCP fixture")
            .0
            .tychat_messages
            .lock()
            .expect("tychat messages")
            .clone()
    }

    /// Chat protocol violations the backend's turn emitter recorded so far in
    /// this scenario. Stable builds only log these, so they are otherwise
    /// invisible to the events a scenario collects.
    pub fn protocol_violations(&self) -> Vec<String> {
        PROTOCOL_VIOLATIONS.with(|violations| violations.borrow().clone())
    }

    pub async fn prepare_bubblewrap(&mut self) -> (protocol::Project, protocol::Project) {
        self.prepare_bubblewrap_with_services(serde_json::json!([]))
            .await
    }

    pub async fn prepare_bubblewrap_with_services(
        &mut self,
        services: serde_json::Value,
    ) -> (protocol::Project, protocol::Project) {
        assert!(self.backend.is_none(), "prepare before provider launch");
        let parent = self.workspace.path();
        std::fs::write(
            parent.join(".gitignore"),
            format!("/build-output/\n/{}/\n", super::MCP_PROBE_DIR),
        )
        .expect("ignore private build output and harness probes");
        std::fs::create_dir(parent.join(".tyde")).expect("project configuration");
        let configuration = serde_json::json!({
            "runtime_directories": ["private"],
            "runtime_files": {"private/runtime-boundary.txt": "runtime-created\n"},
            "services": services
        });
        std::fs::write(
            parent.join(".tyde/workbench.json"),
            configuration.to_string(),
        )
        .expect("explicit language-agnostic runtime configuration");
        std::fs::write(parent.join("tracked.txt"), "committed parent state\n")
            .expect("tracked file the parent later modifies");
        init_workspace_repo(parent);
        // The parent's uncommitted state is part of what every clone captures.
        std::fs::create_dir(parent.join("build-output")).expect("ignored build output");
        std::fs::copy(
            parent.join("README.txt"),
            parent.join("build-output/private-copy.txt"),
        )
        .expect("ignored build artifact");
        std::fs::write(parent.join("tracked.txt"), "unstaged parent edit\n")
            .expect("unstaged parent modification");
        std::fs::write(parent.join("untracked.txt"), "untracked parent state\n")
            .expect("untracked parent file");
        std::fs::write(parent.join("staged.txt"), "staged parent state\n")
            .expect("staged parent file");
        let staged = std::process::Command::new("git")
            .current_dir(parent)
            .args(["add", "staged.txt"])
            .status()
            .expect("stage parent file");
        assert!(staged.success(), "stage parent file");
        let directory = tempfile::tempdir().expect("environment parent");
        let primary = prepare_bubblewrap_root(parent, directory.path(), "primary").await;
        let peer = prepare_bubblewrap_root(parent, directory.path(), "peer").await;
        let canonical = std::fs::canonicalize(parent).expect("canonical parent path");
        for project in [&primary, &peer] {
            let protocol::WorkbenchEnvironment::Bubblewrap {
                logical_root,
                additional_roots,
                initialization,
                ..
            } = workbench_environment(project)
            else {
                panic!("Bubblewrap fixture must produce an engine environment");
            };
            assert!(
                matches!(
                    initialization,
                    protocol::WorkbenchInitialization::Captured { .. }
                ),
                "creation must capture the parent workspace"
            );
            assert_eq!(
                Path::new(&logical_root.0),
                canonical.as_path(),
                "clones must execute at the parent's own path"
            );
            assert!(additional_roots.is_empty());
        }
        self.bubblewrap_siblings.push((
            workbench_environment(&peer),
            peer.root_paths()[0].0.clone().into(),
        ));
        self.workbench = Some((
            directory,
            workbench_environment(&primary),
            primary.root_paths()[0].0.clone().into(),
        ));
        (primary, peer)
    }

    /// The path every Bubblewrap workbench of this harness executes at.
    pub fn bubblewrap_logical_root(&self) -> String {
        match self
            .workbench
            .as_ref()
            .map(|(_, environment, _)| environment)
        {
            Some(protocol::WorkbenchEnvironment::Bubblewrap { logical_root, .. }) => {
                logical_root.0.clone()
            }
            _ => panic!("Bubblewrap workbench was not prepared"),
        }
    }

    /// Moves the running session through the production restart path and
    /// returns the execution scope its new process runs in. `baseline` holds
    /// this test's child processes from before the agent launched.
    pub async fn restart_session(
        &mut self,
        relocation: BackendSessionRelocation,
        baseline: &std::collections::HashSet<u32>,
    ) -> tyde_process_env::launch::ExecutionScope {
        let running = self.backend.take().expect("backend must be running");
        let events = self.events.take().expect("backend events must be open");
        let session_id = running.session_id();
        let owned: Vec<u32> = direct_child_processes()
            .await
            .difference(baseline)
            .copied()
            .collect();
        assert!(
            !owned.is_empty(),
            "the backend must be a child of this test"
        );
        let outcome = restart_backend_session::<B, _, _>(
            session_id,
            self.config.clone(),
            relocation,
            (running, events),
            |(backend, events): (B, EventStream)| async move {
                shut_down_until_exited(backend.shutdown(), events).await;
                let survivors = owned.iter().filter(|pid| process_is_running(**pid)).count();
                assert_eq!(
                    survivors, 0,
                    "the session moved while its process still ran"
                );
                Ok(())
            },
            Box::pin(std::future::ready(Ok(()))),
            tokio::sync::watch::channel(BackendRestartCancel::None).1,
        )
        .await;
        match outcome {
            BackendRestartOutcome::Moved(restarted) => {
                self.backend = Some(restarted.backend);
                self.events = Some(restarted.events);
                restarted.scope
            }
            BackendRestartOutcome::Refused { error, .. } => panic!("restart refused: {error}"),
            BackendRestartOutcome::Restored { error, .. } => {
                panic!("restart returned to the source: {error}")
            }
            BackendRestartOutcome::Abandoned => panic!("restart was abandoned"),
            BackendRestartOutcome::Lost(error) => panic!("restart lost the session: {error}"),
        }
    }

    /// Stops the process, hangs the provider the resume launches so it can
    /// never answer, then cancels the restart. A cancelled resume must leave no
    /// destination process behind, even when its provider is unresponsive. The
    /// commit waits for the cancellation, so a resume that returned before the
    /// hang took effect is torn down through the same path.
    pub async fn restart_session_cancelled_during_resume(
        &mut self,
        relocation: BackendSessionRelocation,
        baseline: &std::collections::HashSet<u32>,
    ) -> tyde_process_env::launch::ExecutionScope {
        const CANCELLED_RESTART: &str = "Project entry cancelled. Your project is unchanged.";
        let running = self.backend.take().expect("backend must be running");
        let events = self.events.take().expect("backend events must be open");
        let session_id = running.session_id();
        let (cancel, cancel_requests) = tokio::sync::watch::channel(BackendRestartCancel::None);
        let (stopped_tx, mut stopped_rx) = tokio::sync::watch::channel(false);
        let mut commit_cancel = cancel.subscribe();
        let restart = restart_backend_session::<B, _, _>(
            session_id,
            self.config.clone(),
            relocation,
            (running, events),
            |(backend, events): (B, EventStream)| async move {
                shut_down_until_exited(backend.shutdown(), events).await;
                stopped_tx.send_replace(true);
                Ok(())
            },
            Box::pin(async move {
                commit_cancel
                    .wait_for(|request| *request == BackendRestartCancel::Restore)
                    .await
                    .expect("the test holds the cancel sender");
                Err(CANCELLED_RESTART.to_owned())
            }),
            cancel_requests,
        );
        tokio::pin!(restart);
        let mut stopped = false;
        let mut launched = std::collections::HashSet::new();
        let mut hung = Vec::new();
        let outcome = loop {
            tokio::select! {
                biased;
                outcome = &mut restart => break outcome,
                _ = stopped_rx.changed(), if !stopped => stopped = *stopped_rx.borrow(),
                children = direct_child_processes(), if stopped && launched.is_empty() => {
                    let candidates = children
                        .difference(baseline)
                        .copied()
                        .filter(|pid| has_piped_stdin(*pid))
                        .collect();
                    let providers = bubblewrap_workloads(&candidates).await;
                    if !providers.is_empty() {
                        for pid in providers {
                            hung.extend(stop_process_tree(pid).await);
                        }
                        launched = candidates;
                        cancel.send_replace(BackendRestartCancel::Restore);
                    }
                }
            }
        };
        let settled = match outcome {
            BackendRestartOutcome::Restored { binding, error } => {
                assert_eq!(
                    error, CANCELLED_RESTART,
                    "only the cancellation may return the session to its source"
                );
                #[cfg(target_os = "linux")]
                for pid in launched.iter().chain(&hung) {
                    process_exited(*pid).await;
                }
                eprintln!("cancelled restart: restored to the source");
                binding
            }
            BackendRestartOutcome::Moved(_) => panic!("a cancelled restart must not move"),
            BackendRestartOutcome::Refused { error, .. } => panic!("restart refused: {error}"),
            BackendRestartOutcome::Abandoned => panic!("restart was abandoned"),
            BackendRestartOutcome::Lost(error) => panic!("restart lost the session: {error}"),
        };
        self.backend = Some(settled.backend);
        self.events = Some(settled.events);
        settled.scope
    }

    pub fn bubblewrap_parent(&self) -> &Path {
        self.workspace.path()
    }

    pub fn bubblewrap_peer(&self) -> &Path {
        &self
            .bubblewrap_siblings
            .last()
            .expect("second private workbench")
            .1
    }

    pub async fn finish(&mut self) {
        self.shutdown().await;
        if let Some((directory, environment, worktree)) = self.workbench.take() {
            self.bubblewrap_siblings.push((environment, worktree));
            for (environment, worktree) in self.bubblewrap_siblings.drain(..) {
                server::finish_workbench_environment(&environment)
                    .await
                    .expect("remove real Bubblewrap environment after provider shutdown");
                let status = std::process::Command::new("git")
                    .current_dir(self.workspace.path())
                    .args(["worktree", "remove", "--force"])
                    .arg(&worktree)
                    .status()
                    .expect("remove conformance Git workbench");
                assert!(
                    status.success(),
                    "remove real Git workbench after engine teardown"
                );
                if let protocol::WorkbenchEnvironment::Bubblewrap { manifest_path, .. } =
                    environment
                {
                    assert!(
                        !Path::new(&manifest_path.0)
                            .parent()
                            .expect("environment directory")
                            .exists(),
                        "owned runtime must be removed"
                    );
                }
                assert!(!worktree.exists(), "owned worktree must be removed");
            }
            drop(directory);
        }
        if let Some((service, task)) = self.control.take() {
            service.shutdown().await;
            for child in service.children.lock().expect("children").iter() {
                assert!(
                    child.failure.is_none(),
                    "child backend failed: {:?}",
                    child.failure
                );
                super::assert_no_error_message("child shutdown", &child.events);
            }
            task.abort();
            let _ = task.await;
        }
    }

    pub fn backend(&self) -> BackendKind {
        B::session_settings_schema().backend_kind
    }

    pub async fn native_tool_catalog(&self) -> Option<protocol::NativeToolCatalog> {
        match self.backend.as_ref() {
            Some(backend) => backend.native_tool_catalog().await,
            None => None,
        }
    }

    pub fn workspace(&self) -> &Path {
        match &self.workbench {
            Some((_, _, root)) => root,
            None => self.workspace.path(),
        }
    }

    pub fn declares(&self, capability: BackendCapability) -> bool {
        B::capabilities().contains(capability)
    }

    pub fn workspace_roots(&self) -> Vec<String> {
        vec![self.workspace().to_string_lossy().into_owned()]
    }

    pub async fn shutdown(&mut self) -> Vec<ChatEvent> {
        if let Some(backend) = self.backend.take() {
            backend.shutdown().await;
        }
        let mut closing = Vec::new();
        if let Some(mut stream) = self.events.take() {
            loop {
                match stream.recv_backend().await {
                    Some(BackendEvent::Chat(event)) => closing.push(event),
                    Some(BackendEvent::ModelRequestTokenUsage(_) | BackendEvent::Compaction(_)) => {
                    }
                    Some(BackendEvent::ResumeReplayComplete(_)) => {
                        panic!("unexpected resume boundary during shutdown")
                    }
                    None => break,
                }
            }
        }
        closing
    }
}

fn workbench_environment(project: &protocol::Project) -> protocol::WorkbenchEnvironment {
    let protocol::ProjectSource::GitWorkbench { environment, .. } = &project.source else {
        panic!("real fixture requires a workbench");
    };
    environment.clone()
}

async fn prepare_bubblewrap_root(parent: &Path, directory: &Path, name: &str) -> protocol::Project {
    let root = directory.join(name);
    let branch = format!("feature/bubblewrap-{name}");
    let status = std::process::Command::new("git")
        .current_dir(parent)
        .args(["worktree", "add", "-q", "--no-checkout", "-b", &branch])
        .arg(&root)
        .status()
        .expect("create conformance Git workbench");
    assert!(status.success(), "create real Git workbench");
    let environment = server::prepare_workbench_environment(
        parent,
        &root,
        &directory.join(format!("environment-{name}")),
    )
    .await
    .expect("real Bubblewrap prerequisites must be available");
    protocol::Project {
        id: protocol::ProjectId(uuid::Uuid::new_v4().to_string()),
        name: format!("Bubblewrap conformance {name}"),
        sort_order: 0,
        source: protocol::ProjectSource::GitWorkbench {
            parent_project_id: protocol::ProjectId(uuid::Uuid::new_v4().to_string()),
            branch: protocol::GitBranchName(branch),
            roots: vec![protocol::WorkbenchRoot {
                parent_root: protocol::ProjectRootPath(parent.to_string_lossy().into_owned()),
                worktree_root: protocol::ProjectRootPath(root.to_string_lossy().into_owned()),
            }],
            environment,
        },
    }
}

pub fn user_message(prompt: &str) -> SendMessagePayload {
    SendMessagePayload {
        message: prompt.to_owned(),
        images: None,
        origin: None,
        tool_response: None,
    }
}

pub async fn spawn_agent<B: Backend>(host: &mut Harness<B>, prompt: &str) -> Agent {
    spawn_agent_at_roots(host, host.workspace_roots(), prompt).await
}

pub async fn spawn_agent_at_roots<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
    prompt: &str,
) -> Agent {
    spawn_agent_with_payload(host, roots, user_message(prompt)).await
}

pub async fn spawn_agent_with_payload<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
    input: SendMessagePayload,
) -> Agent {
    assert!(
        host.backend.is_none(),
        "close the previous session before spawning"
    );
    let (backend, events) = B::spawn(roots, host.config.clone(), input)
        .await
        .expect("spawn through Backend trait");
    let session_id = backend.session_id();
    host.last_session_id = Some(session_id.clone());
    host.backend = Some(backend);
    host.events = Some(events);
    Agent {
        session_id,
        replayed_history: Vec::new(),
        replayed_model_requests: Vec::new(),
    }
}

pub async fn fork_agent<B: Backend>(
    host: &mut Harness<B>,
    source: &SessionId,
    prompt: &str,
) -> Agent {
    assert!(
        host.backend.is_none(),
        "close the previous session before forking"
    );
    let (backend, events) = B::fork(
        host.workspace_roots(),
        host.config.clone(),
        source.clone(),
        user_message(prompt),
    )
    .await
    .expect("fork through Backend trait");
    let session_id = backend.session_id();
    host.last_session_id = Some(session_id.clone());
    host.backend = Some(backend);
    host.events = Some(events);
    Agent {
        session_id,
        replayed_history: Vec::new(),
        replayed_model_requests: Vec::new(),
    }
}

pub async fn ask<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: impl AsRef<str>,
) -> Turn {
    let prompt = prompt.as_ref();
    let backend = host.backend.as_ref().expect("backend must be running");
    assert!(
        backend.session_id() == agent.session_id,
        "input addressed the wrong session"
    );
    assert!(
        matches!(
            backend
                .send_with_outcome(AgentInput::SendMessage(user_message(prompt)))
                .await,
            SendOutcome::Accepted
        ),
        "{:?}: backend did not accept a {}-character message",
        host.backend(),
        prompt.chars().count()
    );
    collect_turn(host, agent, prompt).await
}

pub async fn collect_turn<B: Backend>(host: &mut Harness<B>, _agent: &Agent, prompt: &str) -> Turn {
    let mut turn = host.turn(prompt);
    collect_turn_until(host, &mut turn, |event| {
        matches!(event, ChatEvent::TypingStatusChanged(false))
    })
    .await;
    turn
}

/// Records the running turn's events into `turn` through the first chat event
/// `stop` accepts. The turn must not go idle before then.
pub(super) async fn collect_turn_until<B: Backend>(
    host: &mut Harness<B>,
    turn: &mut Turn,
    mut stop: impl FnMut(&ChatEvent) -> bool,
) {
    let stream = host
        .events
        .as_mut()
        .expect("backend event stream must be open");
    loop {
        let event = stream
            .recv_backend()
            .await
            .unwrap_or_else(|| panic!("{}: backend closed mid-turn", turn.label()));
        eprintln!(
            "{} backend event {}",
            turn.label(),
            match &event {
                BackendEvent::Chat(_) => "chat",
                BackendEvent::ModelRequestTokenUsage(_) => "model_usage",
                BackendEvent::Compaction(_) => "compaction",
                BackendEvent::ResumeReplayComplete(_) => "resume_barrier",
            }
        );
        match event {
            BackendEvent::Chat(event) => {
                let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
                let stopped = stop(&event);
                turn.events.push(event);
                if idle {
                    assert!(
                        stopped,
                        "{}: turn went idle before the event it was waiting for",
                        turn.label()
                    );
                    assert!(
                        turn.events
                            .iter()
                            .any(|event| matches!(event, ChatEvent::StreamEnd(_))),
                        "{}: backend went idle without an assistant response",
                        turn.label()
                    );
                }
                if stopped {
                    return;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => {
                if usage
                    .current_context_usage
                    .as_ref()
                    .and_then(|value| value.known())
                    .is_some()
                {
                    turn.context_usage_event_positions.push(turn.events.len());
                }
                turn.model_requests.push(usage);
            }
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume boundary in live events")
            }
        }
    }
}

/// Runs `prompt` and, while its shell command is running, applies a live
/// session setting. Returns the whole turn through its idle.
pub async fn set_session_setting_mid_turn<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    key: &str,
    value: &str,
) -> (Turn, SessionSettingsValues) {
    send_prompt(host, agent, prompt).await;
    let mut turn = host.turn(prompt);
    collect_turn_until(host, &mut turn, |event| {
        matches!(
            event,
            ChatEvent::ToolRequest(request)
                if matches!(request.tool_type, ToolRequestType::RunCommand { .. })
        )
    })
    .await;
    let applied = set_session_setting(host, agent, key, value).await;
    collect_turn_until(host, &mut turn, |event| {
        matches!(event, ChatEvent::TypingStatusChanged(false))
    })
    .await;
    (turn, applied)
}

pub async fn collect_rejected_turn<B: Backend>(host: &mut Harness<B>) -> Vec<ChatEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    let mut events = Vec::new();
    loop {
        let event = host
            .next_chat(deadline)
            .await
            .expect("rejected turn must settle");
        let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
        events.push(event);
        if idle {
            return events;
        }
    }
}

pub async fn ask_with_images<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    images: Vec<protocol::ImageData>,
) -> Turn {
    let mut input = user_message(prompt);
    input.images = Some(images);
    assert!(
        matches!(
            host.backend
                .as_ref()
                .expect("backend must be running")
                .send_with_outcome(AgentInput::SendMessage(input))
                .await,
            SendOutcome::Accepted
        ),
        "backend refused image input"
    );
    collect_turn(host, agent, prompt).await
}

pub async fn install_mcp_server<B: Backend>(
    host: &mut Harness<B>,
    name: &str,
    command: &str,
    args: Vec<String>,
) {
    host.config
        .startup_mcp_servers
        .push(server::backend::StartupMcpServer {
            name: name.to_owned(),
            supports_parallel_tool_calls: true,
            transport: server::backend::StartupMcpTransport::Stdio {
                command: command.to_owned(),
                args,
                env: Default::default(),
            },
        });
}

pub struct Question {
    backend: BackendKind,
    prompt: String,
    request: ToolRequest,
    question: AskUserQuestion,
    events: Vec<ChatEvent>,
}

impl Question {
    pub fn label(&self) -> String {
        let prompt: String = self.prompt.chars().take(48).collect();
        format!("{:?} question {prompt:?}", self.backend)
    }

    pub fn events(&self) -> &[ChatEvent] {
        &self.events
    }

    pub fn tool_call_id(&self) -> &str {
        &self.request.tool_call_id
    }

    pub fn question(&self) -> &AskUserQuestion {
        &self.question
    }

    pub fn mode(&self) -> protocol::UserQuestionMode {
        match self.request.tool_type {
            ToolRequestType::AskUserQuestion { mode, .. } => mode,
            _ => unreachable!("question fixture requires a user question"),
        }
    }

    /// Chosen from what the provider actually offered rather than from the
    /// prompt: answering with a label the backend did not send would test the
    /// test, not the tool.
    pub fn first_option(&self) -> Option<&str> {
        self.question
            .options
            .first()
            .map(|option| option.label.as_str())
    }

    pub fn completions(&self) -> impl Iterator<Item = &ToolExecutionCompletedData> {
        let tool_call_id = self.request.tool_call_id.clone();
        self.events.iter().filter_map(move |event| match event {
            ChatEvent::ToolExecutionCompleted(completion)
                if completion.tool_call_id == tool_call_id =>
            {
                Some(completion)
            }
            _ => None,
        })
    }
}

pub enum InterruptTrigger {
    /// Once the model has streamed this many characters of text, which is both
    /// proof a response is open and a measure of how far into it the stop
    /// lands.
    ///
    /// How deep matters: a stop sent at the first delta arrives before the
    /// provider has committed to a long answer and is the easy case, while the
    /// failure users report is a stop that lands well inside a long message and
    /// is held until the model finishes writing it.
    ///
    /// Counted in characters rather than deltas because a delta count measures
    /// the transport's chunking, not progress through the answer. Measured on
    /// the same prompt, Claude put 5 numbers in a delta on one run and 24 on
    /// another, and Hermes emits 2 characters at a time — so any delta
    /// threshold deep enough to be interesting for one backend is unreachable
    /// for another, and "unreachable" here means the turn ends before the
    /// interrupt is ever sent.
    AfterStreamedChars(usize),
    /// Once a shell command card has opened, plus [`TOOL_STARTUP_GRACE`].
    AfterCommandRequest,
    ResponseContaining(&'static str),
}

/// How long the client waits for an interrupted turn to report idle.
///
/// Generous next to the sub-second cancellations backends manage today, and far
/// shorter than the ordinary 240s turn budget: a turn that simply runs to
/// completion has to fail here rather than pass four minutes later.
const INTERRUPT_DEADLINE: Duration = Duration::from_secs(45);

/// A tool card opens when the request is emitted, which is before the process
/// behind it has done anything. Interrupting in that window can be satisfied by
/// a backend that had nothing to stop yet, so the command is given a moment to
/// really be running.
const TOOL_STARTUP_GRACE: Duration = Duration::from_secs(3);

/// A turn that was interrupted, and where the interrupt falls in it.
pub struct Interrupted {
    turn: Turn,
    after_completed_response: bool,
    /// How long between sending the interrupt and the turn reporting idle.
    /// `None` when it never did within [`INTERRUPT_DEADLINE`] — deciding
    /// whether that is a defect belongs to `conformance2.rs`.
    settled_in: Option<Duration>,
}

impl Interrupted {
    pub fn after_completed_response(&self) -> bool {
        self.after_completed_response
    }

    /// The turn itself, for the assertions that do not care that it was cut
    /// short.
    pub fn turn(&self) -> &Turn {
        &self.turn
    }

    pub fn label(&self) -> String {
        self.turn.label()
    }

    pub fn events(&self) -> &[ChatEvent] {
        self.turn.events()
    }

    pub fn settled_in(&self) -> Option<Duration> {
        self.settled_in
    }

    pub fn deadline(&self) -> Duration {
        INTERRUPT_DEADLINE
    }
}

impl<B: Backend> Harness<B> {
    pub fn turn(&self, prompt: &str) -> Turn {
        Turn {
            backend: self.backend(),
            capabilities: B::capabilities(),
            expected_models: self.profile.expected_models.clone(),
            prompt: prompt.to_owned(),
            events: Vec::new(),
            model_requests: Vec::new(),
            context_usage_event_positions: Vec::new(),
        }
    }

    pub async fn next_chat(&mut self, deadline: tokio::time::Instant) -> Option<ChatEvent> {
        tokio::time::timeout_at(deadline, self.next_chat_unbounded())
            .await
            .ok()
    }

    pub async fn next_chat_unbounded(&mut self) -> ChatEvent {
        let events = self
            .events
            .as_mut()
            .expect("backend event stream must be open");
        loop {
            match events.recv_backend().await {
                Some(BackendEvent::Chat(event)) => {
                    let kind = serde_json::to_value(&event).expect("serialize event kind");
                    eprintln!("{} event={}", self.test_name, kind["kind"]);
                    return event;
                }
                Some(BackendEvent::ModelRequestTokenUsage(_) | BackendEvent::Compaction(_)) => {}
                Some(BackendEvent::ResumeReplayComplete(_)) => {
                    panic!("unexpected resume boundary in live events")
                }
                None => panic!("{}: backend closed its event stream", self.test_name),
            }
        }
    }

    pub async fn collect_rejected_child_failure(&mut self) -> bool {
        self.observe_rejected_child_failure(|_| {}).await
    }

    pub async fn observe_rejected_child_failure(
        &mut self,
        mut observe: impl FnMut(&ChatEvent),
    ) -> bool {
        let mut idle = false;
        let mut failed = false;
        loop {
            let Some(event) = self
                .events
                .as_mut()
                .expect("backend event stream")
                .recv_backend()
                .await
            else {
                assert!(
                    failed,
                    "child registration failure must be visible before EOF"
                );
                return true;
            };
            if let BackendEvent::Chat(event) = event {
                observe(&event);
                match event {
                    ChatEvent::TypingStatusChanged(active) => idle = !active,
                    ChatEvent::MessageAdded(message)
                        if matches!(message.sender, MessageSender::Error) =>
                    {
                        failed = true
                    }
                    ChatEvent::ToolExecutionCompleted(completed)
                        if matches!(completed.outcome, ToolExecutionOutcome::Failed { .. }) =>
                    {
                        failed = true
                    }
                    _ => {}
                }
                if failed && idle && self.observer.child_registration_rejection_consumed() {
                    return false;
                }
            }
        }
    }

    pub async fn collect_until_backend_error(&mut self) -> Vec<ChatEvent> {
        let mut collected = Vec::new();
        loop {
            let event = self.next_backend_event().await;
            if let BackendEvent::Chat(event) = event {
                let failed = matches!(&event, ChatEvent::MessageAdded(message)
                    if matches!(message.sender, MessageSender::Error));
                collected.push(event);
                if failed {
                    return collected;
                }
            }
        }
    }

    pub async fn collect_until_backend_closed(&mut self) -> Vec<ChatEvent> {
        let mut collected = Vec::new();
        while let Some(event) = self
            .events
            .as_mut()
            .expect("backend event stream")
            .recv_backend()
            .await
        {
            if let BackendEvent::Chat(event) = event {
                collected.push(event);
            }
        }
        collected
    }

    pub async fn next_backend_event(&mut self) -> BackendEvent {
        self.events
            .as_mut()
            .expect("backend event stream must be open")
            .recv_backend()
            .await
            .expect("backend closed before the awaited event")
    }
}

pub async fn send_prompt<B: Backend>(host: &mut Harness<B>, agent: &Agent, prompt: &str) {
    assert!(
        matches!(
            try_send_prompt(host, agent, prompt).await,
            SendOutcome::Accepted
        ),
        "{:?}: backend did not accept a {}-character message",
        host.backend(),
        prompt.chars().count()
    );
}

pub async fn try_send_prompt<B: Backend>(
    host: &Harness<B>,
    agent: &Agent,
    prompt: &str,
) -> SendOutcome {
    let backend = host.backend.as_ref().expect("backend must be running");
    assert!(
        backend.session_id() == agent.session_id,
        "input must address the resumed session"
    );
    backend
        .send_with_outcome(AgentInput::SendMessage(user_message(prompt)))
        .await
}

pub async fn try_deliver_message<B: Backend>(
    host: &Harness<B>,
    agent: &Agent,
    payload: SendMessagePayload,
    running: bool,
) -> SendOutcome {
    let backend = host.backend.as_ref().expect("backend must be running");
    assert!(
        backend.session_id() == agent.session_id,
        "input must address the resumed session"
    );
    if running {
        match backend.steer(payload).await {
            SteerOutcome::Accepted => SendOutcome::Accepted,
            SteerOutcome::NoActiveTurn(payload) => {
                SendOutcome::Busy(AgentInput::SendMessage(payload))
            }
            SteerOutcome::Closed => SendOutcome::Closed,
            SteerOutcome::Unsupported(_) => panic!("native goal follow-up requires steering"),
        }
    } else {
        backend
            .send_with_outcome(AgentInput::SendMessage(payload))
            .await
    }
}

pub async fn drain_events_for<B: Backend>(
    host: &mut Harness<B>,
    window: Duration,
) -> Vec<ChatEvent> {
    let deadline = tokio::time::Instant::now() + window;
    let mut events = Vec::new();
    while let Some(event) = host.next_chat(deadline).await {
        events.push(event);
    }
    events
}

pub async fn ask_expecting_delivery<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
) -> Turn {
    ask(host, agent, prompt).await
}

pub async fn cancel_background_task<B: Backend>(
    host: &mut Harness<B>,
    _agent: &Agent,
    tool_call_id: &str,
) {
    let outcome = host
        .backend
        .as_ref()
        .expect("backend must be running")
        .cancel_background_task(tool_call_id)
        .await;
    assert_eq!(
        outcome,
        server::backend::CancelBackgroundTaskOutcome::Cancelled,
        "backend did not cancel the running background command"
    );
}

pub async fn cancel_turn<B: Backend>(host: &mut Harness<B>, _agent: &Agent) -> Vec<ChatEvent> {
    assert!(
        host.backend
            .as_ref()
            .expect("backend must be running")
            .interrupt()
            .await,
        "backend refused to interrupt the active turn"
    );
    drain_events_for(host, Duration::from_secs(10)).await
}

pub async fn cancel_question<B: Backend>(host: &mut Harness<B>) -> Vec<ChatEvent> {
    assert!(
        host.backend
            .as_ref()
            .expect("backend must be running")
            .interrupt()
            .await,
        "backend refused to interrupt the pending question"
    );
    let deadline = tokio::time::Instant::now() + INTERRUPT_DEADLINE;
    let mut events = Vec::new();
    let mut cancelled = false;
    while let Some(event) = host.next_chat(deadline).await {
        cancelled |= matches!(event, ChatEvent::OperationCancelled(_));
        let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
        events.push(event);
        if cancelled && idle {
            return events;
        }
    }
    panic!("pending question cancellation did not settle");
}

pub async fn interrupt_turn<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    trigger: InterruptTrigger,
) -> Interrupted {
    let mut turn = run_until_trigger(host, agent, prompt, &trigger).await;
    if matches!(trigger, InterruptTrigger::AfterCommandRequest) {
        tokio::time::sleep(TOOL_STARTUP_GRACE).await;
    }
    let sent_at = tokio::time::Instant::now();
    assert!(
        host.backend
            .as_ref()
            .expect("backend must be running")
            .interrupt()
            .await,
        "backend refused to interrupt the active turn"
    );
    let deadline = sent_at + INTERRUPT_DEADLINE;
    let after_completed_response = matches!(trigger, InterruptTrigger::ResponseContaining(_));
    let mut saw_cancellation = false;
    let mut settled_in = None;
    while let Some(event) = host.next_chat(deadline).await {
        let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
        saw_cancellation |= matches!(event, ChatEvent::OperationCancelled(_));
        turn.events.push(event);
        if idle && (!after_completed_response || saw_cancellation) {
            settled_in = Some(sent_at.elapsed());
            break;
        }
    }
    Interrupted {
        turn,
        after_completed_response,
        settled_in,
    }
}

/// Runs `prompt` until `trigger`, then closes the session through
/// `Backend::shutdown`. The turn holds everything the backend emitted for it,
/// including what it emitted while closing.
pub async fn shutdown_turn<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    trigger: InterruptTrigger,
) -> Turn {
    let mut turn = run_until_trigger(host, agent, prompt, &trigger).await;
    turn.events.extend(host.shutdown().await);
    turn
}

async fn run_until_trigger<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    trigger: &InterruptTrigger,
) -> Turn {
    send_prompt(host, agent, prompt).await;
    let mut turn = host.turn(prompt);
    let mut streamed = 0;
    loop {
        let event = host.next_chat_unbounded().await;
        let fire = match (&event, trigger) {
            (ChatEvent::StreamDelta(delta), InterruptTrigger::AfterStreamedChars(wanted)) => {
                streamed += delta.text.chars().count();
                streamed >= *wanted
            }
            // Grok can read its bundled skill before launching the command.
            // Cancelling that read never exercises foreground process cancellation.
            (ChatEvent::ToolRequest(request), InterruptTrigger::AfterCommandRequest) => {
                matches!(request.tool_type, ToolRequestType::RunCommand { .. })
            }
            (ChatEvent::StreamEnd(end), InterruptTrigger::ResponseContaining(marker)) => {
                end.message.content.contains(marker)
            }
            (ChatEvent::TypingStatusChanged(false), _) => panic!(
                "{}: turn went idle before the interrupt trigger ({streamed} characters streamed)",
                turn.label()
            ),
            _ => false,
        };
        turn.events.push(event);
        if fire {
            break;
        }
    }
    turn
}

/// Runs `prompt` as a turn and, once its shell command is running, hands the
/// backend `steer` through `Backend::steer`. Returns everything up to the first
/// idle: a steer accepted this early has the rest of the command to be read in,
/// so its answer belongs to this turn and not to a later one.
pub async fn steer_turn<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: SendMessagePayload,
    steer: SendMessagePayload,
) -> Turn {
    let mut turn = host.turn(&prompt.message);
    assert!(
        matches!(
            try_deliver_message(host, agent, prompt, false).await,
            SendOutcome::Accepted
        ),
        "backend accepts the tagged initial input"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    let mut steer_at = None;
    let mut steered = false;
    loop {
        let stream = host
            .events
            .as_mut()
            .expect("backend event stream must be open");
        let next = match steer_at {
            Some(at) if !steered => tokio::time::timeout_at(at, stream.recv_backend()).await,
            _ => Ok(tokio::time::timeout_at(deadline, stream.recv_backend())
                .await
                .unwrap_or_else(|_| panic!("{}: timed out collecting steered turn", turn.label()))),
        };
        let Ok(event) = next else {
            let outcome = host
                .backend
                .as_ref()
                .expect("backend must be running")
                .steer(steer.clone())
                .await;
            assert!(
                matches!(outcome, SteerOutcome::Accepted),
                "{}: backend did not take a message into its running turn",
                turn.label()
            );
            steered = true;
            continue;
        };
        let event = event.unwrap_or_else(|| panic!("{}: backend closed mid-turn", turn.label()));
        eprintln!("{} steering progress event received", turn.label());
        match event {
            BackendEvent::Chat(event) => {
                if steer_at.is_none()
                    && matches!(
                        &event,
                        ChatEvent::ToolRequest(request)
                            if matches!(request.tool_type, ToolRequestType::RunCommand { .. })
                    )
                {
                    steer_at = Some(tokio::time::Instant::now() + TOOL_STARTUP_GRACE);
                }
                let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
                turn.events.push(event);
                if idle {
                    assert!(
                        steered,
                        "{}: turn went idle before a shell command was running to steer into",
                        turn.label()
                    );
                    return turn;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => {
                if usage
                    .current_context_usage
                    .as_ref()
                    .and_then(|value| value.known())
                    .is_some()
                {
                    turn.context_usage_event_positions.push(turn.events.len());
                }
                turn.model_requests.push(usage);
            }
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume boundary in live events")
            }
        }
    }
}

/// Offers `message` to a backend with no turn running. It must come straight
/// back: a backend that swallowed it, or showed it, has lost or invented input.
pub async fn steer_expecting_no_active_turn<B: Backend>(host: &mut Harness<B>, message: &str) {
    let outcome = host
        .backend
        .as_ref()
        .expect("backend must be running")
        .steer(user_message(message))
        .await;
    match outcome {
        SteerOutcome::NoActiveTurn(returned) => assert_eq!(
            returned.message,
            message,
            "{:?}: an idle steer must hand its payload back untouched",
            host.backend()
        ),
        outcome => panic!(
            "{:?}: steered with no turn running, expected NoActiveTurn, got {outcome:?}",
            host.backend()
        ),
    }
}

pub async fn ask_question<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
) -> Question {
    send_prompt(host, agent, prompt).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    let mut events = Vec::new();
    let (request, question) = loop {
        let event = host
            .next_chat(deadline)
            .await
            .expect("backend did not ask a question");
        let asked = match &event {
            ChatEvent::ToolRequest(request) => match &request.tool_type {
                protocol::ToolRequestType::AskUserQuestion { questions, .. } => questions
                    .first()
                    .map(|question| (request.clone(), question.clone())),
                _ => None,
            },
            _ => None,
        };
        events.push(event);
        if let Some(asked) = asked {
            break asked;
        }
    };
    events.extend(drain_events_for(host, Duration::from_secs(10)).await);
    Question {
        backend: host.backend(),
        prompt: prompt.to_owned(),
        request,
        question,
        events,
    }
}

pub async fn wait_for_unanswered_question_idle<B: Backend>(
    host: &mut Harness<B>,
    question: &mut Question,
) {
    assert!(
        matches!(
            question.request.tool_type,
            protocol::ToolRequestType::AskUserQuestion {
                mode: protocol::UserQuestionMode::NonBlocking,
                ..
            }
        ),
        "async request must explicitly preserve nonblocking semantics"
    );
    let request_index = question
        .events
        .iter()
        .position(|event| {
            matches!(event,
                ChatEvent::ToolRequest(request) if request.tool_call_id == question.tool_call_id()
            )
        })
        .expect("question request event");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    while !question.events[request_index + 1..]
        .iter()
        .any(|event| matches!(event, ChatEvent::TypingStatusChanged(false)))
    {
        let event = host
            .next_chat(deadline)
            .await
            .expect("unanswered nonblocking question prevented terminal typing(false)");
        question.events.push(event);
    }
    let active = question
        .events
        .iter()
        .filter_map(|event| match event {
            ChatEvent::TypingStatusChanged(active) => Some(*active),
            _ => None,
        })
        .next_back()
        .expect("backend turn activity signal");
    assert!(!active, "unanswered question turn must be inactive");
    assert!(
        question
            .events
            .iter()
            .any(|event| matches!(event, ChatEvent::TypingStatusChanged(true))),
        "question turn must have started before becoming idle"
    );
    assert_eq!(
        question.completions().count(),
        0,
        "idle must retain the unanswered question as pending"
    );
}

pub async fn send_question_response<B: Backend>(
    host: &Harness<B>,
    tool_call_id: &str,
    answer: &str,
) {
    let payload = SendMessagePayload {
        message: answer.to_owned(),
        images: None,
        origin: None,
        tool_response: Some(SendMessageToolResponse::AskUserQuestion {
            tool_call_id: tool_call_id.to_owned(),
            answer: answer.to_owned(),

            structured_answers: None,
        }),
    };
    assert!(
        matches!(
            host.backend
                .as_ref()
                .expect("backend must be running")
                .send_with_outcome(AgentInput::SendMessage(payload))
                .await,
            SendOutcome::Accepted
        ),
        "backend refused the question's answer"
    );
}

pub async fn send_structured_question_response<B: Backend>(
    host: &Harness<B>,
    tool_call_id: &str,
    answers: Vec<protocol::UserQuestionAnswer>,
) {
    let payload = SendMessagePayload {
        message: "structured question answer".to_owned(),
        images: None,
        origin: None,
        tool_response: Some(SendMessageToolResponse::AskUserQuestion {
            tool_call_id: tool_call_id.to_owned(),
            answer: "structured question answer".to_owned(),
            structured_answers: Some(answers),
        }),
    };
    assert!(
        matches!(
            host.backend
                .as_ref()
                .expect("backend must be running")
                .send_with_outcome(AgentInput::SendMessage(payload))
                .await,
            SendOutcome::Accepted
        ),
        "backend refused the native structured question answer"
    );
}

pub async fn answer_question<B: Backend>(
    host: &mut Harness<B>,
    _agent: &Agent,
    question: &Question,
    answer: &str,
) -> Turn {
    send_question_response(host, question.tool_call_id(), answer).await;
    let mut turn = host.turn(&format!("answer {answer:?}"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        let event = host
            .next_chat(deadline)
            .await
            .expect("answer turn timed out");
        let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
        turn.events.push(event);
        if idle {
            return turn;
        }
    }
}

pub async fn install_skill<B: Backend>(
    host: &mut Harness<B>,
    name: &str,
    description: &str,
    body: &str,
) {
    let directory = host.workspace.path().join("conformance-skills").join(name);
    std::fs::create_dir_all(&directory).expect("create conformance skill directory");
    let path = directory.join("SKILL.md");
    std::fs::write(&path, body).expect("write conformance skill body");
    host.config
        .resolved_spawn_config
        .skills
        .push(server::backend::ResolvedSkill {
            id: protocol::SkillId(name.to_owned()),
            name: name.to_owned(),
            title: None,
            description: Some(description.to_owned()),
            source_dir: directory,
            skill_md_path: path,
        });
    host.config.resolved_spawn_config.skill_selection =
        server::backend::SkillSelection::AllInstalled;
    host.config.resolved_spawn_config.skill_delivery = B::skill_delivery();
}

#[derive(Default)]
pub struct Observer {
    capacity: std::sync::Mutex<Vec<(BackendKind, protocol::BackendCapacityState)>>,
    pub command_receipt_gate:
        std::sync::OnceLock<(String, std::sync::Arc<server::SpawnOperationTestGateInner>)>,
    pub children: std::sync::Arc<std::sync::Mutex<Vec<ChildObservation>>>,
    child_closers: std::sync::Arc<
        std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    >,
    parent_agent_id: Option<protocol::AgentId>,
    reject_next_registration: std::sync::Arc<std::sync::atomic::AtomicBool>,
    changed: std::sync::Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub struct ChildObservation {
    pub id: protocol::AgentId,
    pub parent_agent_id: Option<protocol::AgentId>,
    pub tool_use_id: String,
    pub name: String,
    pub description: String,
    pub agent_type: String,
    pub session_id_hint: Option<SessionId>,
    pub events: Vec<ChatEvent>,
    pub model_requests: Vec<ModelRequestTokenUsage>,
    pub total_usage: Vec<u64>,
}

impl Observer {
    pub fn reject_next_child_registration(&self) {
        self.reject_next_registration
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn child_registration_rejection_consumed(&self) -> bool {
        !self
            .reject_next_registration
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn child_after_tool_completion(
        &self,
        owner: &protocol::AgentId,
        card: &str,
    ) -> ChildObservation {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let children = self.children.lock().expect("native child observations");
                let child = children
                    .iter()
                    .find(|child| child.id == *owner)
                    .expect("the child must retain its relay");
                if child.events.iter().any(|event| {
                    matches!(event,
                    ChatEvent::ToolExecutionCompleted(end) if end.tool_call_id == card)
                }) {
                    return child.clone();
                }
            }
            changed.await;
        }
    }

    pub async fn completed_child_command(
        &self,
        session: &SessionId,
        first_observation: usize,
        command_fragment: &str,
    ) -> Vec<ChildObservation> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let children = self
                .children
                .lock()
                .expect("native child observations")
                .clone();
            let completed = children.iter().skip(first_observation).any(|child| {
                child.session_id_hint.as_ref() == Some(session)
                    && child.events.iter().any(|event| match event {
                        ChatEvent::ToolRequest(request) => {
                            matches!(&request.tool_type, ToolRequestType::RunCommand { command, .. }
                                if command.contains(command_fragment))
                                && child.events.iter().any(|event| matches!(event,
                                    ChatEvent::ToolExecutionCompleted(completed)
                                        if completed.tool_call_id == request.tool_call_id
                                            && matches!(completed.outcome, ToolExecutionOutcome::Succeeded { .. })))
                        }
                        _ => false,
                    })
                    && child.events.iter().rev().find_map(|event| match event {
                        ChatEvent::TypingStatusChanged(typing) => Some(!typing),
                        _ => None,
                    }) == Some(true)
            });
            if completed {
                return children;
            }
            changed.await;
        }
    }

    /// Waits for the newest of exactly `relays` native children to finish a
    /// run, observed after `resumed_from` of its events, that executed
    /// `command_fragment`. Any further registration fails immediately.
    pub async fn resumed_child(
        &self,
        relays: usize,
        resumed_from: usize,
        command_fragment: &str,
    ) -> ChildObservation {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let children = self
                .children
                .lock()
                .expect("native child observations")
                .clone();
            assert!(
                children.len() <= relays,
                "resuming a native child registered {} relays, expected {relays}",
                children.len()
            );
            if children.len() == relays {
                let child = &children[relays - 1];
                let resumed = &child.events[resumed_from.min(child.events.len())..];
                let ran = resumed.iter().any(|event| {
                    matches!(event, ChatEvent::ToolRequest(request)
                        if matches!(&request.tool_type, ToolRequestType::RunCommand { command, .. }
                            if command.contains(command_fragment)))
                });
                let idle = resumed.iter().rev().find_map(|event| match event {
                    ChatEvent::TypingStatusChanged(typing) => Some(!typing),
                    _ => None,
                }) == Some(true);
                if ran && idle {
                    return child.clone();
                }
            }
            changed.await;
        }
    }

    pub async fn completed_children(&self, count: usize) -> Vec<ChildObservation> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let children = self
                .children
                .lock()
                .expect("native child observations")
                .clone();
            if children.len() >= count
                && children.iter().all(|child| {
                    child.events.iter().rev().find_map(|event| match event {
                        ChatEvent::TypingStatusChanged(typing) => Some(!typing),
                        _ => None,
                    }) == Some(true)
                })
            {
                assert_eq!(
                    children.len(),
                    count,
                    "the scenario must create exactly its requested native children"
                );
                return children;
            }
            changed.await;
        }
    }

    pub async fn close_child_subscriptions(&self) {
        let closers = std::mem::take(
            &mut *self
                .child_closers
                .lock()
                .expect("child subscription controls"),
        );
        for close in closers {
            let (finished, completion) = tokio::sync::oneshot::channel();
            close
                .send(finished)
                .unwrap_or_else(|_| panic!("child subscription ended before explicit close"));
            completion.await.expect("child subscription teardown");
        }
    }
}

impl server::backend::SubAgentEmitter for Observer {
    fn command_receipt_gate(
        &self,
        card: &str,
    ) -> Option<std::sync::Arc<server::SpawnOperationTestGateInner>> {
        let (held, gate) = self.command_receipt_gate.get()?;
        (held == card).then(|| gate.clone())
    }

    fn on_backend_capacity(&self, kind: BackendKind, state: protocol::BackendCapacityState) {
        self.capacity
            .lock()
            .expect("capacity observations")
            .push((kind, state));
    }

    fn on_subagent_spawned(
        &self,
        tool_use_id: String,
        name: String,
        description: String,
        agent_type: String,
        session_id_hint: Option<SessionId>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<server::backend::SubAgentHandle, String>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            if self
                .reject_next_registration
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                eprintln!("REAL NATIVE RELAY host registration rejected=true");
                return Err(
                    "native child host registration rejected by conformance consumer".to_owned(),
                );
            }
            if let Some(parent) = &self.parent_agent_id {
                loop {
                    let changed = self.changed.notified();
                    let published=self.children.lock().expect("native parent observations").iter()
                        .find(|child| &child.id==parent).is_some_and(|child| child.events.iter()
                            .any(|event|matches!(event,ChatEvent::ToolRequest(request) if request.tool_call_id==tool_use_id)));
                    if published {
                        break;
                    }
                    changed.await;
                }
            }
            let id = protocol::AgentId(uuid::Uuid::new_v4().to_string());
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (model_usage_tx, mut model_usage_rx) = tokio::sync::mpsc::unbounded_channel();
            let (total_usage_tx, mut total_usage_rx) = tokio::sync::mpsc::unbounded_channel();
            let (name_update_tx, mut name_update_rx) = tokio::sync::mpsc::unbounded_channel();
            let index = {
                let mut children = self.children.lock().expect("child observations");
                let index = children.len();
                children.push(ChildObservation {
                    id: id.clone(),
                    parent_agent_id: self.parent_agent_id.clone(),
                    tool_use_id,
                    name,
                    description,
                    agent_type,
                    session_id_hint,
                    events: Vec::new(),
                    model_requests: Vec::new(),
                    total_usage: Vec::new(),
                });
                index
            };
            let (close, mut closing) =
                tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
            self.child_closers
                .lock()
                .expect("child subscription controls")
                .push(close);
            let children = self.children.clone();
            let changed = self.changed.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        Ok(closed) = &mut closing => {
                            drop(event_rx); drop(model_usage_rx); drop(total_usage_rx); drop(name_update_rx);
                            let _ = closed.send(()); return;
                        }
                        Some(event) = event_rx.recv() => children.lock().expect("child observations")[index].events.push(event),
                        Some(usage) = model_usage_rx.recv() => children.lock().expect("child observations")[index].model_requests.push(usage),
                        Some(usage) = total_usage_rx.recv() => children.lock().expect("child observations")[index].total_usage.push(usage),
                        Some(name) = name_update_rx.recv() => children.lock().expect("child observations")[index].name = name,
                        else => break,
                    }
                    changed.notify_waiters();
                }
            });
            Ok(server::backend::SubAgentHandle {
                event_tx,
                model_usage_tx,
                total_usage_tx,
                agent_id: id.clone(),
                name_update_tx: Some(name_update_tx),
                subagent_emitter: Some(std::sync::Arc::new(Self {
                    capacity: Default::default(),
                    command_receipt_gate: self.command_receipt_gate.clone(),
                    children: self.children.clone(),
                    child_closers: self.child_closers.clone(),
                    parent_agent_id: Some(id),
                    reject_next_registration: self.reject_next_registration.clone(),
                    changed: self.changed.clone(),
                })),
            })
        })
    }
}

pub struct CapacityObservation {
    pub backend_kind: BackendKind,
    pub state: protocol::BackendCapacityState,
    pub refreshable: bool,
}

impl<B: Backend> Harness<B> {
    pub async fn await_known_capacity(&self) -> CapacityObservation {
        if self.backend.is_none() {
            return self.refresh_capacity_and_await_report().await;
        }
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some((kind, state)) = self
                    .observer
                    .capacity
                    .lock()
                    .expect("capacity observations")
                    .iter()
                    .rev()
                    .find(|(_, state)| {
                        matches!(state, protocol::BackendCapacityState::Known { .. })
                    })
                    .cloned()
                {
                    return CapacityObservation {
                        backend_kind: kind,
                        state,
                        refreshable: B::capabilities()
                            .contains(BackendCapability::OutOfBandCapacity),
                    };
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("backend did not publish Known capacity")
    }

    pub async fn refresh_capacity_and_await_report(&self) -> CapacityObservation {
        let state = B::read_capacity_out_of_band(&server::backend::BackendProbeContext {
            manual_capacity_refresh: true,
            workspace_roots: self.workspace_roots(),
            ..Default::default()
        })
        .await;
        assert!(
            matches!(state, protocol::BackendCapacityState::Known { .. }),
            "capacity read did not return Known: {state:?}"
        );
        CapacityObservation {
            backend_kind: self.backend(),
            state,
            refreshable: B::capabilities().contains(BackendCapability::OutOfBandCapacity),
        }
    }
}

pub fn duplicate_tool_completion_count(turn: &Turn) -> usize {
    let mut ids = std::collections::HashSet::new();
    turn.tool_completions()
        .filter(|completion| !ids.insert(&completion.tool_call_id))
        .count()
}

pub async fn collect_native_subagent_turn<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    final_markers: &[&str],
) -> Turn {
    let mut turn = collect_turn(host, agent, prompt).await;
    let spawned = turn
        .tool_requests()
        .filter(|request| {
            matches!(
                request.tool_type,
                protocol::ToolRequestType::AgentSpawn { .. }
            )
        })
        .map(|request| request.tool_call_id.clone())
        .collect::<Vec<_>>();
    if spawned.is_empty() || native_subagent_lifecycle_complete(&turn, &spawned, final_markers) {
        return turn;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while let Some(event) = host.next_chat(deadline).await {
        let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
        turn.events.push(event);
        if idle && native_subagent_lifecycle_complete(&turn, &spawned, final_markers) {
            break;
        }
    }
    turn
}

fn native_subagent_lifecycle_complete(
    turn: &Turn,
    spawned: &[String],
    final_markers: &[&str],
) -> bool {
    spawned.iter().all(|tool_call_id| {
        turn.tool_completions()
            .any(|completion| &completion.tool_call_id == tool_call_id)
    }) && turn.assistant_messages().last().is_some_and(|message| {
        final_markers
            .iter()
            .all(|marker| message.content.contains(marker))
    })
}

pub async fn stored_session<B: Backend>(host: &mut Harness<B>) -> server::backend::BackendSession {
    let id = host
        .last_session_id
        .as_ref()
        .expect("a session was spawned");
    let sessions = B::list_sessions(&server::backend::BackendProbeContext {
        workspace_roots: host.workspace_roots(),
        ..Default::default()
    })
    .await
    .expect("list real backend sessions");
    let mut matches = sessions
        .into_iter()
        .filter(|session| &session.id == id)
        .collect::<Vec<_>>();
    assert_eq!(
        matches.len(),
        1,
        "provider session catalog must list the spawned session exactly once"
    );
    let session = matches.remove(0);
    assert_eq!(session.backend_kind, host.backend());
    session
}

pub async fn resume_agent<B: Backend>(host: &mut Harness<B>, id: &SessionId) -> Agent {
    resume_agent_at_roots(host, host.workspace_roots(), id).await
}

pub async fn resume_agent_at_roots<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
    id: &SessionId,
) -> Agent {
    assert!(
        host.backend.is_none(),
        "close the previous session before resuming"
    );
    let (backend, mut events) = B::resume(roots, host.config.clone(), id.clone())
        .await
        .expect("resume through Backend trait");
    assert!(
        &backend.session_id() == id,
        "resume silently changed the provider session identity"
    );
    let mut replayed_history = Vec::new();
    let mut replayed_model_requests = Vec::new();
    loop {
        let event = events
            .recv_backend()
            .await
            .expect("backend disconnected before its resume boundary");
        match event {
            BackendEvent::ResumeReplayComplete(result) => {
                assert!(result.is_ok(), "backend reported resume replay failure");
                break;
            }
            BackendEvent::Chat(event) => {
                assert!(
                    !matches!(
                        event,
                        ChatEvent::TypingStatusChanged(true)
                            | ChatEvent::StreamStart(_)
                            | ChatEvent::StreamDelta(_)
                            | ChatEvent::StreamReasoningDelta(_)
                            | ChatEvent::StreamEnd(_)
                    ),
                    "live turn events must follow the ordered resume boundary"
                );
                replayed_history.push(event);
            }
            BackendEvent::ModelRequestTokenUsage(usage) => replayed_model_requests.push(usage),
            BackendEvent::Compaction(_) => {}
        }
    }
    host.backend = Some(backend);
    host.events = Some(events);
    host.last_session_id = Some(id.clone());
    Agent {
        session_id: id.clone(),
        replayed_history,
        replayed_model_requests,
    }
}

pub async fn run_workflow<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
) -> Workflow {
    let turn = ask(host, agent, prompt).await;
    let mut events = turn.events().to_vec();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while let Some(event) = host.next_chat(deadline).await {
        let terminal = matches!(&event, ChatEvent::ToolProgress(progress)
            if matches!(&progress.update, protocol::ToolProgressUpdate::Workflow(state)
                if state.status != protocol::WorkflowRunStatus::Running));
        events.push(event);
        if terminal {
            break;
        }
    }
    Workflow {
        backend: host.backend(),
        prompt: prompt.to_owned(),
        turn,
        events,
    }
}

pub struct Workflow {
    backend: BackendKind,
    prompt: String,
    turn: Turn,
    /// The launching turn's events followed by everything drained after it, in
    /// arrival order. Ordering across that boundary is the point: the tool call
    /// completes in the turn and the run reports for as long as it takes.
    events: Vec<ChatEvent>,
}

impl Workflow {
    pub fn label(&self) -> String {
        let prompt: String = self.prompt.chars().take(48).collect();
        format!("{:?} workflow {prompt:?}", self.backend)
    }

    /// The turn that launched the run, for the universal contract.
    pub fn turn(&self) -> &Turn {
        &self.turn
    }

    pub fn events(&self) -> &[ChatEvent] {
        &self.events
    }

    pub fn snapshots(&self) -> impl Iterator<Item = &protocol::WorkflowRunState> {
        self.events.iter().filter_map(|event| match event {
            ChatEvent::ToolProgress(progress) => match &progress.update {
                protocol::ToolProgressUpdate::Workflow(state) => Some(state),
                _ => None,
            },
            _ => None,
        })
    }

    /// Index into [`Workflow::events`] of the first terminal snapshot, and of the
    /// completion of the tool call that launched the run. Both are positions
    /// rather than values because the assertion that matters is their order.
    pub fn terminal_snapshot_position(&self) -> Option<usize> {
        self.events.iter().position(|event| {
            matches!(event, ChatEvent::ToolProgress(progress)
                if matches!(&progress.update, protocol::ToolProgressUpdate::Workflow(state)
                    if state.status != protocol::WorkflowRunStatus::Running))
        })
    }

    pub fn launching_completion_position(&self) -> Option<usize> {
        let tool_call_id = self.tool_call_id()?;
        self.events.iter().position(|event| {
            matches!(event, ChatEvent::ToolExecutionCompleted(completion)
                if completion.tool_call_id == tool_call_id)
        })
    }

    /// The id every workflow snapshot is addressed to, which is also the tool
    /// call that launched the run.
    pub fn tool_call_id(&self) -> Option<&str> {
        self.events.iter().find_map(|event| match event {
            ChatEvent::ToolProgress(progress)
                if matches!(progress.update, protocol::ToolProgressUpdate::Workflow(_)) =>
            {
                Some(progress.tool_call_id.as_str())
            }
            _ => None,
        })
    }
}

pub async fn close_agent<B: Backend>(host: &mut Harness<B>, agent: &Agent) -> Vec<ChatEvent> {
    assert_eq!(
        &host.backend.as_ref().expect("running backend").session_id(),
        &agent.session_id
    );
    host.shutdown().await
}

pub async fn control_native_goal<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    control: protocol::GoalControl,
) {
    let backend = host.backend.as_ref().expect("running backend");
    assert_eq!(backend.session_id(), agent.session_id);
    assert!(
        matches!(
            backend
                .send_with_outcome(AgentInput::GoalControl(control))
                .await,
            SendOutcome::Accepted
        ),
        "backend refused goal control"
    );
}

pub async fn wait_native_goal<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    expected: Option<protocol::GoalStatus>,
) -> Vec<ChatEvent> {
    assert_eq!(
        host.backend.as_ref().expect("running backend").session_id(),
        agent.session_id
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let mut events = Vec::new();
    let mut reached = false;
    loop {
        let event = host
            .next_chat(deadline)
            .await
            .unwrap_or_else(|| panic!("native goal did not reach {expected:?}"));
        reached |= matches!(&event, ChatEvent::GoalChanged(goal) if goal.as_ref().map(|goal| goal.status) == expected);
        events.push(event);
        // Goal status can change inside a provider turn. The server queues
        // follow-up input there; a direct trait caller waits for actual idle.
        if reached
            && (expected != Some(protocol::GoalStatus::Complete)
                || matches!(events.last(), Some(ChatEvent::TypingStatusChanged(false))))
        {
            return events;
        }
    }
}

pub fn isolated_codex_settings_process() -> bool {
    if std::env::var_os("TYDE_CODEX_SETTINGS_ISOLATED").is_some() {
        return true;
    }
    let home = tempfile::tempdir().expect("isolated Codex home");
    std::fs::set_permissions(
        home.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("restrict isolated home");
    let source = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").expect("home")).join(".codex")
        });
    for name in ["config.toml", "auth.json", "models_cache.json"] {
        let file = source.join(name);
        if file.is_file() {
            std::fs::copy(file, home.path().join(name)).expect("copy isolated Codex state");
        }
    }
    let config = home.path().join("config.toml");
    let mut content = std::fs::read_to_string(&config).unwrap_or_default();
    content.push_str("\n# TYDE_CONFIG_PRESERVATION_SENTINEL\n");
    std::fs::write(&config, content).expect("seed isolated config");
    let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "real_codex_global_settings",
            "--ignored",
            "--nocapture",
        ])
        .env("CODEX_HOME", home.path())
        .env("TYDE_CODEX_SETTINGS_ISOLATED", "1")
        .status()
        .expect("run isolated settings scenario");
    assert!(status.success(), "isolated Codex settings scenario failed");
    false
}

pub async fn await_native_settings<B: Backend>(
    host: &mut Harness<B>,
) -> protocol::BackendNativeSettingsSnapshot {
    let snapshot = B::native_settings_snapshot(&server::backend::BackendProbeContext {
        workspace_roots: host.workspace_roots(),
        ..Default::default()
    })
    .await
    .expect("backend native settings snapshot");
    assert_eq!(snapshot.backend_kind, host.backend());
    snapshot
}

pub async fn save_native_settings<B: Backend>(
    host: &mut Harness<B>,
    document: serde_json::Value,
) -> (Result<(), String>, protocol::BackendNativeSettingsSnapshot) {
    let outcome = B::write_native_settings(
        document,
        &server::backend::BackendProbeContext {
            workspace_roots: host.workspace_roots(),
            ..Default::default()
        },
    )
    .await;
    let saved = await_native_settings(host).await;
    (outcome.result, saved)
}

pub async fn await_session_schema<B: Backend>(
    host: &mut Harness<B>,
) -> protocol::SessionSettingsSchema {
    B::discover(&server::backend::BackendProbeContext {
        workspace_roots: host.workspace_roots(),
        ..Default::default()
    })
    .await
    .expect("discover real session settings schema")
    .schema
}

pub async fn assert_discovery_waits_for_live_reply<B: Backend>(host: &Harness<B>) {
    let normal = B::discover(&server::backend::BackendProbeContext {
        workspace_roots: host.workspace_roots(),
        ..Default::default()
    })
    .await
    .unwrap_or_else(|_| panic!("real native discovery positive control failed"));
    let program = host.workspace().join("discovery_proxy.py");
    let proof = host.workspace().join("discovery-delay-proof.json");
    std::fs::write(&program, include_str!("discovery_proxy.py"))
        .expect("write transparent real CLI discovery proxy");
    std::fs::write(
        program.with_extension("json"),
        serde_json::json!({
            "program": super::spawn_tool_backend_name(host.backend()),
            "proof": proof,
            "delay_seconds": 35,
        })
        .to_string(),
    )
    .expect("write real discovery delay configuration");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))
            .expect("make real discovery proxy executable");
    }
    let started = std::time::Instant::now();
    let delayed = B::discover(&server::backend::BackendProbeContext {
        program: Some(program.to_string_lossy().into_owned()),
        workspace_roots: host.workspace_roots(),
        ..Default::default()
    })
    .await
    .unwrap_or_else(|_| panic!("real native discovery must await the delayed provider reply"));
    let evidence: serde_json::Value = serde_json::from_slice(
        &std::fs::read(proof).expect("real discovery must pass through the reply delay"),
    )
    .expect("read content-free live discovery timing proof");
    assert!(
        started.elapsed() >= Duration::from_secs(35)
            && evidence["held_seconds"]
                .as_f64()
                .is_some_and(|seconds| seconds >= 35.0)
            && evidence["native_result_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
        "a successful real native RPC reply must remain pending beyond the former 30-second deadline"
    );
    assert!(
        delayed.schema == normal.schema,
        "delayed real discovery must preserve the provider's catalog"
    );
}

pub async fn spawn_agent_with_settings<B: Backend>(
    host: &mut Harness<B>,
    prompt: &str,
    settings: Option<SessionSettingsValues>,
) -> Agent {
    host.config.session_settings = settings;
    spawn_agent(host, prompt).await
}

pub async fn read_session_settings<B: Backend>(host: &Harness<B>) -> SessionSettingsValues {
    host.backend
        .as_ref()
        .expect("live backend")
        .read_session_settings()
        .await
        .expect("read backend session settings")
}

pub async fn set_session_setting<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    key: &str,
    value: &str,
) -> SessionSettingsValues {
    set_session_setting_value(
        host,
        agent,
        key,
        protocol::SessionSettingValue::String(value.to_owned()),
    )
    .await
}

pub async fn set_workspace_roots<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
) -> Result<(), server::backend::WorkspaceRelocationError> {
    let backend = host.backend.as_mut().expect("live backend");
    let session_id = backend.session_id();
    let result = backend.set_workspace_roots(roots).await;
    assert!(
        backend.session_id() == session_id,
        "workspace change replaced the conversation"
    );
    result
}

pub async fn ask_until_marker_and_idle<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    marker: &str,
) -> Turn {
    send_prompt(host, agent, prompt).await;
    let mut turn = host.turn(prompt);
    let mut answered = false;
    loop {
        match host
            .events
            .as_mut()
            .expect("live backend stream")
            .recv_backend()
            .await
            .expect("backend stayed open awaiting the requested response")
        {
            BackendEvent::Chat(event) => {
                answered |= matches!(&event, ChatEvent::StreamEnd(end) if end.message.content.contains(marker));
                match &event {
                    ChatEvent::StreamEnd(end) => eprintln!(
                        "WORKSPACE FOLLOW-UP response bytes={} requested_marker={} tools={}",
                        end.message.content.len(),
                        end.message.content.contains(marker),
                        end.message.tool_calls.len()
                    ),
                    ChatEvent::TypingStatusChanged(typing) => {
                        eprintln!("WORKSPACE FOLLOW-UP typing={typing} answered={answered}")
                    }
                    ChatEvent::MessageAdded(message)
                        if matches!(message.sender, protocol::MessageSender::Error) =>
                    {
                        eprintln!("WORKSPACE FOLLOW-UP native error before requested response")
                    }
                    _ => {}
                }
                let done = answered && matches!(event, ChatEvent::TypingStatusChanged(false));
                turn.events.push(event);
                if done {
                    return turn;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => turn.model_requests.push(usage),
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume during a live follow-up")
            }
        }
    }
}

/// Where a hand-polled operation is dropped once it has returned `Pending`
/// `boundary` times. Conformance runs on a current-thread runtime, so no
/// backend task runs between that poll and the drop unless the test yields.
#[derive(Clone, Copy, Debug)]
pub enum CancelPoint {
    /// Drop before any task woken by the operation runs.
    BeforeOwnerRuns,
    /// Let the runtime run until the operation is woken, then drop it
    /// without observing what it was woken for.
    AfterWake,
}

struct WakeFlag {
    woken: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl std::task::Wake for WakeFlag {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }
}

/// Drives `operation` to completion, or drops it at its `boundary`th
/// suspension. Returns its output when it finished first.
pub async fn cancel_at_boundary<F: std::future::Future>(
    operation: F,
    boundary: usize,
    point: CancelPoint,
) -> Option<F::Output> {
    let flag = std::sync::Arc::new(WakeFlag {
        woken: std::sync::atomic::AtomicBool::new(false),
        notify: tokio::sync::Notify::new(),
    });
    let waker = std::task::Waker::from(flag.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let mut operation = std::pin::pin!(operation);
    let mut suspensions = 0;
    loop {
        flag.woken.store(false, std::sync::atomic::Ordering::SeqCst);
        if let std::task::Poll::Ready(output) = operation.as_mut().poll(&mut context) {
            return Some(output);
        }
        if suspensions == boundary && matches!(point, CancelPoint::BeforeOwnerRuns) {
            return None;
        }
        while !flag.woken.load(std::sync::atomic::Ordering::SeqCst) {
            flag.notify.notified().await;
        }
        if suspensions == boundary {
            return None;
        }
        suspensions += 1;
    }
}

pub async fn cancel_send_at<B: Backend>(
    host: &Harness<B>,
    agent: &Agent,
    prompt: &str,
    boundary: usize,
    point: CancelPoint,
) -> Option<SendOutcome> {
    let backend = host.backend.as_ref().expect("backend must be running");
    assert!(
        backend.session_id() == agent.session_id,
        "input addressed the wrong session"
    );
    cancel_at_boundary(
        backend.send_with_outcome(AgentInput::SendMessage(user_message(prompt))),
        boundary,
        point,
    )
    .await
}

pub async fn cancel_relocation_at<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
    boundary: usize,
    point: CancelPoint,
) -> Option<Result<(), server::backend::WorkspaceRelocationError>> {
    let backend = host.backend.as_mut().expect("live backend");
    let session_id = backend.session_id();
    let outcome = cancel_at_boundary(backend.set_workspace_roots(roots), boundary, point).await;
    assert!(
        backend.session_id() == session_id,
        "workspace change replaced the conversation"
    );
    outcome
}

pub fn assert_no_error_after_cancellation(turn: &Turn) {
    assert!(
        !turn.events.iter().any(|event| matches!(
            event,
            ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::Error)
        )),
        "{}: the session reported an error after a cancelled operation",
        turn.label()
    );
}

pub async fn cancel_compaction_at<B: Backend>(
    host: &Harness<B>,
    boundary: usize,
    point: CancelPoint,
) -> Option<server::backend::compaction::BackendCompactionStart> {
    let request = server::backend::compaction::BackendCompactionRequest {
        operation_id: protocol::CompactionOperationId(uuid::Uuid::new_v4().to_string()),
        trigger: protocol::CompactionTrigger::UserRequested,
        focus: None,
        transcript_authoritative: true,
    };
    let backend = host.backend.as_ref().expect("live backend");
    cancel_at_boundary(backend.begin_compaction(request), boundary, point).await
}

/// Waits out the work that refused a probe: a turn ends when it goes idle
/// with an assistant response, and a compaction whose caller was dropped
/// ends when the backend reports it.
async fn await_cancelled_work_end<B: Backend>(host: &mut Harness<B>) {
    use server::backend::compaction::BackendCompactionEvent;
    let mut running = host.turn("cancelled input");
    let mut compaction_seen = false;
    loop {
        match host
            .events
            .as_mut()
            .expect("live backend stream")
            .recv_backend()
            .await
            .expect("backend stayed open awaiting the cancelled work")
        {
            BackendEvent::Chat(event) => {
                let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
                running.events.push(event);
                if idle {
                    assert!(
                        compaction_seen
                            || running
                                .events
                                .iter()
                                .any(|event| matches!(event, ChatEvent::StreamEnd(_))),
                        "{}: backend went idle without an assistant response",
                        running.label()
                    );
                    break;
                }
            }
            BackendEvent::Compaction(BackendCompactionEvent::Observed(_)) => {
                eprintln!("ADMISSION PROBE cancelled compaction observed");
                break;
            }
            BackendEvent::Compaction(_) => compaction_seen = true,
            BackendEvent::ModelRequestTokenUsage(usage) => running.model_requests.push(usage),
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume while awaiting cancelled work")
            }
        }
    }
    assert_no_error_after_cancellation(&running);
}

/// Proves the session still admits a user turn: a busy refusal must be
/// followed by the running turn going idle, and the admitted turn must
/// answer with `marker` and go idle.
pub async fn probe_admission<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    marker: &str,
) -> Turn {
    let prompt = format!("Reply with exactly {marker} and nothing else. Do not use tools.");
    loop {
        let outcome = try_send_prompt(host, agent, &prompt).await;
        eprintln!(
            "ADMISSION PROBE send outcome={}",
            match &outcome {
                SendOutcome::Accepted => "accepted",
                SendOutcome::Busy(_) => "busy",
                SendOutcome::Closed => "closed",
            }
        );
        match outcome {
            SendOutcome::Accepted => break,
            SendOutcome::Busy(_) => {
                eprintln!("ADMISSION PROBE busy; awaiting the running work's end");
                await_cancelled_work_end(host).await;
            }
            SendOutcome::Closed => panic!("backend closed after a cancelled operation"),
        }
    }
    let mut turn = host.turn(&prompt);
    let mut answered = false;
    loop {
        match host
            .events
            .as_mut()
            .expect("live backend stream")
            .recv_backend()
            .await
            .expect("backend stayed open awaiting the admission probe")
        {
            BackendEvent::Chat(event) => {
                answered |= matches!(&event, ChatEvent::StreamEnd(end) if end.message.content.contains(marker));
                match &event {
                    ChatEvent::StreamEnd(end) => eprintln!(
                        "ADMISSION PROBE response bytes={} marker={} tools={}",
                        end.message.content.len(),
                        end.message.content.contains(marker),
                        end.message.tool_calls.len()
                    ),
                    ChatEvent::TypingStatusChanged(typing) => {
                        eprintln!("ADMISSION PROBE typing={typing} answered={answered}")
                    }
                    ChatEvent::MessageAdded(message) => {
                        eprintln!("ADMISSION PROBE message sender={:?}", message.sender);
                        assert!(
                            !matches!(message.sender, MessageSender::Error),
                            "{}: the session reported an error after a cancelled operation",
                            turn.label()
                        );
                    }
                    _ => {}
                }
                let done = answered && matches!(event, ChatEvent::TypingStatusChanged(false));
                turn.events.push(event);
                if done {
                    return turn;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => turn.model_requests.push(usage),
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume during the admission probe")
            }
        }
    }
}

/// Collects runtime-initiated activity, with no user input sent, until a
/// response carrying `marker` has settled idle.
pub async fn await_agent_initiated_marker<B: Backend>(
    host: &mut Harness<B>,
    label: &str,
    marker: &str,
) -> Turn {
    let mut turn = host.turn(label);
    let mut answered = false;
    loop {
        match host
            .events
            .as_mut()
            .expect("live backend stream")
            .recv_backend()
            .await
            .unwrap_or_else(|| panic!("{label}: backend closed before the agent woke"))
        {
            BackendEvent::Chat(event) => {
                answered |= matches!(&event, ChatEvent::StreamEnd(end) if end.message.content.contains(marker));
                match &event {
                    ChatEvent::StreamEnd(end) => eprintln!(
                        "{label} response bytes={} marker={} tools={}",
                        end.message.content.len(),
                        end.message.content.contains(marker),
                        end.message.tool_calls.len()
                    ),
                    ChatEvent::TypingStatusChanged(typing) => {
                        eprintln!("{label} typing={typing} answered={answered}")
                    }
                    ChatEvent::MessageAdded(message)
                        if matches!(message.sender, protocol::MessageSender::Error) =>
                    {
                        eprintln!("{label} native error before the woken response")
                    }
                    _ => {}
                }
                let done = answered && matches!(event, ChatEvent::TypingStatusChanged(false));
                turn.events.push(event);
                if done {
                    return turn;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => turn.model_requests.push(usage),
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("{label}: unexpected resume boundary in live events")
            }
        }
    }
}

pub async fn relocate_workspace_when_ready<B: Backend>(
    host: &mut Harness<B>,
    roots: Vec<String>,
) -> Vec<ChatEvent> {
    let mut events = Vec::new();
    let mut wake = host.backend_ref().workspace_relocation_wake();
    loop {
        match set_workspace_roots(host, roots.clone()).await {
            Ok(()) => return events,
            Err(server::backend::WorkspaceRelocationError::Busy) => {}
            Err(server::backend::WorkspaceRelocationError::Rejected(_)) => {
                panic!("workspace relocation rejected after native work")
            }
            Err(server::backend::WorkspaceRelocationError::OutcomeUnknown(_)) => {
                panic!("workspace relocation reported an unknown mutation outcome")
            }
        }
        let event = tokio::select! {
            event = host.events.as_mut().expect("live backend stream").recv_backend() => event,
            result = async {
                match &mut wake { Some(wake) => wake.changed().await, None => std::future::pending().await }
            } => {
                result.expect("native readiness owner stayed open");
                continue;
            }
        }.expect("backend stayed open while relocation was pending");
        match event {
            BackendEvent::Chat(event) => events.push(event),
            BackendEvent::ModelRequestTokenUsage(_) | BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => panic!("unexpected resume during relocation"),
        }
    }
}

pub async fn assert_session_setting_reset_rejected<B: Backend>(
    host: &mut Harness<B>,
    key: &str,
) -> SessionSettingsValues {
    let backend = host.backend.as_mut().expect("live backend");
    let before = backend
        .read_session_settings()
        .await
        .unwrap_or_else(|_| panic!("read native setting before its unsupported reset"));
    assert!(
        matches!(before.0.get(key), Some(SessionSettingValue::String(value)) if !value.is_empty()),
        "unsupported-reset positive control must have an explicit applied tier"
    );
    let result = backend
        .update_session_settings(protocol::SetSessionSettingsPayload {
            values: SessionSettingsValues(
                [(key.to_owned(), SessionSettingValue::Null)]
                    .into_iter()
                    .collect(),
            ),
        })
        .await;
    assert!(
        result.is_err(),
        "a non-nullable setting must reject an unsupported live reset rather than report success"
    );
    let after = backend
        .read_session_settings()
        .await
        .unwrap_or_else(|_| panic!("read native setting after its rejected reset"));
    assert!(
        after == before,
        "a rejected live reset must preserve the actual native applied tier and other settings"
    );
    after
}

pub async fn set_session_setting_value<B: Backend>(
    host: &mut Harness<B>,
    _agent: &Agent,
    key: &str,
    value: protocol::SessionSettingValue,
) -> SessionSettingsValues {
    let backend = host.backend.as_mut().expect("live backend");
    let values = SessionSettingsValues([(key.to_owned(), value.clone())].into_iter().collect());
    backend
        .update_session_settings(protocol::SetSessionSettingsPayload { values })
        .await
        .expect("apply live backend session setting");
    let observed = backend
        .read_session_settings()
        .await
        .expect("read applied backend session settings");
    match &value {
        protocol::SessionSettingValue::Null => assert!(
            observed
                .0
                .get(key)
                .is_none_or(|value| *value == protocol::SessionSettingValue::Null),
            "reset setting {key}: {observed:?}"
        ),
        _ => assert_eq!(observed.0.get(key), Some(&value), "read back setting {key}"),
    }
    let persisted = host
        .config
        .session_settings
        .get_or_insert_with(SessionSettingsValues::default);
    if value == protocol::SessionSettingValue::Null {
        persisted.0.remove(key);
    } else {
        persisted.0.insert(key.to_owned(), value);
    }
    observed
}

pub fn add_worktree<B: Backend>(host: &Harness<B>, name: &str) -> std::path::PathBuf {
    let path = host.workspace().join(".claude/worktrees").join(name);
    let output = std::process::Command::new("git")
        .args([
            "worktree",
            "add",
            &path.to_string_lossy(),
            "-b",
            name,
            "HEAD",
        ])
        .current_dir(host.workspace())
        .output()
        .expect("run git worktree add");
    assert!(
        output.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

pub fn claude_session_file(cwd: &Path, session_id: &SessionId) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let encoded: String = canonical
        .to_string_lossy()
        .trim()
        .chars()
        .map(|ch| {
            if matches!(ch, '/' | '\\' | ':' | '.' | '_') {
                '-'
            } else {
                ch
            }
        })
        .collect();
    std::path::PathBuf::from(
        std::env::var("HOME").expect("HOME must be set to locate Claude sessions"),
    )
    .join(".claude")
    .join("projects")
    .join(encoded)
    .join(format!("{}.jsonl", session_id.0))
}

pub async fn install_host_steering<B: Backend>(host: &mut Harness<B>, body: &str) {
    host.config.resolved_spawn_config.steering_body = body.to_owned();
}

pub struct Compaction {
    backend: BackendKind,
    events: Vec<ChatEvent>,
    pub model_requests: Vec<ModelRequestTokenUsage>,
    pub observations: Vec<server::backend::compaction::BackendObservedCompaction>,
    pub terminal: server::backend::compaction::BackendCompactionResult,
}

impl Compaction {
    pub fn label(&self) -> String {
        format!("{:?} native compaction", self.backend)
    }
    pub fn events(&self) -> &[ChatEvent] {
        &self.events
    }
}

pub async fn compact<B: Backend>(host: &mut Harness<B>, agent: &Agent) -> Compaction {
    use server::backend::compaction::{BackendCompactionRequest, BackendCompactionStart};
    let operation_id = protocol::CompactionOperationId(uuid::Uuid::new_v4().to_string());
    let mut events = Vec::new();
    let accepted = loop {
        let request = BackendCompactionRequest {
            operation_id: operation_id.clone(),
            trigger: protocol::CompactionTrigger::UserRequested,
            focus: None,
            transcript_authoritative: true,
        };
        let start = host
            .backend
            .as_ref()
            .expect("live backend")
            .begin_compaction(request)
            .await;
        match start {
            BackendCompactionStart::Accepted(accepted) => break accepted,
            BackendCompactionStart::Deferred { reason } => {
                eprintln!("{}: compaction deferred: {reason:?}", host.test_name);
                loop {
                    let event = host
                        .events
                        .as_mut()
                        .expect("backend events")
                        .recv_backend()
                        .await
                        .expect("backend closed while compaction was deferred");
                    let event = match event {
                        BackendEvent::Chat(event) => event,
                        // The blocking compaction reported progress or its
                        // end; ask the backend again whether it admits one.
                        BackendEvent::Compaction(_) => break,
                        BackendEvent::ResumeReplayComplete(_) => {
                            panic!("unexpected resume boundary while compaction was deferred")
                        }
                        BackendEvent::ModelRequestTokenUsage(_) => continue,
                    };
                    let idle = matches!(event, ChatEvent::TypingStatusChanged(false));
                    events.push(event);
                    if idle {
                        break;
                    }
                }
            }
            other => panic!(
                "{:?}: native compaction was not accepted: {other:?}",
                host.backend()
            ),
        }
    };
    assert_eq!(accepted.operation_id, operation_id);
    finish_compaction(host, agent, accepted, events).await
}

/// Collects an accepted compaction through its terminal result, then lets
/// its trailing events settle.
pub async fn finish_compaction<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    mut accepted: server::backend::compaction::BackendAcceptedCompaction,
    mut events: Vec<ChatEvent>,
) -> Compaction {
    use server::backend::compaction::BackendCompactionEvent;
    let operation_id = accepted.operation_id.clone();
    let mut observations = Vec::new();
    let mut model_requests = Vec::new();
    let terminal = loop {
        tokio::select! {
            terminal = &mut accepted.terminal => break terminal.expect("compaction terminal channel closed"),
            event = host.events.as_mut().expect("backend events").recv_backend() => {
                match event.expect("backend closed during compaction") {
                    BackendEvent::Chat(event) => events.push(event),
                    BackendEvent::Compaction(BackendCompactionEvent::Observed(observation)) => observations.push(*observation),
                    BackendEvent::Compaction(BackendCompactionEvent::Progress(progress)) => assert_eq!(progress.operation_id, operation_id),
                    BackendEvent::ModelRequestTokenUsage(usage) => model_requests.push(usage),
                    BackendEvent::ResumeReplayComplete(_) => panic!("unexpected resume boundary during compaction"),
                }
            }
        }
    };
    assert_eq!(terminal.operation_id, operation_id);
    assert_eq!(
        terminal.provider_session_id.as_ref(),
        Some(&agent.session_id)
    );
    let settle = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Ok(event) = tokio::time::timeout_at(
        settle,
        host.events.as_mut().expect("backend events").recv_backend(),
    )
    .await
    {
        match event.expect("backend closed after compaction") {
            BackendEvent::Chat(event) => events.push(event),
            BackendEvent::Compaction(BackendCompactionEvent::Observed(observation)) => {
                observations.push(*observation)
            }
            BackendEvent::Compaction(BackendCompactionEvent::Progress(progress)) => {
                assert_eq!(progress.operation_id, operation_id)
            }
            BackendEvent::ModelRequestTokenUsage(usage) => model_requests.push(usage),
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected resume boundary after compaction")
            }
        }
    }
    Compaction {
        backend: host.backend(),
        events,
        observations,
        model_requests,
        terminal,
    }
}

pub struct Delegation {
    parent: Turn,
    child: Turn,
    child_agent: control::SpawnObservation,
}

impl Delegation {
    pub fn parent(&self) -> &Turn {
        &self.parent
    }
    pub fn child(&self) -> &Turn {
        &self.child
    }
    pub fn child_agent(&self) -> &control::SpawnObservation {
        &self.child_agent
    }
    pub fn child_inputs(&self) -> Vec<&str> {
        self.child
            .user_messages()
            .map(|message| message.content.as_str())
            .collect()
    }
    pub fn into_turns(self) -> [Turn; 2] {
        [self.parent, self.child]
    }
}

pub async fn delegate<B: Backend>(
    host: &mut Harness<B>,
    parent: &Agent,
    prompt: &str,
    child_prompt: &str,
) -> Delegation {
    let service = host
        .control
        .as_ref()
        .expect("agent-control MCP fixture")
        .0
        .clone();
    let before = service.children.lock().expect("children").len();
    let mut changed = service.subscribe_changes();
    let parent = ask(host, parent, prompt).await;
    eprintln!(
        "REAL DELEGATION PARENT requests={} completions={} registered_children={:?}",
        parent.tool_requests().count(),
        parent.tool_completions().count(),
        service
            .children
            .lock()
            .expect("children")
            .len()
            .checked_sub(before)
    );
    loop {
        {
            let children = service.children.lock().expect("children");
            let spawned = children
                .get(before..)
                .expect("child registry cannot shrink");
            assert!(
                spawned.len() <= 1,
                "one spawn call created more than one child"
            );
            // The fixture registers its child before acknowledging the spawn RPC.
            assert!(
                !spawned.is_empty(),
                "parent reached idle without a registered fixture child (registered={})",
                spawned.len()
            );
            if let Some(child) = spawned.first() {
                assert!(
                    child.failure.is_none(),
                    "child backend failed before completing the delegated turn"
                );
                if child.idle {
                    let mut turn = host.turn(child_prompt);
                    turn.events = child.events.clone();
                    turn.model_requests = child.requests.clone();
                    return Delegation {
                        parent,
                        child: turn,
                        child_agent: child.launch.clone(),
                    };
                }
            }
        }
        changed
            .changed()
            .await
            .expect("agent-control observations closed before the delegated turn completed");
    }
}

pub async fn delegate_native<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
    child_prompt: &str,
    marker: &str,
) -> [Turn; 2] {
    send_prompt(host, agent, prompt).await;
    let parent = collect_native_subagent_turn(host, agent, prompt, &[marker]).await;
    let children = super::native_subagent_ids(&parent);
    let [child_id] = children.as_slice() else {
        panic!(
            "{}: expected one native child, got {children:?}",
            parent.label()
        );
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(360);
    loop {
        {
            let observations = host
                .observer
                .children
                .lock()
                .expect("native child observations");
            if let Some(child) = observations.iter().find(|child| &child.id == child_id) {
                let mut turn = host.turn(child_prompt);
                turn.events = child.events.clone();
                turn.model_requests = child.model_requests.clone();
                if turn
                    .assistant_messages()
                    .any(|message| message.content.contains(marker))
                    && turn
                        .events
                        .last()
                        .is_some_and(|event| matches!(event, ChatEvent::TypingStatusChanged(false)))
                {
                    return [parent, turn];
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "native child did not finish its delegated task"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

type NativeScenario<B> =
    for<'a> fn(&'a mut Harness<B>) -> futures_util::future::LocalBoxFuture<'a, ()>;

pub fn run_codex_scenario(
    name: &'static str,
    profile: Profile,
    scenario: NativeScenario<server::backend::codex::CodexBackend>,
) {
    run_native_scenario(name, "codex", profile, scenario);
}

pub fn run_native_scenario<B: Backend>(
    name: &'static str,
    backend: &str,
    profile: Profile,
    scenario: NativeScenario<B>,
) {
    authorize_paid_run();
    if !backend_selected(backend) {
        return;
    }
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build conformance runtime")
                .block_on(async {
                    use futures_util::FutureExt;
                    let mut host = Harness::new(profile, name);
                    let result = std::panic::AssertUnwindSafe(scenario(&mut host))
                        .catch_unwind()
                        .await;
                    host.finish().await;
                    if let Err(panic) = result {
                        std::panic::resume_unwind(panic);
                    }
                });
        })
        .expect("spawn conformance thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

pub async fn request_plan_approval<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    prompt: &str,
) -> (Turn, ToolRequest) {
    send_prompt(host, agent, prompt).await;
    let mut turn = host.turn(prompt);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        let event = host
            .next_chat(deadline)
            .await
            .expect("backend did not request plan approval");
        let request = match &event {
            ChatEvent::ToolRequest(request)
                if matches!(request.tool_type, ToolRequestType::ExitPlanMode { .. }) =>
            {
                Some(request.clone())
            }
            _ => None,
        };
        turn.events.push(event);
        if let Some(request) = request {
            turn.events
                .extend(drain_events_for(host, Duration::from_secs(3)).await);
            return (turn, request);
        }
    }
}

pub async fn approve_plan<B: Backend>(
    host: &mut Harness<B>,
    agent: &Agent,
    tool_call_id: &str,
) -> Turn {
    let mut payload = user_message("Approved. Implement the plan now.");
    payload.tool_response = Some(SendMessageToolResponse::ExitPlanMode {
        tool_call_id: tool_call_id.to_owned(),
        decision: protocol::ExitPlanModeDecision::Approve,
        feedback: None,
    });
    assert!(
        matches!(
            host.backend
                .as_ref()
                .expect("live backend")
                .send_with_outcome(AgentInput::SendMessage(payload))
                .await,
            SendOutcome::Accepted
        ),
        "backend refused plan approval"
    );
    collect_turn(host, agent, "Approved. Implement the plan now.").await
}

pub async fn collect_control_events_until<B: Backend>(
    host: &mut Harness<B>,
    turn: &mut Turn,
    stop: impl Fn(&ChatEvent) -> bool,
) {
    loop {
        match host.next_backend_event().await {
            BackendEvent::Chat(event) => {
                let done = stop(&event);
                turn.events.push(event);
                if done {
                    return;
                }
            }
            BackendEvent::ModelRequestTokenUsage(usage) => {
                if usage
                    .current_context_usage
                    .as_ref()
                    .and_then(|value| value.known())
                    .is_some()
                {
                    turn.context_usage_event_positions.push(turn.events.len());
                }
                turn.model_requests.push(usage);
            }
            BackendEvent::Compaction(_) => {}
            BackendEvent::ResumeReplayComplete(_) => {
                panic!("unexpected replay in live control flow")
            }
        }
    }
}

/// Run process-kill scenarios alone so every direct child belongs to this case.
pub async fn isolated_process_case<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var("TYDE_PROCESS_CASE").ok().as_deref() == Some(&host.test_name) {
        return true;
    }
    let directory = tempfile::Builder::new()
        .prefix("tyde-process-case-")
        .tempdir()
        .expect("create private process evidence")
        .keep();
    let log = std::fs::File::create(directory.join("run.log")).expect("create evidence log");
    let status = tokio::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", &host.test_name, "--ignored", "--nocapture"])
        .env("TYDE_PROCESS_CASE", &host.test_name)
        .stdout(log.try_clone().expect("clone evidence log"))
        .stderr(log)
        .status()
        .await
        .expect("run isolated process case");
    eprintln!("Process case evidence: {}", directory.display());
    assert!(
        status.success(),
        "isolated process case failed; see private evidence log"
    );
    false
}

// Provider errors may contain native identifiers or payloads, so retain them
// privately rather than exposing them in assertion output.
pub fn retain_signed_out_discovery_error(
    backend: BackendKind,
    error: &server::backend::BackendDiscoveryError,
) {
    let path = std::env::var_os("TYDE_SIGNED_OUT_ERROR_PATH")
        .expect("signed-out parent must provide the private error evidence path");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create private discovery error evidence");
    serde_json::to_writer(
        file,
        &serde_json::json!({
            "backend": backend,
            "kind": format!("{:?}", error.kind),
            "message": error.message,
        }),
    )
    .expect("retain private discovery error evidence");
}

/// Re-run with a fresh local home and cleared credential environment, not a
/// claim about host authentication or the native catalog's available providers.
/// Every browser launcher records instead of opening a page.
pub async fn isolated_signed_out_case<B: Backend>(host: &Harness<B>) -> bool {
    if std::env::var("TYDE_SIGNED_OUT_CASE").ok().as_deref() == Some(&host.test_name) {
        return true;
    }
    let directory = tempfile::Builder::new()
        .prefix("tyde-signed-out-case-")
        .tempdir()
        .expect("create private signed-out evidence")
        .keep();
    std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("restrict signed-out evidence");
    let home = directory.join("home");
    let launchers = directory.join("launchers");
    let launches = directory.join("browser-launches.log");
    for path in [&home, &launchers] {
        std::fs::create_dir(path).expect("create signed-out directory");
    }
    std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("restrict signed-out home");
    let recorder = format!("#!/bin/sh\nbasename \"$0\" >> '{}'\n", launches.display());
    for name in [
        "browser",
        "xdg-open",
        "x-www-browser",
        "sensible-browser",
        "www-browser",
        "gio",
    ] {
        let launcher = launchers.join(name);
        std::fs::write(&launcher, &recorder).expect("write recording browser launcher");
        std::fs::set_permissions(
            &launcher,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("make recording browser launcher executable");
    }
    let path = std::env::join_paths(std::iter::once(launchers.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").expect("PATH")),
    ))
    .expect("signed-out PATH");
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("run.log"))
        .expect("create evidence log");
    let mut command =
        tokio::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", &host.test_name, "--ignored", "--nocapture"])
        .env_clear()
        .env("PATH", path)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("BROWSER", launchers.join("browser"))
        .env("TYDE_SIGNED_OUT_CASE", &host.test_name)
        .env(
            "TYDE_SIGNED_OUT_ERROR_PATH",
            directory.join("discovery-error.json"),
        )
        .env(
            "TYDE_TEST_PROCESS_EXECUTABLE",
            std::env::var_os("TYDE_TEST_PROCESS_EXECUTABLE")
                .expect("TYDE_TEST_PROCESS_EXECUTABLE must name the built tyde-server launcher"),
        )
        .stdout(log.try_clone().expect("clone evidence log"))
        .stderr(log);
    for name in [
        "SHELL",
        "HERMES_PYTHON",
        "HERMES_EXECUTABLE",
        "USER",
        "LOGNAME",
        "LANG",
        "TMPDIR",
        "TYDE_RUN_REAL_AI_TESTS",
        "TYDE_REAL_BACKENDS",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let status = command.status().await.expect("run signed-out case");
    eprintln!("Fresh-home case evidence: {}", directory.display());
    let opened = match std::fs::read_to_string(&launches) {
        Ok(log) => log.lines().count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("read recorded browser launches: {error}"),
    };
    assert_eq!(opened, 0, "fresh-home discovery opened a browser sign-in");
    assert!(
        status.success(),
        "fresh-home case failed; see private evidence log"
    );
    false
}

pub async fn backend_process_group(probe: &Path) -> i32 {
    let pid: i32 = std::fs::read_to_string(probe)
        .expect("read running tool pid")
        .trim()
        .parse()
        .expect("parse running tool pid");
    let output = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,pgid="])
        .output()
        .await
        .expect("inspect owned process ancestry");
    assert!(output.status.success(), "process ancestry unavailable");
    let rows: Vec<Vec<i32>> = String::from_utf8(output.stdout)
        .expect("process table encoding")
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(|field| field.parse().expect("numeric process field"))
                .collect()
        })
        .collect();
    let owner = i32::try_from(std::process::id()).expect("test pid range");
    let mut current = pid;
    loop {
        let row = rows
            .iter()
            .find(|row| row[0] == current)
            .expect("tool must descend from the test process");
        if row[1] == owner {
            assert_eq!(row[0], row[2], "backend must own its process group");
            return row[2];
        }
        assert!(row[1] > 1, "tool escaped the test process ancestry");
        current = row[1];
    }
}

pub async fn kill_backend_group(group: i32) {
    let status = tokio::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{group}")])
        .status()
        .await
        .expect("kill owned backend group");
    assert!(status.success(), "owned backend group could not be killed");
}

pub async fn wait_for_process_probe<B: Backend>(host: &mut Harness<B>, probe: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while !probe.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "tool never established the process probe"
        );
        if let Some(event) = host
            .next_chat(std::cmp::min(
                deadline,
                tokio::time::Instant::now() + Duration::from_millis(100),
            ))
            .await
        {
            assert!(
                !matches!(event, ChatEvent::TypingStatusChanged(false)),
                "turn ended before the process probe"
            );
        }
    }
}

/// This test's live child processes, excluding the `ps` taking the sample.
pub async fn direct_child_processes() -> std::collections::HashSet<u32> {
    let output = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,stat=,comm="])
        .output()
        .await
        .expect("read process table");
    assert!(output.status.success(), "cannot inspect child processes");
    let owner = std::process::id().to_string();
    String::from_utf8(output.stdout)
        .expect("process table encoding")
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields[1] == owner && !fields[2].starts_with('Z') && fields[3] != "ps")
                .then(|| fields[0].parse().expect("pid"))
        })
        .collect()
}

/// A provider converses over a stdin pipe. One-shot relocation and quota
/// helpers do not, and hanging one of those would wedge the move instead.
fn has_piped_stdin(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/fd/0")).is_ok_and(|target| {
        let target = target.to_string_lossy();
        target.starts_with("pipe:") || target.starts_with("socket:")
    })
}

/// Resolves once the process recorded in `probe` has exited.
#[cfg(target_os = "linux")]
pub async fn probed_process_exited(probe: &Path) {
    let pid = std::fs::read_to_string(probe)
        .expect("read probed process")
        .trim()
        .parse()
        .expect("probed pid");
    process_exited(pid).await;
}

/// Kills only the provider processes beneath `roots`, as a crash would, and
/// leaves the workbench service and anything the provider started running.
pub async fn kill_bubblewrap_provider(roots: &std::collections::HashSet<u32>, service: &str) {
    let providers = bubblewrap_workloads(roots)
        .await
        .into_iter()
        .filter(|pid| {
            let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let arguments = String::from_utf8_lossy(&arguments);
            !arguments.contains(service) && !arguments.contains("/runner.py")
        })
        .collect::<Vec<_>>();
    assert!(!providers.is_empty(), "provider must run in the workbench");
    signal_processes(&providers, libc::SIGKILL);
}

/// The native commands `runner.py inside` started beneath `roots`. Everything
/// above them is Tyde's own supervision, which has to stay responsive to kill
/// a hung provider.
async fn bubblewrap_workloads(roots: &std::collections::HashSet<u32>) -> Vec<u32> {
    let output = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,args="])
        .output()
        .await
        .expect("read process table");
    assert!(output.status.success(), "cannot inspect the process tree");
    let table = String::from_utf8_lossy(&output.stdout);
    let processes = table
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next().expect("pid").parse().expect("pid");
            let parent: u32 = fields.next().expect("ppid").parse().expect("ppid");
            (pid, parent, fields.collect::<Vec<_>>())
        })
        .collect::<Vec<_>>();
    let mut within = roots.clone();
    loop {
        let known = within.len();
        for (pid, parent, _) in &processes {
            if within.contains(parent) {
                within.insert(*pid);
            }
        }
        if within.len() == known {
            break;
        }
    }
    let supervisors = processes
        .iter()
        .filter(|(pid, _, args)| {
            within.contains(pid)
                && args
                    .windows(2)
                    .any(|pair| pair[0].ends_with("/runner.py") && pair[1] == "inside")
        })
        .map(|(pid, _, _)| *pid)
        .collect::<std::collections::HashSet<_>>();
    processes
        .iter()
        .filter(|(_, parent, _)| supervisors.contains(parent))
        .map(|(pid, _, _)| *pid)
        .collect()
}

fn signal_processes(pids: &[u32], signal: libc::c_int) {
    for pid in pids {
        // SAFETY: `kill` takes no pointers.
        if unsafe { libc::kill(*pid as libc::pid_t, signal) } != 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ESRCH),
                "cannot signal a process: {error}"
            );
        }
    }
}

/// Stops a process and its descendants, parents first so that a stopped
/// process cannot add another descendant.
async fn stop_process_tree(root: u32) -> Vec<u32> {
    let mut stopped = Vec::new();
    let mut pending = vec![root];
    while !pending.is_empty() {
        signal_processes(&pending, libc::SIGSTOP);
        stopped.append(&mut pending);
        let output = tokio::process::Command::new("ps")
            .args(["-eo", "pid=,ppid="])
            .output()
            .await
            .expect("read process tree");
        assert!(output.status.success(), "cannot inspect the process tree");
        pending = String::from_utf8(output.stdout)
            .expect("process table encoding")
            .lines()
            .filter_map(|line| {
                let (pid, parent) = line.trim().split_once(char::is_whitespace)?;
                let pid: u32 = pid.parse().expect("pid");
                let parent: u32 = parent.trim().parse().expect("parent pid");
                (stopped.contains(&parent) && !stopped.contains(&pid)).then_some(pid)
            })
            .collect();
    }
    stopped
}

/// Resolves once a process has exited, even one that is not this process's
/// child: a provider sits beneath Tyde's Bubblewrap supervisor.
#[cfg(target_os = "linux")]
async fn process_exited(pid: u32) {
    use std::os::fd::{AsRawFd, FromRawFd};
    tokio::task::spawn_blocking(move || {
        // SAFETY: `pidfd_open` takes no pointers.
        let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if descriptor < 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ESRCH),
                "cannot watch a process: {error}"
            );
            return;
        }
        // SAFETY: the kernel just returned this descriptor; nothing else owns it.
        let descriptor = unsafe { std::os::fd::OwnedFd::from_raw_fd(descriptor as libc::c_int) };
        let mut exit = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `exit` outlives the call and the count matches.
        while unsafe { libc::poll(&mut exit, 1, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::EINTR),
                "cannot watch a process: {error}"
            );
        }
    })
    .await
    .expect("process exit watcher");
}

/// Reads the kernel's state in-process so the answer describes this instant,
/// not the moment a `ps` child finally samples the table.
fn process_is_running(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let (_, fields) = stat.rsplit_once(") ").expect("process stat format");
    !matches!(fields.chars().next(), Some('Z' | 'X'))
}

pub async fn running_group_members(group: i32) -> Vec<u32> {
    let output = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,pgid=,stat="])
        .output()
        .await
        .expect("read group table");
    assert!(output.status.success(), "cannot inspect process groups");
    String::from_utf8(output.stdout)
        .expect("process table encoding")
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields[1].parse::<i32>().expect("pgid") == group && !fields[2].starts_with('Z'))
                .then(|| fields[0].parse().expect("pid"))
        })
        .collect()
}

pub async fn wait_for_group_member(pid: u32, group: i32) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if running_group_members(group).await.contains(&pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sentinel did not join backend group");
}

pub async fn interrupt_backend<B: Backend>(host: &Harness<B>) {
    assert!(
        host.backend
            .as_ref()
            .expect("live backend")
            .interrupt()
            .await,
        "backend rejected interrupt"
    );
}

/// Pin the real native terminal callback while a notification claims its successor.
pub async fn pending_settlement_gate() -> Option<tokio::net::UnixStream> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let path = std::env::var_os("TYDE_PENDING_SETTLEMENT_SOCKET")?;
    let proof = std::env::var_os("TYDE_SETTLEMENT_PROOF")
        .expect("native settlement fixture must provide its attachment proof");
    assert!(
        std::path::Path::new(&proof).is_file(),
        "native settlement fixture did not attach before model work"
    );
    let mut gate = tokio::net::UnixStream::connect(path)
        .await
        .expect("connect native settlement gate");
    gate.write_all(b"T")
        .await
        .expect("identify settlement test peer");
    gate.write_all(b"A")
        .await
        .expect("arm native settlement boundary");
    assert_eq!(
        gate.read_u8().await.expect("native settlement gate armed"),
        b'A'
    );
    Some(gate)
}

pub async fn wait_pending_settlement(gate: Option<&mut tokio::net::UnixStream>) {
    use tokio::io::AsyncReadExt;
    if let Some(gate) = gate {
        assert_eq!(
            gate.read_u8().await.expect("native terminal callback held"),
            b'S'
        );
    }
}

pub async fn release_pending_settlement(gate: Option<&mut tokio::net::UnixStream>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if let Some(gate) = gate {
        assert_eq!(
            gate.read_u8().await.expect("native next turn claimed"),
            b'C'
        );
        gate.write_all(b"R")
            .await
            .expect("release settled native generation");
    }
}

pub struct PendingControlGate {
    stream: tokio::net::UnixStream,
    held: bool,
}

pub async fn pending_control_gate() -> Option<PendingControlGate> {
    pending_control_gate_from_environment("TYDE_PENDING_CONTROL_SOCKET").await
}

pub async fn pending_cancellation_gate() -> Option<PendingControlGate> {
    pending_control_gate_from_environment("TYDE_PENDING_CANCELLATION_SOCKET").await
}

async fn pending_control_gate_from_environment(variable: &str) -> Option<PendingControlGate> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let path = std::env::var_os(variable)?;
    let mut gate = tokio::net::UnixStream::connect(path)
        .await
        .expect("connect native transport gate");
    gate.write_all(b"A")
        .await
        .expect("arm native transport gate");
    assert_eq!(gate.read_u8().await.expect("native gate armed"), b'A');
    Some(PendingControlGate {
        stream: gate,
        held: false,
    })
}

pub async fn arm_pending_control_gate(gate: Option<&mut PendingControlGate>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if let Some(gate) = gate {
        assert!(!gate.held, "previous native start was released");
        gate.stream
            .write_all(b"A")
            .await
            .expect("arm next native transport gate");
        assert_eq!(
            gate.stream.read_u8().await.expect("next native gate armed"),
            b'A'
        );
    }
}

pub async fn wait_pending_control_start(gate: Option<&mut PendingControlGate>) {
    use tokio::io::AsyncReadExt;
    if let Some(gate) = gate
        && !gate.held
    {
        assert_eq!(
            gate.stream.read_u8().await.expect("native turn start held"),
            b'H'
        );
        gate.held = true;
    }
}

pub async fn release_pending_start(gate: &mut PendingControlGate) {
    use tokio::io::AsyncWriteExt;
    assert!(gate.held);
    gate.stream
        .write_all(b"R")
        .await
        .expect("release genuine native start");
    gate.held = false;
}

pub async fn control_at_start_boundary<F: std::future::Future>(
    control: F,
    gate: Option<&mut PendingControlGate>,
) -> F::Output {
    let Some(gate) = gate else {
        return control.await;
    };
    wait_pending_control_start(Some(gate)).await;
    let (receipts, mut processed) = tokio::sync::mpsc::unbounded_channel();
    NARRATIVE_RECEIPTS.with(|sender| *sender.borrow_mut() = Some(receipts));
    tokio::pin!(control);
    let result = tokio::select! {
        result = &mut control => Some(result),
        receipt = processed.recv() => {
            assert!(receipt == Some(NativeReceipt::ControlStartPending), "control reached its pending native start");
            None
        }
    };
    release_pending_start(gate).await;
    NARRATIVE_RECEIPTS.with(|sender| *sender.borrow_mut() = None);
    assert!(
        result.is_none(),
        "control answered before its native start boundary was released"
    );
    match result {
        Some(result) => result,
        None => control.await,
    }
}
