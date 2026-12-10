use std::borrow::Cow;
use std::io::Write;

use futures_util::future::BoxFuture;
use protocol::{
    AcpAdapterId, AcpAgentSpec, BackendKind, MessageTokenUsage, SlashCommand, TokenUsage,
};
use serde_json::{Value, json};
use tyde_process_env::launch::WorkspacePath;

use crate::backend::READ_ONLY_ACCESS_MODE_INSTRUCTIONS;
use crate::backend::acp::AcpSpawnSpec;
use crate::backend::acp::adapter::{
    AcpAgentAdapter, AcpSessionKind, AcpSessionRoots, AcpSlashCommandCtx, AcpSlashCommandPlan,
};

/// Commands Tyde answers for OpenCode, with the descriptions its own UI uses.
const OPENCODE_TYDE_COMMANDS: &[(&str, &str)] = &[
    ("status", "show session info, model, mode, and token usage"),
    ("models", "list available models"),
];

pub struct OpenCodeAdapter {
    spec: AcpAgentSpec,
    read_only_instruction: Option<tempfile::TempPath>,
}

impl OpenCodeAdapter {
    pub fn new(spec: AcpAgentSpec) -> Self {
        Self {
            spec,
            read_only_instruction: None,
        }
    }

    pub(in crate::backend::acp) async fn with_read_only_advisory(
        spec: AcpAgentSpec,
    ) -> Result<Self, String> {
        let instruction = crate::backend::subprocess::spawn_blocking(|| {
            let mut file = tempfile::Builder::new()
                .prefix("tyde-opencode-read-only-")
                .suffix(".md")
                .tempfile()?;
            file.write_all(READ_ONLY_ACCESS_MODE_INSTRUCTIONS.as_bytes())?;
            Ok::<_, std::io::Error>(file.into_temp_path())
        })
        .await
        .map_err(|error| format!("OpenCode instruction preparation task failed: {error}"))?
        .map_err(|error| format!("Could not prepare the OpenCode read-only advisory: {error}"))?;
        Ok(Self {
            spec,
            read_only_instruction: Some(instruction),
        })
    }

    fn command(&self) -> &str {
        let command = self.spec.command.trim();
        if command.is_empty() {
            "opencode"
        } else {
            command
        }
    }

