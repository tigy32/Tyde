use crate::process_env::launch::{WorkspacePath, environment_var_os, pty, spawn, spawn_blocking};
use futures_util::future::BoxFuture;
use protocol::{AcpAdapterId, AcpAgentSpec, BackendKind, SessionId};
use protocol::{BackendCapacityState as State, CapacityUnavailableReason as Reason};
use tyde_agent_adapter::{BackendCapabilities, BackendCapability};

use super::acp::adapter::{AcpAgentAdapter, AcpCapabilities, AcpSessionKind, AcpSessionRoots};
use super::acp::adapter::{LoadedSession, NormalizedUpdate};
use super::acp::{AcpBridge, AcpSpawnSpec};
use super::{Backend, BackendExecutionTarget, BackendSessionRelocation, BackendSpawnConfig};
use serde_json::{Value, json};

pub(super) struct BobAdapter(pub AcpAgentSpec);

impl AcpAgentAdapter for BobAdapter {
    fn id(&self) -> AcpAdapterId {
        AcpAdapterId::Bob
    }

    fn display_name(&self) -> &str {
        "IBM Bob"
    }

    fn backend_kind(&self) -> BackendKind {
        BackendKind::Bob
    }

    fn agent_name(&self) -> &str {
        "bob"
    }

    fn normalize_tool_name<'a>(
        &self,
        title: &'a str,
        _args: &Value,
        params: &Value,
    ) -> std::borrow::Cow<'a, str> {
        // Live MCP calls carry only Bob's running label, unlike task exports
        // which carry the original mcp__server__tool signature.
        if params["kind"] == "other"
            && let Some(label) = title.strip_prefix("Running ")
            && let Some((tool, server)) = label.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
            && !server.is_empty()
            && !tool.is_empty()
        {
            let name = tool.to_ascii_lowercase().replace(' ', "_");
            return format!("mcp__{server}__{name}").into();
        }
        title.into()
    }

    fn is_mcp_tool(
        &self,
        tool_name: &str,
        _params: &Value,
        servers: &[super::StartupMcpServer],
    ) -> bool {
        servers
            .iter()
            .any(|server| tool_name.starts_with(&format!("mcp__{}__", server.name)))
    }

    fn steered_prompt(&self, steering: &str, message: &str) -> String {
        format!(
            "{STEERING}{}>\n{steering}{END_STEERING}{message}",
            steering.len()
        )
    }

    fn resumes_on_fresh_connection(&self) -> bool {
        true
    }

    fn normalize_session_settings(&self, response: &mut Value) {
        // Bob exposes only team selection under configOptions. The session
        // mode lives exclusively in the standard modes object.
        if let Some(fields) = response.as_object_mut() {
            fields.remove("configOptions");
        }
    }

    fn load_session<'a>(
        &'a self,
        bridge: &'a AcpBridge,
        params: Value,
    ) -> BoxFuture<'a, Result<LoadedSession, String>> {
        Box::pin(async move {
            let session_id = params["sessionId"]
                .as_str()
                .ok_or("Missing Bob session")?
                .to_owned();
            // Bob schedules session/load notifications after its reply with
            // no end marker. Resume without replay and read one atomic snapshot.
            let response = bridge.request("session/resume", params).await?;
            let task = export_task(bridge, &session_id).await?;
            replay(response, task)
        })
    }

    fn session_meter<'a>(
        &'a self,
        bridge: &'a AcpBridge,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<protocol::types::SessionMeter>, String>> {
        Box::pin(async move {
            let snapshot = export_task(bridge, session_id).await?;
            meter(&snapshot).map(Some)
        })
    }

    fn account_capacity(&self) -> Option<BoxFuture<'static, protocol::BackendCapacityState>> {
        Some(Box::pin(read_capacity(self.0.command.clone())))
    }

    fn normalize_capabilities(&self, capabilities: &mut AcpCapabilities) {
        // Bob advertises SSO even when signed in. Let session/new validate the CLI login.
        capabilities
            .auth_methods
            .retain(|method| method.id != "sso");
    }

    fn resolve_roots<'a>(
        &'a self,
        workspace_roots: &'a [String],
        _kind: AcpSessionKind,
    ) -> BoxFuture<'a, Result<AcpSessionRoots, String>> {
        Box::pin(async move {
            let scope_root = super::pick_workspace_root(workspace_roots, self.display_name())?;
            Ok(AcpSessionRoots {
                session_cwd: scope_root.clone(),
                scope_root,
            })
        })
    }

    fn spawn_spec(&self, roots: &AcpSessionRoots) -> Result<AcpSpawnSpec, String> {
        Ok(AcpSpawnSpec::new("IBM Bob", &self.0.command, &["acp"])
            .with_local_cwd(roots.session_cwd.clone()))
    }
}

