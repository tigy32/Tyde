use std::collections::HashSet;

use anyhow::anyhow;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use protocol::types::{AgentCompactPayload, CloseAgentPayload};
use protocol::{
    AgentErrorCode, AgentErrorPayload, AgentId, AgentInput, BackendCapacityRefreshPayload,
    BackendNativeSettingsWritePayload, BackendSettingsRefreshPayload, CancelBackgroundTaskPayload,
    CancelQueuedMessagePayload, CancelWorkflowPayload, ClientErrorCode, ClientErrorPayload,
    CodeIntelCancelReferencesPayload, CodeIntelFindReferencesPayload, CodeIntelHoverPayload,
    CodeIntelNavigatePayload, CodeIntelSetVisibleRangePayload, CodeIntelSubscribeFilePayload,
    CodeIntelUnsubscribeFilePayload, CustomAgentDeletePayload, CustomAgentUpsertPayload,
    DeleteSessionPayload, EditQueuedMessagePayload, Envelope, FetchSessionHistoryPayload,
    FrameKind, HeartbeatPayload, HostBrowseClosePayload, HostBrowseInitial, HostBrowseListPayload,
    HostBrowseStartPayload, InterruptPayload, InvokeSettingsActionPayload, ListSessionsPayload,
    LoadAgentPayload, McpServerDeletePayload, McpServerUpsertPayload, MobileDeviceId,
    MobileDeviceRenamePayload, MobileDeviceRevokePayload, MobilePairingCancelPayload,
    MobilePairingStartPayload, MobilePushSubscribePayload, MobilePushUnsubscribePayload,
    ProjectAccessedPayload, ProjectAddRootPayload, ProjectCreatePayload, ProjectDeletePayload,
    ProjectDeleteRootPayload, ProjectDiscardFilePayload, ProjectFileViewPayload,
    ProjectGitCommitPayload, ProjectId, ProjectOpenPathPayload, ProjectReadDiffPayload,
    ProjectReadFilePayload, ProjectRenamePayload, ProjectReorderPayload, ProjectReorderScope,
    ProjectRootPath, ProjectSearchCancelPayload, ProjectSearchPayload, ProjectStageFilePayload,
    ProjectStageHunkPayload, ProjectUnstageFilesPayload, ReviewActionPayload, ReviewCreatePayload,
    ReviewId, ReviewSubscribePayload, RunBackendSetupPayload, SendMessagePayload,
    SendQueuedMessageNowPayload, SetAgentGroupsPayload, SetAgentNamePayload, SetAgentPinsPayload,
    SetAgentTagsPayload, SetAgentsSmartViewsPayload, SetAgentsViewPreferencesPayload,
    SetSessionSettingsPayload, SettingsWritePayload, SkillRefreshPayload, SpawnAgentParams,
    SpawnAgentPayload, SteeringDeletePayload, SteeringUpsertPayload, StreamPath,
    TeamCompactPayload, TeamCreatePayload, TeamDeletePayload, TeamDraftApplyTemplatePayload,
    TeamDraftCommitPayload, TeamDraftCreatePayload, TeamDraftDiscardPayload,
    TeamDraftShufflePayload, TeamDraftUpdatePayload, TeamMemberActivatePayload,
    TeamMemberCreatePayload, TeamMemberDeletePayload, TeamMemberShufflePayload,
    TeamMemberUpdatePayload, TeamRenamePayload, TeamSetManagerPayload, TerminalClosePayload,
    TerminalCreatePayload, TerminalId, TerminalResizePayload, TerminalSendPayload,
    TriggerWorkflowPayload, WorkbenchCreatePayload, WorkbenchRemovePayload, WorkflowRefreshPayload,
};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::agent::InterruptOutcome;
use crate::connection::ConnectionOrigin;
use crate::error::{AppError, AppResult};
use crate::host::{ConnectedDevice, HostHandle};
use crate::stream::Stream;

/// Frames that act on the calling device are valid only from a mobile
/// connection, whose transport already authenticated which device it is.
fn mobile_device(origin: &ConnectionOrigin, command: &'static str) -> AppResult<MobileDeviceId> {
    match origin {
        ConnectionOrigin::Mobile { device_id } => Ok(device_id.clone()),
        ConnectionOrigin::Desktop { .. } => Err(AppError::invalid(
            command,
            "this command is only valid from a paired mobile device",
        )),
    }
}

