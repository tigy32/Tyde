//! Agent-specific behavior behind the generic ACP session lifecycle.
//!
//! The generic backend in [`super::backend`] owns everything the Agent Client
//! Protocol specifies: `initialize`, `authenticate`, `session/new`,
//! `session/prompt`, `session/cancel`, `session/load`, and the standard
//! `session/update` notification family. An [`AcpAgentAdapter`] supplies only
//! what the protocol does *not* cover for a particular agent — how to find its
//! binary, non-standard request fields, proprietary notification families,
//! stream text that needs sanitizing, and session enumeration for agents that
//! don't implement `session/list`.
//!
//! A conforming agent needs [`adapters::stock::StockAdapter`], which is all
//! defaults. Every method here that has a sensible specification-only answer
//! carries a default implementation, so adding an agent means overriding the
//! handful of things it does differently — not reimplementing a session.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use protocol::{AcpAdapterId, AcpAgentSpec, BackendKind, SlashCommand};
use serde_json::Value;

use super::AcpSpawnSpec;
use crate::backend::BackendSession;

/// Working directories for one ACP session.
///
/// `session_cwd` is where the agent process runs; `scope_root` is the
/// workspace root Tyde reports and resolves relative tool paths against. They
/// differ for agents that need a scratch directory outside the workspace.
#[derive(Debug, Clone)]
pub struct AcpSessionRoots {
    pub session_cwd: String,
    pub scope_root: String,
}

/// How the session was requested, so an adapter can pick its directories.
#[derive(Debug, Clone, Copy, Default)]
pub struct AcpSessionKind {
    /// Tyde-internal session that must not appear in the user's session list.
    pub admin_session: bool,
    /// Session whose state is discarded on shutdown.
    pub ephemeral: bool,
}

/// One authentication method advertised by an ACP agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAuthMethod {
    /// Wire identifier sent back to agent-handled authentication.
    pub id: String,
    /// Optional user-facing method name.
    pub name: Option<String>,
    /// Optional user-facing setup instruction.
    pub description: Option<String>,
}

/// How an adapter handles one advertised authentication method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpAuthMethodHandling {
    /// Invoke ACP `authenticate` with the advertised method identifier.
    ProtocolAuthenticate,
    /// Authentication must be completed outside the ACP connection.
    ExternalSetup {
        /// Bounded user-facing instruction describing the required setup.
        instruction: String,
    },
}

/// What the agent told us it can do, from the `initialize` response.
///
/// The generic backend fills this in during negotiation and refuses to use a
/// capability the agent did not advertise — no probing, no optimistic calls
/// that fail late.
#[derive(Debug, Clone, Default)]
pub struct AcpCapabilities {
    /// Protocol version the agent echoed back.
    pub protocol_version: u32,
    /// `agentCapabilities.loadSession` — may we call `session/load`?
    pub load_session: bool,
    /// `promptCapabilities.image` — may prompts carry image content blocks?
    pub image: bool,
    /// `agentCapabilities.sessionCapabilities.list` — may we call
    /// `session/list`? This is the spec's own way to enumerate sessions, so an
    /// agent advertising it needs no adapter support to be resumable.
    pub session_list: bool,
    /// `authMethods`, in the order the agent listed them.
    pub auth_methods: Vec<AcpAuthMethod>,
    /// Agent name/version from `agentInfo`, for diagnostics.
    pub agent_info: Option<String>,
}

/// Per-request context handed to the decorate hooks.
pub struct AcpRequestCtx<'a> {
    pub session_id: &'a str,
    pub model: Option<&'a str>,
    pub mode: Option<&'a str>,
    /// Combined system/steering instructions Tyde wants applied, when the
    /// session has any.
    pub system_prompt: Option<&'a str>,
    /// Configured workspace roots for this session, primary first.
    pub workspace_roots: &'a [String],
    pub capabilities: &'a AcpCapabilities,
}

/// One metered model request read from provider-owned session state.
#[derive(Debug, Clone)]
pub struct AcpRequestUsageRecord {
    pub provider_message_id: String,
    pub usage: protocol::TokenUsage,
    /// 1-based ordinal among terminal planner responses in the session.
    pub terminal_ordinal: usize,
    /// Whether this planner response issued tool calls.
    pub has_tool_calls: bool,
}

