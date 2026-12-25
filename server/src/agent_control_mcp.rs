use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Json, Router, response::IntoResponse, routing::get};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use http_body::Body as _;
use protocol::{
    AGENT_CONTROL_DEFAULT_READ_LIMIT, AGENT_CONTROL_DEFAULT_READ_MAX_BYTES,
    AGENT_CONTROL_MAX_READ_LIMIT, AGENT_CONTROL_MAX_READ_MAX_BYTES, AgentControlReadDebugResult,
    AgentControlReadResult, AgentControlStatus, AgentId, AgentOrigin, BackendAccessMode,
    BackendCapacityState, BackendKind, CapacityReport, CustomAgentId, GitBranchName, ImageData,
    LaunchProfileEntry, LaunchProfileId, ProjectId, ProjectSource, SendMessagePayload,
    SpawnAgentParams, SpawnAgentPayload, SpawnCostHint, Team, TeamMember, TeamMemberBindingPayload,
    TeamMemberId, WorkbenchCreatePayload, WorkbenchRemovePayload, WorkflowSaveRequest,
    WorkflowSaveResponse, WorkflowTargetsResponse, cap_agent_control_events,
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{
        router::tool::ToolRouter,
        tool::{Extension, ToolCallContext},
        wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResult, Content, ListToolsResult, PaginatedRequestParams,
        ProgressNotificationParam, ProgressToken, ServerCapabilities, ServerInfo,
    },
    schemars,
    service::{Peer, RequestContext},
    tool, tool_router,
    transport::{
        StreamableHttpServerConfig,
        streamable_http_server::{
            session::local::LocalSessionManager, tower::StreamableHttpService,
        },
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use tokio::{
    sync::Notify,
    time::{Instant, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::host::{BaseRevision, CreatedWorkbench, HostHandle, HostStateLeaf};
use crate::store::settings::AgentControlSettings;
use crate::team_registry::team_preset_catalog;

pub const AGENT_CONTROL_AGENT_ID_HEADER: &str = "x-tyde-agent-id";
pub const AGENT_CONTROL_MCP_SERVER_NAME: &str = "tyde-agent-control";
pub const AGENT_CONTROL_AWAIT_MCP_SERVER_NAME: &str = "tyde-agent-await";
pub(crate) const SKILL_GUIDANCE: &str = "All roles may install and edit Tyde skills without Root. Skill edits (via MCP or directly in SKILL.md) and skill index refreshes are not Tyde configuration changes. Read-only restrictions still apply.";

pub(crate) fn tyde_permissions_guidance(role: protocol::AgentTydePermissions) -> String {
    let guidance = match role {
        protocol::AgentTydePermissions::Agent => {
            "Tyde permissions: Agent. Control only your own sub-agents. Assigned team reports count as owned sub-agents. Do not message or interrupt peers or parents, coordinate their builds or commits, or change Tyde configuration. Report results by finishing your turn; your parent reads or awaits them. Human-created does not mean Orchestrator. Do not promote yourself or another agent unless the human explicitly asks."
        }
        protocol::AgentTydePermissions::Orchestrator => {
            "Tyde permissions: Tyde Orchestrator. You may control any agent on this Tyde host, and add new steering, agent presets, or review aspects for self-improvement. Never edit or remove existing steering, presets, aspects, or other Tyde settings, including remote access, authentication, or host pairing. Do not promote yourself or another agent unless the human explicitly asks. New children default to Agent."
        }
        protocol::AgentTydePermissions::Root => {
            "Tyde permissions: Root. You may use any Tyde control, including creating, renaming, and removing projects and their roots, and editing and removing steering, review aspects, agent presets, and other configuration, to carry out the human's request. Read current state before changing it and report what changed. New children default to Agent; do not change their role unless the human explicitly asks."
        }
    };
    format!("{guidance} {SKILL_GUIDANCE}")
}

pub(crate) async fn current_permissions_response(
    host: &HostHandle,
    caller: Option<&AgentId>,
) -> Result<serde_json::Value, String> {
    let role = host.tyde_permissions_for_caller(caller).await?;
    Ok(json!({"tyde_permissions": role, "guidance": tyde_permissions_guidance(role)}))
}

pub(crate) const TYDE_PERMISSIONS_INSTRUCTIONS: &str = "Tyde permissions are assigned by the human, independent of who created an agent or its parent. Before controlling Tyde, read current permissions using the attached server's self-query (tyde_get_permissions on agent-control; tyde_config_get_permissions on config) and obey its current role guidance. Ordinary agents work on their own task and children, not sideways build/commit coordination. Role changes are metadata, not steering entries or permission to interrupt anyone. Use tyde_request_permissions to ask the human for a different Tyde permission mode when needed. This guidance does not grant operating-system privileges or waive confirmations.";

fn agent_control_tool_allowed(
    capabilities: &protocol::types::AgentControlMcpCapabilities,
    tool: &str,
) -> bool {
    match capabilities.scope {
        protocol::types::AgentControlMcpScope::Disabled => false,
        protocol::types::AgentControlMcpScope::Delegation => true,
        protocol::types::AgentControlMcpScope::ReviewOnly => matches!(
            tool,
            "tyde_get_permissions"
                | "tyde_review"
                | "tyde_preview_review"
                | "tyde_list_reviews"
                | "tyde_list_review_findings"
                | "tyde_read_review_finding"
                | "tyde_edit_review_comment"
                | "tyde_resolve_review_findings"
                | "tyde_review_history"
        ),
    }
}

fn agent_control_tool_denial(
    capabilities: &protocol::types::AgentControlMcpCapabilities,
) -> String {
    match capabilities.scope {
        protocol::types::AgentControlMcpScope::Disabled => {
            "Tyde agent-control MCP is disabled in host settings".to_owned()
        }
        protocol::types::AgentControlMcpScope::ReviewOnly => format!(
            "Tyde sub-agent depth limit of {} reached at root-inclusive depth {}; only self-permission and configured review tools are available",
            capabilities.max_depth, capabilities.depth,
        ),
        protocol::types::AgentControlMcpScope::Delegation => {
            "Tool is not available on this agent-control MCP endpoint".to_owned()
        }
    }
}

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:0";
const AWAIT_TOOL_PROGRESS_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct AgentControlMcpHandle {
    pub url: String,
    pub await_url: String,
    pub tychat_url: String,
    credentials: AgentControlCredentialAuthority,
    active_await_requests: Arc<AtomicUsize>,
    await_request_cancellations: Arc<Mutex<HashMap<AgentId, HashMap<Uuid, CancellationToken>>>>,
    active_send_requests: Arc<AtomicUsize>,
    hold_send_requests: Arc<AtomicBool>,
    send_release: Arc<Notify>,
    await_expiration: CancellationToken,
}

#[derive(Clone)]
pub struct AgentControlMcpCaller {
    pub url: String,
    pub await_url: String,
    pub authorization: String,
}

impl std::fmt::Debug for AgentControlMcpCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentControlMcpCaller")
            .field("url", &self.url)
            .field("await_url", &self.await_url)
            .field("authorization", &"<redacted>")
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct AgentControlCredentialAuthority {
    secret: Arc<[u8; 32]>,
}

impl std::fmt::Debug for AgentControlCredentialAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentControlCredentialAuthority")
            .finish_non_exhaustive()
    }
}

impl AgentControlCredentialAuthority {
    fn new() -> Self {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut secret = [0_u8; 32];
        secret[..16].copy_from_slice(first.as_bytes());
        secret[16..].copy_from_slice(second.as_bytes());
        Self {
            secret: Arc::new(secret),
        }
    }

    fn issue(&self, agent_id: &AgentId) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.as_ref())
            .expect("HMAC-SHA256 accepts a 32-byte key");
        mac.update(agent_id.0.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("v1.{}.{signature}", agent_id.0)
    }

    fn verify(&self, token: &str) -> Result<AgentId, String> {
        let mut parts = token.split('.');
        let version = parts.next();
        let agent_id = parts.next();
        let signature = parts.next();
        if version != Some("v1") || parts.next().is_some() {
            return Err("invalid agent-control bearer credential".to_owned());
        }
        let agent_id =
            agent_id.ok_or_else(|| "invalid agent-control bearer credential".to_owned())?;
        let signature = signature
            .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
            .ok_or_else(|| "invalid agent-control bearer credential".to_owned())?;
        let agent_id = parse_agent_id(agent_id)
            .map_err(|_| "invalid agent-control bearer credential".to_owned())?;
        let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.as_ref())
            .expect("HMAC-SHA256 accepts a 32-byte key");
        mac.update(agent_id.0.as_bytes());
        mac.verify_slice(&signature)
            .map_err(|_| "invalid agent-control bearer credential".to_owned())?;
        Ok(agent_id)
    }
}

impl AgentControlMcpHandle {
    pub(crate) fn authenticate(
        &self,
        parts: &axum::http::request::Parts,
    ) -> Result<Option<AgentId>, String> {
        authenticated_caller_from_parts(&self.credentials, parts)
    }

    pub(crate) fn disabled() -> Self {
        Self {
            url: String::new(),
            await_url: String::new(),
            tychat_url: String::new(),
            credentials: AgentControlCredentialAuthority::new(),
            active_await_requests: Arc::new(AtomicUsize::new(0)),
            await_request_cancellations: Arc::new(Mutex::new(HashMap::new())),
            active_send_requests: Arc::new(AtomicUsize::new(0)),
            hold_send_requests: Arc::new(AtomicBool::new(false)),
            send_release: Arc::new(Notify::new()),
            await_expiration: CancellationToken::new(),
        }
    }

    pub(crate) fn caller(&self, agent_id: &AgentId) -> AgentControlMcpCaller {
        AgentControlMcpCaller {
            url: self.url.clone(),
            await_url: self.await_url.clone(),
            authorization: format!("Bearer {}", self.credentials.issue(agent_id)),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn active_await_request_count(&self) -> usize {
        self.active_await_requests.load(Ordering::Acquire)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn active_send_request_count(&self) -> usize {
        self.active_send_requests.load(Ordering::Acquire)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn hold_send_requests(&self, hold: bool) {
        self.hold_send_requests.store(hold, Ordering::Release);
        if !hold {
            self.send_release.notify_waiters();
        }
    }

    pub(crate) fn expire_await_requests(&self) {
        self.await_expiration.cancel();
    }

    pub(crate) fn cancel_await_requests_for(&self, agent_id: &AgentId) {
        let requests = self
            .await_request_cancellations
            .lock()
            .expect("agent await cancellation registry poisoned")
            .remove(agent_id);
        for cancellation in requests.into_iter().flat_map(HashMap::into_values) {
            cancellation.cancel();
        }
    }
}

struct ActiveAwaitRequestGuard(Arc<AtomicUsize>);

struct AgentAwaitCancellationGuard {
    registry: Arc<Mutex<HashMap<AgentId, HashMap<Uuid, CancellationToken>>>>,
    agent_id: AgentId,
    request_id: Uuid,
}

impl AgentAwaitCancellationGuard {
    fn register(
        registry: Arc<Mutex<HashMap<AgentId, HashMap<Uuid, CancellationToken>>>>,
        agent_id: AgentId,
    ) -> (Self, CancellationToken) {
        let request_id = Uuid::new_v4();
        let cancellation = CancellationToken::new();
        registry
            .lock()
            .expect("agent await cancellation registry poisoned")
            .entry(agent_id.clone())
            .or_default()
            .insert(request_id, cancellation.clone());
        (
            Self {
                registry,
                agent_id,
                request_id,
            },
            cancellation,
        )
    }
}

impl Drop for AgentAwaitCancellationGuard {
    fn drop(&mut self) {
        let mut registry = self
            .registry
            .lock()
            .expect("agent await cancellation registry poisoned");
        let remove_agent = registry.get_mut(&self.agent_id).is_some_and(|requests| {
            requests.remove(&self.request_id);
            requests.is_empty()
        });
        if remove_agent {
            registry.remove(&self.agent_id);
        }
    }
}

impl ActiveAwaitRequestGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

struct ActiveSendRequestGuard(Arc<AtomicUsize>);

impl ActiveSendRequestGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for ActiveSendRequestGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for ActiveAwaitRequestGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentControlMcpSurface {
    Control,
    Await,
}

impl AgentControlMcpSurface {
    fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Await => "await",
        }
    }
}

/// Opt-in, content-free discovery diagnostics: correlation numbers, hashed
/// caller references, outcome classes, counts and durations only.
const DISCOVERY_TRACE_TARGET: &str = "tyde_mcp_discovery";

/// The agent-control discovery context of one registered agent. The registry
/// publishes it before the agent's actor starts and retracts it on removal.
/// `start` is the agent's own start-payload watch, so acknowledged role
/// changes are visible to the next discovery request.
#[derive(Clone)]
pub(crate) struct AgentControlDiscoveryEntry {
    pub(crate) start: tokio::sync::watch::Receiver<protocol::AgentStartPayload>,
    pub(crate) parent_agent_id: Option<AgentId>,
    pub(crate) scope: AgentControlDiscoveryScope,
}

/// A swarm's workspace policy cannot change for existing sessions, so it is
/// bound once at spawn.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AgentControlDiscoveryScope {
    Ordinary,
    Swarm(protocol::SwarmWorkspacePolicy),
}

pub(crate) type AgentControlDiscoveryCatalog = HashMap<AgentId, AgentControlDiscoveryEntry>;

/// The authoritative published state `tools/list` reads. Discovery never
/// waits on the host state owner; board discovery reads its storage leaf, and invocation still
/// re-checks live authority.
#[derive(Clone)]
pub(crate) struct AgentControlDiscovery {
    board: crate::board::BoardHandle,
    projects: Arc<crate::host::ProjectCatalogHandle>,
    agents: tokio::sync::watch::Receiver<AgentControlDiscoveryCatalog>,
    settings: tokio::sync::watch::Receiver<settings_model::HostSettings>,
}

struct DiscoveredCaller {
    scope: AgentControlDiscoveryScope,
    capabilities: protocol::types::AgentControlMcpCapabilities,
    subagent: bool,
}

#[derive(Clone, Copy)]
enum DiscoveryFailure {
    AgentsClosed,
    SettingsClosed,
    NotRegistered,
    DepthUnknown,
}

impl DiscoveryFailure {
    fn as_str(self) -> &'static str {
        match self {
            Self::AgentsClosed => "agents_closed",
            Self::SettingsClosed => "settings_closed",
            Self::NotRegistered => "not_registered",
            Self::DepthUnknown => "depth_unknown",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::AgentsClosed => {
                "Tyde agent-control discovery is unavailable: the agent registry publication closed"
            }
            Self::SettingsClosed => {
                "Tyde agent-control discovery is unavailable: the host settings publication closed"
            }
            Self::NotRegistered => "The calling agent is not registered with this Tyde host",
            Self::DepthUnknown => "Cannot determine the caller's Tyde agent depth",
        }
    }
}

impl AgentControlDiscovery {
    pub(crate) fn new(
        board: crate::board::BoardHandle,
        projects: Arc<crate::host::ProjectCatalogHandle>,
        agents: tokio::sync::watch::Receiver<AgentControlDiscoveryCatalog>,
        settings: tokio::sync::watch::Receiver<settings_model::HostSettings>,
    ) -> Self {
        Self {
            board,
            projects,
            agents,
            settings,
        }
    }

    async fn board_tools(&self, caller: Option<&AgentId>) -> Result<Vec<&'static str>, String> {
        let Some(caller) = caller else {
            return Ok(vec![]);
        };
        let start = {
            let agents = self.agents.borrow();
            let entry = agents.get(caller).ok_or("board caller is not registered")?;
            entry.start.borrow().clone()
        };
        if start.parent_agent_id.is_some() {
            return Ok(vec![]);
        }
        let Some(project_id) = start.project_id else {
            return Ok(vec![]);
        };
        let project = self
            .projects
            .get(&project_id)
            .ok_or("board project not found")?;
        let project_id = project.parent_project_id().cloned().unwrap_or(project.id);
        let mut names = vec![];
        if self.board.customized(project_id).await? {
            names.extend(["tyde_board_read", "tyde_board_move", "tyde_await_board"]);
        }
        if start.tyde_permissions != protocol::AgentTydePermissions::Agent {
            names.push("tyde_board_lanes");
        }
        Ok(names)
    }

    fn tiers_enabled(&self) -> Result<bool, DiscoveryFailure> {
        if self.settings.has_changed().is_err() {
            return Err(DiscoveryFailure::SettingsClosed);
        }
        Ok(self.settings.borrow().complexity_tiers_enabled)
    }

    fn caller(&self, caller: &AgentId) -> Result<DiscoveredCaller, DiscoveryFailure> {
        if self.agents.has_changed().is_err() {
            return Err(DiscoveryFailure::AgentsClosed);
        }
        if self.settings.has_changed().is_err() {
            return Err(DiscoveryFailure::SettingsClosed);
        }
        let (entry, depth) = {
            let catalog = self.agents.borrow();
            let entry = catalog
                .get(caller)
                .cloned()
                .ok_or(DiscoveryFailure::NotRegistered)?;
            let depth = catalog_depth(&catalog, caller).ok_or(DiscoveryFailure::DepthUnknown)?;
            (entry, depth)
        };
        let (origin, subagent) = {
            let start = entry.start.borrow();
            (
                start.origin,
                start.parent_agent_id.is_some()
                    && start.tyde_permissions == protocol::AgentTydePermissions::Agent,
            )
        };
        let settings = AgentControlSettings::of(&self.settings.borrow());
        let capabilities = crate::host::agent_control_mcp_capabilities_for(
            settings.enabled || origin == AgentOrigin::Tychat,
            settings.max_depth,
            depth,
        );
        Ok(DiscoveredCaller {
            scope: entry.scope,
            capabilities,
            subagent,
        })
    }
}