    fn config_content(&self) -> Result<String, String> {
        let mut config = match tyde_process_env::launch::environment_var("OPENCODE_CONFIG_CONTENT")
        {
            Ok(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(&raw)
                .map_err(|error| format!("invalid OPENCODE_CONFIG_CONTENT: {error}"))?,
            _ => json!({}),
        };
        let config = config
            .as_object_mut()
            .ok_or("OPENCODE_CONFIG_CONTENT must be a JSON object")?;
        let permission = config.entry("permission").or_insert_with(|| json!({}));
        if let Some(permission) = permission.as_object_mut() {
            // OpenCode does not forward permission requests raised by its internal
            // subagent sessions over ACP, so its default "ask" deadlocks the parent.
            permission
                .entry("external_directory")
                .or_insert_with(|| Value::String("allow".to_owned()));
        }
        if let Some(file) = &self.read_only_instruction {
            let path = WorkspacePath::host(file)?.execution_string()?;
            config
                .entry("instructions")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or("OPENCODE_CONFIG_CONTENT instructions must be an array")?
                .push(Value::String(path));
        }
        serde_json::to_string(config)
            .map_err(|error| format!("failed to serialize OpenCode configuration: {error}"))
    }

    async fn export_session(
        &self,
        session_id: &str,
        workspace_root: &str,
    ) -> Result<Value, String> {
        crate::backend::opencode::export_session(self.command(), session_id, workspace_root).await
    }

    async fn child_transcript_events(
        &self,
        export: &Value,
        workspace_root: &str,
    ) -> Result<Vec<protocol::ChatEvent>, String> {
        use protocol::*;
        let messages = export
            .get("messages")
            .and_then(Value::as_array)
            .ok_or("OpenCode child export omitted messages")?;
        let mut events = Vec::new();
        for entry in messages {
            let info = entry
                .get("info")
                .ok_or("OpenCode child message omitted info")?;
            let parts = entry
                .get("parts")
                .and_then(Value::as_array)
                .ok_or("OpenCode child message omitted parts")?;
            let text_for = |kind| {
                parts
                    .iter()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some(kind))
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            };
            let role = info
                .get("role")
                .and_then(Value::as_str)
                .ok_or("OpenCode child message omitted role")?;
            let sender = match role {
                "user" => MessageSender::User,
                "assistant" => MessageSender::Assistant {
                    agent: "opencode".to_owned(),
                },
                _ => {
                    return Err(format!(
                        "OpenCode child export has unsupported message role {role}"
                    ));
                }
            };
            let mut calls = Vec::new();
            let mut requests = Vec::new();
            let mut completed = Vec::new();
            for part in parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("tool"))
            {
                let id = part
                    .get("callID")
                    .and_then(Value::as_str)
                    .ok_or("OpenCode child tool omitted callID")?
                    .to_owned();
                let provider_name = part
                    .get("tool")
                    .and_then(Value::as_str)
                    .ok_or("OpenCode child tool omitted name")?;
                let state = part
                    .get("state")
                    .ok_or("OpenCode child tool omitted state")?;
                let args = state.get("input").cloned().unwrap_or(Value::Null);
                let name = self
                    .normalize_tool_name(provider_name, &args, part)
                    .into_owned();
                let mapped = self.map_tool_request(&name, &args, workspace_root).await;
                requests.push(ChatEvent::ToolRequest(ToolRequest {
                    tool_call_id: id.clone(),
                    tool_name: name.clone(),
                    tool_type: super::super::backend::kiro_tool_request_type(mapped),
                }));
                calls.push(ToolUseData {
                    tool_call_id: id.clone(),
                    name,
                    arguments: args,
                    content_offset: None,
                });
                let outcome = match state.get("status").and_then(Value::as_str) {
                    Some("completed") => ToolExecutionOutcome::Succeeded {
                        result: ToolExecutionResult::Other {
                            result: state.get("output").cloned().unwrap_or(Value::Null),
                        },
                    },
                    Some("error") => ToolExecutionOutcome::Failed {
                        message: state
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("OpenCode child tool failed")
                            .to_owned(),
                        details: None,
                        normalization_failure: None,
                        result: None,
                    },
                    other => {
                        return Err(format!(
                            "OpenCode completed child contains unfinished tool {id}: {other:?}"
                        ));
                    }
                };
                completed.push(ChatEvent::ToolExecutionCompleted(
                    ToolExecutionCompletedData {
                        tool_call_id: id,
                        outcome,
                    },
                ));
            }
            let reasoning = text_for("reasoning");
            let model = info.get("modelID").and_then(Value::as_str).map(|model| {
                format!(
                    "{}/{model}",
                    info.get("providerID")
                        .and_then(Value::as_str)
                        .unwrap_or("opencode")
                )
            });
            let message = ChatMessage {
                inline_images: Vec::new(),
                origin: None,
                message_id: info
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| ChatMessageId(id.to_owned())),
                timestamp: info
                    .pointer("/time/created")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                sender,
                content: text_for("text"),
                reasoning: (!reasoning.is_empty()).then_some(ReasoningData {
                    text: reasoning,
                    tokens: None,
                    signature: None,
                    blob: None,
                }),
                tool_calls: calls,
                model_info: model.clone().map(|model| ModelInfo { model }),
                token_usage: opencode_token_usage(info).map(MessageTokenUsage::request_known),
                context_breakdown: None,
                images: None,
            };
            if role == "user" {
                events.push(ChatEvent::MessageAdded(message));
                events.push(ChatEvent::TypingStatusChanged(true));
            } else {
                events.push(ChatEvent::StreamStart(StreamStartData {
                    agent: "opencode".to_owned(),
                    model,
                }));
                if !message.content.is_empty() {
                    events.push(ChatEvent::StreamDelta(StreamTextDeltaData {
                        text: message.content.clone(),
                    }));
                }
                events.extend(requests);
                events.push(ChatEvent::StreamEnd(StreamEndData { message }));
                events.extend(completed);
            }
        }
        events.push(protocol::ChatEvent::TypingStatusChanged(false));
        Ok(events)
    }

    async fn exported_tool(
        &self,
        session_id: &str,
        workspace_root: &str,
        tool_call_id: &str,
        require_usage: bool,
        require_complete_input: bool,
        require_result: bool,
    ) -> Option<(Value, Value)> {
        const EXPORT_ATTEMPTS: usize = 30;
        for attempt in 0..EXPORT_ATTEMPTS {
            let export = self.export_session(session_id, workspace_root).await;
            if let Err(error) = &export {
                tracing::warn!(session_id, tool_call_id, attempt, %error, "OpenCode export lookup failed");
            }
            if let Ok(export) = export
                && let Some(messages) = export.get("messages").and_then(Value::as_array)
                && let Some(found) = messages.iter().find_map(|message| {
                    message
                        .get("parts")
                        .and_then(Value::as_array)?
                        .iter()
                        .find(|part| {
                            part.get("callID").and_then(Value::as_str) == Some(tool_call_id)
                        })
                        .map(|part| {
                            (
                                message.get("info").cloned().unwrap_or(Value::Null),
                                part.clone(),
                            )
                        })
                })
            {
                let input = found.1.get("state").and_then(|state| state.get("input"));
                let tool_name = found.1.get("tool").and_then(Value::as_str);
                let complete_input = input.is_some_and(|input| {
                    let nonempty = input.as_object().is_some_and(|object| !object.is_empty());
                    nonempty
                        && (!matches!(tool_name, Some("bash" | "shell"))
                            || input.get("command").is_some()
                            || input.get("cmd").is_some())
                });
                let state = found.1.get("state");
                let complete_result = state.is_some_and(|state| {
                    matches!(
                        state.get("status").and_then(Value::as_str),
                        Some("completed" | "error")
                    ) && (state.get("output").is_some() || state.get("error").is_some())
                });
                if (!require_usage
                    || opencode_token_usage(&found.0).is_some_and(|usage| usage.total_tokens > 0))
                    && (!require_complete_input || complete_input)
                    && (!require_result || complete_result)
                {
                    return Some(found);
                }
            }
            if attempt + 1 < EXPORT_ATTEMPTS {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        tracing::warn!(
            session_id,
            tool_call_id,
            "OpenCode session export did not contain the tool call"
        );
        None
    }
}

impl AcpAgentAdapter for OpenCodeAdapter {
    fn id(&self) -> AcpAdapterId {
        AcpAdapterId::Opencode
    }

    fn display_name(&self) -> &str {
        "OpenCode"
    }

    fn backend_kind(&self) -> BackendKind {
        BackendKind::Opencode
    }

    fn agent_name(&self) -> &str {
        "opencode"
    }

    fn resolve_roots<'a>(
        &'a self,
        workspace_roots: &'a [String],
        _kind: AcpSessionKind,
    ) -> BoxFuture<'a, Result<AcpSessionRoots, String>> {
        Box::pin(async move {
            let scope_root = crate::backend::pick_workspace_root(workspace_roots, "OpenCode")?;
            Ok(AcpSessionRoots {
                session_cwd: scope_root.clone(),
                scope_root,
            })
        })
    }

    fn spawn_spec(&self, roots: &AcpSessionRoots) -> Result<AcpSpawnSpec, String> {
        let command = self.spec.command.trim();
        let program = if command.is_empty() {
            "opencode"
        } else {
            command
        };
        let args = if self.spec.args.is_empty() {
            vec!["acp"]
        } else {
            self.spec.args.iter().map(String::as_str).collect()
        };
        Ok(AcpSpawnSpec::new("OpenCode ACP", program, &args)
            .with_local_cwd(roots.session_cwd.clone())
            .with_local_env("OPENCODE_CONFIG_CONTENT", self.config_content()?))
    }

    fn delete_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let output = crate::process_env::command("opencode")?
                .args(["session", "delete", session_id])
                .output()
                .await
                .map_err(|error| format!("failed to delete OpenCode session: {error}"))?;
            if output.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "failed to delete OpenCode session: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
        })
    }

    fn normalize_slash_commands(&self, mut commands: Vec<SlashCommand>) -> Vec<SlashCommand> {
        // OpenCode advertises only its prompt-expanding commands over ACP; the
        // informational ones its terminal UI has (`/status`, `/models`) never
        // reach the agent, so Tyde answers them from the session it holds.
        for (name, description) in OPENCODE_TYDE_COMMANDS {
            if commands.iter().any(|command| command.name == *name) {
                continue;
            }
            commands.push(SlashCommand {
                name: (*name).to_owned(),
                description: Some((*description).to_owned()),
                input_hint: None,
            });
        }
        commands
    }

    fn plan_slash_command(
        &self,
        command: &SlashCommand,
        _message: &str,
        ctx: &AcpSlashCommandCtx<'_>,
    ) -> AcpSlashCommandPlan {
        match command.name.as_str() {
            "status" => AcpSlashCommandPlan::Reply(render_opencode_status(ctx)),
            "models" => AcpSlashCommandPlan::Reply(render_opencode_models(ctx)),
            _ => AcpSlashCommandPlan::Prompt,
        }
    }

    fn normalize_tool_name<'a>(
        &self,
        tool_name: &'a str,
        _args: &Value,
        _params: &Value,
    ) -> Cow<'a, str> {
        for prefix in ["tyde-agent-control_", "tyde-agent-await_"] {
            if let Some(name) = tool_name.strip_prefix(prefix) {
                return Cow::Owned(name.to_owned());
            }
        }
        Cow::Borrowed(tool_name)
    }

    fn map_tool_request<'a>(
        &'a self,
        kind: &'a str,
        args: &'a Value,
        workspace_root: &'a str,
    ) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            if let Some(tool_type) =
                crate::backend::agent_control_progress::tyde_tool_request_type(kind, args)
                && let Ok(value) = serde_json::to_value(tool_type)
            {
                return value;
            }
            if kind == "task" || kind == "think" || args.get("subagent_type").is_some() {
                return json!({
                    "kind": "AgentSpawn",
                    "prompt": args.get("prompt").and_then(Value::as_str),
                    "name": args.get("description").and_then(Value::as_str),
                    "execution_mode": "foreground",
                });
            }
            if matches!(kind, "websearch" | "web_search") {
                return json!({
                    "kind": "WebSearch",
                    "query": args.get("query").and_then(Value::as_str),
                });
            }
            if kind == "edit"
                && let Some(file_path) = args
                    .get("filePath")
                    .or_else(|| args.get("file_path"))
                    .and_then(Value::as_str)
                && let Some(after) = args.get("content").and_then(Value::as_str)
            {
                return json!({
                    "kind": "ModifyFile",
                    "file_path": file_path,
                    "before": "",
                    "after": after,
                });
            }
            super::super::tools::default_map_tool_request(kind, args, workspace_root).await
        })
    }

    fn map_tool_result(
        &self,
        completion: &crate::backend::acp::AcpToolCallCompletion,
        request_payload: Option<&Value>,
    ) -> Value {
        if completion.is_mcp_tool || !completion.success {
            return super::super::backend::map_tool_completion_result(completion, request_payload);
        }
        match request_payload
            .and_then(|payload| payload.get("kind"))
            .and_then(Value::as_str)
        {
            Some("ModifyFile") => {
                let before = request_payload
                    .and_then(|payload| payload.get("before"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let after = request_payload
                    .and_then(|payload| payload.get("after"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let (lines_added, lines_removed) =
                    crate::backend::estimate_line_delta(before, after);
                json!({
                    "kind": "ModifyFile",
                    "lines_added": lines_added,
                    "lines_removed": lines_removed,
                })
            }
            Some("RunCommand") => {
                let metadata = completion.tool_result.get("metadata");
                let exit_code = metadata
                    .and_then(|value| value.get("exit"))
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                let stdout = completion
                    .tool_result
                    .get("output")
                    .or_else(|| metadata.and_then(|value| value.get("output")))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                json!({
                    "kind": "RunCommand",
                    "exit_code": exit_code,
                    "stdout": stdout,
                    "stderr": "",
                })
            }
            Some("ReadFiles") => {
                let bytes = completion
                    .tool_result
                    .get("metadata")
                    .and_then(|value| value.get("preview"))
                    .or_else(|| completion.tool_result.get("output"))
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or_default();
                let files = request_payload
                    .and_then(|payload| payload.get("file_paths"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|path| json!({ "path": path, "bytes": bytes }))
                    .collect::<Vec<_>>();
                json!({ "kind": "ReadFiles", "files": files })
            }
            Some("WebSearch") => json!({ "kind": "WebSearch" }),
            Some("ViewImage") => json!({ "kind": "ViewImage" }),
            _ => json!({
                "kind": "Other",
                "result": completion.tool_result,
            }),
        }
    }

    fn map_usage(&self, raw: Option<&Value>) -> Option<MessageTokenUsage> {
        Some(MessageTokenUsage::request_known(opencode_token_usage(
            raw?,
        )?))
    }

    fn native_child_transcript<'a>(
        &'a self,
        parent_session_id: &'a str,
        workspace_root: &'a str,
        tool_call_id: &'a str,
        tool_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<super::super::adapter::NativeChildTranscript>, String>> {
        Box::pin(async move {
            if tool_name != "task" {
                return Ok(None);
            }
            let (_, part) = self
                .exported_tool(
                    parent_session_id,
                    workspace_root,
                    tool_call_id,
                    false,
                    false,
                    true,
                )
                .await
                .ok_or_else(|| {
                    format!("OpenCode task {tool_call_id} omitted its native child record")
                })?;
            let Some(id) = part
                .pointer("/state/metadata/sessionId")
                .and_then(Value::as_str)
            else {
                return Ok(None);
            };
            let export = self.export_session(id, workspace_root).await?;
            let name = export
                .pointer("/info/title")
                .and_then(Value::as_str)
                .unwrap_or("OpenCode child")
                .to_owned();
            let events = self
                .child_transcript_events(&export, workspace_root)
                .await?;
            Ok(Some(super::super::adapter::NativeChildTranscript {
                session_id: protocol::SessionId(id.to_owned()),
                name,
                events,
            }))
        })
    }

    fn usage_for_tool_completion<'a>(
        &'a self,
        session_id: &'a str,
        workspace_root: &'a str,
        tool_call_id: &'a str,
    ) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async move {
            let (info, _) = self
                .exported_tool(session_id, workspace_root, tool_call_id, true, false, false)
                .await?;
            Some(json!({
                "usage": opencode_token_usage(&info)?,
                "_tyde_provider_message_id": info.get("id").and_then(Value::as_str),
            }))
        })
    }

    fn args_for_tool_request<'a>(
        &'a self,
        session_id: &'a str,
        workspace_root: &'a str,
        tool_call_id: &'a str,
    ) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async move {
            let (_, part) = self
                .exported_tool(session_id, workspace_root, tool_call_id, false, true, false)
                .await?;
            part.get("state")?.get("input").cloned()
        })
    }

    fn result_for_tool_completion<'a>(
        &'a self,
        session_id: &'a str,
        workspace_root: &'a str,
        tool_call_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            let Some((_, part)) = self
                .exported_tool(session_id, workspace_root, tool_call_id, false, false, true)
                .await
            else {
                return Ok(None);
            };
            let Some(state) = part.get("state") else {
                return Ok(None);
            };
            let mut content = state
                .get("output")
                .or_else(|| state.get("error"))
                .and_then(Value::as_str)
                .map(|text| vec![json!({ "type": "text", "text": text })])
                .unwrap_or_default();
            // OpenCode moves an MCP result's image blocks out of the tool output
            // into data-URL file attachments on the same part.
            content.extend(
                state
                    .get("attachments")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(opencode_image_attachment_content),
            );
            Ok(Some(json!({
                "content": content,
                "isError": state.get("status").and_then(Value::as_str) == Some("error"),
                "_meta": state.get("metadata").cloned().unwrap_or(Value::Null),
            })))
        })
    }

    fn provider_message_id_for_tool<'a>(
        &'a self,
        session_id: &'a str,
        workspace_root: &'a str,
        tool_call_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let Some((info, _)) = self
                .exported_tool(
                    session_id,
                    workspace_root,
                    tool_call_id,
                    false,
                    false,
                    false,
                )
                .await
            else {
                return Ok(None);
            };
            Ok(info.get("id").and_then(Value::as_str).map(str::to_owned))
        })
    }
}