async fn export_task(bridge: &AcpBridge, id: &str) -> Result<Value, String> {
    let mut snapshot = bridge
        .request("_bob/task/export", json!({"sessionId": id}))
        .await
        .map_err(|_| "IBM Bob task export failed")?;
    snapshot["tasks"]
        .as_array_mut()
        .and_then(|tasks| tasks.iter_mut().find(|entry| entry["task"]["id"] == id))
        .map(Value::take)
        .ok_or_else(|| "IBM Bob export missing requested task".into())
}

fn meter(snapshot: &Value) -> Result<protocol::types::SessionMeter, String> {
    let task = &snapshot["task"];
    let costs = &task["costs"];
    let input_tokens = costs["contextTokens"]
        .as_u64()
        .ok_or("Missing Bob context usage")?;
    let context_window = task["env"]["model"]["contextWindow"]
        .as_u64()
        .filter(|window| *window > 0 && *window >= input_tokens)
        .ok_or("Invalid Bob context window")?;
    let cost = costs["cost"].as_number().ok_or("Missing Bobcoin usage")?;
    Ok(protocol::types::SessionMeter::Reported {
        context: protocol::CurrentContextUsage::Known {
            input_tokens,
            context_window,
        },
        cumulative_cost: cost.to_string(),
        unit: "Bobcoins".into(),
    })
}

const STEERING: &str = "<tyde_steering bytes=";
const END_STEERING: &str = "\n</tyde_steering>\n\n";

fn user_text(message: &Value) -> Result<&str, String> {
    if let Some(mask) = message["_meta"].get("mask") {
        return mask.as_str().ok_or_else(|| "Invalid Bob user mask".into());
    }
    let text = super::workspace_prompt_user_text(
        message["content"].as_str().ok_or("Missing Bob user text")?,
    );
    let Some(payload) = text.strip_prefix(STEERING) else {
        return Ok(text);
    };
    let (size, body) = payload
        .split_once(">\n")
        .ok_or("Invalid Bob steering header")?;
    size.parse::<usize>()
        .ok()
        .and_then(|len| body.get(len..))
        .and_then(|suffix| suffix.strip_prefix(END_STEERING))
        .ok_or_else(|| "Invalid Bob steering envelope".into())
}