/// Snapshot of metered model requests and terminal planner-response progress.
#[derive(Debug, Clone, Default)]
pub struct AcpRequestUsageSnapshot {
    pub records: Vec<AcpRequestUsageRecord>,
    /// Total terminal planner responses (completed, cancelled, or errored).
    pub terminal_responses: usize,
    /// Provider message IDs of terminal planner responses (any terminal status).
    pub terminal_provider_message_ids: HashSet<String>,
    /// 1-based ordinals of terminal planner responses that issued no tool calls.
    pub terminal_text_only_ordinals: Vec<usize>,
}

/// Event-driven wait predicate for [`AcpAgentAdapter::request_usages_for_session`].
#[derive(Debug, Clone)]
pub enum AcpRequestUsageWait {
    /// Wait until a terminal tool-less planner response exists at or after this
    /// 1-based terminal-response ordinal.
    TextOnlyAtOrAfter(usize),
    /// Wait until this specific provider message ID reaches a terminal status.
    ProviderMessageId(String),
}

/// Session facts an adapter may fold into a slash command it answers itself.
pub struct AcpSlashCommandCtx<'a> {
    pub session_id: &'a str,
    pub workspace_root: &'a str,
    pub model: Option<&'a str>,
    pub mode: Option<&'a str>,
    /// The agent's model list as the generic backend last recorded it.
    pub known_models: &'a [Value],
    /// Tokens the session has consumed so far, as the agent reported them.
    pub usage: &'a protocol::TokenUsage,
    pub context_usage: Option<&'a protocol::CurrentContextUsage>,
}

/// How a message that invokes an advertised slash command reaches the agent.
pub enum AcpSlashCommandPlan {
    /// Send the message verbatim as the prompt; the agent runs the command.
    Prompt,
    /// Call a JSON-RPC method and show `render`'s view of its result as the
    /// turn's response. For agents whose terminal UI answers the command
    /// client-side from an RPC the ACP session also exposes.
    Request {
        method: &'static str,
        params: Value,
        render: fn(&Value) -> String,
    },
    /// Show text composed from session state without contacting the agent.
    Reply(String),
}

/// A notification an adapter recognized and translated into standard terms.
///
/// Agents that predate or extend the specification emit their own notification
/// families. Rather than teaching the generic backend about each one, the
/// adapter rewrites them into the standard `session/update` shape and the
/// generic dispatch handles them normally.
pub struct NormalizedUpdate {
    /// Standard `sessionUpdate` discriminant, e.g. `agent_message_chunk`.
    pub session_update: &'static str,
    /// Payload in standard `session/update` shape.
    pub params: Value,
}

pub struct LoadedSession {
    pub response: Value,
    pub updates: Vec<NormalizedUpdate>,
    pub metadata: Option<protocol::MessageMetadataUpdateData>,
}

pub struct NativeChildTranscript {
    pub session_id: protocol::SessionId,
    pub name: String,
    pub events: Vec<protocol::ChatEvent>,
}