fn opencode_image_attachment_content(attachment: &Value) -> Option<Value> {
    let mime = attachment.get("mime").and_then(Value::as_str)?;
    let data = attachment
        .get("url")
        .and_then(Value::as_str)?
        .strip_prefix(&format!("data:{mime};base64,"))?;
    mime.starts_with("image/")
        .then(|| json!({ "type": "image", "data": data, "mimeType": mime }))
}

fn opencode_token_usage(raw: &Value) -> Option<TokenUsage> {
    let source = raw
        .get("usage")
        .or_else(|| raw.get("tokens"))
        .unwrap_or(raw);
    let cache = source.get("cache");
    let input_tokens = source
        .get("inputTokens")
        .or_else(|| source.get("input_tokens"))
        .or_else(|| source.get("input"))
        .and_then(Value::as_u64)?;
    let output_tokens = source
        .get("outputTokens")
        .or_else(|| source.get("output_tokens"))
        .or_else(|| source.get("output"))
        .and_then(Value::as_u64)?;
    let cached_prompt_tokens = source
        .get("cachedReadTokens")
        .or_else(|| source.get("cached_prompt_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| cache?.get("read")?.as_u64());
    let cache_creation_input_tokens = source
        .get("cachedWriteTokens")
        .or_else(|| source.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| cache?.get("write")?.as_u64());
    let reasoning_tokens = source
        .get("thoughtTokens")
        .or_else(|| source.get("reasoning_tokens"))
        .or_else(|| source.get("reasoning"))
        .and_then(Value::as_u64);
    let total_tokens = source
        .get("totalTokens")
        .or_else(|| source.get("total_tokens"))
        .or_else(|| source.get("total"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            input_tokens
                .saturating_add(output_tokens)
                .saturating_add(cached_prompt_tokens.unwrap_or(0))
                .saturating_add(cache_creation_input_tokens.unwrap_or(0))
                .saturating_add(reasoning_tokens.unwrap_or(0))
        });
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_prompt_tokens,
        cache_creation_input_tokens,
        reasoning_tokens,
    })
}