fn replay(response: Value, snapshot: Value) -> Result<LoadedSession, String> {
    let mut last_assistant = None;
    let mut updates = Vec::new();
    let messages = snapshot["messages"]
        .as_array()
        .ok_or("Invalid IBM Bob history")?;
    for entry in messages {
        let message = &entry["data"];
        let meta = &message["_meta"];
        if ["hide", "ignore", "summary"]
            .iter()
            .any(|flag| meta[*flag] == true)
        {
            continue;
        }
        let text = &message["content"];
        let id = &message["id"];
        match message["role"].as_str() {
            Some("user") => {
                let text = user_text(message)?;
                let mut content = vec![json!({"type":"text","text":text})];
                if let Some(images) = message.get("images") {
                    for image in images.as_array().ok_or("Invalid Bob images")? {
                        let mime = image["mediaType"]
                            .as_str()
                            .filter(|s| s.starts_with("image/"))
                            .ok_or("Invalid Bob image type")?;
                        let data = image["data"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or("Invalid Bob image data")?;
                        content.push(json!({"type":"image","data":data,"mimeType":mime}));
                    }
                }
                updates.push(NormalizedUpdate {
                    session_update: "user_message_chunk",
                    params: json!({"content":content}),
                });
            }
            Some("assistant") => {
                for (kind, field) in [
                    ("agent_thought_chunk", "reasoning"),
                    ("agent_message_chunk", "content"),
                ] {
                    let Some(value) = message.get(field) else {
                        continue;
                    };
                    let body = value.as_str().ok_or("Invalid IBM Bob assistant text")?;
                    if !body.is_empty() {
                        last_assistant = Some(protocol::ChatMessageId(
                            id.as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or("Missing Bob message identity")?
                                .to_owned(),
                        ));
                        updates.push(NormalizedUpdate {
                            session_update: kind,
                            params: json!({"messageId":id,"text":body}),
                        });
                    }
                }
            }
            Some("tool") => {
                let usage = &message["toolUsage"];
                let signature = &usage["signature"];
                let tool_id = signature["id"]
                    .as_str()
                    .ok_or("Missing Bob tool identity")?;
                let status = match signature.get("isError") {
                    Some(Value::Bool(true)) => "failed",
                    None | Some(Value::Bool(false)) => "completed",
                    _ => return Err("Invalid Bob tool outcome".into()),
                };
                updates.push(NormalizedUpdate {
                    session_update: "tool_call",
                    params: json!({
                        "toolCallId":tool_id, "title":signature["name"],"kind":usage["permission"],
                        "status":status,"rawInput":signature["arguments"],"rawOutput":text
                    }),
                });
            }
            Some("system") => {}
            _ => return Err("Invalid IBM Bob history role".into()),
        }
    }
    let metadata = if let Some(message_id) = last_assistant {
        let mut usage = protocol::MessageTokenUsage::unavailable(
            protocol::TokenUsageUnavailableReason::BackendDidNotReport,
        );
        usage.session_meter = Some(Box::new(meter(&snapshot)?));
        Some(protocol::MessageMetadataUpdateData {
            message_id,
            model_info: None,
            token_usage: Some(usage),
            context_breakdown: None,
        })
    } else {
        None
    };
    Ok(LoadedSession {
        response,
        updates,
        metadata,
    })
}

fn agent_spec() -> AcpAgentSpec {
    AcpAgentSpec {
        command: "bob".into(),
        args: vec!["acp".into()],
        cwd: None,
        env: Default::default(),
        adapter: AcpAdapterId::Bob,
    }
}

fn configure(mut config: BackendSpawnConfig) -> BackendSpawnConfig {
    config.acp_agent = Some(agent_spec());
    config.cost_hint = None;
    config
}

fn task_workspace(target: &BackendExecutionTarget) -> Result<(std::path::PathBuf, String), String> {
    if target.roots.len() > 1 {
        return Err("IBM Bob can only relocate a single workspace root".into());
    }
    target.scope.run_sync(|| {
        let root = super::pick_workspace_root(&target.roots, "IBM Bob")?;
        let cwd = WorkspacePath::host(root)?.execution_string()?;
        if cwd.contains('?') {
            return Err("IBM Bob interprets '?' in a workspace path as a URI query".into());
        }
        let development = environment_var_os("NODE_ENV").is_some_and(|env| env == "development");
        let database = crate::paths::execution_home_dir()?
            .join(".bob")
            .join(if development { "dev-db" } else { "db" })
            .join("bob.db");
        Ok((
            WorkspacePath::execution(database)?.on_host().to_owned(),
            cwd,
        ))
    })
}

fn relocate_task(id: &SessionId, relocation: &BackendSessionRelocation) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags, params};

    let (database, source) = task_workspace(&relocation.source)?;
    let (target, destination) = task_workspace(&relocation.destination)?;
    if database != target {
        return Err("IBM Bob cannot move a task between different native stores".into());
    }

    // Bob's import assigns new task and message IDs. Scope the native change
    // to the entire idle task tree or none of it, in the same SQLite statement.
    const ELIGIBLE: &str = "
        WITH RECURSIVE family(id) AS (
            SELECT id FROM tasks WHERE id = ?1 AND parent_id IS NULL AND task_type = 'normal'
            UNION ALL
            SELECT t.id FROM tasks t JOIN family ON t.parent_id = family.id
        )
        SELECT id FROM family WHERE NOT EXISTS (
            SELECT 1 FROM tasks WHERE id IN family AND (
                project_id IS NOT ('file:' || ?2)
                OR json_extract(env, '$.scheme') IS NOT 'file'
                OR json_extract(env, '$.workspace') IS NOT ?2
                OR json_extract(env, '$.staticEnvInfo.primaryWorkspace') IS NOT ?2
                OR (locked_by IS NOT NULL AND
                    (lock_lease_until IS NULL OR lock_lease_until >= unixepoch('subsec') * 1000))
            )
        )";
    let moving = source != destination;
    let flags = if moving {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(database, flags)
        .map_err(|error| format!("Cannot open the IBM Bob task store: {error}"))?;
    let eligible = if moving {
        db.execute(
            &format!(
                "UPDATE tasks SET project_id = 'file:' || ?3,
                 env = json_replace(env, '$.workspace', ?3, '$.staticEnvInfo.primaryWorkspace', ?3)
                 WHERE id IN ({ELIGIBLE})"
            ),
            params![id.0, source, destination],
        )
        .map(|tasks| tasks > 0)
    } else {
        // Bubblewrap changes the host checkout, not Bob's execution path.
        db.prepare(ELIGIBLE)
            .and_then(|mut query| query.exists(params![id.0, source]))
    }
    .map_err(|error| format!("Cannot relocate the IBM Bob task: {error}"))?;
    if !eligible {
        return Err("IBM Bob task tree is missing, locked, or outside the source workspace".into());
    }
    tracing::info!(moving, "Verified closed IBM Bob task workspace");
    Ok(())
}