/// Agent-specific behavior. See the module docs for the division of labor.
pub trait AcpAgentAdapter: Send + Sync + 'static {
    /// Stable identifier, for diagnostics and error messages.
    fn id(&self) -> AcpAdapterId;

    /// Human-readable agent name used in spawn failures and setup errors.
    fn display_name(&self) -> &str;

    fn backend_kind(&self) -> BackendKind {
        BackendKind::Kiro
    }

    fn agent_name(&self) -> &str {
        "kiro"
    }

    /// Resolve the working directories for a session. The default puts the
    /// agent in the first workspace root and reports that same root as scope;
    /// override when the agent needs a scratch directory.
    fn resolve_roots<'a>(
        &'a self,
        workspace_roots: &'a [String],
        kind: AcpSessionKind,
    ) -> BoxFuture<'a, Result<AcpSessionRoots, String>>;

    /// Build the process invocation. This is where binary discovery lives —
    /// PATH lookup, sibling-binary resolution, wrapper unwrapping.
    fn spawn_spec(&self, roots: &AcpSessionRoots) -> Result<AcpSpawnSpec, String>;

    fn steered_prompt(&self, steering: &str, message: &str) -> String {
        format!("{steering}\n\n{message}")
    }

    fn resumes_on_fresh_connection(&self) -> bool {
        false
    }

    fn normalize_session_settings(&self, _response: &mut Value) {}

    fn load_session<'a>(
        &'a self,
        bridge: &'a super::AcpBridge,
        params: Value,
    ) -> BoxFuture<'a, Result<LoadedSession, String>> {
        Box::pin(async move {
            let response = bridge.request("session/load", params).await?;
            Ok(LoadedSession {
                response,
                updates: Vec::new(),
                metadata: None,
            })
        })
    }

    fn session_meter<'a>(
        &'a self,
        _bridge: &'a super::AcpBridge,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<protocol::types::SessionMeter>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn account_capacity(&self) -> Option<BoxFuture<'static, protocol::BackendCapacityState>> {
        None
    }

    /// Build a read-only subscription-capacity probe when this specific agent
    /// exposes one outside ACP. The generic ACP protocol has no usage method.
    fn capacity_probe_spec(&self, _roots: &AcpSessionRoots) -> Option<AcpSpawnSpec> {
        None
    }

    /// Client capabilities advertised in `initialize`.
    ///
    /// The default declares filesystem read/write and terminal support for
    /// adapters. The generic backend supplies `protocolVersion` and
    /// `clientInfo`; an adapter must not set them.
    fn client_capabilities(&self) -> Value {
        serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true },
            "terminal": true,
        })
    }

    /// Correct agent capability declarations with adapter-specific, measured
    /// behavior before the generic backend relies on them.
    fn normalize_capabilities(&self, _capabilities: &mut AcpCapabilities) {}

    /// Classify an advertised auth method before the generic lifecycle uses it.
    fn auth_method_handling(&self, _method: &AcpAuthMethod) -> AcpAuthMethodHandling {
        AcpAuthMethodHandling::ProtocolAuthenticate
    }

    fn acp_mcp_servers<'a>(
        &self,
        servers: &'a [crate::backend::StartupMcpServer],
    ) -> &'a [crate::backend::StartupMcpServer] {
        servers
    }

    /// Add non-standard fields to `session/new`. Default: nothing.
    fn decorate_session_new(
        &self,
        _params: &mut Value,
        _ctx: &AcpRequestCtx<'_>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Add non-standard fields to `session/load`. Default: nothing.
    fn decorate_session_load(
        &self,
        _params: &mut Value,
        _ctx: &AcpRequestCtx<'_>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Add non-standard fields to `session/prompt`. Default: nothing.
    fn decorate_prompt(&self, _params: &mut Value, _ctx: &AcpRequestCtx<'_>) {}

    /// Configured provider storage root (when overridden by session config).
    fn storage_root(&self) -> Option<&std::path::Path> {
        None
    }

    /// Whether this adapter delivers `system_prompt` natively (for example via
    /// `session/new` metadata) rather than prepending it to every user prompt.
    fn delivers_system_prompt_natively(&self) -> bool {
        false
    }

    /// Recognize agent-specific MCP tool naming beyond the shared ACP markers.
    fn is_mcp_tool(
        &self,
        _tool_name: &str,
        _params: &Value,
        _servers: &[crate::backend::StartupMcpServer],
    ) -> bool {
        false
    }

    /// Unwrap dispatcher arguments (for example Antigravity's `call_mcp_tool`)
    /// so request mapping and recorded tool calls see the inner MCP arguments.
    fn unwrap_mcp_tool_args(
        &self,
        _tool_name: &str,
        _args: &Value,
        _params: &Value,
    ) -> Option<Value> {
        None
    }

    /// Translate a non-standard notification into standard terms, or return
    /// `None` to let the generic dispatch ignore it. Default: recognize
    /// nothing, because a conforming agent only emits `session/update`.
    fn normalize_notification(&self, _method: &str, _params: &Value) -> Option<NormalizedUpdate> {
        None
    }

    /// Adjust the advertised command set before Tyde publishes it: drop
    /// commands only the agent's own terminal UI can carry out, add ones Tyde
    /// answers on the agent's behalf. Default: publish the set as advertised.
    fn normalize_slash_commands(&self, commands: Vec<SlashCommand>) -> Vec<SlashCommand> {
        commands
    }

    /// Decide how an advertised command the user invoked is carried out.
    /// Default: the prompt goes to the agent verbatim, which is what a
    /// conforming agent expects for the commands it advertised.
    fn plan_slash_command(
        &self,
        _command: &SlashCommand,
        _message: &str,
        _ctx: &AcpSlashCommandCtx<'_>,
    ) -> AcpSlashCommandPlan {
        AcpSlashCommandPlan::Prompt
    }

    /// Clean agent text before it reaches a chat stream. Default: pass through
    /// untouched — an agent that leaks terminal control sequences into its
    /// message content is the exception, not the rule.
    fn sanitize_stream_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(text)
    }

    fn normalize_tool_name<'a>(
        &self,
        tool_name: &'a str,
        _args: &Value,
        _params: &Value,
    ) -> Cow<'a, str> {
        Cow::Borrowed(tool_name)
    }

    fn defer_tool_request(&self, _kind: &str, _args: &Value) -> bool {
        false
    }

    fn refine_tool_request(
        &self,
        _completion: &super::AcpToolCallCompletion,
        _request_payload: &Value,
    ) -> Option<Value> {
        None
    }

    /// Enumerate resumable sessions. The default returns none, which is
    /// correct for an agent that neither implements `session/list` nor stores
    /// sessions where Tyde can find them; the generic backend prefers the
    /// protocol method when the agent advertises it.
    fn list_sessions<'a>(&'a self) -> BoxFuture<'a, Result<Vec<BackendSession>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Hook run immediately before `session/load`, for agents that need
    /// out-of-band cleanup first (stale lock files, for example).
    fn before_session_load<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Delete a backend-native session.
    fn delete_session<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("This ACP agent does not support deleting sessions".to_string()) })
    }

    /// Map an ACP tool call onto a Tyde tool request payload.
    ///
    /// Only `kind` is standardized by ACP; `rawInput` is whatever the agent
    /// chose to send. The default therefore classifies on `kind` but emits a
    /// structured payload *only* when the fields it needs are actually
    /// present, falling back to `Other` rather than inventing an empty path or
    /// command. Override when an agent's `rawInput` shapes are known.
    ///
    /// Async because rendering an edit as a diff means reading the file's
    /// current contents.
    fn map_tool_request<'a>(
        &'a self,
        kind: &'a str,
        args: &'a Value,
        workspace_root: &'a str,
    ) -> BoxFuture<'a, Value> {
        Box::pin(super::tools::default_map_tool_request(
            kind,
            args,
            workspace_root,
        ))
    }

    /// Map an ACP tool result onto a Tyde tool result payload.
    ///
    /// `request_payload` is what [`Self::map_tool_request`] returned for this
    /// call, so a result can be described in terms of the request (an edit's
    /// before/after, a read's file list).
    ///
    /// `rawOutput` is agent-defined, so the default reports failures as
    /// `Error` and everything else as `Other` carrying the raw payload. That
    /// is the most an adapter can honestly say about an unknown agent.
    fn map_tool_result(
        &self,
        completion: &super::AcpToolCallCompletion,
        request_payload: Option<&Value>,
    ) -> Value {
        super::tools::default_map_tool_result(completion, request_payload)
    }

    /// Map a completed native task tool onto an authoritative task snapshot.
    ///
    /// ACP does not standardize task tools, so the default recognizes none.
    /// An adapter may return a snapshot only when the provider result carries
    /// the complete list; the generic backend emits it after the tool result.
    fn map_task_update(
        &self,
        _completion: &super::AcpToolCallCompletion,
        _request_payload: Option<&Value>,
    ) -> Option<protocol::TaskList> {
        None
    }

    /// Interpret whatever usage numbers the agent reported.
    ///
    /// Tyde accounts per provider request. An agent that reports only
    /// prompt- or session-scoped totals cannot answer that, and the honest
    /// result is `TokenUsageScope::Unavailable` rather than a substituted
    /// number from another scope. Default: report nothing.
    fn map_usage(&self, _raw: Option<&Value>) -> Option<protocol::MessageTokenUsage> {
        None
    }

    fn native_child_session(
        &self,
        _completion: &super::AcpToolCallCompletion,
        _tool_name: &str,
    ) -> Option<(protocol::SessionId, String)> {
        None
    }

    fn native_child_transcript<'a>(
        &'a self,
        _parent_session_id: &'a str,
        _workspace_root: &'a str,
        _tool_call_id: &'a str,
        _tool_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<NativeChildTranscript>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn usage_for_tool_completion<'a>(
        &'a self,
        _session_id: &'a str,
        _workspace_root: &'a str,
        _tool_call_id: &'a str,
    ) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async { None })
    }

    fn args_for_tool_request<'a>(
        &'a self,
        _session_id: &'a str,
        _workspace_root: &'a str,
        _tool_call_id: &'a str,
    ) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async { None })
    }

    fn result_for_tool_completion<'a>(
        &'a self,
        _session_id: &'a str,
        _workspace_root: &'a str,
        _tool_call_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn provider_message_id_for_tool<'a>(
        &'a self,
        _session_id: &'a str,
        _workspace_root: &'a str,
        _tool_call_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Metered per-request token usages recorded by the provider for this
    /// session, in chronological order. When `wait` is `Some(...)`, waits
    /// on provider storage events until the predicate is satisfied.
    fn request_usages_for_session<'a>(
        &'a self,
        _session_id: &'a str,
        _workspace_root: &'a str,
        _wait: Option<AcpRequestUsageWait>,
    ) -> BoxFuture<'a, Result<AcpRequestUsageSnapshot, String>> {
        Box::pin(async { Ok(AcpRequestUsageSnapshot::default()) })
    }

    /// Recovers original user-uploaded image attachments for a replayed user
    /// message when the ACP server's `session/load` omits image content blocks.
    /// Returns `(images, next_search_index)` after matching `expected_text`
    /// starting from `from_index`.
    fn user_message_images_for_replay<'a>(
        &'a self,
        _session_id: &'a str,
        _from_index: usize,
        _expected_text: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<protocol::ImageData>, usize), String>> {
        Box::pin(async move { Ok((Vec::new(), _from_index)) })
    }

    /// Optional user-facing warning produced while preparing session resources
    /// (for example, skipped skills), emitted once the ACP session starts.
    fn startup_warning(&self) -> Option<&str> {
        None
    }

    /// Extra environment for the agent process, merged over the spec's `env`.
    fn extra_env(&self) -> HashMap<String, String> {
        HashMap::new()
    }
}