/// Root-inclusive depth over published parent links; `None` for a missing
/// ancestor or a cycle, exactly like the registry's own depth walk.
fn catalog_depth(catalog: &AgentControlDiscoveryCatalog, agent_id: &AgentId) -> Option<u8> {
    let mut current = agent_id;
    let mut depth = 1_u8;
    let mut visited = std::collections::HashSet::new();
    loop {
        if !visited.insert(current.clone()) {
            return None;
        }
        let entry = catalog.get(current)?;
        let Some(parent_agent_id) = entry.parent_agent_id.as_ref() else {
            return Some(depth);
        };
        depth = depth.checked_add(1)?;
        current = parent_agent_id;
    }
}

fn discovery_caller_ref(caller: &AgentId) -> String {
    use sha2::Digest;
    let digest = Sha256::digest(caller.0.as_bytes());
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Correlates an MCP HTTP exchange with the handler that served it.
#[derive(Clone, Copy, Debug)]
struct McpHttpExchange(u64);

static NEXT_MCP_HTTP_EXCHANGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

async fn trace_mcp_http_exchange(
    axum::extract::State(surface): axum::extract::State<AgentControlMcpSurface>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let exchange = NEXT_MCP_HTTP_EXCHANGE.fetch_add(1, Ordering::Relaxed);
    request.extensions_mut().insert(McpHttpExchange(exchange));
    let method = match *request.method() {
        axum::http::Method::GET => "get",
        axum::http::Method::POST => "post",
        axum::http::Method::DELETE => "delete",
        _ => "other",
    };
    let mut exchange_trace = McpHttpExchangeTrace {
        exchange,
        surface: surface.as_str(),
        started: Instant::now(),
        stage: "head",
    };
    tracing::debug!(
        target: DISCOVERY_TRACE_TARGET,
        event = "http_received",
        exchange,
        surface = surface.as_str(),
        method,
    );
    let response = next.run(request).await;
    tracing::debug!(
        target: DISCOVERY_TRACE_TARGET,
        event = "http_head",
        exchange,
        surface = surface.as_str(),
        status = response.status().as_u16(),
        elapsed_us = exchange_trace.started.elapsed().as_micros() as u64,
    );
    exchange_trace.stage = "body";
    response.map(|inner| {
        axum::body::Body::new(TracedMcpBody {
            inner,
            exchange_trace,
        })
    })
}

/// Reports whether a response finished, failed, or was dropped by the
/// transport before completion.
struct McpHttpExchangeTrace {
    exchange: u64,
    surface: &'static str,
    started: Instant,
    stage: &'static str,
}

impl McpHttpExchangeTrace {
    fn finish(&mut self, outcome: &'static str) {
        if self.stage == "finished" {
            return;
        }
        tracing::debug!(
            target: DISCOVERY_TRACE_TARGET,
            event = "http_finished",
            exchange = self.exchange,
            surface = self.surface,
            stage = self.stage,
            outcome,
            elapsed_us = self.started.elapsed().as_micros() as u64,
        );
        self.stage = "finished";
    }
}

impl Drop for McpHttpExchangeTrace {
    fn drop(&mut self) {
        self.finish("dropped");
    }
}

struct TracedMcpBody {
    inner: axum::body::Body,
    exchange_trace: McpHttpExchangeTrace,
}

impl http_body::Body for TracedMcpBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let polled = std::pin::Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            std::task::Poll::Ready(None) => this.exchange_trace.finish("completed"),
            std::task::Poll::Ready(Some(Err(_))) => this.exchange_trace.finish("errored"),
            _ if this.inner.is_end_stream() => this.exchange_trace.finish("completed"),
            _ => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for TracedMcpBody {
    fn drop(&mut self) {
        if self.inner.is_end_stream() {
            self.exchange_trace.finish("completed");
        }
    }
}

fn trace_list_tools_result(
    exchange: Option<u64>,
    surface: AgentControlMcpSurface,
    received: Instant,
    outcome: &'static str,
    caller_ref: Option<&str>,
    tool_count: Option<usize>,
) {
    tracing::debug!(
        target: DISCOVERY_TRACE_TARGET,
        event = "list_tools_result",
        exchange,
        surface = surface.as_str(),
        outcome,
        caller_ref,
        tool_count,
        elapsed_us = received.elapsed().as_micros() as u64,
    );
}

#[derive(Clone)]
struct TydeAgentControlMcpServer {
    host: HostHandle,
    credentials: AgentControlCredentialAuthority,
    discovery: AgentControlDiscovery,
    surface: AgentControlMcpSurface,
    active_await_requests: Arc<AtomicUsize>,
    await_request_cancellations: Arc<Mutex<HashMap<AgentId, HashMap<Uuid, CancellationToken>>>>,
    active_send_requests: Arc<AtomicUsize>,
    hold_send_requests: Arc<AtomicBool>,
    send_release: Arc<Notify>,
    await_expiration: CancellationToken,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BackendKindInput {
    Kiro,
    Claude,
    Codex,
    Antigravity,
    Hermes,
    Grok,
    Bob,
    Opencode,
    Muse,
}

impl From<BackendKindInput> for BackendKind {
    fn from(value: BackendKindInput) -> Self {
        match value {
            BackendKindInput::Kiro => Self::Kiro,
            BackendKindInput::Claude => Self::Claude,
            BackendKindInput::Codex => Self::Codex,
            BackendKindInput::Antigravity => Self::Antigravity,
            BackendKindInput::Hermes => Self::Hermes,
            BackendKindInput::Grok => Self::Grok,
            BackendKindInput::Bob => Self::Bob,
            BackendKindInput::Opencode => Self::Opencode,
            BackendKindInput::Muse => Self::Muse,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BackendAccessModeInput {
    Unrestricted,
    ReadOnly,
}

impl From<BackendAccessModeInput> for BackendAccessMode {
    fn from(value: BackendAccessModeInput) -> Self {
        match value {
            BackendAccessModeInput::Unrestricted => Self::Unrestricted,
            BackendAccessModeInput::ReadOnly => Self::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CostHintInput {
    Low,
    Med,
    High,
}

impl From<CostHintInput> for SpawnCostHint {
    fn from(value: CostHintInput) -> Self {
        match value {
            CostHintInput::Low => Self::Low,
            CostHintInput::Med => Self::Medium,
            CostHintInput::High => Self::High,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SpawnAgentToolInput {
    /// Absolute roots for the child.
    #[serde(default)]
    workspace_roots: Vec<String>,
    #[serde(alias = "task")]
    prompt: String,
    launch_profile_id: Option<String>,
    backend_kind: Option<BackendKindInput>,
    #[schemars(skip)]
    parent_agent_id: Option<String>,
    /// An opaque UUID returned by tyde_list_workbenches. Never derive this from
    /// a directory name or path.
    project_id: Option<String>,
    name: Option<String>,
    /// Task complexity. `low`: trivial task that needs no real reasoning —
    /// runs on a cheaper/faster configuration. `high`: extremely complex
    /// task — runs on the most capable configuration. Omit for normal tasks.
    cost_hint: Option<CostHintInput>,
    access_mode: Option<BackendAccessModeInput>,
    /// Agent type: a custom agent id from tyde_list_launch_options. The child
    /// runs with that agent's instructions, so the prompt carries only the
    /// task. Omit for a plain agent.
    custom_agent_id: Option<String>,
    /// Top-level agents only: create an independent top-level agent instead
    /// of your child. Supply a project_id from tyde_list_workbenches with
    /// global=true, or absolute workspace_roots; nothing is inherited from you.
    #[serde(default)]
    global: bool,
    // OpenCode decorates MCP calls that resemble its native task tool with
    // these fields even though they are absent from the advertised schema.
    #[serde(default)]
    #[schemars(skip)]
    command: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    description: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    subagent_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct AwaitAgentsToolInput {
    /// One or more non-empty direct child agent IDs. Pass every child whose
    /// transition to idle, awaiting_user, or failed should wake this wait.
    #[schemars(length(min = 1), inner(length(min = 1)))]
    agent_ids: Vec<String>,
    /// Top-level agents only: target any other live agent on this host,
    /// including other top-level agents, instead of only your direct children.
    #[serde(default)]
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct AgentIdToolInput {
    agent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadAgentToolInput {
    agent_id: String,
    /// Top-level agents only: target any other live agent on this host,
    /// including other top-level agents, instead of only your direct children.
    #[serde(default)]
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListWorkbenchesToolInput {
    /// Top-level agents only: list every project and workbench on this host
    /// instead of only yours, for global spawns.
    #[serde(default)]
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListAgentsToolInput {
    /// Top-level agents only: list every live agent on this host instead of
    /// only your direct children.
    #[serde(default)]
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadAgentDebugToolInput {
    agent_id: String,
    after_seq: Option<u64>,
    limit: Option<u32>,
    max_bytes: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendAgentMessageToolInput {
    #[schemars(length(min = 1))]
    agent_id: String,
    #[schemars(length(min = 1))]
    message: String,
    /// Interrupt active work and send next. False steers into the running turn
    /// natively, or cancels it and sends next when steering is unsupported.
    #[serde(default)]
    interrupt: bool,
    /// Top-level agents only: target any other live agent on this host,
    /// including other top-level agents, instead of only your direct children.
    #[serde(default)]
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TeamMessageMemberToolInput {
    member_id: String,
    message: String,
    images: Option<Vec<TeamMessageImageInput>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TeamMessageImageInput {
    media_type: String,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct EmptyToolInput {}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateWorkbenchToolInput {
    parent_project_id: String,
    branch: String,
    name: Option<String>,
    base_ref: Option<String>,
    #[serde(default)]
    action: protocol::WorkbenchCreateAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct MoveProjectToolInput {
    /// Existing host project ID; null or omitted moves to Home without changing roots.
    project_id: Option<String>,
    /// Omit to move yourself at the end of this turn; controlled agents must be idle.
    agent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveWorkbenchToolInput {
    project_id: String,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RecoverWorkbenchToolInput {
    operation: String,
    parent_project_id: String,
}

#[derive(Debug, Serialize)]
struct CreateWorkbenchResult {
    project_id: String,
    name: String,
    branch: String,
    parent_project_id: String,
    roots: Vec<CreatedWorkbenchRootResult>,
    environment: protocol::WorkbenchEnvironment,
    entry_scheduled: bool,
}

#[derive(Debug, Serialize)]
struct CreatedWorkbenchRootResult {
    parent_root: String,
    worktree_root: String,
    base_commit: String,
    parent_root_dirty: bool,
}

#[derive(Debug, Serialize)]
struct ListWorkbenchesResult {
    caller_project_id: Option<String>,
    projects: Vec<ProjectOverview>,
    interrupted_creations: Vec<protocol::WorkbenchCreationIntent>,
}

#[derive(Debug, Serialize)]
struct ProjectOverview {
    project_id: String,
    name: String,
    kind: ProjectKindOutput,
    parent_project_id: Option<String>,
    branch: Option<String>,
    workspace_roots: Vec<String>,
    environment: protocol::WorkbenchEnvironment,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectKindOutput {
    Standalone,
    Workbench,
}

#[derive(Debug, Serialize)]
pub(crate) struct SpawnAgentResult {
    pub agent_id: AgentId,
    pub project_id: Option<ProjectId>,
    name: String,
    status: AgentControlStatus,
    agent_control: protocol::types::AgentControlMcpCapabilities,
}

#[derive(Debug, Serialize)]
struct AwaitAgentStatus {
    agent_id: String,
    status: AgentControlStatus,
}

#[derive(Debug, Serialize)]
pub(crate) struct AwaitAgentsResult {
    ready: Vec<AwaitAgentStatus>,
    still_thinking: Vec<AwaitAgentStatus>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListLaunchOptionsResult {
    enabled_backends: Vec<BackendKind>,
    default_backend: Option<BackendKind>,
    complexity_tiers_enabled: bool,
    launch_profiles: Vec<AgentLaunchProfileOption>,
    default_launch_profile_id: Option<String>,
    launch_profile_preference: Vec<String>,
    backend_limits: Vec<BackendKnownLimits>,
    custom_agents: Vec<CustomAgentOption>,
}

#[derive(Debug, Serialize)]
struct CustomAgentOption {
    hidden: bool,
    id: String,
    name: String,
    description: String,
}

#[derive(Debug, Serialize)]
struct BackendKnownLimits {
    backend_kind: BackendKind,
    report: CapacityReport,
    retrieved_at_ms: u64,
}

#[derive(Debug, Serialize)]
struct AgentLaunchProfileOption {
    id: String,
    label: String,
    description: Option<String>,
    backend_kind: BackendKind,
}

#[derive(Clone)]
struct AwaitProgressReporter {
    peer: Peer<RoleServer>,
    progress_token: ProgressToken,
    interval: Duration,
}

impl AwaitProgressReporter {
    fn from_context(context: &RequestContext<RoleServer>) -> Option<Self> {
        context
            .meta
            .get_progress_token()
            .map(|progress_token| Self {
                peer: context.peer.clone(),
                progress_token,
                interval: AWAIT_TOOL_PROGRESS_INTERVAL,
            })
    }

    async fn notify(&self, progress: f64, still_thinking_count: usize) {
        let message = format!("Waiting for {still_thinking_count} Tyde agent(s)");
        let _ = self
            .peer
            .notify_progress(ProgressNotificationParam {
                progress_token: self.progress_token.clone(),
                progress,
                total: None,
                message: Some(message),
            })
            .await;
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct AgentOverview {
    agent_id: String,
    name: String,
    backend_kind: BackendKind,
    origin: AgentOrigin,
    tyde_permissions: protocol::AgentTydePermissions,
    status: AgentControlStatus,
    workspace_roots: Vec<String>,
    parent_agent_id: Option<String>,
    project_id: Option<String>,
    created_at_ms: u64,
}

#[derive(Debug, Serialize)]
struct TeamDescribeResult {
    team: Team,
    members: Vec<TeamDescribeMember>,
}

#[derive(Debug, Serialize)]
struct TeamDescribeMember {
    member: TeamMember,
    profile: Option<TeamProfileSummary>,
    custom_agent: Option<TeamCustomAgentSummary>,
    binding: TeamMemberBindingPayload,
}

#[derive(Debug, Serialize)]
struct TeamProfileSummary {
    role_preset: Option<String>,
    personality_preset: Option<String>,
    traits: Vec<String>,
}

#[derive(Debug, Serialize)]
struct TeamCustomAgentSummary {
    id: CustomAgentId,
    name: String,
    description: String,
}

#[derive(Debug, Serialize)]
struct TeamMessageMemberResult {
    member_id: String,
    agent_id: String,
    queued: bool,
}

#[derive(Debug, Serialize)]
struct TeamToolError {
    code: TeamToolErrorCode,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum TeamToolErrorCode {
    Authorization,
    Conflict,
}

#[derive(Debug, Serialize)]
struct AwaitToolError {
    code: AwaitToolErrorCode,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AwaitToolErrorCode {
    HostStopping,
}

#[derive(Debug)]
pub(crate) enum AwaitToolFailure {
    HostStopping,
    Message(String),
}

impl From<String> for AwaitToolFailure {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl AwaitToolFailure {
    pub(crate) fn into_tool_result(self, tool_name: &str) -> Result<CallToolResult, McpError> {
        match self {
            Self::HostStopping => err_json(AwaitToolError {
                code: AwaitToolErrorCode::HostStopping,
                message: format!(
                    "{tool_name} did not complete: the Tyde host is stopping to restart. Call {tool_name} again after the host restarts."
                ),
            }),
            Self::Message(message) => Ok(err_text(message)),
        }
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
}

fn ok_json<T: Serialize>(value: T) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![Content::json(value)?]))
}

fn err_text(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(message.into())])
}

fn err_json<T: Serialize>(value: T) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![Content::json(value)?]))
}

fn claimed_agent_id_from_parts(
    parts: &axum::http::request::Parts,
) -> Result<Option<AgentId>, String> {
    let header_agent_id = parts
        .headers
        .get(AGENT_CONTROL_AGENT_ID_HEADER)
        .map(|value| {
            value
                .to_str()
                .map_err(|_| "x-tyde-agent-id header must be UTF-8".to_owned())
                .and_then(|value| parse_agent_id(value.trim()))
        })
        .transpose()?;

    let target = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let (_, query_agent_id) = split_request_target(target)?;
    match (header_agent_id, query_agent_id) {
        (Some(header), Some(query)) if header != query => {
            Err("x-tyde-agent-id header does not match agent_id query parameter".to_owned())
        }
        (Some(agent_id), _) | (_, Some(agent_id)) => Ok(Some(agent_id)),
        (None, None) => Ok(None),
    }
}

pub(crate) fn authenticated_caller_from_parts(
    credentials: &AgentControlCredentialAuthority,
    parts: &axum::http::request::Parts,
) -> Result<Option<AgentId>, String> {
    let claimed_agent_id = claimed_agent_id_from_parts(parts)?;
    let authorization = parts.headers.get(axum::http::header::AUTHORIZATION);
    let Some(authorization) = authorization else {
        if claimed_agent_id.is_some() {
            return Err("agent identity requires an agent-control bearer credential".to_owned());
        }
        return Ok(None);
    };
    let authorization = authorization
        .to_str()
        .map_err(|_| "authorization header must be UTF-8".to_owned())?;
    let token = authorization
        .strip_prefix("Bearer ")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "authorization header must contain a Bearer credential".to_owned())?;
    let authenticated_agent_id = credentials.verify(token.trim())?;
    if claimed_agent_id
        .as_ref()
        .is_some_and(|claimed| claimed != &authenticated_agent_id)
    {
        return Err("agent identity header/query does not match bearer credential".to_owned());
    }
    Ok(Some(authenticated_agent_id))
}

async fn require_authenticated_caller(
    server: &TydeAgentControlMcpServer,
    parts: &axum::http::request::Parts,
    tool_name: &'static str,
) -> Result<AgentId, String> {
    let caller = authenticated_caller_from_parts(&server.credentials, parts)?
        .ok_or_else(|| format!("{tool_name} requires an agent-control bearer credential"))?;
    if matches!(
        tool_name,
        "tyde_board_read" | "tyde_board_move" | "tyde_board_lanes" | "tyde_await_board"
    ) && !server.host.board_tool_allowed(&caller, tool_name).await?
    {
        return Err("board tool is not enabled for this caller".into());
    }
    if server.host.agent_handle(&caller).await.is_none() {
        return Err("authenticated agent-control caller is not active".to_owned());
    }
    if server
        .host
        .is_swarm_agent(&caller)
        .await
        .map_err(|error| error.message)?
        && !swarm_tool_allowed(&server.host, &caller, tool_name).await?
    {
        return Err("Tool is outside the swarm workspace scope; child/workflow/review/team execution is not authorized".into());
    }
    Ok(caller)
}

async fn swarm_tool_allowed(
    host: &HostHandle,
    caller: &AgentId,
    tool_name: &str,
) -> Result<bool, String> {
    if !matches!(
        tool_name,
        "tyde_list_workbenches"
            | "tyde_create_workbench"
            | "tyde_remove_workbench"
            | "tyde_recover_workbench_creation"
    ) {
        return Ok(swarm_tool_allowed_for_policy(
            protocol::SwarmWorkspacePolicy::ReadOnly,
            tool_name,
        ));
    }
    let describe = host
        .describe_swarm_for_agent(caller.clone())
        .await
        .map_err(|error| error.message)?;
    Ok(swarm_tool_allowed_for_policy(
        describe.swarm.constraints.workspace_policy,
        tool_name,
    ))
}

fn swarm_tool_allowed_for_policy(policy: protocol::SwarmWorkspacePolicy, tool_name: &str) -> bool {
    matches!(
        tool_name,
        "tyde_swarm_describe"
            | "tyde_swarm_list_threads"
            | "tyde_swarm_read_summary"
            | "tyde_swarm_read_deltas"
            | "tyde_swarm_create_thread"
            | "tyde_swarm_update_thread"
            | "tyde_swarm_read_board"
            | "tyde_swarm_read_thread"
            | "tyde_swarm_read_image"
    ) || (matches!(
        policy,
        protocol::SwarmWorkspacePolicy::SharedHost {
            writable_consent: true
        } | protocol::SwarmWorkspacePolicy::SharedProject {
            writable_consent: true
        }
    ) && matches!(
        tool_name,
        "tyde_list_workbenches"
            | "tyde_create_workbench"
            | "tyde_remove_workbench"
            | "tyde_recover_workbench_creation"
    ))
}

async fn authorize_direct_children(
    host: &HostHandle,
    caller: &AgentId,
    targets: &[AgentId],
) -> Result<(), String> {
    let agents = host.list_agents().await;
    for target in targets {
        let authorized = agents.iter().any(|agent| {
            agent.agent_id == *target && agent.parent_agent_id.as_ref() == Some(caller)
        });
        if !authorized {
            return Err(format!(
                "authorization: agent_id {} is not a direct child of caller {}",
                target.0, caller.0
            ));
        }
    }
    Ok(())
}

async fn require_top_level_caller(host: &HostHandle, caller: &AgentId) -> Result<(), String> {
    if caller_is_subagent(host, caller).await? {
        return Err("authorization: global=true is only available to top-level agents; ordinary sub-agents manage only their own children; explicitly assigned Orchestrator or Root roles can use global tools".to_owned());
    }
    Ok(())
}

async fn caller_is_subagent(host: &HostHandle, caller: &AgentId) -> Result<bool, String> {
    let handle = host
        .agent_handle(caller)
        .await
        .ok_or_else(|| "authorization: caller is no longer live".to_owned())?;
    let start = handle.snapshot();
    let restricted = start.parent_agent_id.is_some()
        && start.tyde_permissions == protocol::AgentTydePermissions::Agent;
    tracing::debug!(origin = ?start.origin, has_parent = start.parent_agent_id.is_some(), restricted,
        "Evaluating global agent-control authority");
    Ok(restricted)
}

async fn authorize_global_targets(
    host: &HostHandle,
    caller: &AgentId,
    targets: &[AgentId],
) -> Result<(), String> {
    let agents = host.list_agents().await;
    for target in targets {
        if target == caller {
            return Err(format!(
                "authorization: agent_id {} is the caller itself",
                target.0
            ));
        }
        if !agents.iter().any(|agent| agent.agent_id == *target) {
            return Err(format!(
                "authorization: agent_id {} is not a live agent on this host",
                target.0
            ));
        }
    }
    Ok(())
}

async fn authorize_observed_agents(
    host: &HostHandle,
    caller: &AgentId,
    targets: &[AgentId],
) -> Result<(), String> {
    let agents = host.list_agents().await;
    for target in targets {
        let direct_child = agents.iter().any(|agent| {
            agent.agent_id == *target && agent.parent_agent_id.as_ref() == Some(caller)
        });
        if direct_child
            || host
                .team_manager_observes_report_agent(caller.clone(), target.clone())
                .await?
        {
            continue;
        }
        return Err(format!(
            "authorization: agent_id {} is not a direct child of caller {} or a report on a team it manages",
            target.0, caller.0
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewToolInput {
    /// Stable caller-chosen ID for this invocation. Repeat it to reattach after
    /// interruption, including when launch completed before the response arrived.
    request_id: String,
    #[serde(default)]
    mode: Option<protocol::ReviewMode>,
    #[serde(default)]
    scope: protocol::ReviewAiScope,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewPreviewInput {
    #[serde(default)]
    mode: Option<protocol::ReviewMode>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewPageInput {
    #[serde(default)]
    offset: usize,
    /// Required explicit bound, between 1 and 50 records.
    limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewFindingPageInput {
    review_id: protocol::ReviewId,
    #[serde(default)]
    offset: usize,
    limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewHistoryInput {
    review_id: protocol::ReviewId,
    #[serde(default)]
    offset: usize,
    limit: usize,
    #[serde(default)]
    text_offset: usize,
    /// Bound for each large text value, in characters (1–8192). Large values
    /// become {text,total_characters,next_offset}; repeat with text_offset.
    text_limit: usize,
}

pub(crate) fn review_history_items(
    review: &protocol::Review,
    text_offset: usize,
    text_limit: usize,
) -> Result<Vec<serde_json::Value>, McpError> {
    let mut items = Vec::new();
    for execution in &review.ai_reviewer.rounds {
        let mut detail = serde_json::to_value(execution)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let object = detail
            .as_object_mut()
            .ok_or_else(|| McpError::internal_error("Execution must be an object", None))?;
        object.remove("reviewers");
        object.remove("dispositions");
        items.push(json!({"kind": "execution", "execution": detail}));
        for reviewer in &execution.reviewers {
            let mut detail = serde_json::to_value(reviewer)
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            detail
                .as_object_mut()
                .ok_or_else(|| McpError::internal_error("Reviewer must be an object", None))?
                .remove("aspects");
            items.push(
                json!({"kind": "reviewer", "execution_id": execution.id, "reviewer": detail}),
            );
            for aspect in &reviewer.aspects {
                items.push(json!({"kind": "aspect", "execution_id": execution.id, "reviewer_id": reviewer.reviewer_id, "aspect": aspect}));
            }
        }
        for (finding_id, reason) in &execution.dispositions {
            items.push(json!({"kind": "disposition", "execution_id": execution.id, "finding_id": finding_id, "reason": reason}));
        }
    }
    for finding in &review.suggestions {
        let mut detail = serde_json::to_value(finding)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        detail
            .as_object_mut()
            .ok_or_else(|| McpError::internal_error("Finding must be an object", None))?
            .remove("audit");
        items.push(json!({"kind": "finding", "finding": detail}));
        for entry in &finding.audit {
            items.push(json!({"kind": "audit", "finding_id": finding.id, "entry": entry}));
        }
    }
    for item in &mut items {
        paginate_history_text(item, text_offset, text_limit);
    }
    Ok(items)
}

fn paginate_history_text(value: &mut serde_json::Value, offset: usize, limit: usize) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                paginate_history_text(value, offset, limit);
            }
        }
        serde_json::Value::Object(values) => {
            for (key, value) in values {
                if matches!(
                    key.as_str(),
                    "body"
                        | "previous_body"
                        | "reason"
                        | "instructions"
                        | "description"
                        | "name"
                        | "error"
                        | "rationale"
                        | "string"
                ) && let serde_json::Value::String(text) = value
                    && text.chars().count() > limit
                {
                    *value = text_page(text, offset, limit);
                } else {
                    paginate_history_text(value, offset, limit);
                }
            }
        }
        _ => {}
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadReviewFindingInput {
    review_id: protocol::ReviewId,
    finding_id: protocol::ReviewSuggestionId,
    /// Character offset in body and rationale. Each is paginated independently.
    #[serde(default)]
    offset: usize,
    /// Maximum characters per text field, between 1 and 8192.
    limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResolveReviewFindingsInput {
    review_id: protocol::ReviewId,
    dispositions: Vec<protocol::ReviewFindingDisposition>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditReviewCommentToolInput {
    review_id: protocol::ReviewId,
    finding_id: protocol::ReviewSuggestionId,
    body: String,
}

fn outstanding_count(review: &protocol::Review) -> usize {
    review
        .suggestions
        .iter()
        .filter(|s| s.state == protocol::ReviewSuggestionState::Pending)
        .count()
}

pub(crate) fn review_page(
    items: Vec<serde_json::Value>,
    offset: usize,
    limit: usize,
) -> Result<CallToolResult, McpError> {
    if !(1..=50).contains(&limit) || offset > items.len() {
        return Ok(err_text("Use limit 1–50 and offset within total"));
    }
    let total = items.len();
    let end = offset.saturating_add(limit).min(total);
    let page = &items[offset..end];
    // Never truncate serialized JSON. A pathological individual record requires
    // the text-paginated finding reader rather than an unbounded history replay.
    if serde_json::to_vec(page)
        .map_err(|e| McpError::internal_error(e.to_string(), None))?
        .len()
        > 1024 * 1024
    {
        return Ok(err_text(
            "Page exceeds 1 MiB; reduce limit or read finding text with tyde_read_review_finding",
        ));
    }
    ok_json(json!({ "items": page, "total": total, "next_offset": (end < total).then_some(end) }))
}

pub(crate) fn text_page(text: &str, offset: usize, limit: usize) -> serde_json::Value {
    let total = text.chars().count();
    let end = offset.saturating_add(limit).min(total);
    json!({ "text": text.chars().skip(offset).take(limit).collect::<String>(), "total_characters": total,
        "next_offset": (end < total).then_some(end) })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RequestPermissionsInput {
    /// Permission mode to request from the human.
    access: protocol::AgentTydePermissions,
    /// Why this task needs the different permission mode.
    reason: String,
}

#[tool_router]
impl TydeAgentControlMcpServer {
    #[tool(
        description = "Ask the human to change your Tyde permission mode. Shows a pinned approval tray and waits for their decision, with no automatic grant. The chosen mode lasts until the human changes it. Request only what this task needs; do not repeat a denied request. This does not grant OS privileges or change backend execution mode."
    )]
    async fn tyde_request_permissions(
        &self,
        Parameters(input): Parameters<RequestPermissionsInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let _active_request = ActiveAwaitRequestGuard::new(Arc::clone(&self.active_await_requests));
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_request_permissions").await {
                Ok(caller) => caller,
                Err(error) => return Ok(err_text(error)),
            };
        let Some(agent) = self.host.agent_handle(&caller).await else {
            return Ok(err_text("Agent is no longer live"));
        };
        let access = input.access;
        let (_cancellation_guard, host_cancellation) = AgentAwaitCancellationGuard::register(
            Arc::clone(&self.await_request_cancellations),
            caller.clone(),
        );
        let id = Uuid::new_v4();
        let request = agent.request_tyde_permissions(protocol::AgentTydePermissionRequest {
            id,
            access,
            reason: input.reason,
        });
        let reporter = AwaitProgressReporter::from_context(&context);
        tracing::info!(
            has_progress_token = reporter.is_some(),
            "Permission request human-decision wait started"
        );
        let mut progress_tick = tokio::time::interval(AWAIT_TOOL_PROGRESS_INTERVAL);
        progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut progress = 0.0;
        tokio::pin!(request);
        let result = loop {
            tokio::select! {
                biased;
                _ = self.await_expiration.cancelled() => break Err("Host stopped while awaiting permission decision".to_owned()),
                _ = host_cancellation.cancelled() => break Err("Permission request cancelled".to_owned()),
                _ = context.ct.cancelled() => break Err("Permission request cancelled".to_owned()),
                result = &mut request => break result,
                _ = progress_tick.tick(), if reporter.is_some() => {
                    if let Some(reporter) = &reporter {
                        progress += 1.0;
                        if let Err(error) = reporter.peer.notify_progress(ProgressNotificationParam {
                            progress_token: reporter.progress_token.clone(), progress, total: None,
                            message: Some("Waiting for the human permission-mode decision".to_owned()),
                        }).await {
                            break Err(format!("Cannot report pending permission decision: {error}"));
                        }
                    }
                }
            }
        };
        if result.is_err() {
            agent
                .cancel_tyde_permission_request(id)
                .await
                .map_err(|error| McpError::internal_error(error, None))?;
        }
        match result {
            Ok(()) => match current_permissions_response(&self.host, Some(&caller)).await {
                Ok(value) => ok_json(value),
                Err(error) => Ok(err_text(error)),
            },
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Read your own current human-assigned Tyde permissions and role guidance before using Tyde controls. Does not read or change host configuration or another agent's permissions.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_get_permissions(
        &self,
        Parameters(_input): Parameters<EmptyToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_get_permissions").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        match current_permissions_response(&self.host, Some(&caller)).await {
            Ok(value) => ok_json(value),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Inline returns all selected aspect guidance to you for self-review, without spawning agents or creating findings. Single reviewer forks your native session when your backend supports it; otherwise it starts a fresh reviewer on your backend/model without your context. Review team uses the configured source/layout schedule (per_aspect, per_reviewer, every_combination); Fork current agent sources follow the same rule. Reviewers are instructed not to edit files. Use tyde_preview_review to inspect the actual schedule. Non-inline modes event-wait for advisory completion without a local work timer. Returns only review_id, completed/incomplete/failed status, new_finding_count and outstanding_count. Completed means reviewers finished, not approval or coverage. Use a new request_id for a follow-up; repeat the same request_id to reattach after cancellation without starting duplicate work. Findings are never injected into chat. List outstanding findings, read details by ID, edit text without resolving, or batch-resolve with concrete reasons. Failures are never clean reviews. Working tree is default; committed_range requires exact root/base_oid/tip_oid. No commits or stashes are created."
    )]
    async fn tyde_review(
        &self,
        Parameters(input): Parameters<ReviewToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let _active_request = ActiveAwaitRequestGuard::new(Arc::clone(&self.active_await_requests));
        let caller = match require_authenticated_caller(self, &parts, "tyde_review").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        match self
            .host
            .agent_inline_review_guidance(&caller, input.mode, &input.scope)
            .await
        {
            Ok(Some(guidance)) => {
                return ok_json(
                    json!({"mode": "inline", "status": "guidance", "guidance": guidance}),
                );
            }
            Ok(None) => {}
            Err(error) => return Ok(err_text(error)),
        }
        let (_cancellation_guard, host_cancellation) = AgentAwaitCancellationGuard::register(
            Arc::clone(&self.await_request_cancellations),
            caller.clone(),
        );
        let wait = async {
            let review = self
                .host
                .request_agent_review(
                    caller.clone(),
                    input.request_id.clone(),
                    input.scope,
                    input.mode,
                )
                .await?;
            let execution_id = review
                .ai_reviewer
                .rounds
                .iter()
                .find(|r| {
                    r.requested_by.as_ref() == Some(&caller)
                        && r.request_id.as_ref() == Some(&input.request_id)
                })
                .map(|r| r.id.clone())
                .ok_or_else(|| "Requested review execution is missing".to_owned())?;
            let handle = self
                .host
                .agent_review_handle(&caller, Some(review.id))
                .await?;
            let mut result = await_review_execution(
                handle,
                caller.clone(),
                execution_id,
                AwaitProgressReporter::from_context(&context),
            )
            .await?;
            result.outstanding_count = self
                .host
                .project_reviews(review.project_id)
                .await?
                .iter()
                .map(outstanding_count)
                .sum();
            Ok::<_, String>(result)
        };
        let result = tokio::select! {
            biased;
            _ = self.await_expiration.cancelled() => Err(AwaitToolFailure::HostStopping),
            _ = host_cancellation.cancelled() => Err(AwaitToolFailure::Message("Review wait cancelled; repeat the same request_id to reattach".to_owned())),
            _ = context.ct.cancelled() => Err(AwaitToolFailure::Message("Review wait cancelled; repeat the same request_id to reattach".to_owned())),
            result = wait => result.map_err(AwaitToolFailure::from),
        };
        match result {
            Ok(result) => ok_json(result),
            Err(failure) => failure.into_tool_result("tyde_review"),
        }
    }

    #[tool(
        description = "Preview the server-owned review schedule and native fork capability for your current project/author session. Returns canonical configuration, assignments, counts and actionable unsupported reasons. Does not run a review or spend model tokens."
    )]
    async fn tyde_preview_review(
        &self,
        Parameters(input): Parameters<ReviewPreviewInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_preview_review").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let Some(project) = self.host.project_id_for_agent(&caller).await else {
            return Ok(err_text("Caller has no project"));
        };
        match self
            .host
            .review_plan(&project, Some(caller), input.mode)
            .await
        {
            Ok(plan) => ok_json(plan),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "List outstanding reviews in your project, with review IDs, honest execution status and counts across all prior findings. Explicit bounded pagination: limit 1–50; next_offset discloses remaining records. No history replay."
    )]
    async fn tyde_list_reviews(
        &self,
        Parameters(input): Parameters<ReviewPageInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_list_reviews").await {
            Ok(c) => c,
            Err(e) => return Ok(err_text(e)),
        };
        match self.host.agent_project_reviews(&caller).await {
            Ok(reviews) => review_page(reviews.iter().filter(|r| outstanding_count(r) > 0 || r.ai_reviewer.status == protocol::ReviewAiReviewerStatus::Running || r.ai_reviewer.status == protocol::ReviewAiReviewerStatus::Failed)
                .map(|r| json!({ "review_id": r.id, "status": r.ai_reviewer.status, "outstanding_count": outstanding_count(r), "error": r.ai_reviewer.error.as_ref().map(|e| e.chars().take(180).collect::<String>()), "error_is_excerpt": r.ai_reviewer.error.as_ref().is_some_and(|e| e.chars().count() > 180) })).collect(), input.offset, input.limit),
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(
        description = "List every currently outstanding finding in a project review, including earlier executions. Returns IDs, location, severity and short text summaries, with total and next_offset. limit 1–50; use tyde_read_review_finding for full text."
    )]
    async fn tyde_list_review_findings(
        &self,
        Parameters(input): Parameters<ReviewFindingPageInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_list_review_findings").await {
                Ok(c) => c,
                Err(e) => return Ok(err_text(e)),
            };
        let result = async {
            self.host
                .agent_review_handle(&caller, Some(input.review_id))
                .await?
                .snapshot()
                .await
        }
        .await;
        match result {
            Ok(review) => review_page(review.suggestions.iter().filter(|s| s.state == protocol::ReviewSuggestionState::Pending)
                .map(|s| json!({ "finding_id": s.id, "severity": s.severity, "location": s.location, "summary": s.body.chars().take(180).collect::<String>(), "summary_is_excerpt": s.body.chars().count() > 180 })).collect(), input.offset, input.limit),
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(
        description = "Read a finding by ID in your project, including state, attribution and exact location. Body and rationale are explicitly character-paginated (limit 1–8192) with separate totals/next_offset, never truncated JSON. Audit history is available on demand through tyde_review_history."
    )]
    async fn tyde_read_review_finding(
        &self,
        Parameters(input): Parameters<ReadReviewFindingInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_read_review_finding").await {
                Ok(c) => c,
                Err(e) => return Ok(err_text(e)),
            };
        if !(1..=8192).contains(&input.limit) {
            return Ok(err_text("Use limit 1–8192 characters"));
        }
        let result = async {
            self.host
                .agent_review_handle(&caller, Some(input.review_id))
                .await?
                .snapshot()
                .await
        }
        .await;
        match result {
            Ok(review) => match review.suggestions.iter().find(|s| s.id == input.finding_id) {
                Some(s) => ok_json(
                    json!({ "finding_id": s.id, "state": s.state, "location": s.location, "severity": s.severity,
                    "reviewer_agent_id": s.reviewer_agent_id, "execution_id": s.execution_id, "anchor_status": s.anchor_status,
                    "body": text_page(&s.body, input.offset, input.limit), "rationale": s.rationale.as_ref().map(|r| text_page(r, input.offset, input.limit)), "audit_count": s.audit.len() }),
                ),
                None => Ok(err_text("Unknown finding")),
            },
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(
        description = "Edit a finding's text by ID without accepting, resolving, reopening or changing its attribution/location. Accepted findings update their backing inline comment too. Returns a compact acknowledgement; previous and new text remain in audit history."
    )]
    async fn tyde_edit_review_comment(
        &self,
        Parameters(input): Parameters<EditReviewCommentToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_edit_review_comment").await {
                Ok(c) => c,
                Err(e) => return Ok(err_text(e)),
            };
        let result = async {
            self.host
                .agent_review_handle(&caller, Some(input.review_id))
                .await?
                .edit_finding(caller, input.finding_id.clone(), input.body)
                .await
        }
        .await;
        match result {
            Ok(review) => ok_json(
                json!({ "review_id": review.id, "finding_id": input.finding_id, "edited": true, "outstanding_count": outstanding_count(&review) }),
            ),
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(
        description = "Resolve 1–100 findings by ID with concrete reasons, atomically validating the whole batch before mutation. Duplicate/unknown IDs or empty reasons reject the entire batch. Preserves accepted/rejected human decisions. Updating a reason appends audit history. Returns counts only, not repeated reasons or history."
    )]
    async fn tyde_resolve_review_findings(
        &self,
        Parameters(input): Parameters<ResolveReviewFindingsInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(
            self,
            &parts,
            "tyde_resolve_review_findings",
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return Ok(err_text(e)),
        };
        let count = input.dispositions.len();
        let result = async {
            self.host
                .agent_review_handle(&caller, Some(input.review_id))
                .await?
                .dispositions(caller, input.dispositions)
                .await
        }
        .await;
        match result {
            Ok(review) => ok_json(
                json!({ "review_id": review.id, "updated_count": count, "outstanding_count": outstanding_count(&review) }),
            ),
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(
        description = "Read complete persisted review history on demand, explicitly paginated with limit 1–50 and next_offset. Includes internal execution attribution, findings, and every text edit/resolution reason, not approval certificates. Supply text_limit 1–8192; large strings become explicit text pages with totals/next_offset. Repeat the record page with text_offset to read the remainder. Large finding text is also available through the character-paginated reader. Common review/edit/resolve operations never replay history."
    )]
    async fn tyde_review_history(
        &self,
        Parameters(input): Parameters<ReviewHistoryInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_review_history").await {
            Ok(c) => c,
            Err(e) => return Ok(err_text(e)),
        };
        let result = async {
            self.host
                .agent_review_handle(&caller, Some(input.review_id))
                .await?
                .snapshot()
                .await
        }
        .await;
        match result {
            Ok(review) => {
                if !(1..=8192).contains(&input.text_limit) {
                    return Ok(err_text("Use text_limit 1–8192 characters"));
                }
                let items = review_history_items(&review, input.text_offset, input.text_limit)?;
                review_page(items, input.offset, input.limit)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    #[tool(description = "Read this project's board, lanes and card move history.")]
    async fn tyde_board_read(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let result = async {
            let caller = require_authenticated_caller(self, &parts, "tyde_board_read").await?;
            let project_id = self
                .host
                .board_caller_project(&caller)
                .await?
                .ok_or("caller has no top-level project card")?;
            let board = self
                .host
                .board_command(
                    protocol::BoardCommandPayload::Read(protocol::BoardReadPayload { project_id }),
                    crate::board::BoardCaller::Agent(caller.clone()),
                )
                .await
                .map_err(|error| error.message)?;
            let own_card_id = board
                .cards
                .iter()
                .find(|card| card.agent_id == caller)
                .ok_or("caller card is no longer on this board")?
                .id
                .clone();
            Ok::<_, String>(protocol::BoardToolReadResult {
                own_card_id,
                people: self.host.profile_refs(),
                board,
            })
        }
        .await;
        match result {
            Ok(board) => ok_json(board),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Move your own card to a lane by name or nest it under a parent card. A lane destination un-nests. Only Orchestrator and Root may specify card_id. Sends no message."
    )]
    async fn tyde_board_move(
        &self,
        Parameters(input): Parameters<protocol::BoardToolMoveInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let result = async {
            let caller = require_authenticated_caller(self, &parts, "tyde_board_move").await?;
            let project_id = self
                .host
                .board_caller_project(&caller)
                .await?
                .ok_or("caller has no top-level project card")?;
            if input.card_id.is_some()
                && self.host.tyde_permissions_for_caller(Some(&caller)).await?
                    == protocol::AgentTydePermissions::Agent
            {
                return Err("only Orchestrator and Root may pass card_id".into());
            }
            let board = self
                .host
                .board_command(
                    protocol::BoardCommandPayload::Read(protocol::BoardReadPayload {
                        project_id: project_id.clone(),
                    }),
                    crate::board::BoardCaller::Agent(caller.clone()),
                )
                .await
                .map_err(|error| error.message)?;
            let authority = if input.card_id.is_some() {
                crate::board::BoardCaller::Editor(caller.clone())
            } else {
                crate::board::BoardCaller::Agent(caller.clone())
            };
            let card = match input.card_id {
                Some(id) => board.cards.iter().find(|card| card.id == id),
                None => board.cards.iter().find(|card| card.agent_id == caller),
            }
            .ok_or("card not found")?;
            self.host
                .board_command(
                    protocol::BoardCommandPayload::Move(protocol::BoardMovePayload {
                        project_id,
                        card_id: card.id.clone(),
                        destination: input.destination,
                        note: input.note,
                        position: None,
                        expected_version: card.version,
                    }),
                    authority,
                )
                .await
                .map_err(|error| error.message)
        }
        .await;
        match result {
            Ok(board) => ok_json(board),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Read or replace this project's ordered lanes. Lane IDs are stable across renames. Requires Orchestrator or Root; editing enables the board tools."
    )]
    async fn tyde_board_lanes(
        &self,
        Parameters(input): Parameters<protocol::BoardToolLanesInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let result = async {
            let caller = require_authenticated_caller(self, &parts, "tyde_board_lanes").await?;
            if self.host.tyde_permissions_for_caller(Some(&caller)).await?
                == protocol::AgentTydePermissions::Agent
            {
                return Err("only Orchestrator and Root may edit lanes".into());
            }
            let project_id = self
                .host
                .board_caller_project(&caller)
                .await?
                .ok_or("caller has no top-level project card")?;
            let board = self
                .host
                .board_command(
                    protocol::BoardCommandPayload::Read(protocol::BoardReadPayload {
                        project_id: project_id.clone(),
                    }),
                    crate::board::BoardCaller::Editor(caller.clone()),
                )
                .await
                .map_err(|error| error.message)?;
            match input.lanes {
                None => Ok(board),
                Some(lanes) => self
                    .host
                    .board_command(
                        protocol::BoardCommandPayload::Lanes(protocol::BoardLanesPayload {
                            project_id,
                            lanes,
                            expected_version: board.version,
                        }),
                        crate::board::BoardCaller::Editor(caller),
                    )
                    .await
                    .map_err(|error| error.message),
            }
        }
        .await;
        match result {
            Ok(board) => ok_json(board),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Spawn a direct child of the authenticated caller and return immediately with its agent_id. Call tyde_list_launch_options first, then follow its ordered launch-profile preference and factual backend limits unless the user explicitly selected a backend or profile."
    )]
    async fn tyde_spawn_agent(
        &self,
        Parameters(input): Parameters<SpawnAgentToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_spawn_agent").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let message_origin = match self.host.agent_message_origin(&caller).await {
            Ok(origin) => origin,
            Err(error) => return Ok(err_text(error)),
        };
        let global = input.global;
        let request = SpawnRequestInput::from(input);
        let result = if global {
            if let Err(error) = require_top_level_caller(&self.host, &caller).await {
                return Ok(err_text(error));
            }
            if request.parent_agent_id.is_some() {
                return Ok(err_text(
                    "parent_agent_id cannot be combined with global=true",
                ));
            }
            do_spawn_agent(&self.host, request, None, message_origin).await
        } else {
            do_spawn_agent(&self.host, request, Some(caller), message_origin).await
        };
        match result {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Create a git workbench under the authenticated caller's project. Choose action=enter to create and schedule moving yourself into it; finish this turn immediately without editing or requesting review, and Tyde will move your conversation and automatically continue in that project (a Bubblewrap workbench restarts your backend process inside it and resumes the same session). Choose action=create_only (the default) when coordinating workers; it leaves your project unchanged. Never work in a workbench just by changing shell directories. Writable host/project swarms may create only, within their explicit workspace scope. Defaults to each parent root's HEAD; base_ref is resolved in every root before mutation. Native workbenches disclose but never copy uncommitted and untracked parent changes; Bubblewrap workbenches clone the parent's whole working tree (including ignored build outputs) at its current HEAD and reject any other base_ref. On an unexpected branch/path conflict, stop and report it rather than retrying with another name."
    )]
    async fn tyde_create_workbench(
        &self,
        Parameters(input): Parameters<CreateWorkbenchToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_create_workbench").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        match do_create_workbench(&self.host, &caller, input).await {
            Ok(result) => ok_json(result),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Move yourself or an authorized agent into any existing project or workbench on this host, preserving the conversation. Use project_id from tyde_config_list_projects; null or omitted means Home and retains workspace roots. Omit agent_id for yourself: entry is scheduled at the end of your turn, so finish immediately without editing or requesting review; Tyde updates backend workspace, UI project, and review target together, then continues automatically; crossing a Bubblewrap boundary restarts the backend process in the destination and resumes the same session. An ordinary Agent may move only itself or direct children; Orchestrator and Root retain host-wide agent control. Other agents move immediately and must be idle. Close the moving agent’s children and background work first. Team, workflow, swarm, and Tychat agents cannot move independently."
    )]
    async fn tyde_move_to_project(
        &self,
        Parameters(input): Parameters<MoveProjectToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_move_to_project").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let result = async {
            let project_id = input.project_id.as_deref().map(parse_project_id).transpose()?;
            let agent_id = input.agent_id.as_deref().map(parse_agent_id).transpose()?
                .unwrap_or_else(|| caller.clone());
            if agent_id == caller {
                self.host.schedule_agent_project_move(&caller, project_id.as_ref()).await?;
                Ok::<_, String>(json!({"agent_id": agent_id, "project_id": project_id, "entry_scheduled": true,
                    "instruction": "Finish this turn now. Tyde will move your conversation and continue automatically in the destination project or Home. Do not edit or request review before that continuation."}))
            } else {
                let handle = self.host.agent_handle(&caller).await
                    .ok_or_else(|| "Caller is no longer running".to_owned())?;
                let targets = std::slice::from_ref(&agent_id);
                match handle.snapshot().tyde_permissions {
                    protocol::AgentTydePermissions::Agent => authorize_direct_children(&self.host, &caller, targets).await?,
                    protocol::AgentTydePermissions::Orchestrator | protocol::AgentTydePermissions::Root => authorize_global_targets(&self.host, &caller, targets).await?,
                }
                let moved = self.host.move_agent_to_project(&agent_id, project_id.as_ref()).await?;
                Ok(json!({"agent_id": moved.agent_id, "project_id": moved.project_id, "entry_scheduled": false}))
            }
        }.await;
        match result {
            Ok(result) => ok_json(result),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Return caller_project_id as the authenticated caller's current project, and list its canonical parent and workbenches or a writable swarm's host/project scope. Includes newly created workbenches. An agent spawned in a workbench is already assigned there; no create or move is needed."
    )]
    async fn tyde_list_workbenches(
        &self,
        Parameters(input): Parameters<ListWorkbenchesToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_list_workbenches").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        match do_list_workbenches(&self.host, &caller, input.global).await {
            Ok(result) => ok_json(result),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Remove a git workbench in the authenticated caller's canonical project or writable swarm scope. Cascades through its active agents, terminals, sessions, steering, team references, reviews, and workflow runs. Dirty worktrees are refused unless force=true, which permanently discards their uncommitted and untracked files. Cannot remove the caller's own active workbench."
    )]
    async fn tyde_remove_workbench(
        &self,
        Parameters(input): Parameters<RemoveWorkbenchToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_remove_workbench").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let project_id = input.project_id.clone();
        match do_remove_workbench(&self.host, &caller, input).await {
            Ok(()) => ok_json(json!({ "project_id": project_id, "removed": true })),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "Retry owned rollback of an interrupted workbench creation listed by tyde_list_workbenches. Never adopts directories or discards changed/unowned resources. Requires the exact operation and its canonical parent project."
    )]
    async fn tyde_recover_workbench_creation(
        &self,
        Parameters(input): Parameters<RecoverWorkbenchToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let result = async {
            let caller =
                require_authenticated_caller(self, &parts, "tyde_recover_workbench_creation")
                    .await?;
            let (canonical, _) = caller_project_scope(&self.host, &caller).await?;
            let parent = parse_project_id(&input.parent_project_id)?;
            if parent != canonical {
                return Err("Creation is outside the caller's canonical project".to_owned());
            }
            self.host
                .recover_workbench_creation(protocol::WorkbenchRecoverPayload {
                    operation: protocol::StreamPath(input.operation.clone()),
                    parent_project_id: parent,
                })
                .await
                .map_err(|error| error.message)?;
            Ok::<_, String>(json!({"operation": input.operation, "rolled_back": true}))
        }
        .await;
        match result {
            Ok(value) => ok_json(value),
            Err(error) => Ok(err_text(error)),
        }
    }

    #[tool(
        description = "List enabled backends, launch profiles, the user's ordered advisory preference, factual last-known backend limits when Tyde has an actual report, defaults, whether optional task complexity tiers may be requested, and the custom agents (agent types) tyde_spawn_agent accepts as custom_agent_id. Requires the calling agent's bearer credential."
    )]
    async fn tyde_list_launch_options(
        &self,
        Parameters(_input): Parameters<EmptyToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        if let Err(error) =
            require_authenticated_caller(self, &parts, "tyde_list_launch_options").await
        {
            return Ok(err_text(error));
        }
        match do_list_launch_options(&self.host, false).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Wait until this project's board or lane membership differs from members, the last observed set of stable card IDs. Returns immediately if already different; otherwise event-waits without a timeout. Lane scope includes nested cards. Ignores order, titles, activity and session rebinding. Returns current members plus added/removed IDs; use board_read for card details. No agent messages are sent."
    )]
    async fn tyde_await_board(
        &self,
        Parameters(input): Parameters<protocol::AwaitBoardInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let _active_request = ActiveAwaitRequestGuard::new(Arc::clone(&self.active_await_requests));
        let caller = match require_authenticated_caller(self, &parts, "tyde_await_board").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let (_guard, cancellation) = AgentAwaitCancellationGuard::register(
            Arc::clone(&self.await_request_cancellations),
            caller.clone(),
        );
        let reporter = AwaitProgressReporter::from_context(&context);
        let mut progress = 0.0;
        let mut tick = tokio::time::interval_at(
            Instant::now() + AWAIT_TOOL_PROGRESS_INTERVAL,
            AWAIT_TOOL_PROGRESS_INTERVAL,
        );
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let members: std::collections::HashSet<_> = input.members.iter().cloned().collect();
        if members.len() != input.members.len() {
            return Ok(err_text("members must contain unique card IDs"));
        }
        let project = match self.host.board_caller_project(&caller).await {
            Ok(Some(project)) => project,
            Ok(None) => return Ok(err_text("caller has no top-level project card")),
            Err(error) => return Ok(err_text(error)),
        };
        // Subscribe before the first snapshot so a concurrent move cannot be lost.
        let mut changes = self.host.subscribe_board_membership_changes().await;
        let mut initial = true;
        loop {
            let snapshot = self
                .host
                .board_membership_snapshot(&caller, &project, &input)
                .await;
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(error) => return Ok(err_text(error)),
            };
            if !snapshot.added.is_empty() || !snapshot.removed.is_empty() {
                return ok_json(snapshot);
            }
            if initial {
                if let Some(reporter) = &reporter {
                    progress += 1.0;
                    if let Err(error) = reporter
                        .peer
                        .notify_progress(ProgressNotificationParam {
                            progress_token: reporter.progress_token.clone(),
                            progress,
                            total: None,
                            message: Some("Waiting for board membership changes".into()),
                        })
                        .await
                    {
                        return Ok(err_text(format!(
                            "Cannot report board wait progress: {error}"
                        )));
                    }
                }
                initial = false;
            }
            loop {
                tokio::select! {
                biased;
                _ = self.await_expiration.cancelled() => return AwaitToolFailure::HostStopping.into_tool_result("tyde_await_board"),
                _ = cancellation.cancelled() => return Ok(err_text("board await request cancelled")),
                _ = context.ct.cancelled() => return Ok(err_text("board await request cancelled")),
                changed = changes.changed() => {
                    if changed.is_err() {
                        return Ok(err_text("board membership notification channel closed"));
                    }
                    break;
                },
                _ = tick.tick(), if reporter.is_some() => {
                    if let Some(reporter) = &reporter {
                        progress += 1.0;
                        if let Err(error) = reporter.peer.notify_progress(ProgressNotificationParam {
                            progress_token: reporter.progress_token.clone(), progress, total: None,
                            message: Some("Waiting for board membership changes".into()),
                        }).await {
                            return Ok(err_text(format!("Cannot report board wait progress: {error}")));
                        }
                    }
                }
                }
            }
        }
    }

    #[tool(
        description = "Wait without a Tyde tool timer until any supplied direct child, or team manager report, becomes idle, awaiting_user (waiting on the user's answer; not finished), or failed. agent_ids is required and must contain at least one non-empty agent ID. Requires the calling agent's bearer credential and returns statuses only."
    )]
    async fn tyde_await_agents(
        &self,
        Parameters(input): Parameters<AwaitAgentsToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let _active_request = ActiveAwaitRequestGuard::new(Arc::clone(&self.active_await_requests));
        let caller = match require_authenticated_caller(self, &parts, "tyde_await_agents").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let agent_ids = match parse_agent_ids(input.agent_ids) {
            Ok(ids) => ids,
            Err(err) => return Ok(err_text(err)),
        };
        if input.global
            && let Err(error) = require_top_level_caller(&self.host, &caller).await
        {
            return Ok(err_text(error));
        }
        let authorized = if input.global {
            authorize_global_targets(&self.host, &caller, &agent_ids).await
        } else {
            authorize_observed_agents(&self.host, &caller, &agent_ids).await
        };
        if let Err(error) = authorized {
            return Ok(err_text(error));
        }
        let (_cancellation_guard, host_cancellation) = AgentAwaitCancellationGuard::register(
            Arc::clone(&self.await_request_cancellations),
            caller,
        );
        match do_await_agents(
            &self.host,
            agent_ids,
            context,
            Some(host_cancellation),
            Some(self.await_expiration.clone()),
        )
        .await
        {
            Ok(result) => ok_json(result),
            Err(failure) => failure.into_tool_result("tyde_await_agents"),
        }
    }

    #[tool(
        description = "Read only a direct child's, or team manager report's, server-owned latest assistant-visible message, error, or empty record, with its current status. An awaiting_user agent is waiting on the user, not finished. Never scans backward."
    )]
    async fn tyde_read_agent(
        &self,
        Parameters(input): Parameters<ReadAgentToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_read_agent").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let agent_id = match parse_agent_id(&input.agent_id) {
            Ok(id) => id,
            Err(err) => return Ok(err_text(err)),
        };
        let targets = std::slice::from_ref(&agent_id);
        if input.global
            && let Err(error) = require_top_level_caller(&self.host, &caller).await
        {
            return Ok(err_text(error));
        }
        let authorized = if input.global {
            authorize_global_targets(&self.host, &caller, targets).await
        } else {
            authorize_observed_agents(&self.host, &caller, targets).await
        };
        if let Err(error) = authorized {
            return Ok(err_text(error));
        }
        match do_read_agent(&self.host, &agent_id).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Debug-only detailed incremental output events for a direct child or team manager report. Results are capped by limit and max_bytes."
    )]
    async fn tyde_read_agent_debug(
        &self,
        Parameters(input): Parameters<ReadAgentDebugToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_read_agent_debug").await
        {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let agent_id = match parse_agent_id(&input.agent_id) {
            Ok(id) => id,
            Err(err) => return Ok(err_text(err)),
        };
        if let Err(error) =
            authorize_observed_agents(&self.host, &caller, std::slice::from_ref(&agent_id)).await
        {
            return Ok(err_text(error));
        }
        match do_read_agent_debug(
            &self.host,
            &agent_id,
            input.after_seq,
            input.limit,
            input.max_bytes,
        )
        .await
        {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Close a direct child of the authenticated caller when it is no longer needed. Stops active work and closes its descendants, while preserving saved session history. Read needed results first: closed agents can no longer be read or messaged. Cannot close yourself, ancestors, or unrelated agents."
    )]
    async fn tyde_close_agent(
        &self,
        Parameters(input): Parameters<AgentIdToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_close_agent").await {
            Ok(caller) => caller,
            Err(error) => return Ok(err_text(error)),
        };
        let agent_id = match parse_agent_id(&input.agent_id) {
            Ok(id) => id,
            Err(error) => return Ok(err_text(error)),
        };
        if let Err(error) =
            authorize_direct_children(&self.host, &caller, std::slice::from_ref(&agent_id)).await
        {
            return Ok(err_text(error));
        }
        match self.host.close_agent(&agent_id).await {
            Err(error) => Ok(err_text(error.to_string())),
            Ok(true) => ok_json(json!({ "agent_id": agent_id, "closed": true })),
            Ok(false) => Ok(err_text("agent is not open or is already closing")),
        }
    }

    #[tool(
        description = "Send a follow-up to a direct child. By default steers into the running turn, or cancels it and sends next when the backend cannot steer; interrupt=true cancels the running turn and sends next. Idle children start immediately. Await then read to collect output."
    )]
    async fn tyde_send_agent_message(
        &self,
        Parameters(input): Parameters<SendAgentMessageToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let request_agent_id =
            match require_authenticated_caller(self, &parts, "tyde_send_agent_message").await {
                Ok(agent_id) => agent_id,
                Err(err) => return Ok(err_text(err)),
            };
        let agent_id = match parse_agent_id(&input.agent_id) {
            Ok(id) => id,
            Err(err) => return Ok(err_text(err)),
        };
        if input.message.trim().is_empty() {
            return Ok(err_text("message must not be empty"));
        }
        let targets = std::slice::from_ref(&agent_id);
        if input.global
            && let Err(error) = require_top_level_caller(&self.host, &request_agent_id).await
        {
            return Ok(err_text(error));
        }
        let authorized = if input.global {
            authorize_global_targets(&self.host, &request_agent_id, targets).await
        } else {
            authorize_direct_children(&self.host, &request_agent_id, targets).await
        };
        if let Err(error) = authorized {
            return Ok(err_text(error));
        }
        tracing::info!(target: "tyde_project_entry_diagnostic", interrupt = input.interrupt,
            global = input.global, "agent-control MCP delivery authorized");
        let _active = ActiveSendRequestGuard::new(Arc::clone(&self.active_send_requests));
        loop {
            let released = self.send_release.notified();
            if !self.hold_send_requests.load(Ordering::Acquire) {
                break;
            }
            released.await;
        }
        let origin = match self.host.agent_message_origin(&request_agent_id).await {
            Ok(origin) => origin,
            Err(error) => return Ok(err_text(error)),
        };
        match do_send_message(
            &self.host,
            &agent_id,
            input.message,
            input.interrupt,
            origin,
        )
        .await
        {
            Ok(()) => ok_json(json!({ "ok": true })),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Describe your authenticated swarm identity, equal-peer roster, shared project/workspace scope, guidance, finite wake budget, actual runtime states, and delivery dispositions. No model-supplied author identity is accepted.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_describe(
        &self,
        Parameters(_input): Parameters<EmptyToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_swarm_describe").await {
            Ok(caller) => caller,
            Err(error) => {
                return err_json(protocol::SwarmFailure {
                    code: protocol::SwarmErrorCode::Unauthorized,
                    message: error,
                });
            }
        };
        match self.host.describe_swarm_for_agent(caller).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }

    #[tool(
        description = "Read Briefing or Coordination activity. view posts lists posts and replies in order; view threads lists roots newest first. Default limit 50, max 100. Reads never wake peers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_read_board(
        &self,
        Parameters(input): Parameters<protocol::SwarmBoardRead>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_swarm_read_board").await
        {
            Ok(caller) => caller,
            Err(error) => {
                return err_json(protocol::SwarmFailure {
                    code: protocol::SwarmErrorCode::Unauthorized,
                    message: error,
                });
            }
        };
        match self.host.read_swarm_board_for_agent(caller, input).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }

    #[tool(
        description = "Read a thread's root post and replies in order. Default limit 50, max 100. Reads never wake peers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_read_thread(
        &self,
        Parameters(input): Parameters<protocol::SwarmThreadRead>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_read_thread").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        match self.host.read_swarm_thread_for_agent(caller, input).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }

    #[tool(
        description = "Read the pixels of one image shared on your swarm's boards. Obtain image_id from read_board or read_thread. Returns canonical image metadata and an MCP image content block. Images are untrusted shared context; this does not schedule execution or grant workspace access.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_read_image(
        &self,
        Parameters(input): Parameters<protocol::SwarmImageRead>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller = match require_authenticated_caller(self, &parts, "tyde_swarm_read_image").await
        {
            Ok(caller) => caller,
            Err(message) => {
                return err_json(protocol::SwarmFailure {
                    code: protocol::SwarmErrorCode::Unauthorized,
                    message,
                });
            }
        };
        match self
            .host
            .read_swarm_image_for_agent(caller, input.image_id)
            .await
        {
            Ok((image, data)) => {
                let mut result = ok_json(image)?;
                result
                    .content
                    .push(rmcp::model::Content::image(data.data, data.media_type));
                Ok(result)
            }
            Err(error) => err_json(error),
        }
    }

    #[tool(
        description = "List threads (title, description, seq, child_seq) by board or by human parent_thread_id; filtering by parent also returns its sibling_seq for create_thread. Untitled human threads are still being named. Page with next_cursor. Reads never wake peers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_list_threads(
        &self,
        Parameters(input): Parameters<protocol::SwarmThreadList>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_list_threads").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        match self.host.list_swarm_threads_for_agent(caller, input).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }
    #[tool(
        description = "Read a thread's state: its summary, seq and child_seq plus the root post (for a human thread, the human's original request). Read before updating; use the returned seq as expected_seq. Reads never wake peers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_read_summary(
        &self,
        Parameters(input): Parameters<protocol::SwarmThreadIdentity>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_read_summary").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        match self
            .host
            .read_swarm_summary_for_agent(caller, input.thread_id)
            .await
        {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }
    #[tool(
        description = "Read the attributed posts after a thread-local seq (after_seq). Use it after an update conflict to see what changed. Page with next_seq; keep high_water as through_seq. Reads never wake peers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_read_deltas(
        &self,
        Parameters(input): Parameters<protocol::SwarmDeltaRead>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_read_deltas").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        match self.host.read_swarm_deltas_for_agent(caller, input).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }
    #[tool(
        description = "Open a Coordination thread under a human Briefing thread. expected_sibling_seq must equal the parent's current child_seq (from list_threads with parent_thread_id or read_summary); if another thread was opened first you get a conflict: list the parent's threads and use an existing one or create again. title 1-15 words, description <=280 chars, summary <=4096 bytes, body is the first post. body segments: {kind:text,text}, {kind:member_mention,member_id}, {kind:post_link,post_id}; only member_mention wakes a peer. Reuse publication_id when retrying.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_create_thread(
        &self,
        Parameters(input): Parameters<protocol::SwarmThreadCreate>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_create_thread").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        let publication = protocol::SwarmPublication {
            result: false,
            board: protocol::SwarmBoard::Coordination,
            thread_id: None,
            publication_id: input.publication_id,
            body: input.body,
            attachments: input.attachments,
            images: input.images,
            thread_change: Some(protocol::SwarmThreadChange::Create {
                title: input.title,
                description: input.description,
                summary: input.summary,
                parent_thread_id: input.parent_thread_id,
                expected_sibling_seq: input.expected_sibling_seq,
            }),
        };
        match self
            .host
            .post_swarm_for_agent(caller.clone(), publication)
            .await
        {
            Ok(result) => {
                let thread = match self
                    .host
                    .read_swarm_summary_for_agent(caller, result.post.thread_id.clone())
                    .await
                {
                    Ok(state) => state.thread,
                    Err(error) => return err_json(error),
                };
                ok_json(protocol::SwarmThreadCreation {
                    publication: result,
                    thread,
                })
            }
            Err(error) => err_json(error),
        }
    }
    #[tool(
        description = "Post to a thread and change its summary in one step. expected_seq must equal the thread's current seq; on conflict nothing is committed, so read_deltas, reconsider and retry. summary_change is append or replace; the new summary must be nonempty and <=4096 bytes. Set result=true only on the post that answers the human's latest request in a Briefing thread. body segments: {kind:text,text}, {kind:member_mention,member_id}, {kind:post_link,post_id}; only member_mention wakes a peer. Reuse publication_id when retrying.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tyde_swarm_update_thread(
        &self,
        Parameters(input): Parameters<protocol::SwarmThreadUpdate>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let caller =
            match require_authenticated_caller(self, &parts, "tyde_swarm_update_thread").await {
                Ok(caller) => caller,
                Err(error) => {
                    return err_json(protocol::SwarmFailure {
                        code: protocol::SwarmErrorCode::Unauthorized,
                        message: error,
                    });
                }
            };
        let thread = match self
            .host
            .read_swarm_summary_for_agent(caller.clone(), input.thread_id.clone())
            .await
        {
            Ok(thread) => thread,
            Err(error) => return err_json(error),
        };
        let publication = protocol::SwarmPublication {
            result: input.result,
            board: thread.thread.board,
            thread_id: Some(input.thread_id),
            publication_id: input.publication_id,
            body: input.body,
            attachments: input.attachments,
            images: input.images,
            thread_change: Some(protocol::SwarmThreadChange::Update {
                expected_seq: input.expected_seq,
                summary: input.summary_change,
            }),
        };
        match self.host.post_swarm_for_agent(caller, publication).await {
            Ok(result) => ok_json(result),
            Err(error) => err_json(error),
        }
    }
    #[tool(
        description = "Describe the calling team member's team, roster, optional custom-agent summaries, and live bindings."
    )]
    async fn tyde_team_describe(
        &self,
        Parameters(_input): Parameters<EmptyToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let request_agent_id =
            match require_authenticated_caller(self, &parts, "tyde_team_describe").await {
                Ok(agent_id) => agent_id,
                Err(err) => return Ok(err_text(err)),
            };
        match do_team_describe(&self.host, request_agent_id).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Manager-only: send a message to an active report. Returns the report member_id and live agent_id."
    )]
    async fn tyde_team_message_member(
        &self,
        Parameters(input): Parameters<TeamMessageMemberToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let request_agent_id =
            match require_authenticated_caller(self, &parts, "tyde_team_message_member").await {
                Ok(agent_id) => agent_id,
                Err(err) => return Ok(err_text(err)),
            };
        match do_team_message_member(&self.host, request_agent_id, input).await {
            Ok(result) => ok_json(result),
            Err(err) if err.starts_with("authorization:") => err_json(TeamToolError {
                code: TeamToolErrorCode::Authorization,
                message: err,
            }),
            Err(err) if err.starts_with("conflict:") => err_json(TeamToolError {
                code: TeamToolErrorCode::Conflict,
                message: err,
            }),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(description = "Return valid Tyde workflow target directories for this caller context.")]
    async fn tyde_workflow_targets(
        &self,
        Parameters(_input): Parameters<EmptyToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let request_agent_id = match authenticated_caller_from_parts(&self.credentials, &parts) {
            Ok(agent_id) => agent_id,
            Err(err) => return Ok(err_text(err)),
        };
        match do_workflow_targets(&self.host, request_agent_id.as_ref()).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(
        description = "Validate and save one Tyde workflow Markdown file, then reload the catalog."
    )]
    async fn tyde_workflow_save(
        &self,
        Parameters(input): Parameters<WorkflowSaveRequest>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        match authenticated_caller_from_parts(&self.credentials, &parts) {
            Ok(_) => {}
            Err(err) => return Ok(err_text(err)),
        }
        match do_workflow_save(&self.host, input).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }

    #[tool(description = "List agents directly created by the calling Tyde agent.")]
    async fn tyde_list_agents(
        &self,
        Parameters(input): Parameters<ListAgentsToolInput>,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, McpError> {
        let request_agent_id =
            match require_authenticated_caller(self, &parts, "tyde_list_agents").await {
                Ok(agent_id) => agent_id,
                Err(err) => return Ok(err_text(err)),
            };
        if input.global
            && let Err(error) = require_top_level_caller(&self.host, &request_agent_id).await
        {
            return Ok(err_text(error));
        }
        let scope = (!input.global).then_some(&request_agent_id);
        match do_list_agents(&self.host, scope).await {
            Ok(result) => ok_json(result),
            Err(err) => Ok(err_text(err)),
        }
    }
}

impl ServerHandler for TydeAgentControlMcpServer {
    fn get_info(&self) -> ServerInfo {
        let instructions = match self.surface {
            AgentControlMcpSurface::Control => {
                "Tools for orchestrating direct child Tyde agents. Spawn agents, send follow-ups, read the latest visible output, inspect incremental debug events, and list or close direct children. Long-running waits are exposed by the separate tyde-agent-await MCP server. Use tyde_review on the await server to run configured advisory reviewers and return completion/counts in one call. Use ID-scoped list/read/edit/resolve tools on this server; full audit history is bounded and on demand. Completion is not approval. Review results never arrive as injected messages. Before controlling Tyde, call tyde_get_permissions and follow the returned role guidance."
            }
            AgentControlMcpSurface::Await => {
                "Long-running tools without local work timers: tyde_request_permissions waits for a human permission-mode decision; tyde_await_agents waits for direct children; tyde_await_board waits for board/lane membership changes; tyde_review runs configured advisory review and returns completion/counts in one call. Repeat its request_id to reattach after interruption. Use control tools for bounded finding details and audit history."
            }
        };
        ServerInfo {
            instructions: Some(instructions.into()),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            ..Default::default()
        }
    }

    // Hand-written (instead of #[tool_handler]) so the tool list can be
    // filtered against host settings: when task complexity tiers are
    // disabled, the cost_hint field is hidden from the spawn tool schema so
    // agents never pick a tier. The host spawn path independently ignores
    // hints while tiers are disabled, so a stale schema can't re-enable them.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let received = Instant::now();
        let parts = context.extensions.get::<axum::http::request::Parts>();
        let exchange = parts
            .and_then(|parts| parts.extensions.get::<McpHttpExchange>())
            .map(|exchange| exchange.0);
        let activity = self.host.state_activity();
        tracing::debug!(
            target: DISCOVERY_TRACE_TARGET,
            event = "list_tools_received",
            exchange,
            surface = self.surface.as_str(),
            host_state_executing = activity.executing_operation,
            host_state_queued = activity.queued_operations,
            host_state_awaiting_leaf = activity.awaiting_leaf.map(HostStateLeaf::as_str),
        );
        let caller = match parts {
            Some(parts) => match authenticated_caller_from_parts(&self.credentials, parts) {
                Ok(caller) => caller,
                Err(error) => {
                    trace_list_tools_result(
                        exchange,
                        self.surface,
                        received,
                        "rejected",
                        None,
                        None,
                    );
                    return Err(McpError::invalid_params(error, None));
                }
            },
            None => None,
        };
        let caller_ref = caller.as_ref().map(discovery_caller_ref);
        let discovered = match &caller {
            Some(caller) => match self.discovery.caller(caller) {
                Ok(discovered) => Some(discovered),
                Err(failure) => {
                    trace_list_tools_result(
                        exchange,
                        self.surface,
                        received,
                        failure.as_str(),
                        caller_ref.as_deref(),
                        None,
                    );
                    return Err(McpError::internal_error(failure.message(), None));
                }
            },
            None => None,
        };
        let tiers_enabled = match self.discovery.tiers_enabled() {
            Ok(enabled) => enabled,
            Err(failure) => {
                trace_list_tools_result(
                    exchange,
                    self.surface,
                    received,
                    failure.as_str(),
                    caller_ref.as_deref(),
                    None,
                );
                return Err(McpError::internal_error(failure.message(), None));
            }
        };
        let mut tools = self.tool_router.list_all();
        let board_tools = self
            .discovery
            .board_tools(caller.as_ref())
            .await
            .map_err(|error| McpError::internal_error(error, None))?;
        tools.retain(|tool| {
            !matches!(
                tool.name.as_ref(),
                "tyde_board_read" | "tyde_board_move" | "tyde_board_lanes" | "tyde_await_board"
            ) || board_tools.contains(&tool.name.as_ref())
        });
        if let Some(discovered) = &discovered {
            match discovered.scope {
                AgentControlDiscoveryScope::Ordinary => tools.retain(|tool| {
                    agent_control_tool_allowed(&discovered.capabilities, tool.name.as_ref())
                }),
                AgentControlDiscoveryScope::Swarm(policy) => {
                    tools.retain(|tool| swarm_tool_allowed_for_policy(policy, tool.name.as_ref()))
                }
            }
        }
        tools.retain(|tool| match self.surface {
            AgentControlMcpSurface::Control => !matches!(
                tool.name.as_ref(),
                "tyde_await_agents"
                    | "tyde_await_board"
                    | "tyde_review"
                    | "tyde_request_permissions"
            ),
            AgentControlMcpSurface::Await => {
                matches!(
                    tool.name.as_ref(),
                    "tyde_await_agents"
                        | "tyde_await_board"
                        | "tyde_review"
                        | "tyde_request_permissions"
                )
            }
        });
        if !tiers_enabled {
            for tool in &mut tools {
                if tool.name == "tyde_spawn_agent" {
                    let schema = std::sync::Arc::make_mut(&mut tool.input_schema);
                    if let Some(properties) = schema
                        .get_mut("properties")
                        .and_then(|value| value.as_object_mut())
                    {
                        properties.remove("cost_hint");
                    }
                }
            }
        }
        if discovered
            .as_ref()
            .is_some_and(|discovered| discovered.subagent)
        {
            for tool in &mut tools {
                let schema = std::sync::Arc::make_mut(&mut tool.input_schema);
                if let Some(properties) = schema
                    .get_mut("properties")
                    .and_then(|value| value.as_object_mut())
                {
                    properties.remove("global");
                }
            }
        }
        let outcome = match &discovered {
            Some(discovered) => match discovered.scope {
                AgentControlDiscoveryScope::Ordinary => "agent",
                AgentControlDiscoveryScope::Swarm(_) => "swarm_agent",
            },
            None => "anonymous",
        };
        trace_list_tools_result(
            exchange,
            self.surface,
            received,
            outcome,
            caller_ref.as_deref(),
            Some(tools.len()),
        );
        Ok(ListToolsResult {
            tools,
            next_cursor: None,
            meta: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let tool_name = request.name.clone();
        let result = async {
            if let Some(parts) = context.extensions.get::<axum::http::request::Parts>() {
                match authenticated_caller_from_parts(&self.credentials, parts) {
                    Ok(Some(caller)) => {
                        let Some(handle) = self.host.agent_handle(&caller).await else {
                            tracing::info!(
                                caller_registered = false,
                                "Authenticated MCP invocation rejected for unregistered caller"
                            );
                            return err_json(protocol::SwarmFailure {
                                code: protocol::SwarmErrorCode::Unauthorized,
                                message: "Authenticated agent-control caller is closing or no longer registered"
                                    .into(),
                            });
                        };
                        let swarm_owned = if handle.snapshot().swarm_membership.is_some() {
                            Ok(true)
                        } else {
                            self.host.is_swarm_agent(&caller).await
                        };
                        match swarm_owned {
                            Ok(true) => {
                                let active = !handle.is_closing()
                                    && self
                                        .host
                                        .agent_status_snapshot(&caller)
                                        .await
                                        .is_some_and(|status| !status.terminated);
                                if !active {
                                    tracing::info!(
                                        caller_registered = true,
                                        swarm_owned = true,
                                        closing = handle.is_closing(),
                                        "Authenticated MCP invocation rejected for inactive swarm caller"
                                    );
                                    return err_json(protocol::SwarmFailure {
                                        code: protocol::SwarmErrorCode::Unauthorized,
                                        message: "Authenticated swarm caller is no longer active"
                                            .into(),
                                    });
                                }
                                let allowed = match swarm_tool_allowed(
                                    &self.host,
                                    &caller,
                                    request.name.as_ref(),
                                )
                                .await
                                {
                                    Ok(allowed) => allowed,
                                    Err(message) => {
                                        return err_json(protocol::SwarmFailure {
                                            code: protocol::SwarmErrorCode::Unauthorized,
                                            message,
                                        });
                                    }
                                };
                                if !allowed {
                                    return err_json(protocol::SwarmFailure {
                                        code: protocol::SwarmErrorCode::Unauthorized,
                                        message: "Tool is outside the swarm workspace scope; child/workflow/review/team execution is not authorized".into(),
                                    });
                                }
                            }
                            Ok(false) => {
                                let capabilities = match self.host.agent_control_mcp_capabilities(&caller).await {
                                    Ok(capabilities) => capabilities,
                                    Err(error) => return Ok(err_text(error)),
                                };
                                if !agent_control_tool_allowed(&capabilities, request.name.as_ref()) {
                                    return Ok(err_text(agent_control_tool_denial(&capabilities)));
                                }
                                // Registered parked ordinary actors retain management authority;
                                // closing/execution restrictions belong to their per-tool lifecycle checks.
                                tracing::debug!(
                                    caller_registered = true,
                                    swarm_owned = false,
                                    closing = handle.is_closing(),
                                    "Authenticated MCP invocation using ordinary caller authority"
                                );
                            }
                            Err(error) => return err_json(error),
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Ok(err_text(error)),
                }
            }
            let allowed = match self.surface {
                AgentControlMcpSurface::Control => !matches!(
                    request.name.as_ref(),
                    "tyde_await_agents" | "tyde_await_board" | "tyde_review" | "tyde_request_permissions"
                ),
                AgentControlMcpSurface::Await => matches!(
                    request.name.as_ref(),
                    "tyde_await_agents" | "tyde_await_board" | "tyde_review" | "tyde_request_permissions"
                ),
            };
            if !allowed {
                return Ok(err_text(format!(
                    "tool {} is not available on this agent-control MCP endpoint",
                    request.name
                )));
            }
            let context = ToolCallContext::new(self, request, context);
            self.tool_router.call(context).await
        }
        .await;
        // Authorization can finish after the swarm registry stops, before
        // the await handler has entered its expiration-aware wait.
        if self.surface == AgentControlMcpSurface::Await && self.host.is_stopping_for_restart() {
            tracing::debug!("Host restart interrupted await tool routing");
            AwaitToolFailure::HostStopping.into_tool_result(tool_name.as_ref())
        } else {
            result
        }
    }
}

pub(crate) fn start_server(
    bind_addr: Option<SocketAddr>,
    host_handle: HostHandle,
    discovery: AgentControlDiscovery,
) -> Result<AgentControlMcpHandle, String> {
    let bind_addr = bind_addr.unwrap_or_else(|| {
        DEFAULT_BIND_ADDR
            .parse()
            .expect("default loopback agent-control MCP bind addr must parse")
    });
    if !bind_addr.ip().is_loopback() {
        return Err(format!(
            "agent-control MCP server must bind to loopback only, got {bind_addr}"
        ));
    }

    let listener = std::net::TcpListener::bind(bind_addr).map_err(|err| {
        format!("failed to bind agent-control MCP HTTP server on {bind_addr}: {err}")
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("failed to set agent-control MCP listener nonblocking: {err}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| format!("failed to read agent-control MCP listener addr: {err}"))?;
    let credentials = AgentControlCredentialAuthority::new();
    let server_credentials = credentials.clone();
    let active_await_requests = Arc::new(AtomicUsize::new(0));
    let server_active_await_requests = Arc::clone(&active_await_requests);
    let await_request_cancellations = Arc::new(Mutex::new(HashMap::new()));
    let server_await_request_cancellations = Arc::clone(&await_request_cancellations);
    let active_send_requests = Arc::new(AtomicUsize::new(0));
    let server_active_send_requests = Arc::clone(&active_send_requests);
    let hold_send_requests = Arc::new(AtomicBool::new(false));
    let server_hold_send_requests = Arc::clone(&hold_send_requests);
    let send_release = Arc::new(Notify::new());
    let server_send_release = Arc::clone(&send_release);
    let await_expiration = CancellationToken::new();
    let server_await_expiration = await_expiration.clone();

    std::thread::Builder::new()
        .name("tyde-agent-control-mcp".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build agent-control MCP runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)
                    .expect("failed to create tokio agent-control MCP listener");
                let control_host = host_handle.clone();
                let control_credentials = server_credentials.clone();
                let control_discovery = discovery.clone();
                let control_active_await_requests = Arc::clone(&server_active_await_requests);
                let control_await_request_cancellations =
                    Arc::clone(&server_await_request_cancellations);
                let control_active_send_requests = Arc::clone(&server_active_send_requests);
                let control_hold_send_requests = Arc::clone(&server_hold_send_requests);
                let control_send_release = Arc::clone(&server_send_release);
                let control_await_expiration = server_await_expiration.clone();
                let control_service: StreamableHttpService<
                    TydeAgentControlMcpServer,
                    LocalSessionManager,
                > = StreamableHttpService::new(
                    move || {
                        Ok(TydeAgentControlMcpServer {
                            host: control_host.clone(),
                            credentials: control_credentials.clone(),
                            discovery: control_discovery.clone(),
                            surface: AgentControlMcpSurface::Control,
                            active_await_requests: Arc::clone(&control_active_await_requests),
                            await_request_cancellations: Arc::clone(
                                &control_await_request_cancellations,
                            ),
                            active_send_requests: Arc::clone(&control_active_send_requests),
                            hold_send_requests: Arc::clone(&control_hold_send_requests),
                            send_release: Arc::clone(&control_send_release),
                            await_expiration: control_await_expiration.clone(),
                            tool_router: TydeAgentControlMcpServer::tool_router(),
                        })
                    },
                    Default::default(),
                    StreamableHttpServerConfig {
                        stateful_mode: false,
                        ..Default::default()
                    },
                );
                let await_host = host_handle.clone();
                let await_credentials = server_credentials.clone();
                let await_discovery = discovery;
                let await_active_requests = Arc::clone(&server_active_await_requests);
                let await_request_cancellations = Arc::clone(&server_await_request_cancellations);
                let await_active_send_requests = Arc::clone(&server_active_send_requests);
                let await_hold_send_requests = Arc::clone(&server_hold_send_requests);
                let await_send_release = Arc::clone(&server_send_release);
                let await_expiration_for_service = server_await_expiration.clone();
                let await_service: StreamableHttpService<
                    TydeAgentControlMcpServer,
                    LocalSessionManager,
                > = StreamableHttpService::new(
                    move || {
                        Ok(TydeAgentControlMcpServer {
                            host: await_host.clone(),
                            credentials: await_credentials.clone(),
                            discovery: await_discovery.clone(),
                            surface: AgentControlMcpSurface::Await,
                            active_await_requests: Arc::clone(&await_active_requests),
                            await_request_cancellations: Arc::clone(&await_request_cancellations),
                            active_send_requests: Arc::clone(&await_active_send_requests),
                            hold_send_requests: Arc::clone(&await_hold_send_requests),
                            send_release: Arc::clone(&await_send_release),
                            await_expiration: await_expiration_for_service.clone(),
                            tool_router: TydeAgentControlMcpServer::tool_router(),
                        })
                    },
                    Default::default(),
                    StreamableHttpServerConfig {
                        stateful_mode: false,
                        ..Default::default()
                    },
                );
                let tychat_service =
                    crate::tychat_mcp::service(host_handle.clone(), server_credentials.clone());
                let control_router = Router::new().nest_service("/mcp", control_service).layer(
                    axum::middleware::from_fn_with_state(
                        AgentControlMcpSurface::Control,
                        trace_mcp_http_exchange,
                    ),
                );
                let await_router = Router::new().nest_service("/await", await_service).layer(
                    axum::middleware::from_fn_with_state(
                        AgentControlMcpSurface::Await,
                        trace_mcp_http_exchange,
                    ),
                );
                let router = Router::new()
                    .route("/healthz", get(healthz_handler))
                    .merge(control_router)
                    .merge(await_router)
                    .nest_service("/tychat", tychat_service);
                if let Err(err) = axum::serve(listener, router).await {
                    tracing::warn!("agent-control MCP HTTP server stopped: {err}");
                }
            });
        })
        .map_err(|err| format!("failed to spawn agent-control MCP server thread: {err}"))?;

    Ok(AgentControlMcpHandle {
        url: format!("http://{local_addr}/mcp"),
        await_url: format!("http://{local_addr}/await"),
        tychat_url: format!("http://{local_addr}/tychat"),
        credentials,
        active_await_requests,
        await_request_cancellations,
        active_send_requests,
        hold_send_requests,
        send_release,
        await_expiration,
    })
}

pub(crate) async fn do_spawn_agent(
    host: &HostHandle,
    mut input: SpawnRequestInput,
    request_agent_id: Option<AgentId>,
    message_origin: protocol::MessageOrigin,
) -> Result<SpawnAgentResult, String> {
    if input.workspace_roots.iter().any(|r| r.trim().is_empty()) {
        return Err("workspace_roots must not contain empty values".to_string());
    }
    if input.prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    let workspace_caller = match &message_origin {
        protocol::MessageOrigin::Agent { agent_id, .. } => agent_id.as_ref(),
        _ => request_agent_id.as_ref(),
    };
    for root in &mut input.workspace_roots {
        *root = host.host_path_for_agent(workspace_caller, root).await?;
    }

    let host_settings = host.read_settings().await?;
    let launch_profile_id = input
        .launch_profile_id
        .as_deref()
        .map(parse_launch_profile_id)
        .transpose()?;
    let launch_profile_backend = match launch_profile_id.as_ref() {
        Some(launch_profile_id) => Some(
            host.resolve_launch_profile(launch_profile_id)
                .await?
                .backend_kind,
        ),
        None => None,
    };
    let backend_kind = match (
        input.backend_kind.map(BackendKind::from),
        launch_profile_backend,
    ) {
        (Some(explicit), Some(profile_backend)) if explicit != profile_backend => {
            return Err(format!(
                "launch_profile_id {} targets {:?}, but backend_kind is {:?}",
                launch_profile_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                profile_backend,
                explicit
            ));
        }
        (Some(explicit), _) => explicit,
        (None, Some(profile_backend)) => profile_backend,
        (None, None) => host_settings.default_backend.ok_or_else(|| {
            "backend_kind is required because the host has no default_backend".to_string()
        })?,
    };

    let project_id = input
        .project_id
        .as_deref()
        .map(parse_project_id)
        .transpose()?;
    let explicit_parent = input
        .parent_agent_id
        .as_deref()
        .map(parse_agent_id)
        .transpose()?;
    let caller_agent_id = request_agent_id.clone();
    let parent_agent_id = match (request_agent_id, explicit_parent) {
        (Some(caller), Some(explicit)) if caller != explicit => {
            return Err("parent_agent_id must match the authenticated caller".to_string());
        }
        (Some(caller), _) => Some(caller),
        (None, Some(_)) => {
            return Err(
                "parent_agent_id requires an authenticated agent-control caller".to_owned(),
            );
        }
        (None, None) => None,
    };
    if input.workspace_roots.is_empty()
        && project_id.is_none()
        && let Some(caller_agent_id) = caller_agent_id.as_ref()
    {
        input.workspace_roots = host
            .list_agents()
            .await
            .into_iter()
            .find(|agent| &agent.agent_id == caller_agent_id)
            .map(|agent| {
                crate::backend::default_child_workspace_roots(
                    agent.backend_kind,
                    &agent.workspace_roots,
                )
            })
            .unwrap_or_default();
    }
    let requested_name = input.name.filter(|value| !value.trim().is_empty());
    let custom_agent_id = match input.custom_agent_id.as_deref().map(str::trim) {
        None => None,
        Some("") => return Err("custom_agent_id must not be empty".to_owned()),
        Some(id) if id == protocol::OPERATOR_CUSTOM_AGENT_ID && caller_agent_id.is_some() => {
            return Err(format!(
                "custom_agent_id {id} is the host Operator and cannot be spawned through agent control"
            ));
        }
        Some(id) => {
            let id = CustomAgentId(id.to_owned());
            if host.custom_agent_by_id(&id).await?.is_none() {
                return Err(format!(
                    "unknown custom_agent_id {id}; call tyde_list_launch_options for available agents"
                ));
            }
            Some(id)
        }
    };

    let payload = SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::Standard,
        name: requested_name.clone(),
        custom_agent_id,
        parent_agent_id,
        project_id,
        params: SpawnAgentParams::New {
            workspace_roots: input.workspace_roots,
            prompt: input.prompt,
            images: None,
            backend_kind,
            launch_profile_id,
            cost_hint: input.cost_hint.map(SpawnCostHint::from),
            access_mode: input
                .access_mode
                .map(BackendAccessMode::from)
                .unwrap_or_default(),
            session_settings: None,
        },
    };

    let agent_id = host
        .spawn_agent_from_agent_control(payload, caller_agent_id.as_ref(), message_origin)
        .await?;
    let agent_status = host
        .agent_status_snapshot(&agent_id)
        .await
        .ok_or_else(|| format!("spawned agent {} missing status snapshot", agent_id.0))?
        .status();
    let start = host
        .list_agents()
        .await
        .into_iter()
        .find(|start| start.agent_id == agent_id)
        .ok_or_else(|| format!("spawned agent {} missing from host registry", agent_id.0))?;

    let agent_control = host.agent_control_mcp_capabilities(&agent_id).await?;
    Ok(SpawnAgentResult {
        agent_control,
        agent_id,
        project_id: start.project_id,
        name: start.name,
        status: agent_status,
    })
}

async fn caller_project_scope(
    host: &HostHandle,
    caller: &AgentId,
) -> Result<(ProjectId, Vec<protocol::Project>), String> {
    if host
        .is_swarm_agent(caller)
        .await
        .map_err(|error| error.message)?
    {
        let describe = host
            .describe_swarm_for_agent(caller.clone())
            .await
            .map_err(|error| error.message)?;
        return Ok((
            describe.swarm.constraints.project_id,
            describe.workspace_projects,
        ));
    }
    let caller_project_id = host
        .project_id_for_agent(caller)
        .await
        .ok_or_else(|| "authenticated caller is not assigned to a project".to_owned())?;
    let projects = host.list_projects().await?;
    let caller_project = projects
        .iter()
        .find(|project| project.id == caller_project_id)
        .ok_or_else(|| format!("caller project {caller_project_id} no longer exists"))?;
    let canonical_project_id = caller_project
        .parent_project_id()
        .cloned()
        .unwrap_or_else(|| caller_project_id.clone());
    let scoped = projects
        .into_iter()
        .filter(|project| {
            project.id == canonical_project_id
                || project.parent_project_id() == Some(&canonical_project_id)
        })
        .collect();
    Ok((canonical_project_id, scoped))
}

async fn do_create_workbench(
    host: &HostHandle,
    caller: &AgentId,
    input: CreateWorkbenchToolInput,
) -> Result<CreateWorkbenchResult, String> {
    if input.action == protocol::WorkbenchCreateAction::Enter {
        let handle = host.validate_agent_project_entry(caller).await?;
        let start = handle.snapshot();
        let leaves_bubblewrap = host
            .project_move_source(start.project_id.as_ref())
            .await?
            .is_some_and(|source| crate::workbench::bubblewrap_environment(&source).is_some());
        if leaves_bubblewrap
            || host.selected_workbench_engine().await? == protocol::WorkbenchEngine::Bubblewrap
        {
            crate::workbench::require_backend_restart_capability(start.backend_kind)?;
        }
    }
    let parent_project_id = parse_project_id(&input.parent_project_id)?;
    let (canonical_project_id, projects) = caller_project_scope(host, caller).await?;
    if !projects
        .iter()
        .any(|project| project.id == parent_project_id && !project.is_workbench())
    {
        return Err(format!(
            "parent_project_id {} is outside caller project scope {}",
            parent_project_id, canonical_project_id
        ));
    }
    let branch = input.branch.trim();
    if branch.is_empty() {
        return Err("branch must not be empty".to_owned());
    }
    let name = match input.name {
        Some(name) if name.trim().is_empty() => {
            return Err("name must not be empty when supplied".to_owned());
        }
        Some(name) => name,
        None => branch.to_owned(),
    };
    let base = input.base_ref.map(BaseRevision);
    let created = host
        .create_workbench(
            WorkbenchCreatePayload {
                parent_project_id,
                branch: GitBranchName(branch.to_owned()),
                name,
            },
            base,
        )
        .await
        .map_err(|error| error.to_string())?;
    let mut result = create_workbench_result(created)?;
    if input.action == protocol::WorkbenchCreateAction::Enter {
        host.schedule_agent_project_move(caller, Some(&ProjectId(result.project_id.clone()))).await
            .map_err(|error| format!("Workbench {} was created, but entry failed: {error}. Your project is unchanged; use tyde_move_to_project to enter it explicitly.", result.project_id))?;
        result.entry_scheduled = true;
    }
    Ok(result)
}

fn create_workbench_result(created: CreatedWorkbench) -> Result<CreateWorkbenchResult, String> {
    let project_id = created.project.id.0;
    let name = created.project.name;
    let ProjectSource::GitWorkbench {
        parent_project_id,
        branch,
        environment,
        ..
    } = created.project.source
    else {
        return Err(format!(
            "workbench_create returned standalone project {project_id}"
        ));
    };
    Ok(CreateWorkbenchResult {
        environment,
        entry_scheduled: false,
        project_id,
        name,
        branch: branch.0,
        parent_project_id: parent_project_id.0,
        roots: created
            .roots
            .into_iter()
            .map(|root| CreatedWorkbenchRootResult {
                parent_root: root.root.parent_root.0,
                worktree_root: root.root.worktree_root.0,
                base_commit: root.base_commit,
                parent_root_dirty: root.parent_root_dirty,
            })
            .collect(),
    })
}

async fn do_list_workbenches(
    host: &HostHandle,
    caller: &AgentId,
    global: bool,
) -> Result<ListWorkbenchesResult, String> {
    let (caller_project_id, projects) = if global {
        require_top_level_caller(host, caller).await?;
        if host
            .is_swarm_agent(caller)
            .await
            .map_err(|error| error.message)?
        {
            return Err("global=true is outside the swarm workspace scope".to_owned());
        }
        (
            host.project_id_for_agent(caller).await,
            host.list_projects().await?,
        )
    } else {
        let (_, projects) = caller_project_scope(host, caller).await?;
        (host.project_id_for_agent(caller).await, projects)
    };
    let interrupted_creations = host
        .project_catalog
        .snapshot_creations()
        .into_iter()
        .filter(|intent| {
            projects
                .iter()
                .any(|project| project.id == intent.payload.parent_project_id)
        })
        .collect();
    let projects = projects
        .into_iter()
        .map(|project| {
            let workspace_roots = project
                .root_paths()
                .into_iter()
                .map(|root| root.0)
                .collect();
            let (kind, parent_project_id, branch) = match &project.source {
                ProjectSource::Standalone { .. } => (ProjectKindOutput::Standalone, None, None),
                ProjectSource::GitWorkbench {
                    parent_project_id,
                    branch,
                    ..
                } => (
                    ProjectKindOutput::Workbench,
                    Some(parent_project_id.0.clone()),
                    Some(branch.0.clone()),
                ),
            };
            let environment = match &project.source {
                ProjectSource::GitWorkbench { environment, .. } => environment.clone(),
                ProjectSource::Standalone { .. } => protocol::WorkbenchEnvironment::Native,
            };
            ProjectOverview {
                environment,
                project_id: project.id.0,
                name: project.name,
                kind,
                parent_project_id,
                branch,
                workspace_roots,
            }
        })
        .collect();
    Ok(ListWorkbenchesResult {
        caller_project_id: caller_project_id.map(|id| id.0),
        projects,
        interrupted_creations,
    })
}

async fn do_remove_workbench(
    host: &HostHandle,
    caller: &AgentId,
    input: RemoveWorkbenchToolInput,
) -> Result<(), String> {
    let project_id = parse_project_id(&input.project_id)?;
    let caller_project_id = host
        .project_id_for_agent(caller)
        .await
        .ok_or_else(|| "authenticated caller is not assigned to a project".to_owned())?;
    if caller_project_id == project_id {
        return Err(
            "cannot remove the authenticated caller's active workbench; ask an agent in the parent project to remove it"
                .to_owned(),
        );
    }
    let (canonical_project_id, projects) = caller_project_scope(host, caller).await?;
    let target = projects
        .iter()
        .find(|project| project.id == project_id)
        .ok_or_else(|| {
            format!(
                "project_id {} is outside caller project scope {}",
                project_id, canonical_project_id
            )
        })?;
    if !target.is_workbench() {
        return Err(format!("project_id {project_id} is not a workbench"));
    }
    host.remove_workbench(WorkbenchRemovePayload {
        id: project_id,
        force: input.force,
    })
    .await
    .map_err(|error| error.to_string())
}

pub(crate) async fn do_list_launch_options(
    host: &HostHandle,
    include_host_operator: bool,
) -> Result<ListLaunchOptionsResult, String> {
    let settings = host.read_settings().await?;
    let catalog = host.read_launch_profile_catalog().await?;
    let backend_limits = host
        .read_backend_capacity_snapshots()
        .await
        .into_iter()
        .filter_map(|snapshot| {
            let report = match snapshot.state {
                BackendCapacityState::Known { report }
                | BackendCapacityState::Stale { report, .. } => report,
                BackendCapacityState::Unavailable { .. }
                | BackendCapacityState::Unsupported { .. }
                | BackendCapacityState::AuthError { .. }
                | BackendCapacityState::RateLimited { .. } => return None,
            };
            Some(BackendKnownLimits {
                backend_kind: snapshot.backend_kind,
                report,
                retrieved_at_ms: snapshot.retrieved_at_ms,
            })
        })
        .collect();
    let launch_profiles = catalog
        .entries
        .into_iter()
        .filter_map(|entry| match entry {
            LaunchProfileEntry::Ready { profile } => Some(AgentLaunchProfileOption {
                id: profile.id.0,
                label: profile.label,
                description: profile.description,
                backend_kind: profile.backend_kind,
            }),
            LaunchProfileEntry::Unavailable { .. } => None,
        })
        .collect();
    let custom_agents = host
        .list_custom_agents()
        .await?
        .into_iter()
        .filter(|agent| include_host_operator || agent.id.0 != protocol::OPERATOR_CUSTOM_AGENT_ID)
        .map(|agent| CustomAgentOption {
            hidden: agent.hidden,
            id: agent.id.0,
            name: agent.name,
            description: agent.description,
        })
        .collect();
    Ok(ListLaunchOptionsResult {
        enabled_backends: settings.enabled_backends,
        default_backend: settings.default_backend,
        complexity_tiers_enabled: settings.complexity_tiers_enabled,
        launch_profiles,
        default_launch_profile_id: catalog.default_profile_id.map(|id| id.0),
        launch_profile_preference: settings
            .delegation_launch_profile_order
            .into_iter()
            .map(|id| id.0)
            .collect(),
        backend_limits,
        custom_agents,
    })
}

pub(crate) async fn do_send_message(
    host: &HostHandle,
    agent_id: &AgentId,
    message: String,
    interrupt: bool,
    origin: protocol::MessageOrigin,
) -> Result<(), String> {
    let handle = host
        .agent_handle(agent_id)
        .await
        .ok_or_else(|| format!("unknown agent_id {}", agent_id.0))?;

    let payload = SendMessagePayload {
        message,
        images: None,
        origin: Some(origin),
        tool_response: None,
    };
    let result = if interrupt {
        handle.deliver_interrupt_message(payload).await
    } else {
        handle.deliver_steer_message(payload).await
    };
    tracing::info!(target: "tyde_project_entry_diagnostic", interrupt, accepted = result.is_ok(),
        "MCP delivery actor receipt");
    result
}

async fn do_team_describe(
    host: &HostHandle,
    caller_agent_id: AgentId,
) -> Result<TeamDescribeResult, String> {
    let data = host.describe_team_for_agent(caller_agent_id).await?;
    let catalog = team_preset_catalog();
    let mut members = Vec::with_capacity(data.members.len());
    for member in data.members {
        let profile = describe_member_profile(member.profile.as_ref(), &catalog)?;
        let custom_agent = if let Some(custom_agent_id) = member.custom_agent_id.as_ref() {
            let custom_agent =
                host.custom_agent_by_id(custom_agent_id)
                    .await?
                    .ok_or_else(|| {
                        format!(
                            "team member {} references missing custom agent {}",
                            member.id, custom_agent_id
                        )
                    })?;
            Some(TeamCustomAgentSummary {
                id: custom_agent.id,
                name: custom_agent.name,
                description: custom_agent.description,
            })
        } else {
            None
        };
        let binding = team_describe_binding(&data.bindings, &member.id)?;
        members.push(TeamDescribeMember {
            member,
            profile,
            custom_agent,
            binding,
        });
    }
    Ok(TeamDescribeResult {
        team: data.team,
        members,
    })
}

fn describe_member_profile(
    profile: Option<&protocol::TeamMemberPresetProfile>,
    catalog: &protocol::TeamPresetCatalog,
) -> Result<Option<TeamProfileSummary>, String> {
    let Some(profile) = profile else {
        return Ok(None);
    };
    let role_preset = match profile.role_preset_id.as_ref() {
        Some(role_preset_id) => Some(
            catalog
                .role_presets
                .iter()
                .find(|preset| preset.id == *role_preset_id)
                .ok_or_else(|| format!("missing role preset {role_preset_id}"))?
                .name
                .clone(),
        ),
        None => None,
    };
    let personality_preset = match profile.personality_preset_id.as_ref() {
        Some(personality_preset_id) => Some(
            catalog
                .personality_presets
                .iter()
                .find(|preset| preset.id == *personality_preset_id)
                .ok_or_else(|| format!("missing personality preset {personality_preset_id}"))?
                .name
                .clone(),
        ),
        None => None,
    };
    let mut traits = Vec::new();
    for trait_id in &profile.personality_traits {
        let name = catalog
            .personality_traits
            .iter()
            .find(|preset| preset.trait_id == *trait_id)
            .ok_or_else(|| format!("missing personality trait {trait_id:?}"))?
            .name
            .clone();
        traits.push(name);
    }
    Ok(Some(TeamProfileSummary {
        role_preset,
        personality_preset,
        traits,
    }))
}

fn team_describe_binding(
    bindings: &[TeamMemberBindingPayload],
    member_id: &TeamMemberId,
) -> Result<TeamMemberBindingPayload, String> {
    bindings
        .iter()
        .find(|binding| binding.member_id == *member_id)
        .cloned()
        .ok_or_else(|| format!("team member {member_id} has no team registry binding"))
}

async fn do_team_message_member(
    host: &HostHandle,
    caller_agent_id: AgentId,
    input: TeamMessageMemberToolInput,
) -> Result<TeamMessageMemberResult, String> {
    let member_id = parse_team_member_id(&input.member_id)?;
    if input.message.trim().is_empty() {
        return Err("message must not be empty".to_string());
    }
    let images = input.images.map(|images| {
        images
            .into_iter()
            .map(|image| ImageData {
                media_type: image.media_type,
                data: image.data,
            })
            .collect::<Vec<_>>()
    });
    if let Some(images) = images.as_ref() {
        for image in images {
            if image.media_type.trim().is_empty() {
                return Err("images media_type must not be empty".to_string());
            }
            if image.data.trim().is_empty() {
                return Err("images data must not be empty".to_string());
            }
        }
    }
    let outcome = host
        .message_team_member(caller_agent_id, member_id, input.message, images)
        .await?;
    Ok(TeamMessageMemberResult {
        member_id: outcome.member_id.0,
        agent_id: outcome.agent_id.0,
        queued: outcome.queued,
    })
}

async fn do_workflow_targets(
    host: &HostHandle,
    caller_agent_id: Option<&AgentId>,
) -> Result<WorkflowTargetsResponse, String> {
    host.workflow_targets_for_agent(caller_agent_id).await
}

async fn do_workflow_save(
    host: &HostHandle,
    input: WorkflowSaveRequest,
) -> Result<WorkflowSaveResponse, String> {
    host.workflow_save_from_agent(input).await
}

pub(crate) async fn do_list_agents(
    host: &HostHandle,
    caller_agent_id: Option<&AgentId>,
) -> Result<Vec<AgentOverview>, String> {
    if let Some(caller_agent_id) = caller_agent_id
        && host.agent_handle(caller_agent_id).await.is_none()
    {
        return Err(format!("unknown caller agent_id {}", caller_agent_id.0));
    }
    let agents = host
        .list_agents()
        .await
        .into_iter()
        .filter(|start| {
            caller_agent_id.is_none_or(|caller| start.parent_agent_id.as_ref() == Some(caller))
        })
        .collect::<Vec<_>>();
    let mut overviews = Vec::with_capacity(agents.len());
    for start in agents {
        let status = host
            .agent_status_snapshot(&start.agent_id)
            .await
            .ok_or_else(|| format!("missing status for agent_id {}", start.agent_id.0))?;
        overviews.push(AgentOverview {
            agent_id: start.agent_id.0,
            name: start.name,
            backend_kind: start.backend_kind,
            origin: start.origin,
            tyde_permissions: start.tyde_permissions,
            status: status.status(),
            workspace_roots: start.workspace_roots,
            parent_agent_id: start.parent_agent_id.map(|id| id.0),
            project_id: start.project_id.map(|id| id.0),
            created_at_ms: start.created_at_ms,
        });
    }
    overviews.sort_by_key(|o| o.created_at_ms);
    Ok(overviews)
}

async fn await_review_execution(
    handle: crate::review::ReviewHandle,
    caller: AgentId,
    execution_id: String,
    progress_reporter: Option<AwaitProgressReporter>,
) -> Result<protocol::ReviewToolSummary, String> {
    let mut changes = handle.changes.clone();
    let interval = progress_reporter
        .as_ref()
        .map_or(AWAIT_TOOL_PROGRESS_INTERVAL, |reporter| reporter.interval);
    let mut progress_tick = tokio::time::interval_at(Instant::now() + interval, interval);
    progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut progress = 0.0;
    loop {
        changes.borrow_and_update();
        let review = handle.snapshot().await?;
        let round = review
            .ai_reviewer
            .rounds
            .iter()
            .find(|round| round.id == execution_id)
            .ok_or_else(|| "Unknown review execution".to_owned())?;
        if round.requested_by.as_ref() != Some(&caller) {
            return Err("Only the requesting agent may reattach a review".to_owned());
        }
        let running = round
            .reviewers
            .iter()
            .filter(|reviewer| reviewer.status == protocol::ReviewAiReviewerStatus::Running)
            .count();
        if running == 0 {
            let completed = !round.reviewers.is_empty()
                && round
                    .reviewers
                    .iter()
                    .all(|reviewer| reviewer.status == protocol::ReviewAiReviewerStatus::Completed);
            let succeeded = round
                .reviewers
                .iter()
                .filter(|r| r.status == protocol::ReviewAiReviewerStatus::Completed)
                .count();
            return Ok(protocol::ReviewToolSummary {
                review_id: review.id.clone(),
                status: if completed {
                    protocol::ReviewCompletionStatus::Completed
                } else if succeeded > 0 {
                    protocol::ReviewCompletionStatus::Incomplete
                } else {
                    protocol::ReviewCompletionStatus::Failed
                },
                new_finding_count: review
                    .suggestions
                    .iter()
                    .filter(|s| s.execution_id.as_ref() == Some(&execution_id))
                    .count(),
                outstanding_count: outstanding_count(&review),
                failed_reviewer_count: round.reviewers.len() - succeeded,
            });
        }
        if let Some(reporter) = &progress_reporter {
            progress += 1.0;
            reporter.notify(progress, running).await;
        }
        tokio::select! {
            changed = changes.changed() => {
                changed.map_err(|_| "review actor stopped".to_owned())?;
            }
            _ = progress_tick.tick(), if progress_reporter.is_some() => {}
        }
    }
}

pub(crate) async fn do_await_agents(
    host: &HostHandle,
    agent_ids: Vec<AgentId>,
    context: RequestContext<RoleServer>,
    host_cancellation: Option<CancellationToken>,
    host_expiration: Option<CancellationToken>,
) -> Result<AwaitAgentsResult, AwaitToolFailure> {
    let cancellation_token = context.ct.clone();
    let progress_reporter = AwaitProgressReporter::from_context(&context);
    do_await_agents_with_progress(
        host,
        agent_ids,
        Some(cancellation_token),
        host_cancellation,
        host_expiration,
        progress_reporter,
    )
    .await
}

async fn do_await_agents_with_progress(
    host: &HostHandle,
    agent_ids: Vec<AgentId>,
    cancellation_token: Option<CancellationToken>,
    host_cancellation: Option<CancellationToken>,
    host_expiration: Option<CancellationToken>,
    progress_reporter: Option<AwaitProgressReporter>,
) -> Result<AwaitAgentsResult, AwaitToolFailure> {
    if agent_ids.is_empty() {
        return Err(AwaitToolFailure::Message(
            "agent_ids must contain at least one agent_id".to_owned(),
        ));
    }

    for agent_id in &agent_ids {
        if host.agent_status_snapshot(agent_id).await.is_none() {
            return Err(AwaitToolFailure::Message(format!(
                "unknown agent_id {}",
                agent_id.0
            )));
        }
    }

    let mut status_rx = host.subscribe_agent_status_changes().await;
    let progress_interval = progress_reporter
        .as_ref()
        .map(|reporter| reporter.interval)
        .unwrap_or(AWAIT_TOOL_PROGRESS_INTERVAL);
    let mut progress_tick =
        tokio::time::interval_at(Instant::now() + progress_interval, progress_interval);
    progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut progress_count = 0.0;
    let mut emitted_initial_progress = false;

    loop {
        if host_expiration
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(AwaitToolFailure::HostStopping);
        }
        let result = await_result_from_snapshot(host, &agent_ids).await?;
        if !result.ready.is_empty() || result.still_thinking.is_empty() {
            return Ok(result);
        }
        if let Some(progress_reporter) = progress_reporter.as_ref()
            && !emitted_initial_progress
        {
            progress_count += 1.0;
            progress_reporter
                .notify(progress_count, result.still_thinking.len())
                .await;
            emitted_initial_progress = true;
        }

        tokio::select! {
            biased;
            _ = async {
                if let Some(host_expiration) = host_expiration.as_ref() {
                    host_expiration.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                return Err(AwaitToolFailure::HostStopping);
            }
            changed = status_rx.changed() => {
                if changed.is_err() {
                    return Err(AwaitToolFailure::Message(
                        "agent status notification channel closed".to_owned(),
                    ));
                }
            }
            _ = progress_tick.tick(), if progress_reporter.is_some() => {
                let result = await_result_from_snapshot(host, &agent_ids).await?;
                if !result.ready.is_empty() || result.still_thinking.is_empty() {
                    return Ok(result);
                }
                if let Some(progress_reporter) = progress_reporter.as_ref() {
                    progress_count += 1.0;
                    progress_reporter
                        .notify(progress_count, result.still_thinking.len())
                        .await;
                }
            }
            _ = async {
                if let Some(host_cancellation) = host_cancellation.as_ref() {
                    host_cancellation.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                return Err(AwaitToolFailure::Message("agent await request cancelled".to_owned()));
            }
            _ = async {
                if let Some(cancellation_token) = cancellation_token.as_ref() {
                    cancellation_token.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                return Err(AwaitToolFailure::Message("agent await request cancelled".to_owned()));
            }
        }
    }
}

async fn await_result_from_snapshot(
    host: &HostHandle,
    agent_ids: &[AgentId],
) -> Result<AwaitAgentsResult, String> {
    let mut ready = Vec::new();
    let mut still_thinking = Vec::new();

    for agent_id in agent_ids {
        let Some(status) = host.agent_status_snapshot(agent_id).await else {
            ready.push(AwaitAgentStatus {
                agent_id: agent_id.0.clone(),
                status: AgentControlStatus::Idle,
            });
            continue;
        };
        let entry = AwaitAgentStatus {
            agent_id: agent_id.0.clone(),
            status: status.status(),
        };
        // A turn waiting on the user is ready: the caller must not block on
        // an answer only the user can give, and the typed status tells it the
        // agent has not finished.
        if status.activity() != protocol::AgentActivity::Thinking {
            ready.push(entry);
        } else {
            still_thinking.push(entry);
        }
    }

    Ok(AwaitAgentsResult {
        ready,
        still_thinking,
    })
}

pub(crate) async fn do_read_agent(
    host: &HostHandle,
    agent_id: &AgentId,
) -> Result<AgentControlReadResult, String> {
    let handle = host
        .agent_handle(agent_id)
        .await
        .ok_or_else(|| format!("unknown agent_id {}", agent_id.0))?;
    let latest = handle
        .read_latest_output()
        .await
        .ok_or_else(|| format!("agent {} is not available", agent_id.0))??;
    let status = host
        .agent_status_snapshot(agent_id)
        .await
        .ok_or_else(|| format!("missing status for agent_id {}", agent_id.0))?
        .status();

    Ok(AgentControlReadResult {
        agent_id: agent_id.clone(),
        status,
        output: latest,
    })
}

async fn do_read_agent_debug(
    host: &HostHandle,
    agent_id: &AgentId,
    after_seq: Option<u64>,
    limit: Option<u32>,
    max_bytes: Option<u32>,
) -> Result<AgentControlReadDebugResult, String> {
    let limit = limit
        .map(|value| value as usize)
        .unwrap_or(AGENT_CONTROL_DEFAULT_READ_LIMIT);
    if limit == 0 {
        return Err("limit must be greater than zero".to_string());
    }
    if limit > AGENT_CONTROL_MAX_READ_LIMIT {
        return Err(format!("limit must be <= {AGENT_CONTROL_MAX_READ_LIMIT}"));
    }
    let max_bytes = max_bytes
        .map(|value| value as usize)
        .unwrap_or(AGENT_CONTROL_DEFAULT_READ_MAX_BYTES);
    if max_bytes == 0 {
        return Err("max_bytes must be greater than zero".to_string());
    }
    if max_bytes > AGENT_CONTROL_MAX_READ_MAX_BYTES {
        return Err(format!(
            "max_bytes must be <= {AGENT_CONTROL_MAX_READ_MAX_BYTES}"
        ));
    }

    let handle = host
        .agent_handle(agent_id)
        .await
        .ok_or_else(|| format!("unknown agent_id {}", agent_id.0))?;
    let events = handle
        .read_output(after_seq, limit)
        .await
        .ok_or_else(|| format!("agent {} is not available", agent_id.0))?;
    let capped = cap_agent_control_events(events, max_bytes, after_seq)
        .map_err(|error| format!("failed to size agent output events: {error}"))?;

    Ok(AgentControlReadDebugResult {
        agent_id: agent_id.clone(),
        events: capped.events,
        next_after_seq: capped.next_after_seq,
        max_bytes,
        omitted_events: capped.omitted_events,
        omitted_event_bytes: capped.omitted_event_bytes,
    })
}

#[derive(Debug)]
pub(crate) struct SpawnRequestInput {
    pub(crate) workspace_roots: Vec<String>,
    pub(crate) prompt: String,
    pub(crate) launch_profile_id: Option<String>,
    pub(crate) backend_kind: Option<BackendKindInput>,
    pub(crate) parent_agent_id: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) cost_hint: Option<CostHintInput>,
    pub(crate) access_mode: Option<BackendAccessModeInput>,
    pub(crate) custom_agent_id: Option<String>,
}

impl From<SpawnAgentToolInput> for SpawnRequestInput {
    fn from(v: SpawnAgentToolInput) -> Self {
        let SpawnAgentToolInput {
            workspace_roots,
            prompt,
            launch_profile_id,
            backend_kind,
            parent_agent_id,
            project_id,
            name,
            cost_hint,
            access_mode,
            custom_agent_id,
            global: _,
            command: _,
            description: _,
            subagent_type: _,
        } = v;
        Self {
            workspace_roots,
            prompt,
            launch_profile_id,
            backend_kind,
            parent_agent_id,
            project_id,
            name,
            cost_hint,
            access_mode,
            custom_agent_id,
        }
    }
}

pub(crate) fn parse_agent_id(input: &str) -> Result<AgentId, String> {
    Uuid::parse_str(input).map_err(|err| format!("invalid agent_id '{input}': {err}"))?;
    Ok(AgentId(input.to_string()))
}

pub(crate) fn parse_agent_ids(inputs: Vec<String>) -> Result<Vec<AgentId>, String> {
    let mut agent_ids = Vec::with_capacity(inputs.len());
    for input in inputs {
        let agent_id = parse_agent_id(&input)?;
        if agent_ids.contains(&agent_id) {
            return Err(format!("duplicate agent_id {}", agent_id.0));
        }
        agent_ids.push(agent_id);
    }
    Ok(agent_ids)
}

fn parse_project_id(input: &str) -> Result<ProjectId, String> {
    Uuid::parse_str(input).map_err(|err| format!("invalid project_id '{input}': {err}"))?;
    Ok(ProjectId(input.to_string()))
}

fn parse_launch_profile_id(input: &str) -> Result<LaunchProfileId, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("launch_profile_id must not be empty".to_string());
    }
    Ok(LaunchProfileId(trimmed.to_owned()))
}

fn parse_team_member_id(input: &str) -> Result<TeamMemberId, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("member_id must not be empty".to_string());
    }
    Ok(TeamMemberId(trimmed.to_string()))
}

fn split_request_target(target: &str) -> Result<(&str, Option<AgentId>), String> {
    let path = target.split('?').next().unwrap_or(target);
    let Some((_, query)) = target.split_once('?') else {
        return Ok((path, None));
    };
    Ok((path, parse_agent_id_from_query(query)?))
}

fn parse_agent_id_from_query(query: &str) -> Result<Option<AgentId>, String> {
    let mut parsed = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != "agent_id" {
            continue;
        }
        if parsed.is_some() {
            return Err("agent_id query parameter must not be repeated".to_owned());
        }
        let decoded = percent_decode_query_component(value)
            .ok_or_else(|| format!("invalid agent_id query parameter encoding: {value}"))?;
        parsed = Some(parse_agent_id(&decoded)?);
    }
    Ok(parsed)
}

fn percent_decode_query_component(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut chars = value.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let high = chars.next()?;
                let low = chars.next()?;
                let decoded = (decode_hex_nibble(high)? << 4) | decode_hex_nibble(low)?;
                bytes.push(decoded);
            }
            _ => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).ok()
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn healthz_handler() -> impl IntoResponse {
    Json(HealthResponse { status: "ok" })
}