pub struct BobBackend(super::acp::backend::KiroBackend);

impl Backend for BobBackend {
    fn capabilities() -> BackendCapabilities {
        [
            BackendCapability::SessionMeter,
            BackendCapability::ContextUsageReported,
            BackendCapability::CapacityTelemetry,
            BackendCapability::OutOfBandCapacity,
            BackendCapability::ListSessions,
            BackendCapability::ResumeSession,
            BackendCapability::ImageInput,
            BackendCapability::Interrupt,
            BackendCapability::SessionSettings,
            BackendCapability::StartupMcpServers,
            BackendCapability::AgentControlTools,
            BackendCapability::GenericModifyFile,
            BackendCapability::GenericReadFiles,
            BackendCapability::GenericOtherTool,
            BackendCapability::SlashCommands,
        ]
        .into()
    }

    async fn read_capacity_out_of_band(
        context: &super::BackendProbeContext,
    ) -> protocol::BackendCapacityState {
        read_capacity(
            context
                .program
                .clone()
                .unwrap_or_else(|| agent_spec().command),
        )
        .await
    }

    fn session_settings_schema() -> protocol::SessionSettingsSchema {
        protocol::SessionSettingsSchema {
            backend_kind: BackendKind::Bob,
            model_resolutions: Default::default(),
            fields: vec![protocol::SessionSettingField {
                key: "mode".into(),
                label: "Mode".into(),
                description: None,
                select_options_by_setting: None,
                use_slider: false,
                field_type: protocol::SessionSettingFieldType::Select {
                    options: Vec::new(),
                    default: None,
                    nullable: false,
                },
            }],
        }
    }

    fn has_dynamic_session_schema() -> bool {
        true
    }