/// Construct the adapter a launch profile asks for.
pub fn adapter_for_spec(spec: &AcpAgentSpec) -> Arc<dyn AcpAgentAdapter> {
    match spec.adapter {
        AcpAdapterId::Bob => Arc::new(crate::backend::bob::BobAdapter(spec.clone())),
        AcpAdapterId::Stock => Arc::new(super::adapters::stock::StockAdapter::new(spec.clone())),
        AcpAdapterId::Kiro => Arc::new(super::adapters::kiro::KiroAdapter::new(spec.clone())),
        AcpAdapterId::Grok => Arc::new(super::adapters::grok::GrokAdapter::new(spec.clone())),
        AcpAdapterId::Opencode => Arc::new(super::adapters::opencode::OpenCodeAdapter::new(
            spec.clone(),
        )),
        AcpAdapterId::Antigravity => Arc::new(
            super::adapters::antigravity::AntigravityAdapter::new(spec.clone()),
        ),
    }
}

pub(super) async fn adapter_for_session(
    spec: &AcpAgentSpec,
    config: &crate::backend::ResolvedSpawnConfig,
    storage_root: Option<&std::path::Path>,
    startup_mcp_servers: &[crate::backend::StartupMcpServer],
) -> Result<(Arc<dyn AcpAgentAdapter>, Option<String>), String> {
    if spec.adapter == AcpAdapterId::Opencode
        && config.access_mode == protocol::BackendAccessMode::ReadOnly
    {
        let adapter =
            super::adapters::opencode::OpenCodeAdapter::with_read_only_advisory(spec.clone())
                .await?;
        return Ok((
            Arc::new(adapter),
            crate::backend::render_spawn_instructions(config, false),
        ));
    }
    if spec.adapter == AcpAdapterId::Antigravity {
        let adapter = super::adapters::antigravity::AntigravityAdapter::for_session(
            spec.clone(),
            config,
            storage_root,
            startup_mcp_servers,
        )
        .await?;
        return Ok((
            Arc::new(adapter),
            crate::backend::render_combined_spawn_instructions(config),
        ));
    }
    Ok((
        adapter_for_spec(spec),
        crate::backend::render_combined_spawn_instructions(config),
    ))
}
