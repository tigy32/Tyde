use futures_util::future::BoxFuture;
use protocol::{AcpAdapterId, AcpAgentSpec, BackendKind, SessionId};
use tyde_agent_adapter::{BackendCapabilities, BackendCapability};

use super::acp::adapter::{AcpAgentAdapter, AcpCapabilities, AcpSessionKind, AcpSessionRoots};
use super::acp::adapter::{LoadedSession, NormalizedUpdate};
use super::acp::{AcpBridge, AcpSpawnSpec};
use super::{Backend, BackendSpawnConfig};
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
        Some(Box::pin(read_capacity()))
    }

    fn normalize_capabilities(&self, capabilities: &mut AcpCapabilities) {
        // Bob advertises interactive SSO even for authenticated API key sessions.
        // session/new validates the stored login or BOB_API_KEY itself.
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
        _context: &super::BackendProbeContext,
    ) -> protocol::BackendCapacityState {
        read_capacity().await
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
        _session_id: &SessionId,
        _relocation: &super::BackendSessionRelocation,
    ) -> Result<(), String> {
        Err("IBM Bob cannot relocate sessions between workspaces".into())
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

#[derive(serde::Deserialize)]
struct Profile {
    instances: Vec<Instance>,
}

#[derive(serde::Deserialize)]
struct Instance {
    plan_name: String,
    refresh_at: Option<u64>,
    teams: Vec<Team>,
}

#[derive(serde::Deserialize)]
struct Team {
    usage: f64,
    budget_limit: Option<f64>,
}

async fn read_capacity() -> protocol::BackendCapacityState {
    use protocol::{
        BackendCapacityState as State, CapacityBucket, CapacityBucketId, CapacityCoverage,
        CapacityErrorCode, CapacityErrorDetail, CapacityMeasure, CapacityPlanLabel, CapacityReport,
        CapacityReset, CapacityScope, CapacitySource, CapacityUnavailableReason as Reason,
        CapacityWindow, ValueProvenance,
    };

    let auth_error = || State::AuthError {
        detail: CapacityErrorDetail {
            code: CapacityErrorCode::NotAuthenticated,
            summary: "IBM Bob capacity requires a valid General BOB_API_KEY".into(),
        },
    };
    let Ok(key) = std::env::var("BOB_API_KEY") else {
        return auth_error();
    };
    if key.trim().is_empty() {
        return auth_error();
    }
    let Ok(mut header) = reqwest::header::HeaderValue::from_str(&format!("apikey {key}")) else {
        return auth_error();
    };
    header.set_sensitive(true);
    crate::install_default_crypto_provider();
    let unreachable = State::Unavailable {
        reason: Reason::SourceUnreachable,
    };
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return unreachable;
    };
    let Ok(response) = client
        .get("https://api.us-east.bob.ibm.com/admin/v1/profile")
        .header(reqwest::header::AUTHORIZATION, header)
        .send()
        .await
    else {
        return unreachable;
    };
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return auth_error(),
        429 => {
            return State::RateLimited {
                detail: CapacityErrorDetail {
                    code: CapacityErrorCode::RateLimited,
                    summary: "IBM Bob rate limited the account lookup".into(),
                },
                retry_at_ms: None,
            };
        }
        _ => return unreachable,
    }
    let malformed = State::Unavailable {
        reason: Reason::MalformedReport,
    };
    let Ok(profile) = response.json::<Profile>().await else {
        return malformed;
    };
    // A general key can span teams. Never attribute a different team's budget
    // to the active session when there is no unambiguous account.
    let [instance] = profile.instances.as_slice() else {
        return ambiguous_account();
    };
    let [team] = instance.teams.as_slice() else {
        return ambiguous_account();
    };
    let Some(limit) = team.budget_limit else {
        return ambiguous_account();
    };
    if limit <= 0.0 || team.usage < 0.0 {
        return malformed;
    }
    let used_percent = (team.usage / limit * 100.0).round().min(100.0) as u8;
    State::Known {
        report: CapacityReport {
            source: CapacitySource::BobProfile,
            observed_at_ms: None,
            plan: Some(CapacityPlanLabel {
                label: instance.plan_name.clone(),
            }),
            buckets: vec![CapacityBucket {
                id: CapacityBucketId::BobMonthly,
                label: "Monthly Bobcoins".into(),
                measure: CapacityMeasure::CreditUsage {
                    used: team.usage.to_string(),
                    limit: limit.to_string(),
                    used_percent,
                    remaining_percent: 100 - used_percent,
                    provenance: ValueProvenance {
                        vendor_reported: false,
                    },
                },
                scope: CapacityScope::Account,
                window: CapacityWindow::NotReported,
                reset: instance
                    .refresh_at
                    .and_then(|s| s.checked_mul(1000))
                    .map(|at_ms| CapacityReset::At { at_ms })
                    .unwrap_or(CapacityReset::NotReported),
                status: None,
            }],
            coverage: CapacityCoverage::RepresentativeBucketOnly,
        },
    }
}

fn ambiguous_account() -> protocol::BackendCapacityState {
    protocol::BackendCapacityState::Unsupported {
        reason: protocol::CapacityUnsupportedReason::AccountTypeNotReported,
    }
}