    async fn discover_in_workspace(
        context: &super::BackendProbeContext,
    ) -> Result<super::BackendDiscovery, super::BackendDiscoveryError> {
        let mut spec = agent_spec();
        if let Some(program) = &context.program {
            spec.command.clone_from(program);
        }
        let mut schema = super::acp::backend::probe_session_settings_schema(
            &context.workspace_roots,
            None,
            Some(&spec),
        )
        .await?;
        schema.backend_kind = BackendKind::Bob;
        for field in &mut schema.fields {
            if let protocol::SessionSettingFieldType::Select { nullable, .. } =
                &mut field.field_type
            {
                *nullable = false;
            }
        }
        Ok(super::BackendDiscovery {
            schema,
            launch_profiles: Vec::new(),
        })
    }

    async fn relocate_stopped_session(
        session_id: &SessionId,
        relocation: &BackendSessionRelocation,
    ) -> Result<(), String> {
        let id = session_id.clone();
        let relocation = relocation.clone();
        spawn_blocking(move || relocate_task(&id, &relocation))
            .await
            .map_err(|_| "IBM Bob task relocation worker failed")?
    }

    async fn spawn_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, crate::backend::EventStream), String> {
        let (backend, events) = crate::backend::acp::backend::KiroBackend::spawn(
            workspace_roots,
            configure(config),
            initial_input,
        )
        .await?;
        Ok((Self(backend), events))
    }

    async fn resume_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> Result<(Self, crate::backend::EventStream), String> {
        let (backend, events) = crate::backend::acp::backend::KiroBackend::resume(
            workspace_roots,
            configure(config),
            session_id,
        )
        .await?;
        Ok((Self(backend), events))
    }

    async fn fork_in_workspace(
        _workspace_roots: Vec<String>,
        _config: BackendSpawnConfig,
        _from_session_id: SessionId,
        _initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, crate::backend::EventStream), crate::backend::BackendStartupError> {
        Err(crate::backend::BackendStartupError::unsupported(
            crate::backend::backend_fork_unsupported_message(BackendKind::Bob),
        ))
    }

    async fn list_sessions_in_workspace(
        context: &crate::backend::BackendProbeContext,
    ) -> Result<Vec<crate::backend::BackendSession>, String> {
        let mut spec = agent_spec();
        if let Some(program) = &context.program {
            spec.command.clone_from(program);
        }
        super::acp::backend::list_native_sessions(&BobAdapter(spec), &context.workspace_roots).await
    }

    fn session_id(&self) -> SessionId {
        self.0.session_id()
    }

    fn validate_runtime_session_settings_update(
        _current: &protocol::SessionSettingsValues,
        update: &protocol::SessionSettingsValues,
    ) -> Result<(), String> {
        if update.0.iter().any(|(key, value)| key != "mode" || !matches!(value, protocol::SessionSettingValue::String(mode) if !mode.trim().is_empty())) {
            return Err("IBM Bob requires an explicit session mode".into());
        }
        Ok(())
    }

    async fn update_session_settings(
        &mut self,
        payload: protocol::SetSessionSettingsPayload,
    ) -> Result<(), String> {
        Self::validate_runtime_session_settings_update(&Default::default(), &payload.values)?;
        self.0.update_session_settings(payload).await
    }

    async fn read_session_settings(&self) -> Result<protocol::SessionSettingsValues, String> {
        let mut settings = self.0.read_session_settings().await?;
        settings.0.retain(|key, _| key == "mode");
        Ok(settings)
    }

    async fn send(&self, input: protocol::AgentInput) -> bool {
        self.0.send(input).await
    }

    async fn interrupt(&self) -> bool {
        self.0.interrupt().await
    }

    async fn shutdown(self) {
        self.0.shutdown().await;
    }
}

const UNREACHABLE: State = State::Unavailable {
    reason: Reason::SourceUnreachable,
};
const MALFORMED: State = State::Unavailable {
    reason: Reason::MalformedReport,
};