fn render_opencode_status(ctx: &AcpSlashCommandCtx<'_>) -> String {
    let mut lines = vec![
        "**Session**".to_owned(),
        format!("- Session: `{}`", ctx.session_id),
        format!("- Working directory: {}", ctx.workspace_root),
    ];
    if let Some(model) = ctx.model {
        lines.push(format!("- Model: {model}"));
    }
    if let Some(mode) = ctx.mode {
        lines.push(format!("- Mode: {mode}"));
    }
    lines.push(String::new());
    lines.push("**Token usage**".to_owned());
    if ctx.usage.total_tokens == 0 {
        lines.push("- No turns completed yet".to_owned());
    } else {
        lines.push(format!(
            "- Total: {} tokens ({} input, {} output)",
            ctx.usage.total_tokens, ctx.usage.input_tokens, ctx.usage.output_tokens
        ));
    }
    if let Some((input_tokens, context_window)) = ctx.context_usage.and_then(|usage| usage.known())
    {
        let percent = input_tokens
            .saturating_mul(100)
            .checked_div(context_window)
            .unwrap_or(0);
        lines.push(format!(
            "- Context: {input_tokens} / {context_window} tokens ({percent}%)"
        ));
    }
    lines.join("\n")
}

fn render_opencode_models(ctx: &AcpSlashCommandCtx<'_>) -> String {
    if ctx.known_models.is_empty() {
        return "OpenCode has not reported a model list for this session.".to_owned();
    }
    let mut lines = vec!["**Available models**".to_owned()];
    for model in ctx.known_models {
        let Some(id) = model
            .get("id")
            .or_else(|| model.get("modelId"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let name = model
            .get("name")
            .or_else(|| model.get("displayName"))
            .and_then(Value::as_str)
            .filter(|name| *name != id)
            .map(|name| format!(" — {name}"))
            .unwrap_or_default();
        let current = if ctx.model == Some(id) {
            " (current)"
        } else {
            ""
        };
        lines.push(format!("- `{id}`{name}{current}"));
    }
    lines.join("\n")
}