pub(crate) async fn route_client_envelope(
    host: &HostHandle,
    connection_host_stream: &StreamPath,
    host_output_stream: &Stream,
    origin: &ConnectionOrigin,
    envelope: Envelope,
) -> AppResult<()> {
    if let Some(parent) = envelope.stream.spawn_parent() {
        if parent != *connection_host_stream || envelope.kind != FrameKind::SpawnAgent {
            return Err(AppError::protocol(
                "spawn_agent",
                "creation stream does not belong to this connection or command",
            ));
        }
        let payload: SpawnAgentPayload = parse_payload(&envelope, "spawn_agent")?;
        validate_spawn_agent(&payload)?;
        return host.start_spawn_agent_operation(
            payload,
            origin.device().as_ref(),
            envelope.stream.clone(),
            host_output_stream.with_path(envelope.stream),
        );
    }
    if envelope.stream == *connection_host_stream {
        match envelope.kind {
            FrameKind::SettingsRecordWrite => {
                use protocol::SettingsRecordAction;
                let payload: protocol::SettingsRecordWritePayload =
                    parse_payload(&envelope, "settings_record_write")?;
                ensure_non_empty(
                    "settings_record_write",
                    "write_id",
                    payload.write_id.0.as_str(),
                )?;
                let outcome = match payload.action {
                    SettingsRecordAction::UpsertAgent(action) => {
                        host.upsert_custom_agent(action).await
                    }
                    SettingsRecordAction::DeleteAgent(action) => {
                        host.delete_custom_agent(action).await
                    }
                    SettingsRecordAction::UpsertSteering(action) => {
                        host.upsert_steering(action).await
                    }
                    SettingsRecordAction::DeleteSteering(action) => {
                        host.delete_steering(action).await
                    }
                    SettingsRecordAction::UpsertMcp(action) => host.upsert_mcp_server(action).await,
                    SettingsRecordAction::DeleteMcp(action) => host.delete_mcp_server(action).await,
                }
                .map_err(|error| error.to_payload(envelope.stream, FrameKind::SettingsRecordWrite));
                let result = protocol::SettingsRecordWriteResultPayload {
                    write_id: payload.write_id,
                    outcome,
                };
                let value = serde_json::to_value(result)
                    .map_err(|error| AppError::internal("settings_record_write", error))?;
                host_output_stream
                    .send_value(FrameKind::SettingsRecordWriteResult, value)
                    .map_err(|_| {
                        AppError::protocol("settings_record_write", "host output stream closed")
                    })?;
            }
            FrameKind::SettingsWrite => {
                let payload: SettingsWritePayload = parse_payload(&envelope, "settings_write")?;
                ensure_non_empty("settings_write", "write_id", payload.write_id.0.as_str())?;
                host.settings_write(payload, host_output_stream).await?;
            }
            FrameKind::BackendNativeSettingsWrite => {
                let payload: BackendNativeSettingsWritePayload =
                    parse_payload(&envelope, "backend_native_settings_write")?;
                ensure_non_empty(
                    "backend_native_settings_write",
                    "write_id",
                    payload.write_id.0.as_str(),
                )?;
                host.backend_native_settings_write(payload, host_output_stream)
                    .await?;
            }
            FrameKind::InvokeSettingsAction => {
                let payload: InvokeSettingsActionPayload =
                    parse_payload(&envelope, "invoke_settings_action")?;
                ensure_non_empty(
                    "invoke_settings_action",
                    "write_id",
                    payload.write_id.0.as_str(),
                )?;
                ensure_non_empty(
                    "invoke_settings_action",
                    "resource",
                    payload.resource.as_str(),
                )?;
                ensure_non_empty("invoke_settings_action", "action", payload.action.as_str())?;
                host.invoke_settings_action(payload, host_output_stream)
                    .await?;
            }
            FrameKind::SetAgentsViewPreferences => {
                let payload: SetAgentsViewPreferencesPayload =
                    parse_payload(&envelope, "set_agents_view_preferences")?;
                host.set_agents_view_preferences(payload).await?;
            }
            FrameKind::SetAgentsSmartViews => {
                let payload: SetAgentsSmartViewsPayload =
                    parse_payload(&envelope, "set_agents_smart_views")?;
                host.set_agents_smart_views(payload).await?;
            }
            FrameKind::SetAgentTags => {
                let payload: SetAgentTagsPayload = parse_payload(&envelope, "set_agent_tags")?;
                host.set_agent_tags(payload).await?;
            }
            FrameKind::SetAgentPins => {
                let payload: SetAgentPinsPayload = parse_payload(&envelope, "set_agent_pins")?;
                host.set_agent_pins(payload).await?;
            }
            FrameKind::SetAgentGroups => {
                let payload: SetAgentGroupsPayload = parse_payload(&envelope, "set_agent_groups")?;
                host.set_agent_groups(payload).await?;
            }
            FrameKind::BoardCommand => {
                let payload: protocol::BoardCommandPayload =
                    parse_payload(&envelope, "board_command")?;
                if let Err(error) = host
                    .admit_client_board_command(payload, host_output_stream.clone())
                    .await
                {
                    host_output_stream
                        .send_value(
                            FrameKind::BoardError,
                            serde_json::to_value(error).map_err(|error| {
                                crate::error::AppError::invalid("board_error", error.to_string())
                            })?,
                        )
                        .map_err(|_| {
                            crate::error::AppError::invalid("board_error", "host stream closed")
                        })?;
                }
            }
            FrameKind::ProfileCommand => {
                let payload = parse_payload(&envelope, "profile_command")?;
                host.profile_command(
                    origin.device(),
                    payload,
                    envelope.stream,
                    host_output_stream,
                )
                .await?;
            }
            FrameKind::DotsCommand => {
                let payload: protocol::DotsCommandPayload =
                    parse_payload(&envelope, "dots_command")?;
                host.dots_command(payload)
                    .await
                    .map_err(|error| crate::error::AppError::invalid("dots_command", error))?;
            }
            FrameKind::TychatCommand => {
                let payload: protocol::TychatCommandPayload =
                    parse_payload(&envelope, "tychat_command")?;
                host.tychat_command(payload)
                    .await
                    .map_err(|error| crate::error::AppError::invalid("tychat_command", error))?;
            }
            FrameKind::MobilePairingStart => {
                let payload: MobilePairingStartPayload =
                    parse_payload(&envelope, "mobile_pairing_start")?;
                host.start_mobile_pairing(envelope.stream.clone(), payload.direct)
                    .await?;
            }
            FrameKind::MobilePairingCancel => {
                let payload: MobilePairingCancelPayload =
                    parse_payload(&envelope, "mobile_pairing_cancel")?;
                ensure_non_empty(
                    "mobile_pairing_cancel",
                    "offer_id",
                    payload.offer_id.0.as_str(),
                )?;
                host.cancel_mobile_pairing(payload).await?;
            }
            FrameKind::MobileDeviceRevoke => {
                let payload: MobileDeviceRevokePayload =
                    parse_payload(&envelope, "mobile_device_revoke")?;
                ensure_non_empty(
                    "mobile_device_revoke",
                    "device_id",
                    payload.device_id.0.as_str(),
                )?;
                host.revoke_mobile_device(payload).await?;
            }
            FrameKind::MobileDeviceRename => {
                let payload: MobileDeviceRenamePayload =
                    parse_payload(&envelope, "mobile_device_rename")?;
                ensure_non_empty(
                    "mobile_device_rename",
                    "device_id",
                    payload.device_id.0.as_str(),
                )?;
                ensure_non_empty("mobile_device_rename", "label", payload.label.as_str())?;
                host.rename_mobile_device(payload).await?;
            }
            FrameKind::MobilePushSubscribe => {
                let payload: MobilePushSubscribePayload =
                    parse_payload(&envelope, "mobile_push_subscribe")?;
                let device_id = mobile_device(origin, "mobile_push_subscribe")?;
                let subscription = payload.subscription;
                ensure_non_empty(
                    "mobile_push_subscribe",
                    "endpoint",
                    subscription.endpoint.0.as_str(),
                )?;
                ensure_non_empty(
                    "mobile_push_subscribe",
                    "p256dh",
                    subscription.p256dh.0.as_str(),
                )?;
                ensure_non_empty(
                    "mobile_push_subscribe",
                    "auth",
                    subscription.auth.0.as_str(),
                )?;
                ensure_non_empty(
                    "mobile_push_subscribe",
                    "vapid_public_key",
                    subscription.vapid_public_key.0.as_str(),
                )?;
                ensure_non_empty(
                    "mobile_push_subscribe",
                    "vapid_private_key",
                    subscription.vapid_private_key.0.as_str(),
                )?;
                host.register_mobile_push(device_id, subscription).await?;
            }
            FrameKind::MobilePushUnsubscribe => {
                let _: MobilePushUnsubscribePayload =
                    parse_payload(&envelope, "mobile_push_unsubscribe")?;
                let device_id = mobile_device(origin, "mobile_push_unsubscribe")?;
                host.unregister_mobile_push(device_id).await?;
            }
            FrameKind::ClientError => {
                let payload: ClientErrorPayload = parse_payload(&envelope, "client_error")?;
                ensure_non_empty("client_error", "message", payload.message.as_str())?;
                log_client_error_report(connection_host_stream, &envelope, &payload);
            }
            FrameKind::Heartbeat => {
                let payload: HeartbeatPayload = parse_payload(&envelope, "heartbeat")?;
                let payload = serde_json::to_value(payload).map_err(|error| {
                    AppError::internal("heartbeat", anyhow!("failed to encode heartbeat: {error}"))
                })?;
                host_output_stream
                    .send_value(FrameKind::HeartbeatAck, payload)
                    .map_err(|_| {
                        AppError::internal("heartbeat", anyhow!("host output stream closed"))
                    })?;
            }
            FrameKind::SpawnAgent => {
                let payload: SpawnAgentPayload = parse_payload(&envelope, "spawn_agent")?;
                validate_spawn_agent(&payload)?;
                host.start_spawn_agent_operation(
                    payload,
                    origin.device().as_ref(),
                    envelope.stream,
                    host_output_stream.clone(),
                )?;
            }
            FrameKind::ListSessions => {
                let payload: ListSessionsPayload = parse_payload(&envelope, "list_sessions")?;
                host.list_sessions(host_output_stream, payload).await?;
            }
            FrameKind::DeleteSession => {
                let payload: DeleteSessionPayload = parse_payload(&envelope, "delete_session")?;
                ensure_non_empty(
                    "delete_session",
                    "session_id",
                    payload.session_id.0.as_str(),
                )?;
                host.delete_session(payload.session_id).await?;
            }
            FrameKind::ProjectCreate => {
                let payload: ProjectCreatePayload = parse_payload(&envelope, "project_create")?;
                ensure_non_empty("project_create", "name", payload.name.as_str())?;
                validate_project_roots(&payload.roots)?;
                host.create_client_project(
                    payload,
                    origin.device().as_ref(),
                    envelope.stream,
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::AgentMove => {
                let payload: protocol::types::AgentMovePayload =
                    parse_payload(&envelope, "agent_move")?;
                host.move_agent(payload, host_output_stream).await?;
            }
            FrameKind::ProjectRename => {
                let payload: ProjectRenamePayload = parse_payload(&envelope, "project_rename")?;
                ensure_non_empty("project_rename", "id", payload.id.0.as_str())?;
                ensure_non_empty("project_rename", "name", payload.name.as_str())?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::Rename(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::ProjectReorder => {
                let payload: ProjectReorderPayload = parse_payload(&envelope, "project_reorder")?;
                validate_project_reorder(&payload)?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::Reorder(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::ProjectAddRoot => {
                let payload: ProjectAddRootPayload = parse_payload(&envelope, "project_add_root")?;
                ensure_non_empty("project_add_root", "id", payload.id.0.as_str())?;
                ensure_non_empty("project_add_root", "root", payload.root.0.as_str())?;
                crate::paths::reject_ssh_workspace_roots([&payload.root.0])
                    .map_err(|error| AppError::invalid("project_add_root", error))?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::AddRoot(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::ProjectDeleteRoot => {
                let payload: ProjectDeleteRootPayload =
                    parse_payload(&envelope, "project_delete_root")?;
                ensure_non_empty("project_delete_root", "id", payload.id.0.as_str())?;
                ensure_non_empty("project_delete_root", "root", payload.root.0.as_str())?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::DeleteRoot(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::ProjectDelete => {
                let payload: ProjectDeletePayload = parse_payload(&envelope, "project_delete")?;
                ensure_non_empty("project_delete", "id", payload.id.0.as_str())?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::Delete(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::WorkbenchCreate => {
                let payload: WorkbenchCreatePayload = parse_payload(&envelope, "workbench_create")?;
                ensure_non_empty(
                    "workbench_create",
                    "parent_project_id",
                    payload.parent_project_id.0.as_str(),
                )?;
                ensure_non_empty("workbench_create", "branch", payload.branch.0.as_str())?;
                ensure_non_empty("workbench_create", "name", payload.name.as_str())?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::CreateWorkbench(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::WorkbenchRecover => {
                let payload = parse_payload::<protocol::WorkbenchRecoverPayload>(
                    &envelope,
                    "workbench_recover",
                )?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::RecoverWorkbench(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::WorkbenchRemove => {
                let payload: WorkbenchRemovePayload = parse_payload(&envelope, "workbench_remove")?;
                ensure_non_empty("workbench_remove", "id", payload.id.0.as_str())?;
                host.admit_project_mutation(
                    protocol::ProjectMutation::RemoveWorkbench(payload),
                    host_output_stream.clone(),
                )
                .await?;
            }
            FrameKind::CustomAgentUpsert => {
                let payload: CustomAgentUpsertPayload =
                    parse_payload(&envelope, "custom_agent_upsert")?;
                host.upsert_custom_agent(payload).await?;
            }
            FrameKind::CustomAgentDelete => {
                let payload: CustomAgentDeletePayload =
                    parse_payload(&envelope, "custom_agent_delete")?;
                host.delete_custom_agent(payload).await?;
            }
            FrameKind::SelfImprovementAction => {
                let payload: protocol::SelfImprovementAction =
                    parse_payload(&envelope, "self_improvement_action")?;
                host.learning_action(payload).await?;
            }
            FrameKind::SteeringUpsert => {
                let payload: SteeringUpsertPayload = parse_payload(&envelope, "steering_upsert")?;
                host.upsert_steering(payload).await?;
            }
            FrameKind::SteeringDelete => {
                let payload: SteeringDeletePayload = parse_payload(&envelope, "steering_delete")?;
                host.delete_steering(payload).await?;
            }
            FrameKind::SkillRefresh => {
                let payload: SkillRefreshPayload = parse_payload(&envelope, "skill_refresh")?;
                host.refresh_skills(payload).await?;
            }
            FrameKind::WorkflowRefresh => {
                let _: WorkflowRefreshPayload = parse_payload(&envelope, "workflow_refresh")?;
                host.refresh_workflows().await?;
            }
            FrameKind::BackendSetupRefresh => {
                let _: protocol::BackendSetupRefreshPayload =
                    parse_payload(&envelope, "backend_setup_refresh")?;
                host.refresh_backend_setup()?;
            }
            FrameKind::BackendSettingsRefresh => {
                let payload: BackendSettingsRefreshPayload =
                    parse_payload(&envelope, "backend_settings_refresh")?;
                host.refresh_backend_settings(payload).await?;
            }
            FrameKind::BackendCapacityRefresh => {
                let payload: BackendCapacityRefreshPayload =
                    parse_payload(&envelope, "backend_capacity_refresh")?;
                host.refresh_backend_capacity(payload.backend).await?;
            }
            FrameKind::TriggerWorkflow => {
                let payload: TriggerWorkflowPayload = parse_payload(&envelope, "trigger_workflow")?;
                ensure_non_empty(
                    "trigger_workflow",
                    "workflow_id",
                    payload.workflow_id.0.as_str(),
                )?;
                host.trigger_workflow(payload, origin.device().as_ref())
                    .await?;
            }
            FrameKind::CancelWorkflow => {
                let payload: CancelWorkflowPayload = parse_payload(&envelope, "cancel_workflow")?;
                ensure_non_empty("cancel_workflow", "run_id", payload.run_id.0.as_str())?;
                host.cancel_workflow(payload).await?;
            }
            FrameKind::McpServerUpsert => {
                let payload: McpServerUpsertPayload =
                    parse_payload(&envelope, "mcp_server_upsert")?;
                host.upsert_mcp_server(payload).await?;
            }
            FrameKind::McpServerDelete => {
                let payload: McpServerDeletePayload =
                    parse_payload(&envelope, "mcp_server_delete")?;
                host.delete_mcp_server(payload).await?;
            }
            FrameKind::SwarmCommand => {
                let payload: protocol::SwarmCommandPayload =
                    parse_payload(&envelope, "swarm_command")?;
                host.swarm_command(connection_host_stream, payload).await?;
            }
            FrameKind::TeamCreate => {
                let payload: TeamCreatePayload = parse_payload(&envelope, "team_create")?;
                ensure_non_empty("team_create", "name", payload.name.as_str())?;
                validate_team_member_create_spec("team_create", &payload.manager)?;
                host.create_team(payload).await?;
            }
            FrameKind::TeamRename => {
                let payload: TeamRenamePayload = parse_payload(&envelope, "team_rename")?;
                ensure_non_empty("team_rename", "id", payload.id.0.as_str())?;
                ensure_non_empty("team_rename", "name", payload.name.as_str())?;
                host.rename_team(payload).await?;
            }
            FrameKind::TeamDelete => {
                let payload: TeamDeletePayload = parse_payload(&envelope, "team_delete")?;
                ensure_non_empty("team_delete", "id", payload.id.0.as_str())?;
                host.delete_team(payload).await?;
            }
            FrameKind::TeamsStoreReset => {
                let _: protocol::TeamsStoreResetPayload =
                    parse_payload(&envelope, "teams_store_reset")?;
                host.reset_teams_store().await?;
            }
            FrameKind::TeamSetManager => {
                let payload: TeamSetManagerPayload = parse_payload(&envelope, "team_set_manager")?;
                ensure_non_empty("team_set_manager", "team_id", payload.team_id.0.as_str())?;
                ensure_non_empty(
                    "team_set_manager",
                    "new_manager_member_id",
                    payload.new_manager_member_id.0.as_str(),
                )?;
                host.set_team_manager(payload).await?;
            }
            FrameKind::TeamMemberCreate => {
                let payload: TeamMemberCreatePayload =
                    parse_payload(&envelope, "team_member_create")?;
                ensure_non_empty("team_member_create", "team_id", payload.team_id.0.as_str())?;
                if payload.session_id.is_some() {
                    return Err(AppError::invalid(
                        "team_member_create",
                        "session_id must be absent",
                    ));
                }
                validate_team_member_create_spec("team_member_create", &payload.member)?;
                host.create_team_member(payload).await?;
            }
            FrameKind::TeamMemberUpdate => {
                let payload: TeamMemberUpdatePayload =
                    parse_payload(&envelope, "team_member_update")?;
                ensure_non_empty("team_member_update", "id", payload.id.0.as_str())?;
                ensure_non_empty("team_member_update", "name", payload.name.as_str())?;
                ensure_non_empty(
                    "team_member_update",
                    "description",
                    payload.description.as_str(),
                )?;
                validate_team_profile("team_member_update", payload.profile.as_ref())?;
                validate_team_project_ids("team_member_update", &payload.project_ids)?;
                host.update_team_member(payload).await?;
            }
            FrameKind::TeamMemberDelete => {
                let payload: TeamMemberDeletePayload =
                    parse_payload(&envelope, "team_member_delete")?;
                ensure_non_empty("team_member_delete", "id", payload.id.0.as_str())?;
                host.delete_team_member(payload).await?;
            }
            FrameKind::TeamMemberActivate => {
                let payload: TeamMemberActivatePayload =
                    parse_payload(&envelope, "team_member_activate")?;
                ensure_non_empty(
                    "team_member_activate",
                    "member_id",
                    payload.member_id.0.as_str(),
                )?;
                host.activate_team_member(payload.member_id, payload.prompt, payload.images)
                    .await?;
            }
            FrameKind::TeamCompact => {
                let payload: TeamCompactPayload = parse_payload(&envelope, "team_compact")?;
                ensure_non_empty("team_compact", "team_id", payload.team_id.0.as_str())?;
                if let Some(summary_prompt) = payload.summary_prompt.as_ref() {
                    ensure_non_empty("team_compact", "summary_prompt", summary_prompt.as_str())?;
                }
                host.compact_team(payload, host_output_stream.clone())
                    .await?;
            }
            FrameKind::TeamDraftCreate => {
                let payload: TeamDraftCreatePayload =
                    parse_payload(&envelope, "team_draft_create")?;
                host.create_team_draft(payload).await?;
            }
            FrameKind::TeamDraftUpdate => {
                let payload: TeamDraftUpdatePayload =
                    parse_payload(&envelope, "team_draft_update")?;
                validate_team_draft_update(&payload)?;
                host.update_team_draft(payload).await?;
            }
            FrameKind::TeamDraftShuffle => {
                let payload: TeamDraftShufflePayload =
                    parse_payload(&envelope, "team_draft_shuffle")?;
                ensure_non_empty(
                    "team_draft_shuffle",
                    "draft_id",
                    payload.draft_id.0.as_str(),
                )?;
                if let Some(member_id) = payload.member_id.as_ref() {
                    ensure_non_empty("team_draft_shuffle", "member_id", member_id.0.as_str())?;
                }
                host.shuffle_team_draft(payload).await?;
            }
            FrameKind::TeamMemberShuffle => {
                let payload: TeamMemberShufflePayload =
                    parse_payload(&envelope, "team_member_shuffle")?;
                ensure_non_empty("team_member_shuffle", "team_id", payload.team_id.0.as_str())?;
                host.shuffle_team_member(payload).await?;
            }
            FrameKind::TeamDraftApplyTemplate => {
                let payload: TeamDraftApplyTemplatePayload =
                    parse_payload(&envelope, "team_draft_apply_template")?;
                ensure_non_empty(
                    "team_draft_apply_template",
                    "draft_id",
                    payload.draft_id.0.as_str(),
                )?;
                ensure_non_empty(
                    "team_draft_apply_template",
                    "template_id",
                    payload.template_id.0.as_str(),
                )?;
                host.apply_team_draft_template(payload).await?;
            }
            FrameKind::TeamDraftCommit => {
                let payload: TeamDraftCommitPayload =
                    parse_payload(&envelope, "team_draft_commit")?;
                ensure_non_empty("team_draft_commit", "draft_id", payload.draft_id.0.as_str())?;
                host.commit_team_draft(payload).await?;
            }
            FrameKind::TeamDraftDiscard => {
                let payload: TeamDraftDiscardPayload =
                    parse_payload(&envelope, "team_draft_discard")?;
                ensure_non_empty(
                    "team_draft_discard",
                    "draft_id",
                    payload.draft_id.0.as_str(),
                )?;
                host.discard_team_draft(payload).await?;
            }
            FrameKind::HostBrowseStart => {
                let payload: HostBrowseStartPayload =
                    parse_payload(&envelope, "host_browse_start")?;
                if !payload.browse_stream.0.starts_with("/browse/") {
                    return Err(AppError::invalid(
                        "host_browse_start",
                        format!(
                            "browse_stream must start with /browse/, got {}",
                            payload.browse_stream
                        ),
                    ));
                }
                match &payload.initial {
                    HostBrowseInitial::Home => {}
                    HostBrowseInitial::Path { path } => {
                        ensure_non_empty("host_browse_start", "initial.path", path.0.as_str())?;
                    }
                    HostBrowseInitial::ProjectRoots { project_id } => {
                        ensure_non_empty(
                            "host_browse_start",
                            "initial.project_id",
                            project_id.0.as_str(),
                        )?;
                    }
                }
                host.open_browse_stream(connection_host_stream, host_output_stream, payload)
                    .await?;
            }
            FrameKind::TerminalCreate => {
                let payload: TerminalCreatePayload = parse_payload(&envelope, "terminal_create")?;
                validate_terminal_dimensions("terminal_create", payload.cols, payload.rows)?;
                host.create_terminal(connection_host_stream, host_output_stream, payload)
                    .await?;
            }
            FrameKind::RunBackendSetup => {
                let payload: RunBackendSetupPayload =
                    parse_payload(&envelope, "run_backend_setup")?;
                host.run_backend_setup(connection_host_stream, host_output_stream, payload)
                    .await?;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on host stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    if envelope.stream.0.starts_with("/agent/") {
        match envelope.kind {
            FrameKind::LoadAgent => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let _: LoadAgentPayload = parse_payload(&envelope, "load_agent")?;
                host.load_agent_stream(
                    connection_host_stream,
                    host_output_stream,
                    agent_id,
                    stream_path,
                )
                .await?;
            }
            FrameKind::FetchSessionHistory => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: FetchSessionHistoryPayload =
                    parse_payload(&envelope, "fetch_session_history")?;
                if payload.agent_id != agent_id {
                    return Err(AppError::invalid(
                        "fetch_session_history",
                        format!(
                            "payload agent_id {} does not match stream agent_id {}",
                            payload.agent_id, agent_id
                        ),
                    ));
                }
                host.fetch_session_history(
                    connection_host_stream,
                    host_output_stream,
                    stream_path,
                    payload,
                )
                .await?;
            }
            FrameKind::HumanInput => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: protocol::HumanInputPayload = parse_payload(&envelope, "human_input")?;
                let id = payload.id.clone();
                let action = payload.action;
                let requires_status = payload.request_status
                    || action == protocol::HumanInputAction::InterruptAndSend
                    || matches!(
                        payload.input.tool_response,
                        Some(protocol::SendMessageToolResponse::AskUserQuestion { .. })
                    );
                let input = (|| {
                    if !matches!(
                        payload.input.origin,
                        None | Some(protocol::MessageOrigin::User)
                    ) {
                        return Err(AppError::invalid(
                            "human_input",
                            "human input cannot claim server or agent provenance",
                        ));
                    }
                    ensure_non_empty("human_input", "id", &payload.id.0)?;
                    validate_message_images("human_input", payload.input.images.as_deref())?;
                    match action {
                        protocol::HumanInputAction::Send => {
                            Ok(AgentInput::SendMessage(payload.input))
                        }
                        protocol::HumanInputAction::Steer => {
                            Ok(AgentInput::SteerMessage(payload.input))
                        }
                        protocol::HumanInputAction::InterruptAndSend => {
                            if payload.input.tool_response.is_some() {
                                return Err(AppError::invalid(
                                    "human_input",
                                    "interrupt-and-send cannot carry a tool response",
                                ));
                            }
                            Ok(AgentInput::SteerMessage(payload.input))
                        }
                    }
                })();
                let input = match input {
                    Ok(input) => input,
                    Err(error) => {
                        if requires_status {
                            send_human_input_status(
                                host_output_stream,
                                agent_id,
                                id,
                                protocol::HumanInputStatus::Refused {
                                    reason: error.to_string(),
                                },
                            );
                        }
                        return Err(error);
                    }
                };
                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    input,
                    stream_path,
                    host_output_stream,
                    Some((id, action, requires_status)),
                )
                .await;
            }
            FrameKind::SendMessage => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: SendMessagePayload = parse_payload(&envelope, "send_message")?;
                if matches!(
                    payload.origin,
                    Some(
                        protocol::MessageOrigin::HostRestart
                            | protocol::MessageOrigin::LaneKeepWorking
                            | protocol::MessageOrigin::Tychat { .. }
                            | protocol::MessageOrigin::Agent { .. }
                            | protocol::MessageOrigin::System
                            | protocol::MessageOrigin::Review { .. }
                    )
                ) {
                    return Err(AppError::invalid(
                        "send_message",
                        "message origin is reserved for the server",
                    ));
                }
                validate_message_images("send_message", payload.images.as_deref())?;

                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::SendMessage(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            FrameKind::SteerMessage => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: SendMessagePayload = parse_payload(&envelope, "steer_message")?;
                if matches!(
                    payload.origin,
                    Some(
                        protocol::MessageOrigin::HostRestart
                            | protocol::MessageOrigin::LaneKeepWorking
                            | protocol::MessageOrigin::Tychat { .. }
                            | protocol::MessageOrigin::Agent { .. }
                            | protocol::MessageOrigin::System
                            | protocol::MessageOrigin::Review { .. }
                    )
                ) {
                    return Err(AppError::invalid(
                        "steer_message",
                        "message origin is reserved for the server",
                    ));
                }
                validate_message_images("steer_message", payload.images.as_deref())?;

                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::SteerMessage(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            FrameKind::GoalControl => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: protocol::GoalControl = parse_payload(&envelope, "goal_control")?;
                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::GoalControl(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            FrameKind::EditQueuedMessage => {
                let agent_id = parse_agent_id(&envelope.stream)?;
                let payload: EditQueuedMessagePayload =
                    parse_payload(&envelope, "edit_queued_message")?;
                let agent = host.agent_handle(&agent_id).await.ok_or_else(|| {
                    AppError::not_found("edit_queued_message", "The agent is no longer available.")
                })?;
                agent
                    .edit_queued_message(payload)
                    .await
                    .map_err(|error| AppError::conflict("edit_queued_message", error))?;
            }
            FrameKind::CancelQueuedMessage => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: CancelQueuedMessagePayload =
                    parse_payload(&envelope, "cancel_queued_message")?;

                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::CancelQueuedMessage(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            FrameKind::SendQueuedMessageNow => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: SendQueuedMessageNowPayload =
                    parse_payload(&envelope, "send_queued_message_now")?;

                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::SendQueuedMessageNow(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            FrameKind::DenyAgentTydePermissionRequest => {
                let agent_id = parse_agent_id(&envelope.stream)?;
                let payload: protocol::DenyAgentTydePermissionRequestPayload =
                    parse_payload(&envelope, "deny_agent_tyde_permission_request")?;
                let agent = host.agent_handle(&agent_id).await.ok_or_else(|| {
                    AppError::invalid(
                        "deny_agent_tyde_permission_request",
                        "Agent is no longer live",
                    )
                })?;
                agent
                    .deny_tyde_permission_request(payload.id)
                    .await
                    .map_err(|error| {
                        AppError::invalid("deny_agent_tyde_permission_request", error)
                    })?;
            }
            FrameKind::SetAgentTydePermissions => {
                let agent_id = parse_agent_id(&envelope.stream)?;
                let payload: protocol::SetAgentTydePermissionsPayload =
                    parse_payload(&envelope, "set_agent_tyde_permissions")?;
                host.set_agent_tyde_permissions(&agent_id, payload.access, payload.request_id)
                    .await
                    .map_err(|error| AppError::invalid("set_agent_tyde_permissions", error))?;
            }
            FrameKind::SetAgentName => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: SetAgentNamePayload = parse_payload(&envelope, "set_agent_name")?;
                ensure_non_empty("set_agent_name", "name", payload.name.as_str())?;

                match host.agent_handle(&agent_id).await {
                    Some(agent) => match agent.set_name(payload.name).await {
                        Some(true) => host.fan_out_session_lists().await?,
                        Some(false) => {}
                        None => {
                            let stream = host_output_stream.with_path(stream_path);
                            send_agent_not_running_error(stream, agent_id).await;
                        }
                    },
                    None => {
                        let stream = host_output_stream.with_path(stream_path);
                        send_agent_not_running_error(stream, agent_id).await;
                    }
                }
            }
            FrameKind::ResetTaskUsage => {
                let agent_id = parse_agent_id(&envelope.stream)?;
                let _: protocol::ResetTaskUsagePayload =
                    parse_payload(&envelope, "reset_task_usage")?;
                host.reset_task_usage(agent_id).await?;
            }
            FrameKind::AgentCompact => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: AgentCompactPayload = parse_payload(&envelope, "agent_compact")?;
                if let Some(summary_prompt) = payload.summary_prompt.as_ref() {
                    ensure_non_empty("agent_compact", "summary_prompt", summary_prompt.as_str())?;
                }
                let stream = host_output_stream.with_path(stream_path);
                host.compact_agent_in_background(agent_id, payload, stream)
                    .await?;
            }
            FrameKind::SwitchAgentBackend => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: protocol::SwitchAgentBackendPayload =
                    parse_payload(&envelope, "switch_agent_backend")?;
                let stream = host_output_stream.with_path(stream_path);
                host.switch_agent_backend_in_background(agent_id, payload, stream)
                    .await?;
            }
            FrameKind::CancelBackgroundTask => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: CancelBackgroundTaskPayload =
                    parse_payload(&envelope, "cancel_background_task")?;

                // The card stays open only when the stop itself failed, which
                // is the honest report: the command may still be running. A
                // card the backend does not track is closed by the backend, so
                // the row it left in the in-flight tray goes away.
                match host
                    .cancel_background_task(&agent_id, &payload.tool_call_id)
                    .await
                {
                    crate::backend::CancelBackgroundTaskOutcome::Cancelled => {}
                    crate::backend::CancelBackgroundTaskOutcome::NotTracked => {
                        tracing::info!(
                            agent_id = %agent_id,
                            tool_call_id = payload.tool_call_id,
                            "background task cancel found no running command; closing its card"
                        );
                    }
                    crate::backend::CancelBackgroundTaskOutcome::Failed(error) => {
                        tracing::warn!(
                            agent_id = %agent_id,
                            tool_call_id = payload.tool_call_id,
                            error,
                            "background task cancel failed; leaving the card open"
                        );
                    }
                }
            }
            FrameKind::Interrupt => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let _: InterruptPayload = parse_payload(&envelope, "interrupt")?;

                let outcome = host.interrupt_agent(&agent_id).await;

                if matches!(outcome, InterruptOutcome::NotRunning) {
                    let stream = host_output_stream.with_path(stream_path);
                    send_agent_not_running_error(stream, agent_id).await;
                }
            }
            FrameKind::CloseAgent => {
                let agent_id = parse_agent_id(&envelope.stream)?;
                let _: CloseAgentPayload = parse_payload(&envelope, "close_agent")?;
                if host
                    .agent_start_snapshot(&agent_id)
                    .await
                    .is_some_and(|agent| agent.origin == protocol::AgentOrigin::Tychat)
                {
                    tracing::info!("Rejected close of the host-owned Tychat agent");
                    return Err(AppError::invalid(
                        "close_agent",
                        "Use Reset Tychat agent instead of closing the host-owned agent",
                    ));
                }
                host.close_agent(&agent_id).await?;
            }
            FrameKind::SetSessionSettings => {
                let stream_path = envelope.stream.clone();
                let agent_id = parse_agent_id(&stream_path)?;
                let payload: SetSessionSettingsPayload =
                    parse_payload(&envelope, "set_session_settings")?;

                deliver_agent_input(
                    host,
                    origin.device(),
                    agent_id,
                    AgentInput::UpdateSessionSettings(payload),
                    stream_path,
                    host_output_stream,
                    None,
                )
                .await;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on agent stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    if envelope.stream.0.starts_with("/terminal/") {
        let stream_path = envelope.stream.clone();
        let terminal_id = parse_terminal_id(&stream_path)?;

        match envelope.kind {
            FrameKind::TerminalSend => {
                let payload: TerminalSendPayload = parse_payload(&envelope, "terminal_send")?;
                host.send_terminal_input(connection_host_stream, &terminal_id, payload)
                    .await?;
            }
            FrameKind::TerminalResize => {
                let payload: TerminalResizePayload = parse_payload(&envelope, "terminal_resize")?;
                validate_terminal_dimensions("terminal_resize", payload.cols, payload.rows)?;
                host.resize_terminal(connection_host_stream, &terminal_id, payload)
                    .await?;
            }
            FrameKind::TerminalClose => {
                let _: TerminalClosePayload = parse_payload(&envelope, "terminal_close")?;
                host.close_terminal(connection_host_stream, &terminal_id)
                    .await?;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on terminal stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    if envelope.stream.0.starts_with("/project/") {
        let stream_path = envelope.stream.clone();
        let project_id = parse_project_id(&stream_path)?;
        let project_output_stream = host_output_stream.with_path(stream_path.clone());
        if envelope.kind == FrameKind::ProjectFileView {
            let payload: ProjectFileViewPayload = parse_payload(&envelope, "project_file_view")?;
            #[cfg(feature = "test-support")]
            if let Some(action) = crate::project_stream::scan_test_support::take(
                std::path::Path::new(&envelope.stream.0),
                crate::project_stream::scan_test_support::ScanPoint::FileViewRouting,
            ) {
                tokio::task::spawn_blocking(action).await.map_err(|error| {
                    AppError::internal_message(
                        "project_file_view",
                        "file view routing gate failed",
                        error,
                    )
                })?;
            }
            return host
                .set_project_file_view(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await;
        }
        host.ensure_host_project_subscription(
            connection_host_stream,
            &project_output_stream,
            project_id.clone(),
            "project_subscription",
        )
        .await?;

        match envelope.kind {
            FrameKind::ProjectAccessed => {
                let _: ProjectAccessedPayload = parse_payload(&envelope, "project_accessed")?;
                host.project_accessed(connection_host_stream, &project_output_stream, project_id)
                    .await?;
            }
            FrameKind::ProjectReadFile => {
                let payload: ProjectReadFilePayload =
                    parse_payload(&envelope, "project_read_file")?;
                ensure_non_empty("project_read_file", "root", payload.path.root.0.as_str())?;
                ensure_non_empty_literal(
                    "project_read_file",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                host.read_project_file(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectSearch => {
                let payload: ProjectSearchPayload = parse_payload(&envelope, "project_search")?;
                ensure_non_empty("project_search", "query", payload.query.as_str())?;
                host.search_project_files(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectSearchCancel => {
                let payload: ProjectSearchCancelPayload =
                    parse_payload(&envelope, "project_search_cancel")?;
                host.cancel_project_search(connection_host_stream, project_id, payload)
                    .await?;
            }
            FrameKind::CodeIntelSubscribeFile => {
                let payload: CodeIntelSubscribeFilePayload =
                    parse_payload(&envelope, "code_intel_subscribe_file")?;
                ensure_non_empty(
                    "code_intel_subscribe_file",
                    "root",
                    payload.path.root.0.as_str(),
                )?;
                ensure_non_empty_literal(
                    "code_intel_subscribe_file",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                host.code_intel_subscribe_file(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelUnsubscribeFile => {
                let payload: CodeIntelUnsubscribeFilePayload =
                    parse_payload(&envelope, "code_intel_unsubscribe_file")?;
                ensure_non_empty(
                    "code_intel_unsubscribe_file",
                    "root",
                    payload.path.root.0.as_str(),
                )?;
                host.code_intel_unsubscribe_file(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelSetVisibleRange => {
                let payload: CodeIntelSetVisibleRangePayload =
                    parse_payload(&envelope, "code_intel_set_visible_range")?;
                ensure_non_empty(
                    "code_intel_set_visible_range",
                    "root",
                    payload.path.root.0.as_str(),
                )?;
                host.code_intel_set_visible_range(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelHover => {
                let payload: CodeIntelHoverPayload = parse_payload(&envelope, "code_intel_hover")?;
                ensure_non_empty("code_intel_hover", "root", payload.path.root.0.as_str())?;
                host.code_intel_hover(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelNavigate => {
                let payload: CodeIntelNavigatePayload =
                    parse_payload(&envelope, "code_intel_navigate")?;
                ensure_non_empty("code_intel_navigate", "root", payload.path.root.0.as_str())?;
                host.code_intel_navigate(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelFindReferences => {
                let payload: CodeIntelFindReferencesPayload =
                    parse_payload(&envelope, "code_intel_find_references")?;
                ensure_non_empty(
                    "code_intel_find_references",
                    "root",
                    payload.path.root.0.as_str(),
                )?;
                host.code_intel_find_references(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::CodeIntelCancelReferences => {
                let payload: CodeIntelCancelReferencesPayload =
                    parse_payload(&envelope, "code_intel_cancel_references")?;
                host.code_intel_cancel_references(project_id, payload)
                    .await?;
            }
            FrameKind::ProjectOpenPath => {
                let payload: ProjectOpenPathPayload =
                    parse_payload(&envelope, "project_open_path")?;
                ensure_non_empty("project_open_path", "root", payload.path.root.0.as_str())?;
                ensure_non_empty_literal(
                    "project_open_path",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                host.open_project_path(project_id, payload).await?;
            }
            FrameKind::ProjectReadDiff => {
                let payload: ProjectReadDiffPayload =
                    parse_payload(&envelope, "project_read_diff")?;
                ensure_non_empty("project_read_diff", "root", payload.root.0.as_str())?;
                if let Some(path) = &payload.path {
                    ensure_non_empty_literal("project_read_diff", "path", path.as_str())?;
                }
                host.read_project_diff(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ReviewCreate => {
                let payload: ReviewCreatePayload = parse_payload(&envelope, "review_create")?;
                host.create_review(
                    connection_host_stream,
                    &project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectStageFile => {
                let payload: ProjectStageFilePayload =
                    parse_payload(&envelope, "project_stage_file")?;
                ensure_non_empty("project_stage_file", "root", payload.path.root.0.as_str())?;
                ensure_non_empty_literal(
                    "project_stage_file",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                host.stage_project_file(
                    connection_host_stream,
                    project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectStageHunk => {
                let payload: ProjectStageHunkPayload =
                    parse_payload(&envelope, "project_stage_hunk")?;
                ensure_non_empty("project_stage_hunk", "root", payload.path.root.0.as_str())?;
                ensure_non_empty_literal(
                    "project_stage_hunk",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                ensure_non_empty("project_stage_hunk", "hunk_id", payload.hunk_id.as_str())?;
                host.stage_project_hunk(
                    connection_host_stream,
                    project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectUnstageFiles => {
                let payload: ProjectUnstageFilesPayload =
                    parse_payload(&envelope, "project_unstage_files")?;
                ensure_non_empty("project_unstage_files", "root", payload.root.0.as_str())?;
                host.unstage_project_files(
                    connection_host_stream,
                    project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectDiscardFile => {
                let payload: ProjectDiscardFilePayload =
                    parse_payload(&envelope, "project_discard_file")?;
                ensure_non_empty("project_discard_file", "root", payload.path.root.0.as_str())?;
                ensure_non_empty_literal(
                    "project_discard_file",
                    "relative_path",
                    payload.path.relative_path.as_str(),
                )?;
                host.discard_project_file(
                    connection_host_stream,
                    project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ProjectGitCommit => {
                let payload: ProjectGitCommitPayload =
                    parse_payload(&envelope, "project_git_commit")?;
                ensure_non_empty("project_git_commit", "root", payload.root.0.as_str())?;
                ensure_non_empty("project_git_commit", "message", payload.message.as_str())?;
                host.commit_project(
                    connection_host_stream,
                    project_output_stream,
                    project_id,
                    payload,
                )
                .await?;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on project stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    if envelope.stream.0.starts_with("/browse/") {
        let stream_path = envelope.stream.clone();
        match envelope.kind {
            FrameKind::HostBrowseList => {
                let payload: HostBrowseListPayload = parse_payload(&envelope, "host_browse_list")?;
                ensure_non_empty("host_browse_list", "path", payload.path.0.as_str())?;
                host.list_browse_dir(connection_host_stream, &stream_path, payload)
                    .await?;
            }
            FrameKind::HostBrowseSubmit => {
                let payload: protocol::HostBrowseSubmitPayload =
                    parse_payload(&envelope, "host_browse_submit")?;
                host.submit_browse_dir(connection_host_stream, &stream_path, payload)
                    .await?;
            }
            FrameKind::HostBrowseClose => {
                let _: HostBrowseClosePayload = parse_payload(&envelope, "host_browse_close")?;
                host.close_browse_stream(connection_host_stream, &stream_path)
                    .await;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on browse stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    if envelope.stream.0.starts_with("/review/") {
        let stream_path = envelope.stream.clone();
        let review_id = parse_review_id(&stream_path)?;
        let review_output_stream = host_output_stream.with_path(stream_path.clone());

        match envelope.kind {
            FrameKind::ReviewAction => {
                let payload: ReviewActionPayload = parse_payload(&envelope, "review_action")?;
                host.review_action(
                    connection_host_stream,
                    review_output_stream,
                    review_id,
                    payload,
                )
                .await?;
            }
            FrameKind::ReviewSubscribe => {
                let payload: ReviewSubscribePayload = parse_payload(&envelope, "review_subscribe")?;
                host.review_subscribe(
                    connection_host_stream,
                    review_output_stream,
                    review_id,
                    payload.include_diffs,
                )
                .await?;
            }
            other => {
                return Err(AppError::protocol(
                    "route_client_envelope",
                    format!(
                        "unexpected client frame kind {} on review stream {}",
                        other, envelope.stream
                    ),
                ));
            }
        }
        return Ok(());
    }

    Err(AppError::protocol(
        "route_client_envelope",
        format!("unknown stream {} from client", envelope.stream),
    ))
}

fn parse_payload<T: DeserializeOwned>(
    envelope: &Envelope,
    operation: &'static str,
) -> AppResult<T> {
    envelope.parse_payload().map_err(|error| {
        AppError::invalid_with_source(
            operation,
            format!("invalid {operation} payload: {error}"),
            error,
        )
    })
}

fn log_client_error_report(
    connection_host_stream: &StreamPath,
    envelope: &Envelope,
    payload: &ClientErrorPayload,
) {
    match payload.code {
        ClientErrorCode::ProtocolParse
        | ClientErrorCode::ProtocolValidation
        | ClientErrorCode::Transport
        | ClientErrorCode::Internal => {
            tracing::error!(
                connection_host_stream = %connection_host_stream,
                report_stream = %envelope.stream,
                seq = envelope.seq,
                kind = %envelope.kind,
                code = ?payload.code,
                message = %payload.message,
                raw_context = ?payload.raw_context,
                "client reported error"
            );
        }
    }
}

fn validate_spawn_agent(payload: &SpawnAgentPayload) -> AppResult<()> {
    if let Some(name) = payload.name.as_ref() {
        ensure_non_empty("spawn_agent", "name", name)?;
    }

    match &payload.params {
        SpawnAgentParams::New {
            workspace_roots,
            prompt,
            images,
            launch_profile_id,
            ..
        } => {
            crate::paths::reject_ssh_workspace_roots(workspace_roots)
                .map_err(|error| AppError::invalid("spawn_agent", error))?;
            for root in workspace_roots {
                ensure_non_empty("spawn_agent", "workspace_root", root)?;
            }
            if let Some(launch_profile_id) = launch_profile_id {
                ensure_non_empty(
                    "spawn_agent",
                    "launch_profile_id",
                    launch_profile_id.0.as_str(),
                )?;
            }
            if prompt.trim().is_empty() && images.as_ref().is_none_or(|images| images.is_empty()) {
                return Err(AppError::invalid(
                    "spawn_agent",
                    "new prompt must not be empty unless images are attached",
                ));
            }
            validate_message_images("spawn_agent", images.as_deref())?;
        }
        SpawnAgentParams::Resume { session_id, .. } => {
            ensure_non_empty("spawn_agent", "session_id", session_id.0.as_str())?;
        }
        SpawnAgentParams::Fork {
            from_session_id,
            prompt,
            images,
            ..
        } => {
            if payload.parent_agent_id.is_some() {
                return Err(AppError::invalid(
                    "spawn_agent",
                    "fork must not specify parent_agent_id",
                ));
            }
            ensure_non_empty("spawn_agent", "from_session_id", from_session_id.0.as_str())?;
            if prompt.trim().is_empty() && images.as_ref().is_none_or(|images| images.is_empty()) {
                return Err(AppError::invalid(
                    "spawn_agent",
                    "fork prompt must not be empty unless images are attached",
                ));
            }
            validate_message_images("spawn_agent", images.as_deref())?;
        }
    }

    Ok(())
}

fn validate_message_images(
    operation: &'static str,
    images: Option<&[protocol::ImageData]>,
) -> AppResult<()> {
    for image in images.unwrap_or_default() {
        let expected = match image.media_type.as_str() {
            "image/png" => ImageFormat::Png,
            "image/jpeg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::Webp,
            _ => {
                return Err(AppError::invalid(
                    operation,
                    format!("unsupported image media type {:?}", image.media_type),
                ));
            }
        };
        if image.data.trim().is_empty() || image.data.trim() != image.data {
            return Err(AppError::invalid(
                operation,
                "image data must be non-empty base64",
            ));
        }
        let bytes = BASE64_STANDARD
            .decode(&image.data)
            .map_err(|_| AppError::invalid(operation, "image data is not valid base64"))?;
        let actual = detect_image_format(&bytes).ok_or_else(|| {
            AppError::invalid(operation, "image data is not a complete supported image")
        })?;
        if actual != expected {
            return Err(AppError::invalid(
                operation,
                "image media type does not match its encoded content",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
}

fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 24
        && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        && bytes[12..16] == *b"IHDR"
        && u32::from_be_bytes(bytes[16..20].try_into().ok()?) > 0
        && u32::from_be_bytes(bytes[20..24].try_into().ok()?) > 0
    {
        return Some(ImageFormat::Png);
    }
    if bytes.len() >= 4 && bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 13
        && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"))
        && u16::from_le_bytes(bytes[6..8].try_into().ok()?) > 0
        && u16::from_le_bytes(bytes[8..10].try_into().ok()?) > 0
        && bytes.iter().rev().find(|byte| !byte.is_ascii_whitespace()) == Some(&0x3b)
    {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 20
        && bytes.starts_with(b"RIFF")
        && bytes[8..12] == *b"WEBP"
        && matches!(&bytes[12..16], b"VP8 " | b"VP8L" | b"VP8X")
        && usize::try_from(u32::from_le_bytes(bytes[4..8].try_into().ok()?))
            .ok()?
            .checked_add(8)?
            <= bytes.len()
    {
        return Some(ImageFormat::Webp);
    }
    None
}

fn validate_team_member_create_spec(
    operation: &'static str,
    spec: &protocol::TeamMemberCreateSpec,
) -> AppResult<()> {
    ensure_non_empty(operation, "name", spec.name.as_str())?;
    ensure_non_empty(operation, "description", spec.description.as_str())?;
    validate_team_profile(operation, spec.profile.as_ref())?;
    if let Some(custom_agent_id) = spec.custom_agent_id.as_ref() {
        ensure_non_empty(operation, "custom_agent_id", custom_agent_id.0.as_str())?;
    }
    validate_optional_team_project_ids(operation, &spec.project_ids)
}

fn validate_team_draft_update(payload: &TeamDraftUpdatePayload) -> AppResult<()> {
    match payload {
        TeamDraftUpdatePayload::SetName { draft_id, .. } => {
            ensure_non_empty("team_draft_update", "draft_id", draft_id.0.as_str())
        }
        TeamDraftUpdatePayload::ReplaceMember { draft_id, member } => {
            ensure_non_empty("team_draft_update", "draft_id", draft_id.0.as_str())?;
            ensure_non_empty("team_draft_update", "member_id", member.id.0.as_str())?;
            if let Some(custom_agent_id) = member.custom_agent_id.as_ref() {
                ensure_non_empty(
                    "team_draft_update",
                    "custom_agent_id",
                    custom_agent_id.0.as_str(),
                )?;
            }
            validate_optional_team_project_ids("team_draft_update", &member.project_ids)
        }
        TeamDraftUpdatePayload::AddReport { draft_id } => {
            ensure_non_empty("team_draft_update", "draft_id", draft_id.0.as_str())
        }
        TeamDraftUpdatePayload::RemoveMember {
            draft_id,
            member_id,
        } => {
            ensure_non_empty("team_draft_update", "draft_id", draft_id.0.as_str())?;
            ensure_non_empty("team_draft_update", "member_id", member_id.0.as_str())
        }
        TeamDraftUpdatePayload::SetMemberProfile {
            draft_id,
            member_id,
            role_preset_id,
            personality_preset_id,
            ..
        } => {
            ensure_non_empty("team_draft_update", "draft_id", draft_id.0.as_str())?;
            ensure_non_empty("team_draft_update", "member_id", member_id.0.as_str())?;
            if let Some(role_preset_id) = role_preset_id.as_ref() {
                ensure_non_empty(
                    "team_draft_update",
                    "role_preset_id",
                    role_preset_id.0.as_str(),
                )?;
            }
            if let Some(personality_preset_id) = personality_preset_id.as_ref() {
                ensure_non_empty(
                    "team_draft_update",
                    "personality_preset_id",
                    personality_preset_id.0.as_str(),
                )?;
            }
            Ok(())
        }
    }
}

fn validate_team_profile(
    operation: &'static str,
    profile: Option<&protocol::TeamMemberPresetProfile>,
) -> AppResult<()> {
    let Some(profile) = profile else {
        return Ok(());
    };
    if let Some(role_preset_id) = profile.role_preset_id.as_ref() {
        ensure_non_empty(operation, "role_preset_id", role_preset_id.0.as_str())?;
    }
    if let Some(personality_preset_id) = profile.personality_preset_id.as_ref() {
        ensure_non_empty(
            operation,
            "personality_preset_id",
            personality_preset_id.0.as_str(),
        )?;
    }
    Ok(())
}

fn validate_team_project_ids(operation: &'static str, project_ids: &[ProjectId]) -> AppResult<()> {
    let mut seen = HashSet::new();
    for project_id in project_ids {
        ensure_non_empty(operation, "project_id", project_id.0.as_str())?;
        if !seen.insert(project_id.0.as_str()) {
            return Err(AppError::invalid(
                operation,
                format!("project_ids contains duplicate id {}", project_id),
            ));
        }
    }
    Ok(())
}

fn validate_optional_team_project_ids(
    operation: &'static str,
    project_ids: &[ProjectId],
) -> AppResult<()> {
    if project_ids.is_empty() {
        return Ok(());
    }
    validate_team_project_ids(operation, project_ids)
}

fn validate_project_reorder(payload: &ProjectReorderPayload) -> AppResult<()> {
    match &payload.scope {
        ProjectReorderScope::TopLevel => {}
        ProjectReorderScope::WorkbenchChildren { parent_project_id } => ensure_non_empty(
            "project_reorder",
            "parent_project_id",
            parent_project_id.0.as_str(),
        )?,
    }

    let mut seen_ids = HashSet::new();
    for project_id in &payload.project_ids {
        ensure_non_empty("project_reorder", "project_id", project_id.0.as_str())?;
        if !seen_ids.insert(project_id.0.clone()) {
            return Err(AppError::invalid(
                "project_reorder",
                format!("contains duplicate id {}", project_id),
            ));
        }
    }
    Ok(())
}

fn validate_terminal_dimensions(operation: &'static str, cols: u16, rows: u16) -> AppResult<()> {
    if cols < 2 {
        return Err(AppError::invalid(
            operation,
            format!("cols must be at least 2, got {cols}"),
        ));
    }
    if rows < 1 {
        return Err(AppError::invalid(
            operation,
            format!("rows must be at least 1, got {rows}"),
        ));
    }
    Ok(())
}

pub(crate) fn ensure_non_empty(
    operation: &'static str,
    field: &'static str,
    value: &str,
) -> AppResult<()> {
    ensure_non_empty_literal(operation, field, value.trim())
}

fn ensure_non_empty_literal(
    operation: &'static str,
    field: &'static str,
    value: &str,
) -> AppResult<()> {
    if value.is_empty() {
        return Err(AppError::invalid(
            operation,
            format!("{field} must not be empty"),
        ));
    }
    Ok(())
}

pub(crate) fn parse_agent_id(stream: &StreamPath) -> AppResult<AgentId> {
    let segments: Vec<&str> = stream.0.split('/').collect();
    if segments.len() != 4 {
        return Err(AppError::protocol(
            "parse_agent_stream",
            format!(
                "agent stream must have format /agent/<agent_id>/<instance_id>, got {}",
                stream
            ),
        ));
    }
    if segments.first() != Some(&"") {
        return Err(AppError::protocol(
            "parse_agent_stream",
            format!("agent stream must be absolute path, got {}", stream),
        ));
    }
    if segments[1] != "agent" {
        return Err(AppError::protocol(
            "parse_agent_stream",
            format!("expected /agent/<agent_id>/<instance_id>, got {}", stream),
        ));
    }

    Uuid::parse_str(segments[2]).map_err(|error| {
        AppError::protocol(
            "parse_agent_stream",
            format!(
                "agent stream contains invalid agent_id UUID {} in {}",
                segments[2], stream
            ),
        )
        .with_source(anyhow!(error))
    })?;
    Uuid::parse_str(segments[3]).map_err(|error| {
        AppError::protocol(
            "parse_agent_stream",
            format!(
                "agent stream contains invalid instance_id UUID {} in {}",
                segments[3], stream
            ),
        )
        .with_source(anyhow!(error))
    })?;

    Ok(AgentId(segments[2].to_owned()))
}

fn parse_project_id(stream: &StreamPath) -> AppResult<ProjectId> {
    let segments: Vec<&str> = stream.0.split('/').collect();
    if segments.len() != 3 {
        return Err(AppError::protocol(
            "parse_project_stream",
            format!(
                "project stream must have format /project/<project_id>, got {}",
                stream
            ),
        ));
    }
    if segments.first() != Some(&"") {
        return Err(AppError::protocol(
            "parse_project_stream",
            format!("project stream must be absolute path, got {}", stream),
        ));
    }
    if segments[1] != "project" {
        return Err(AppError::protocol(
            "parse_project_stream",
            format!("expected /project/<project_id> stream, got {}", stream),
        ));
    }

    Uuid::parse_str(segments[2]).map_err(|error| {
        AppError::protocol(
            "parse_project_stream",
            format!(
                "project stream contains invalid project_id UUID {} in {}",
                segments[2], stream
            ),
        )
        .with_source(anyhow!(error))
    })?;

    Ok(ProjectId(segments[2].to_owned()))
}

fn parse_terminal_id(stream: &StreamPath) -> AppResult<TerminalId> {
    let segments: Vec<&str> = stream.0.split('/').collect();
    if segments.len() != 3 {
        return Err(AppError::protocol(
            "parse_terminal_stream",
            format!(
                "terminal stream must have format /terminal/<terminal_id>, got {}",
                stream
            ),
        ));
    }
    if segments.first() != Some(&"") {
        return Err(AppError::protocol(
            "parse_terminal_stream",
            format!("terminal stream must be absolute path, got {}", stream),
        ));
    }
    if segments[1] != "terminal" {
        return Err(AppError::protocol(
            "parse_terminal_stream",
            format!("expected /terminal/<terminal_id> stream, got {}", stream),
        ));
    }

    Uuid::parse_str(segments[2]).map_err(|error| {
        AppError::protocol(
            "parse_terminal_stream",
            format!(
                "terminal stream contains invalid terminal_id UUID {} in {}",
                segments[2], stream
            ),
        )
        .with_source(anyhow!(error))
    })?;

    Ok(TerminalId(segments[2].to_owned()))
}

fn parse_review_id(stream: &StreamPath) -> AppResult<ReviewId> {
    let segments: Vec<&str> = stream.0.split('/').collect();
    if segments.len() != 3 {
        return Err(AppError::protocol(
            "parse_review_stream",
            format!(
                "review stream must have format /review/<review_id>, got {}",
                stream
            ),
        ));
    }
    if segments.first() != Some(&"") {
        return Err(AppError::protocol(
            "parse_review_stream",
            format!("review stream must be absolute path, got {}", stream),
        ));
    }
    if segments[1] != "review" {
        return Err(AppError::protocol(
            "parse_review_stream",
            format!("expected /review/<review_id> stream, got {}", stream),
        ));
    }
    Uuid::parse_str(segments[2]).map_err(|error| {
        AppError::protocol(
            "parse_review_stream",
            format!(
                "review stream contains invalid review_id UUID {} in {}",
                segments[2], stream
            ),
        )
        .with_source(anyhow!(error))
    })?;
    Ok(ReviewId(segments[2].to_owned()))
}

async fn send_agent_not_running_error(stream: Stream, agent_id: AgentId) {
    send_agent_unavailable_error(stream, agent_id, AgentUnavailable::NotRunning).await;
}

/// Hands a client frame to an agent actor, reporting an accurate reason when
/// it cannot be delivered.
///
/// Every fire-and-forget agent input shares this path so the closing case is
/// distinguished once rather than at five call sites that each defaulted to
/// "agent not running".
async fn deliver_agent_input(
    host: &HostHandle,
    device: Option<ConnectedDevice>,
    agent_id: AgentId,
    input: AgentInput,
    stream_path: StreamPath,
    host_output_stream: &Stream,
    human: Option<(protocol::HumanInputId, protocol::HumanInputAction, bool)>,
) {
    let status_id = human
        .as_ref()
        .and_then(|(id, _, requested)| requested.then(|| id.clone()));
    match host
        .deliver_swarm_private_input(&agent_id, &input, status_id.clone())
        .await
    {
        Ok(None) => {}
        Ok(Some(settlement)) => {
            if let Some(id) = status_id {
                let mut status = human_input_status(&settlement.delivery);
                if let Err(error) = &settlement.bookkeeping {
                    let bookkeeping = format!("Swarm bookkeeping failed: {}.", error.message);
                    match &mut status {
                        protocol::HumanInputStatus::Accepted { warning } => {
                            let bookkeeping = format!("{bookkeeping} Do not resend this input.");
                            *warning = Some(match warning.take() {
                                Some(existing) => format!("{existing} {bookkeeping}"),
                                None => bookkeeping,
                            });
                        }
                        protocol::HumanInputStatus::Refused { reason }
                        | protocol::HumanInputStatus::Unconfirmed { reason } => {
                            reason.push(' ');
                            reason.push_str(&bookkeeping);
                        }
                    }
                }
                send_human_input_status(host_output_stream, agent_id, id, status);
                return;
            }
            if let Err(error) = settlement.into_result() {
                send_swarm_private_rejection(host_output_stream, stream_path, agent_id, error);
            }
            return;
        }
        Err(error) => {
            if let Some(id) = status_id {
                send_human_input_status(
                    host_output_stream,
                    agent_id,
                    id,
                    protocol::HumanInputStatus::Refused {
                        reason: error.message,
                    },
                );
                return;
            }
            send_swarm_private_rejection(host_output_stream, stream_path, agent_id, error);
            return;
        }
    }
    let reason = match host.agent_handle(&agent_id).await {
        Some(agent) => {
            if matches!(
                &input,
                AgentInput::SendMessage(payload) | AgentInput::SteerMessage(payload)
                    if matches!(payload.origin, None | Some(protocol::MessageOrigin::User))
            ) {
                let (id, action, _) = human.unwrap_or_else(|| {
                    (
                        protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
                        match &input {
                            AgentInput::SteerMessage(_) => protocol::HumanInputAction::Steer,
                            _ => protocol::HumanInputAction::Send,
                        },
                        false,
                    )
                });
                let receipt = agent.enqueue_human_input(input, id, action, host.config.clone());
                let stream = host_output_stream.with_path(stream_path);
                let status_stream = host_output_stream.clone();
                let host = host.clone();
                tokio::spawn(async move {
                    let result = match receipt {
                        Ok(receipt) => receipt.wait().await,
                        Err(error) => Err(error),
                    };
                    let report = |agent_id: &AgentId, message: String| {
                        let payload = AgentErrorPayload {
                            agent_id: agent_id.clone(),
                            code: AgentErrorCode::Internal,
                            message,
                            fatal: false,
                        };
                        if let Ok(value) = serde_json::to_value(payload) {
                            let _ = stream.send_value(FrameKind::AgentError, value);
                        }
                    };
                    if let Some(id) = status_id {
                        let status = human_input_status(&result);
                        send_human_input_status(&status_stream, agent_id.clone(), id, status);
                    } else if let Err(error) = &result
                        && !matches!(error, crate::agent::AgentDeliveryFailure::Reported(_))
                    {
                        report(&agent_id, error.to_string());
                    }
                    if result.is_err() {
                        return;
                    }
                    if let Err(error) = host.claim_messaged_chat(device.as_ref(), &agent_id).await {
                        report(
                            &agent_id,
                            format!(
                                "Your message was sent, but the chat could not be assigned to you: {error}"
                            ),
                        );
                    }
                });
                return;
            }
            if agent.send_input(input).await {
                return;
            }
            if agent.is_closing() {
                AgentUnavailable::Closing
            } else {
                AgentUnavailable::NotRunning
            }
        }
        None => AgentUnavailable::NotRunning,
    };
    let stream = host_output_stream.with_path(stream_path);
    if let Some(id) = status_id {
        send_human_input_status(
            host_output_stream,
            agent_id,
            id,
            protocol::HumanInputStatus::Refused {
                reason: reason.message().to_owned(),
            },
        );
        return;
    }
    send_agent_unavailable_error(stream, agent_id, reason).await;
}

fn send_swarm_private_rejection(
    host_output_stream: &Stream,
    stream_path: StreamPath,
    agent_id: AgentId,
    error: protocol::SwarmFailure,
) {
    let payload = AgentErrorPayload {
        agent_id,
        code: AgentErrorCode::Unsupported,
        message: error.message,
        fatal: false,
    };
    match serde_json::to_value(payload) {
        Ok(value) => {
            let _ = host_output_stream
                .with_path(stream_path)
                .send_value(FrameKind::AgentError, value);
        }
        Err(error) => {
            tracing::error!(%error, "Cannot encode swarm private-input rejection")
        }
    }
}

/// The custody verdict a human input's actor delivery result reports.
fn human_input_status(
    result: &Result<(), crate::agent::AgentDeliveryFailure>,
) -> protocol::HumanInputStatus {
    use crate::agent::AgentDeliveryFailure;
    match result {
        Ok(()) => protocol::HumanInputStatus::Accepted { warning: None },
        Err(AgentDeliveryFailure::AcceptedWithWarning(reason)) => {
            protocol::HumanInputStatus::Accepted {
                warning: Some(reason.clone()),
            }
        }
        Err(AgentDeliveryFailure::Unconfirmed(reason)) => protocol::HumanInputStatus::Unconfirmed {
            reason: reason.clone(),
        },
        Err(error) => protocol::HumanInputStatus::Refused {
            reason: error.to_string(),
        },
    }
}

pub(crate) fn reject_agent_request(
    output: &Stream,
    agent_id: AgentId,
    envelope: &Envelope,
) -> AppError {
    let error = AppError::conflict("agent_request", "agent request queue is full");
    if envelope.kind == FrameKind::HumanInput {
        match parse_payload::<protocol::HumanInputPayload>(envelope, "human_input") {
            Ok(payload) => send_human_input_status(
                output,
                agent_id,
                payload.id,
                protocol::HumanInputStatus::Refused {
                    reason: error.to_string(),
                },
            ),
            Err(error) => return error,
        }
    }
    error
}

fn send_human_input_status(
    stream: &Stream,
    agent_id: AgentId,
    id: protocol::HumanInputId,
    status: protocol::HumanInputStatus,
) {
    tracing::info!(
        accepted = matches!(status, protocol::HumanInputStatus::Accepted { .. }),
        unconfirmed = matches!(status, protocol::HumanInputStatus::Unconfirmed { .. }),
        "Human input actor admission settled"
    );
    let payload = protocol::HumanInputStatusPayload {
        agent_id,
        id,
        status,
    };
    match serde_json::to_value(payload) {
        Ok(value) => {
            let _ = stream.send_value(FrameKind::HumanInputStatus, value);
        }
        Err(error) => tracing::error!(%error, "Cannot encode human input custody status"),
    }
}

/// Why the router could not hand an agent frame to its actor.
///
/// The distinction is user-facing: "not running" sends someone looking for a
/// crashed agent, while a closing agent is alive and mid-teardown. Collapsing
/// the two is what made a wedged close read as a dead agent.
#[derive(Clone, Copy)]
enum AgentUnavailable {
    NotRunning,
    Closing,
}

impl AgentUnavailable {
    fn message(self) -> &'static str {
        match self {
            Self::NotRunning => "agent not running",
            Self::Closing => "agent is closing",
        }
    }
}

async fn send_agent_unavailable_error(stream: Stream, agent_id: AgentId, reason: AgentUnavailable) {
    let payload = AgentErrorPayload {
        agent_id,
        code: AgentErrorCode::Internal,
        message: reason.message().to_owned(),
        fatal: false,
    };
    match serde_json::to_value(&payload) {
        Ok(payload) => {
            let _ = stream.send_value(FrameKind::AgentError, payload);
        }
        Err(error) => {
            tracing::error!(
                agent_id = %payload.agent_id,
                error = %error,
                "failed to serialize AgentError payload for stream error emission"
            );
        }
    }
}

pub(crate) fn validate_project_roots(roots: &[ProjectRootPath]) -> AppResult<()> {
    if roots.is_empty() {
        return Err(AppError::invalid(
            "project_create",
            "requires at least one root",
        ));
    }

    crate::paths::reject_ssh_workspace_roots(roots.iter().map(|root| &root.0))
        .map_err(|error| AppError::invalid("project_create", error))?;
    let mut seen = HashSet::new();
    for root in roots {
        ensure_non_empty("project_create", "root", root.0.as_str())?;
        if !seen.insert(root.0.as_str()) {
            return Err(AppError::invalid(
                "project_create",
                format!("roots must be unique: {}", root.0),
            ));
        }
    }

    Ok(())
}