// Interactive Bob opens a browser when signed out. ACP rejects the same
// startup without prompting. Close this empty, prompt-free session before
// opening /status. Bob refuses ACP sessions in the explicitly untrusted
// folder used by the interactive panel.
async fn check_cli_session(program: &str) -> Result<(), Box<State>> {
    let cwd = spawn_blocking(|| super::tyde_owned_no_root_cwd("bob-check"))
        .await
        .map_err(|_| UNREACHABLE)?
        .map_err(|_| UNREACHABLE)?;
    let spec = AcpSpawnSpec::new(
        "IBM Bob",
        program,
        &["acp", "--disable-mcp", "--disable-subagents"],
    )
    .with_local_cwd(&cwd);
    let (bridge, _events) = AcpBridge::spawn(spec).await.map_err(|_| UNREACHABLE)?;
    let outcome = async {
        bridge
            .request(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await
            .map_err(|_| UNREACHABLE)?;
        let session = bridge
            .request_typed("session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await
            .map_err(|err| match err {
                super::acp::AcpRequestError::Rejected(message)
                    if message.contains("(code -32000)") =>
                {
                    State::AuthError {
                        detail: protocol::CapacityErrorDetail {
                            code: protocol::CapacityErrorCode::NotAuthenticated,
                            summary: "Sign in to IBM Bob Shell".into(),
                        },
                    }
                }
                _ => UNREACHABLE,
            })?;
        let id = session["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(MALFORMED)?;
        bridge
            .request("session/close", json!({"sessionId":id}))
            .await
            .map_err(|_| UNREACHABLE)?;
        Ok(())
    }
    .await;
    bridge.shutdown().await;
    outcome
}

const STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TIMED_OUT: State = State::Unavailable {
    reason: Reason::SourceTimedOut,
};

async fn read_capacity(program: String) -> State {
    // Bob exposes /status only in its interactive terminal. Keep the process
    // owner alive through cleanup even if the caller drops its refresh.
    spawn(async move {
        let deadline = tokio::time::Instant::now() + STATUS_TIMEOUT;
        match tokio::time::timeout_at(deadline, check_cli_session(&program)).await {
            Ok(Ok(())) => {}
            Ok(Err(state)) => return *state,
            Err(_) => return TIMED_OUT,
        }
        let Ok(Ok(pty::Session { master, mut child })) = spawn_blocking(move || {
            let mut command = crate::process_env::command(program)?;
            command
                .current_dir(super::tyde_owned_no_root_cwd("bob-status")?)
                .args(["chat", "--disable-mcp", "--disable-subagents", "/status"]);
            pty::spawn(
                command,
                portable_pty::PtySize {
                    rows: 55,
                    cols: 140,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())
        })
        .await
        else {
            return UNREACHABLE;
        };
        let mut read = spawn_blocking(move || {
            let reader = master.try_clone_reader()?;
            let mut writer = master.take_writer()?;
            let state = read_status(
                reader,
                &mut writer,
                #[cfg(unix)]
                master
                    .as_raw_fd()
                    .ok_or_else(|| anyhow::anyhow!("No Bob terminal fd"))?,
                #[cfg(unix)]
                deadline.into_std(),
            )
            .unwrap_or(UNREACHABLE);
            // A PTY writer can send Enter + EOF on drop. Retain it until the
            // child has exited, including when an unexpected prompt appears.
            Ok::<_, anyhow::Error>((state, master, writer))
        });
        let result = tokio::time::timeout_at(deadline, &mut read).await;
        let cleanup = spawn_blocking(move || {
            child.kill()?;
            child.wait()
        })
        .await;
        if !cleanup.is_ok_and(|exit| exit.is_ok()) {
            return UNREACHABLE;
        }
        match result {
            Ok(Ok(Ok((state, ..)))) => state,
            Ok(_) => UNREACHABLE,
            Err(_) => TIMED_OUT,
        }
    })
    .await
    .unwrap_or(UNREACHABLE)
}

fn read_status(
    mut reader: impl std::io::Read,
    mut writer: impl std::io::Write,
    #[cfg(unix)] fd: std::os::fd::RawFd,
    #[cfg(unix)] deadline: std::time::Instant,
) -> std::io::Result<State> {
    let ansi = regex::Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").expect("ANSI pattern");
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let mut selecting = false;
    let mut declined = false;
    while output.len() < 256 * 1024 {
        // A descendant may retain the slave after Bob exits. Bound the
        // blocking reader independently of process exit and terminal EOF.
        #[cfg(unix)]
        {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Ok(TIMED_OUT);
            };
            let mut event = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: master owns fd through this call, and poll receives
            // one live, writable pollfd for the single terminal reader.
            match unsafe { libc::poll(&mut event, 1, remaining.as_millis() as i32) } {
                0 => return Ok(TIMED_OUT),
                -1 => {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                _ => {}
            }
        }
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(UNREACHABLE);
        }
        output.extend_from_slice(&buffer[..count]);
        let text = String::from_utf8_lossy(&output);
        let screen = ansi.replace_all(&text, "");
        if !declined && screen.contains("Do you trust this folder?") {
            // Never authorize a directory. Only confirm an explicitly
            // selected "Don't trust", not a positional menu default.
            if selecting && screen.contains("→ 3. Don't trust") {
                writer.write_all(b"\r")?;
                declined = true;
            } else if !selecting
                && screen.contains("→ 1. Trust folder")
                && screen.contains("3. Don't trust")
            {
                writer.write_all(b"\x1b[A")?;
                selecting = true;
            }
        }
        if let Some(state) = status_capacity(&screen) {
            return Ok(state);
        }
    }
    Ok(MALFORMED)
}

fn status_capacity(screen: &str) -> Option<State> {
    use protocol::{
        CapacityBucket, CapacityBucketId, CapacityCoverage, CapacityMeasure, CapacityReport,
        CapacityReset, CapacityScope, CapacitySource, CapacityWindow, ValueProvenance,
    };
    let (_, overview) = screen.rsplit_once("Task Overview")?;
    let (_, rows) = overview.rsplit_once("Monthly Budget:")?;
    let (budget, rest) = rows.split_once('\n')?;
    let usage = rest
        .trim_start()
        .strip_prefix("Monthly Usage:")?
        .split_once('\n')?
        .0
        .trim();
    let budget = budget.trim();
    if budget == "Fetching budget..." || usage == "Fetching budget..." {
        return None;
    }
    if budget == "Unlimited" {
        return Some(State::Unsupported {
            reason: protocol::CapacityUnsupportedReason::AccountTypeNotReported,
        });
    }
    if budget == "—" || usage == "—" {
        return Some(UNREACHABLE);
    }
    let coins = |row: &str| {
        row.strip_suffix('🅞')?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    };
    let (Some(limit), Some(used)) = (coins(budget), coins(usage)) else {
        return Some(MALFORMED);
    };
    if limit <= 0.0 || used < 0.0 {
        return Some(MALFORMED);
    }
    let used_percent = (used / limit * 100.0).round().min(100.0) as u8;
    Some(State::Known {
        report: CapacityReport {
            retired_buckets: Vec::new(),
            source: CapacitySource::BobProfile,
            observed_at_ms: None,
            plan: None,
            buckets: vec![CapacityBucket {
                id: CapacityBucketId::BobMonthly,
                label: "Monthly Bobcoins".into(),
                measure: CapacityMeasure::CreditUsage {
                    used: used.to_string(),
                    limit: limit.to_string(),
                    used_percent,
                    remaining_percent: 100 - used_percent,
                    provenance: ValueProvenance {
                        vendor_reported: false,
                    },
                },
                scope: CapacityScope::Account,
                window: CapacityWindow::NotReported,
                reset: CapacityReset::NotReported,
                status: None,
            }],
            coverage: CapacityCoverage::RepresentativeBucketOnly,
        },
    })
}
