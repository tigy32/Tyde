mod fixture;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use fixture::Fixture;
use protocol::{
    AgentErrorPayload, AgentStartPayload, BackendKind, CommandErrorCode, CommandErrorPayload,
    CustomAgent, CustomAgentDeletePayload, CustomAgentId, CustomAgentNotifyPayload,
    CustomAgentUpsertPayload, Envelope, FrameKind, McpServerConfig, McpServerDeletePayload,
    McpServerId, McpServerNotifyPayload, McpServerUpsertPayload, McpTransportConfig,
    NewAgentPayload, ProjectCreatePayload, ProjectNotifyPayload, ProjectRootPath,
    SettingExpectation, SettingOp, SettingsWriteId, SettingsWritePayload, Skill, SkillId,
    SkillNotifyPayload, SkillRefreshPayload, SpawnAgentParams, SpawnAgentPayload, Steering,
    SteeringDeletePayload, SteeringId, SteeringNotifyPayload, SteeringScope, SteeringUpsertPayload,
    ToolPolicy,
};
use serde_json::to_string_pretty;
async fn expect_next_event(client: &mut client::Connection, context: &str) -> Envelope {
    loop {
        let env = fixture::next_frame_unpacking_agent_bootstrap_on(client, context).await;
        if fixture::is_routine_control_plane_frame(&env)
            || matches!(
                env.kind,
                FrameKind::HostSettings
                    | FrameKind::BackendCapacity
                    | FrameKind::TeamPresetCatalogNotify
                    | FrameKind::SessionList
                    | FrameKind::TaskTokenUsage
                    | FrameKind::WorkflowNotify
                    | FrameKind::AgentsViewPreferencesNotify
                    | FrameKind::AgentActivityStats
                    | FrameKind::AgentActivityChanged
                    | FrameKind::SessionSummaryCountUpdated
                    | FrameKind::ProjectBootstrap
                    | FrameKind::ProjectGitStatus
                    | FrameKind::ProjectFileList
                    | FrameKind::CodeIntelOverview
                    | FrameKind::ProjectEvent
                    | FrameKind::ContextCompactionNotify
                    | FrameKind::ContextCompactionCapability
            )
        {
            continue;
        }
        return env;
    }
}

fn builtin_team_custom_agent_ids() -> HashSet<&'static str> {
    [
        "tyde-default",
        "tyde-team-lead",
        "tyde-help",
        "tyde-project-manager",
        "tyde-lander",
        "tyde-implementer",
    ]
    .into_iter()
    .collect()
}

fn collect_builtin_team_custom_agents_from_bootstrap(
    bootstrap: &settings_model::HostBootstrapPayload,
) -> HashMap<CustomAgentId, CustomAgent> {
    let expected = builtin_team_custom_agent_ids();
    bootstrap
        .custom_agents
        .iter()
        .filter(|agent| expected.contains(agent.id.0.as_str()))
        .map(|agent| (agent.id.clone(), agent.clone()))
        .collect()
}

fn assert_orchestrator_uses_tyde_agent_control(orchestrator: &CustomAgent) {
    let instructions = orchestrator
        .instructions
        .as_deref()
        .expect("Orchestrator should have instructions");
    let normalized = instructions
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for suffix in [
        "tyde_list_launch_options",
        "tyde_spawn_agent",
        "tyde_await_agents",
        "tyde_read_agent",
        "tyde_send_agent_message",
        "tyde_close_agent",
    ] {
        assert!(
            instructions.contains(&format!("`{suffix}`")),
            "Orchestrator should name the Tyde tool suffix {suffix}: {instructions}"
        );
    }
    assert!(
        normalized.contains("follow its launch-profile preference")
            && normalized.contains("unless the user selected a backend or profile"),
        "Orchestrator should follow the live list-options preference: {instructions}"
    );
    assert!(
        !normalized.contains("Prefer Codex for the Implementer")
            && !normalized.contains("Use Claude and Codex for paired roles"),
        "Orchestrator must not retain hard-coded backend preferences: {instructions}"
    );
    for native_tool in [
        "`spawn_agent`",
        "`wait`",
        "`wait_agent`",
        "`send_message`",
        "`followup_task`",
    ] {
        assert!(
            instructions.contains(native_tool),
            "Orchestrator should prohibit native tool {native_tool}: {instructions}"
        );
    }
    assert!(
        normalized.contains("For agent delegation and lifecycle operations")
            && normalized.contains("A bare `spawn_agent` is not Tyde agent control")
            && normalized.contains("Claude Agent or Task tools")
            && normalized.contains("Hermes delegation tools")
            && normalized.contains("never fall back to native tools"),
        "Orchestrator should scope Tyde control and prohibit native fallback: {instructions}"
    );
    assert!(
        normalized.contains("Await returns status only")
            && normalized.contains("read each ready result")
            && normalized.contains("`tyde_send_agent_message` steers running agents by default")
            && normalized.contains("cancels the turn and sends next when steering is unsupported")
            && normalized.contains("`interrupt: true` cancels the running turn and sends next")
            && normalized
                .contains("Read needed results before closing agents with `tyde_close_agent`")
            && normalized.contains(
                "Repeat `tyde_await_agents` and `tyde_read_agent` until no delegated work remains"
            )
            && normalized.contains("Do not end your turn before then")
            && normalized.contains("except if blocked or stopped by the user"),
        "Orchestrator should require repeated await/read cycles through completion: {instructions}"
    );
    assert!(
        normalized.contains("Call `tyde_list_launch_options` first")
            && normalized.contains("follow its launch-profile preference")
            && normalized.contains("unless the user selected a backend or profile")
            && normalized.contains("Treat reported limits as advisory")
            && normalized.contains(
                "Keep independent investigations and competing plans isolated until results return"
            )
            && normalized.contains("Present the plan before implementation if requested")
            && !normalized.contains("Present the plan before implementation only if requested"),
        "Orchestrator should preserve launch preferences, independent planning, and plan presentation"
    );
    assert!(
        normalized.contains("Use one Implementer per cohesive change")
            && normalized.contains("when uncertainty or risk justifies the overhead")
            && normalized.contains("The Implementer is the sole editor and owns every revision")
            && normalized.contains("Required validation and review gates always apply")
            && normalized.contains("Reviewer approval does not replace executable validation")
            && normalized.contains("supported blockers are resolved"),
        "Orchestrator must delegate selectively without waiving ownership or gates"
    );
    assert!(
        normalized.contains("roughly every 30 minutes")
            && normalized.contains("Update before a long await")
            && normalized.contains(
                "Run as much useful work concurrently as dependencies and editing ownership allow"
            )
            && normalized
                .contains("request independent read-only plans against the same requirements")
            && normalized
                .contains("Compare their evidence and trade-offs and choose the approach yourself"),
        "Orchestrator must report progress, maximize useful concurrency, and adjudicate competing plans"
    );
}

fn normalized_instructions(agent: &CustomAgent) -> String {
    agent
        .instructions
        .as_deref()
        .unwrap_or_else(|| panic!("{} should have instructions", agent.name))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn assert_project_manager_and_lander(builtins: &HashMap<CustomAgentId, CustomAgent>) {
    let manager = builtins
        .get(&CustomAgentId("tyde-project-manager".to_owned()))
        .expect("built-in Project Manager should be seeded");
    assert_eq!(manager.name, "Project Manager");
    let lander = builtins
        .get(&CustomAgentId("tyde-lander".to_owned()))
        .expect("built-in Lander should be seeded");
    assert_eq!(lander.name, "Lander");
    let implementer = builtins
        .get(&CustomAgentId("tyde-implementer".to_owned()))
        .expect("built-in Implementer should be seeded");
    assert_eq!(implementer.name, "Implementer");
    let manager_text = normalized_instructions(manager);
    let lander_text = normalized_instructions(lander);
    let implementer_text = normalized_instructions(implementer);

    for suffix in [
        "tyde_list_launch_options",
        "tyde_create_workbench",
        "tyde_spawn_agent",
        "tyde_await_agents",
        "tyde_read_agent",
        "tyde_send_agent_message",
        "tyde_close_agent",
        "tyde_remove_workbench",
    ] {
        assert!(
            manager_text.contains(&format!("`{suffix}`")),
            "Project Manager should name the Tyde tool suffix {suffix}"
        );
    }
    assert!(
        manager_text.contains(
            "follow its launch-profile preference unless the user selected a backend or profile"
        ) && !manager_text.contains("Use Claude and Codex as the primary"),
        "Project Manager must follow live launch preferences, not hard-coded backends"
    );
    assert!(
        manager_text.contains("never edit project files, implement, or land changes yourself")
            && manager_text.contains("Run at most four Implementers at once")
            && manager_text.contains("Spawn exactly one Lander"),
        "Project Manager must delegate, cap concurrency, and serialize landing"
    );
    assert!(
        implementer_text.contains("`tyde_review` in its default mode")
            && implementer_text.contains("You do not land it on `main`; the Lander does")
            && implementer_text.contains("Stay available"),
        "the Implementer agent type must carry the review-then-ready workflow"
    );
    assert!(
        manager_text
            .contains("Spawn each Implementer with `custom_agent_id: \"tyde-implementer\"`")
            && manager_text.contains("Spawn it with `custom_agent_id: \"tyde-lander\"`")
            && !manager_text.contains("<implementer-workflow>")
            && !manager_text.contains("<lander-workflow>")
            && !manager_text.contains("You own this change")
            && !manager_text.contains(&lander_text),
        "Project Manager must spawn workers by agent type instead of pasting their workflows"
    );
    assert!(
        lander_text.contains("land everything queued as one train")
            && lander_text
                .contains("Run the repository validation gate once in the train workbench")
            && lander_text.contains("split the train in halves")
            && lander_text.contains("`git merge --ff-only`")
            && lander_text.contains("Never force-push")
            && lander_text.contains("Do not guess"),
        "Lander must batch, validate once, bisect failures, fast-forward, and return semantic conflicts"
    );
}

async fn expect_command_error(
    client: &mut client::Connection,
    context: &str,
) -> CommandErrorPayload {
    let env = expect_next_event(client, context).await;
    assert_eq!(env.kind, FrameKind::CommandError);
    env.parse_payload()
        .expect("failed to parse CommandErrorPayload")
}

async fn expect_agent_error_containing(
    client: &mut client::Connection,
    stream: &protocol::StreamPath,
    expected: &str,
    context: &str,
) -> AgentErrorPayload {
    loop {
        if let Some(env) = fixture::pop_pending_frame_matching_on(client, |env| {
            env.stream == *stream && env.kind == FrameKind::AgentError
        }) {
            let payload: AgentErrorPayload = env.parse_payload().expect("parse AgentErrorPayload");
            if payload.message.contains(expected) {
                return payload;
            }
        }
        let env = expect_next_event(client, context).await;
        if env.kind != FrameKind::AgentError || env.stream != *stream {
            continue;
        }
        let payload: AgentErrorPayload = env.parse_payload().expect("parse AgentErrorPayload");
        if payload.message.contains(expected) {
            return payload;
        }
    }
}

async fn expect_session_list(
    client: &mut client::Connection,
    context: &str,
) -> protocol::SessionListPayload {
    let allowed_noise = fixture::routine_control_plane_noise_plus(&[
        FrameKind::HostSettings,
        FrameKind::BackendCapacity,
        FrameKind::TeamPresetCatalogNotify,
        FrameKind::WorkflowNotify,
        FrameKind::AgentsViewPreferencesNotify,
        FrameKind::AgentActivityStats,
        FrameKind::AgentActivityChanged,
        FrameKind::TaskTokenUsage,
        FrameKind::ProjectBootstrap,
        FrameKind::ProjectGitStatus,
        FrameKind::ProjectFileList,
        FrameKind::CodeIntelOverview,
        FrameKind::ProjectEvent,
    ]);
    fixture::next_frame_matching_strict_on(client, context, &allowed_noise, |env| {
        env.kind == FrameKind::SessionList
    })
    .await
    .parse_payload()
    .expect("failed to parse SessionListPayload")
}

async fn expect_turn_text(client: &mut client::Connection, context: &str) -> String {
    let env = expect_next_event(client, &format!("{context}: TypingStatusChanged(true)")).await;
    assert_eq!(env.kind, FrameKind::ChatEvent);
    let env = expect_next_event(client, &format!("{context}: StreamStart")).await;
    assert_eq!(env.kind, FrameKind::ChatEvent);
    let env = expect_next_event(client, &format!("{context}: StreamDelta")).await;
    assert_eq!(env.kind, FrameKind::ChatEvent);
    let delta: protocol::ChatEvent = env.parse_payload().expect("parse StreamDelta ChatEvent");
    let text = match delta {
        protocol::ChatEvent::StreamDelta(data) => data.text,
        other => panic!("expected StreamDelta, got {other:?}"),
    };
    let env = expect_next_event(client, &format!("{context}: StreamEnd")).await;
    assert_eq!(env.kind, FrameKind::ChatEvent);
    let env = expect_next_event(client, &format!("{context}: TypingStatusChanged(false)")).await;
    assert_eq!(env.kind, FrameKind::ChatEvent);
    text
}

fn write_skill(store_dir: &Path, skill: &Skill, body: &str) {
    let skill_dir = store_dir.join("skills").join(&skill.name);
    fs::create_dir_all(&skill_dir)
        .unwrap_or_else(|err| panic!("create skill dir {} failed: {err}", skill_dir.display()));
    fs::write(
        skill_dir.join("metadata.json"),
        to_string_pretty(skill).expect("serialize skill metadata"),
    )
    .unwrap_or_else(|err| panic!("write skill metadata failed: {err}"));
    fs::write(skill_dir.join("SKILL.md"), body)
        .unwrap_or_else(|err| panic!("write skill body failed: {err}"));
}

fn remove_skill(store_dir: &Path, skill_name: &str) {
    let skill_dir = store_dir.join("skills").join(skill_name);
    if skill_dir.exists() {
        fs::remove_dir_all(&skill_dir)
            .unwrap_or_else(|err| panic!("remove skill dir {} failed: {err}", skill_dir.display()));
    }
}

fn ensure_dir(path: &str) {
    fs::create_dir_all(path).unwrap_or_else(|err| panic!("create dir {path} failed: {err}"));
}

async fn expect_project_notify(
    client: &mut client::Connection,
    context: &str,
) -> protocol::Project {
    let env = expect_next_event(client, context).await;
    assert_eq!(env.kind, FrameKind::ProjectNotify);
    match env
        .parse_payload::<ProjectNotifyPayload>()
        .expect("parse ProjectNotifyPayload")
    {
        ProjectNotifyPayload::Upsert { project } => project,
        other => panic!("expected ProjectNotify::Upsert, got {other:?}"),
    }
}

fn sample_mcp_server(id: &str, name: &str) -> McpServerConfig {
    McpServerConfig {
        id: McpServerId(id.to_string()),
        name: name.to_string(),
        supports_parallel_tool_calls: false,
        transport: McpTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec!["hello".to_string()],
            env: HashMap::new(),
        },
    }
}

fn sample_http_mcp_server(id: &str, name: &str, url: &str) -> McpServerConfig {
    McpServerConfig {
        id: McpServerId(id.to_string()),
        name: name.to_string(),
        supports_parallel_tool_calls: false,
        transport: McpTransportConfig::Http {
            url: url.to_string(),
            headers: HashMap::new(),
            bearer_token_env_var: None,
        },
    }
}

fn sample_skill(id: &str, name: &str) -> Skill {
    Skill {
        id: SkillId(id.to_string()),
        name: name.to_string(),
        title: Some(format!("{name} title")),
        description: Some(format!("{name} description")),
    }
}

fn sample_custom_agent(
    id: &str,
    skill_ids: Vec<SkillId>,
    mcp_server_ids: Vec<McpServerId>,
    tool_policy: ToolPolicy,
) -> CustomAgent {
    CustomAgent {
        hidden: false,
        id: CustomAgentId(id.to_string()),
        name: format!("{id} name"),
        description: format!("{id} description"),
        instructions: Some(format!("{id} instructions")),
        skill_ids,
        mcp_server_ids,
        tool_policy,
    }
}

#[tokio::test(start_paused = true)]
async fn hidden_templates_migrate_and_preserve_visibility_edits() {
    let mut fixture = Fixture::new().await;
    for agent in &fixture.bootstrap.custom_agents {
        assert_eq!(
            agent.hidden,
            matches!(
                agent.id.0.as_str(),
                "tyde-implementer" | "tyde-lander" | "tyde-review"
            )
        );
    }
    let path = fixture.store_dir().join("custom_agents.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let records = saved["records"].as_object_mut().unwrap();
    // The old store predates both explicit visibility and the Review preset.
    records.remove("tyde-review").expect("Review was seeded");
    for record in records.values_mut() {
        record.as_object_mut().unwrap().remove("hidden");
    }
    records.get_mut("tyde-implementer").unwrap()["instructions"] =
        serde_json::json!("Keep my customized instructions");
    let mut custom = serde_json::to_value(sample_custom_agent(
        "mine",
        vec![],
        vec![],
        ToolPolicy::Unrestricted,
    ))
    .unwrap();
    custom.as_object_mut().unwrap().remove("hidden");
    records.insert("mine".into(), custom);
    fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();
    let migrated = fixture.restart_host().await;
    for agent in &migrated.custom_agents {
        assert_eq!(
            agent.hidden,
            matches!(
                agent.id.0.as_str(),
                "tyde-implementer" | "tyde-lander" | "tyde-review"
            )
        );
    }
    let mut implementer = migrated
        .custom_agents
        .iter()
        .find(|agent| agent.id.0 == "tyde-implementer")
        .unwrap()
        .clone();
    assert_eq!(
        implementer.instructions.as_deref(),
        Some("Keep my customized instructions")
    );
    implementer.hidden = false;
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: implementer.clone(),
        })
        .await
        .unwrap();
    fixture
        .next_frame_matching("visibility change", |env| {
            env.kind == FrameKind::CustomAgentNotify
        })
        .await;
    let mut mine = migrated
        .custom_agents
        .iter()
        .find(|agent| agent.id.0 == "mine")
        .unwrap()
        .clone();
    mine.hidden = true;
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: mine.clone(),
        })
        .await
        .unwrap();
    fixture
        .next_frame_matching("custom visibility change", |env| {
            env.kind == FrameKind::CustomAgentNotify
        })
        .await;
    let restarted = fixture.restart_host().await;
    assert!(restarted.custom_agents.contains(&implementer));
    assert!(restarted.custom_agents.contains(&mine));
    let exported: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(exported["records"]["tyde-implementer"]["hidden"], false);
    assert_eq!(exported["records"]["mine"]["hidden"], true);
}

#[tokio::test(start_paused = true)]
async fn builtin_team_custom_agents_seed_and_preserve_user_edits() {
    let mut fixture = Fixture::new().await;
    let builtins = collect_builtin_team_custom_agents_from_bootstrap(&fixture.bootstrap);
    assert_eq!(
        builtins.len(),
        6,
        "expected Default, Orchestrator, Help, Project Manager, Lander, and Implementer builtins: {builtins:?}"
    );
    let default = builtins
        .get(&CustomAgentId("tyde-default".to_owned()))
        .expect("built-in Default should be seeded");
    assert_eq!(default.name, "Default");
    assert_eq!(
        default.instructions, None,
        "Default starts uncustomized: {default:?}"
    );
    let orchestrator_id = CustomAgentId("tyde-team-lead".to_owned());
    let orchestrator = builtins
        .get(&orchestrator_id)
        .expect("built-in Orchestrator should be seeded");
    assert_eq!(orchestrator.name, "Orchestrator");
    assert!(
        orchestrator
            .instructions
            .as_deref()
            .is_some_and(|instructions| instructions.contains("Feature Owner workflow")),
        "Orchestrator should describe the feature-owner workflow: {orchestrator:?}"
    );
    assert_orchestrator_uses_tyde_agent_control(orchestrator);
    let help = builtins
        .get(&CustomAgentId("tyde-help".to_owned()))
        .expect("built-in Tyde Operator should be seeded");
    assert_eq!(help.name, "Help");
    assert!(
        help.instructions.as_deref().is_some_and(|instructions| {
            instructions.contains("tyde-config")
                && instructions.contains("top-level coordinator")
                && instructions.contains("tyde_config_spawn_agent")
        }),
        "the Operator should coordinate through its config tools: {help:?}"
    );
    assert!(
        help.instructions.as_deref().is_some_and(|instructions| {
            instructions.contains("**Project Manager**")
                && instructions.contains("**Lander**")
                && instructions.contains("**Implementer**")
                && instructions.contains("`custom_agent_id`")
        }),
        "Help should introduce the Project Manager and Lander builtins: {help:?}"
    );
    let guidance = help.instructions.as_deref().unwrap();
    for required in [
        "clone or check out repositories",
        "create folders",
        "set up the",
        "go-ahead",
        "INDEPENDENT",
        "original task",
        "Stay in Home",
        "Claude",
        "Open agent",
        "Root is host configuration",
    ] {
        assert!(
            guidance.contains(required),
            "Help must teach practical setup and ownership: missing {required}"
        );
    }
    assert!(!guidance.contains("You coordinate; other agents do the work"));
    assert!(
        guidance.contains("Installed means the CLI is present")
            && guidance.contains("Tyde has no sign-in buttons or links")
    );
    assert!(!guidance.contains("signed in from Settings"));
    assert_project_manager_and_lander(&builtins);
    for deprecated in [
        "tyde-code-reviewer",
        "tyde-frontend-engineer",
        "tyde-backend-engineer",
        "tyde-test-qa-engineer",
        "tyde-debugger",
    ] {
        assert!(
            !fixture
                .bootstrap
                .custom_agents
                .iter()
                .any(|agent| agent.id.0 == deprecated),
            "deprecated builtin {deprecated} must not be seeded on a fresh install"
        );
    }

    let mut edited = orchestrator.clone();
    edited.description = "Custom orchestration policy".to_owned();
    edited.instructions = Some("Always plan with two backends before coding.".to_owned());
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: edited.clone(),
        })
        .await
        .expect("custom_agent_upsert built-in override failed");
    let mut notified = None;
    fixture
        .next_frame_matching("edited built-in upsert", |env| {
            if env.kind != FrameKind::CustomAgentNotify {
                return false;
            }
            match env
                .parse_payload::<CustomAgentNotifyPayload>()
                .expect("parse CustomAgentNotifyPayload")
            {
                CustomAgentNotifyPayload::Upsert { custom_agent }
                    if custom_agent.id == orchestrator_id =>
                {
                    notified = Some(custom_agent);
                    true
                }
                CustomAgentNotifyPayload::Upsert { .. }
                | CustomAgentNotifyPayload::Delete { .. } => false,
            }
        })
        .await;
    assert_eq!(
        notified.expect("edited built-in upsert payload"),
        edited,
        "the built-in override must be notified verbatim"
    );

    for (id, instructions) in [
        (
            "tyde-implementer",
            server::store::custom_agents::superseded_implementer_v1_instructions(),
        ),
        (
            "tyde-lander",
            server::store::custom_agents::superseded_lander_v1_instructions(),
        ),
        (
            "tyde-project-manager",
            server::store::custom_agents::superseded_project_manager_v3_instructions(),
        ),
    ] {
        let mut previous = builtins.get(&CustomAgentId(id.to_owned())).unwrap().clone();
        previous.instructions = Some(instructions);
        fixture
            .client
            .custom_agent_upsert(CustomAgentUpsertPayload {
                custom_agent: previous,
            })
            .await
            .unwrap();
        fixture
            .next_frame_matching("previous workflow saved", |env| {
                env.kind == FrameKind::CustomAgentNotify
            })
            .await;
    }
    let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap);
    for id in ["tyde-implementer", "tyde-lander", "tyde-project-manager"] {
        let id = CustomAgentId(id.to_owned());
        assert!(
            upgraded.get(&id) == builtins.get(&id),
            "Unedited workflow must upgrade on restart"
        );
    }
    assert!(
        upgraded.get(&orchestrator_id) == Some(&edited),
        "Workflow migration must preserve user edits"
    );

    for instructions in [
        server::store::custom_agents::superseded_operator_v1_instructions(),
        server::store::custom_agents::superseded_operator_v2_instructions(),
        server::store::custom_agents::superseded_operator_v3_instructions(),
    ] {
        let mut previous = help.clone();
        previous.name = "Tyde Operator".to_owned();
        previous.description = "Top-level coordinator for this host: runs agents, changes settings, and answers questions about Tyde.".to_owned();
        previous.instructions = Some(instructions);
        fixture
            .client
            .custom_agent_upsert(CustomAgentUpsertPayload {
                custom_agent: previous,
            })
            .await
            .unwrap();
        fixture
            .next_frame_matching("old Operator saved", |env| {
                env.kind == FrameKind::CustomAgentNotify
            })
            .await;
        let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
        let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap);
        assert_eq!(
            upgraded.get(&help.id),
            Some(help),
            "Every unedited Operator migrates to Help"
        );
    }
    let mut customized_help = help.clone();
    customized_help.description = "My personal setup guide".to_owned();
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: customized_help.clone(),
        })
        .await
        .unwrap();
    fixture
        .next_frame_matching("custom Help saved", |env| {
            env.kind == FrameKind::CustomAgentNotify
        })
        .await;
    let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    assert_eq!(
        collect_builtin_team_custom_agents_from_bootstrap(&bootstrap).get(&help.id),
        Some(&customized_help),
        "Any customized Help field must prevent migration"
    );

    let shipped_help_v2 = server::store::custom_agents::superseded_help_v2_instructions();
    let shipped_help_v1 = shipped_help_v2
        .split_once("\n\n## Global agent control")
        .expect("Help v2 must document its global controls")
        .0
        .to_owned();
    let shipped_help_v3 = server::store::custom_agents::superseded_help_v3_instructions();
    for instructions in [shipped_help_v1, shipped_help_v2, shipped_help_v3] {
        let mut previous_help = help.clone();
        previous_help.name = "Help".to_owned();
        previous_help.description =
            "Answers questions about Tyde and can configure settings for you.".to_owned();
        previous_help.instructions = Some(instructions);
        fixture
            .client
            .custom_agent_upsert(CustomAgentUpsertPayload {
                custom_agent: previous_help,
            })
            .await
            .expect("install previously shipped Help");
        fixture.next_frame_matching("previous Help upsert", |env| {
            env.kind == FrameKind::CustomAgentNotify
                && env.parse_payload::<CustomAgentNotifyPayload>().is_ok_and(|p| {
                    matches!(p, CustomAgentNotifyPayload::Upsert { custom_agent } if custom_agent.id == help.id)
                })
        }).await;

        let (_fresh, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
        let replayed = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap);
        assert_eq!(
            replayed.get(&help.id),
            Some(help),
            "Unedited shipped Help must upgrade to current Help on restart"
        );
        assert_eq!(
            replayed.get(&orchestrator_id),
            Some(&edited),
            "built-in seeding must not overwrite user edits"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn superseded_orchestrator_v5_upgrades_on_restart() {
    let mut fixture = Fixture::new().await;
    let orchestrator_id = CustomAgentId("tyde-team-lead".to_owned());
    let active = collect_builtin_team_custom_agents_from_bootstrap(&fixture.bootstrap)
        .remove(&orchestrator_id)
        .expect("built-in Orchestrator should be seeded");

    let mut v5 = active.clone();
    v5.instructions = Some(
        server::store::custom_agents::SUPERSEDED_ORCHESTRATOR_V5_INSTRUCTIONS
            .trim()
            .to_owned(),
    );
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload { custom_agent: v5 })
        .await
        .expect("install superseded Orchestrator V5 failed");
    fixture
        .next_frame_matching("superseded Orchestrator V5 upsert", |env| {
            env.kind == FrameKind::CustomAgentNotify
                && env
                    .parse_payload::<CustomAgentNotifyPayload>()
                    .is_ok_and(|payload| {
                        matches!(
                            payload,
                            CustomAgentNotifyPayload::Upsert { custom_agent }
                                if custom_agent.id == orchestrator_id
                        )
                    })
        })
        .await;

    let (_fresh, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap)
        .remove(&orchestrator_id)
        .expect("upgraded Orchestrator should be replayed");
    assert_eq!(
        upgraded, active,
        "an unedited published V5 record should upgrade to the active prompt"
    );
    assert_orchestrator_uses_tyde_agent_control(&upgraded);
}

#[tokio::test(start_paused = true)]
async fn superseded_orchestrator_v6_upgrades_on_restart() {
    let mut fixture = Fixture::new().await;
    let orchestrator_id = CustomAgentId("tyde-team-lead".to_owned());
    let active = collect_builtin_team_custom_agents_from_bootstrap(&fixture.bootstrap)
        .remove(&orchestrator_id)
        .expect("built-in Orchestrator should be seeded");

    let mut v6 = active.clone();
    v6.instructions = Some(
        server::store::custom_agents::SUPERSEDED_ORCHESTRATOR_V6_INSTRUCTIONS
            .trim()
            .to_owned(),
    );
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload { custom_agent: v6 })
        .await
        .expect("install superseded Orchestrator V6 failed");
    fixture
        .next_frame_matching("superseded Orchestrator V6 upsert", |env| {
            env.kind == FrameKind::CustomAgentNotify
                && env
                    .parse_payload::<CustomAgentNotifyPayload>()
                    .is_ok_and(|payload| {
                        matches!(
                            payload,
                            CustomAgentNotifyPayload::Upsert { custom_agent }
                                if custom_agent.id == orchestrator_id
                        )
                    })
        })
        .await;

    let (_fresh, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap)
        .remove(&orchestrator_id)
        .expect("upgraded Orchestrator should be replayed");
    assert_eq!(
        upgraded, active,
        "an unedited published V6 record should upgrade to the active prompt"
    );
    assert_orchestrator_uses_tyde_agent_control(&upgraded);
}

#[tokio::test(start_paused = true)]
async fn superseded_orchestrator_v7_upgrades_on_restart() {
    let mut fixture = Fixture::new().await;
    let orchestrator_id = CustomAgentId("tyde-team-lead".to_owned());
    let active = collect_builtin_team_custom_agents_from_bootstrap(&fixture.bootstrap)
        .remove(&orchestrator_id)
        .expect("built-in Orchestrator should be seeded");

    let mut v7 = active.clone();
    v7.instructions = Some(
        server::store::custom_agents::SUPERSEDED_ORCHESTRATOR_V7_INSTRUCTIONS
            .trim()
            .to_owned(),
    );
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload { custom_agent: v7 })
        .await
        .expect("install superseded Orchestrator V7 failed");
    fixture
        .next_frame_matching("superseded Orchestrator V7 upsert", |env| {
            env.kind == FrameKind::CustomAgentNotify
                && env
                    .parse_payload::<CustomAgentNotifyPayload>()
                    .is_ok_and(|payload| {
                        matches!(
                            payload,
                            CustomAgentNotifyPayload::Upsert { custom_agent }
                                if custom_agent.id == orchestrator_id
                        )
                    })
        })
        .await;

    let (_fresh, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap)
        .remove(&orchestrator_id)
        .expect("upgraded Orchestrator should be replayed");
    assert_eq!(
        upgraded, active,
        "an unedited published V7 record should upgrade to the active prompt"
    );
    assert_orchestrator_uses_tyde_agent_control(&upgraded);
}

#[tokio::test(start_paused = true)]
async fn superseded_builtin_prompts_upgrade_on_restart() {
    let mut fixture = Fixture::new().await;
    let builtins = collect_builtin_team_custom_agents_from_bootstrap(&fixture.bootstrap);
    let orchestrator_id = CustomAgentId("tyde-team-lead".to_owned());
    let orchestrator = normalized_instructions(&builtins[&orchestrator_id]);
    assert!(
        orchestrator.contains(
            "spawn one Feature Owner per workstream with `custom_agent_id: \"tyde-team-lead\"`"
        ) && !orchestrator.contains("scope, and this workflow"),
        "Orchestrator must spawn Feature Owners by agent type: {orchestrator}"
    );

    for (id, instructions) in [
        (
            "tyde-team-lead",
            server::store::custom_agents::superseded_orchestrator_v11_instructions(),
        ),
        (
            "tyde-project-manager",
            server::store::custom_agents::superseded_project_manager_v2_instructions(),
        ),
        (
            "tyde-help",
            server::store::custom_agents::superseded_operator_v2_instructions(),
        ),
        (
            "tyde-team-lead",
            server::store::custom_agents::SUPERSEDED_ORCHESTRATOR_V8_INSTRUCTIONS
                .trim()
                .to_owned(),
        ),
        (
            "tyde-team-lead",
            server::store::custom_agents::superseded_orchestrator_v9_instructions(),
        ),
        (
            "tyde-team-lead",
            server::store::custom_agents::SUPERSEDED_ORCHESTRATOR_V10_INSTRUCTIONS
                .trim()
                .to_owned(),
        ),
        (
            "tyde-project-manager",
            server::store::custom_agents::superseded_project_manager_v1_instructions(),
        ),
        (
            "tyde-help",
            server::store::custom_agents::superseded_operator_v1_instructions(),
        ),
    ] {
        let id = CustomAgentId(id.to_owned());
        let mut active = builtins[&id].clone();
        active.hidden = !active.hidden;
        assert_ne!(
            active.instructions.as_deref(),
            Some(instructions.as_str()),
            "{id} must have changed since the superseded version"
        );
        let mut previous = active.clone();
        previous.instructions = Some(instructions);
        if id.0 == protocol::OPERATOR_CUSTOM_AGENT_ID {
            // Published Operator records predate Help's new name and description.
            previous.name = "Tyde Operator".to_owned();
            previous.description = "Top-level coordinator for this host: runs agents, changes settings, and answers questions about Tyde.".to_owned();
        }
        fixture
            .client
            .custom_agent_upsert(CustomAgentUpsertPayload {
                custom_agent: previous,
            })
            .await
            .expect("install superseded builtin failed");
        fixture
            .next_frame_matching("superseded builtin upsert", |env| {
                env.kind == FrameKind::CustomAgentNotify
                    && env
                        .parse_payload::<CustomAgentNotifyPayload>()
                        .is_ok_and(|payload| {
                            matches!(
                                payload,
                                CustomAgentNotifyPayload::Upsert { custom_agent }
                                    if custom_agent.id == id
                            )
                        })
            })
            .await;

        let (_fresh, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
        let upgraded = collect_builtin_team_custom_agents_from_bootstrap(&bootstrap)
            .remove(&id)
            .expect("upgraded builtin should be replayed");
        assert_eq!(
            upgraded, active,
            "an unedited published {id} should upgrade to the active prompt"
        );
        if id == orchestrator_id {
            assert_orchestrator_uses_tyde_agent_control(&upgraded);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn host_customization_upsert_delete_round_trip_and_notify() {
    let mut fixture = Fixture::new().await;
    let mcp_server = sample_mcp_server("docs", "docs-server");
    let skill = sample_skill("lint", "lint");
    let steering = Steering {
        id: SteeringId("host-steering".to_string()),
        scope: SteeringScope::Host,
        title: "Host Rules".to_string(),
        content: "Prefer deterministic tools.".to_string(),
    };
    let custom_agent = sample_custom_agent(
        "reviewer",
        vec![skill.id.clone()],
        vec![mcp_server.id.clone()],
        ToolPolicy::Unrestricted,
    );

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let env = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;
    assert_eq!(env.kind, FrameKind::McpServerNotify);
    assert_eq!(
        env.parse_payload::<McpServerNotifyPayload>()
            .expect("parse McpServerNotifyPayload"),
        McpServerNotifyPayload::Upsert {
            mcp_server: mcp_server.clone()
        }
    );

    write_skill(
        fixture.store_dir(),
        &skill,
        "Use cargo fmt before final output.",
    );
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let env = expect_next_event(&mut fixture.client, "SkillNotify upsert").await;
    assert_eq!(env.kind, FrameKind::SkillNotify);
    assert_eq!(
        env.parse_payload::<SkillNotifyPayload>()
            .expect("parse SkillNotifyPayload"),
        SkillNotifyPayload::Upsert {
            skill: skill.clone()
        }
    );

    let write_id = SettingsWriteId("settings-record-steering".to_owned());
    fixture
        .client
        .settings_record_write(protocol::SettingsRecordWritePayload {
            write_id: write_id.clone(),
            action: protocol::SettingsRecordAction::UpsertSteering(SteeringUpsertPayload {
                steering: steering.clone(),
            }),
        })
        .await
        .expect("send steering settings write");
    let mut saw_inventory = false;
    let mut saw_receipt = false;
    while !saw_inventory || !saw_receipt {
        let env = expect_next_event(&mut fixture.client, "steering edit and receipt").await;
        match env.kind {
            FrameKind::SteeringNotify => {
                assert_eq!(
                    env.parse_payload::<SteeringNotifyPayload>()
                        .expect("parse steering notification"),
                    SteeringNotifyPayload::Upsert {
                        steering: steering.clone()
                    }
                );
                saw_inventory = true;
            }
            FrameKind::SettingsRecordWriteResult => {
                let receipt = env
                    .parse_payload::<protocol::SettingsRecordWriteResultPayload>()
                    .expect("parse settings record receipt");
                assert!(
                    receipt.write_id == write_id,
                    "receipt identifies this write"
                );
                assert!(receipt.outcome.is_ok(), "steering edit was accepted");
                saw_receipt = true;
            }
            kind => panic!("unexpected steering event: {kind}"),
        }
    }

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let env = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;
    assert_eq!(env.kind, FrameKind::CustomAgentNotify);
    assert_eq!(
        env.parse_payload::<CustomAgentNotifyPayload>()
            .expect("parse CustomAgentNotifyPayload"),
        CustomAgentNotifyPayload::Upsert {
            custom_agent: custom_agent.clone()
        }
    );

    let (_replay, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    assert!(bootstrap.mcp_servers.contains(&mcp_server));
    assert!(bootstrap.skills.contains(&skill));
    assert!(bootstrap.steering.contains(&steering));
    assert!(bootstrap.custom_agents.contains(&custom_agent));

    fixture
        .client
        .custom_agent_delete(CustomAgentDeletePayload {
            id: custom_agent.id.clone(),
        })
        .await
        .expect("custom_agent_delete failed");
    let env = expect_next_event(&mut fixture.client, "CustomAgentNotify delete").await;
    assert_eq!(
        env.parse_payload::<CustomAgentNotifyPayload>()
            .expect("parse CustomAgentNotify delete"),
        CustomAgentNotifyPayload::Delete {
            id: custom_agent.id.clone()
        }
    );

    fixture
        .client
        .steering_delete(SteeringDeletePayload {
            id: steering.id.clone(),
        })
        .await
        .expect("steering_delete failed");
    let env = expect_next_event(&mut fixture.client, "SteeringNotify delete").await;
    assert_eq!(
        env.parse_payload::<SteeringNotifyPayload>()
            .expect("parse SteeringNotify delete"),
        SteeringNotifyPayload::Delete {
            id: steering.id.clone()
        }
    );

    fixture
        .client
        .mcp_server_delete(McpServerDeletePayload {
            id: mcp_server.id.clone(),
        })
        .await
        .expect("mcp_server_delete failed");
    let env = expect_next_event(&mut fixture.client, "McpServerNotify delete").await;
    assert_eq!(
        env.parse_payload::<McpServerNotifyPayload>()
            .expect("parse McpServerNotify delete"),
        McpServerNotifyPayload::Delete {
            id: mcp_server.id.clone()
        }
    );

    remove_skill(fixture.store_dir(), &skill.name);
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh delete failed");
    let env = expect_next_event(&mut fixture.client, "SkillNotify delete").await;
    assert_eq!(
        env.parse_payload::<SkillNotifyPayload>()
            .expect("parse SkillNotify delete"),
        SkillNotifyPayload::Delete {
            id: skill.id.clone()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_custom_agent_upsert_with_blank_description_keeps_connection_alive() {
    let mut fixture = Fixture::new().await;
    let custom_agent = CustomAgent {
        hidden: false,
        id: CustomAgentId("invalid-agent".to_string()),
        name: "Invalid Agent".to_string(),
        description: "   ".to_string(),
        instructions: Some("still has instructions".to_string()),
        skill_ids: Vec::new(),
        mcp_server_ids: Vec::new(),
        tool_policy: ToolPolicy::Unrestricted,
    };

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload { custom_agent })
        .await
        .expect("custom_agent_upsert write failed");

    fixture
        .client
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .expect("list_sessions after invalid custom agent upsert failed");

    let error = expect_command_error(&mut fixture.client, "command error").await;
    assert_eq!(error.operation, "custom_agent_upsert");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);
    assert!(!error.fatal);
    assert!(
        error.message.contains("description must not be empty"),
        "unexpected custom agent error: {}",
        error.message
    );

    let list = expect_session_list(&mut fixture.client, "SessionList").await;
    assert!(list.sessions.is_empty());
}

#[tokio::test(start_paused = true)]
async fn deleting_referenced_mcp_server_keeps_connection_alive() {
    let mut fixture = Fixture::new().await;
    let mcp_server = sample_mcp_server("docs", "docs-server");
    let custom_agent = sample_custom_agent(
        "reviewer",
        Vec::new(),
        vec![mcp_server.id.clone()],
        ToolPolicy::Unrestricted,
    );

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;

    fixture
        .client
        .mcp_server_delete(McpServerDeletePayload {
            id: mcp_server.id.clone(),
        })
        .await
        .expect("mcp_server_delete failed");

    fixture
        .client
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .expect("list_sessions after referenced MCP delete failed");

    let error = expect_command_error(&mut fixture.client, "command error").await;
    assert_eq!(error.operation, "mcp_server_delete");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(!error.fatal);
    assert!(
        error.message.contains("referenced by custom agent"),
        "unexpected MCP delete error: {}",
        error.message
    );

    let list = expect_session_list(&mut fixture.client, "SessionList").await;
    assert!(list.sessions.is_empty());
}

#[tokio::test(start_paused = true)]
async fn replay_order_replays_customization_before_agents() {
    let mut fixture = Fixture::new().await;
    ensure_dir("/tmp/custom-project");
    let mcp_server = sample_mcp_server("docs", "docs-server");
    let skill = sample_skill("lint", "lint");
    let steering = Steering {
        id: SteeringId("host-steering".to_string()),
        scope: SteeringScope::Host,
        title: "Host Rules".to_string(),
        content: "Replay host steering".to_string(),
    };
    let custom_agent = sample_custom_agent(
        "reviewer",
        vec![skill.id.clone()],
        vec![mcp_server.id.clone()],
        ToolPolicy::Unrestricted,
    );

    fixture
        .client
        .project_create(ProjectCreatePayload {
            name: "Custom Project".to_string(),
            roots: vec![ProjectRootPath("/tmp/custom-project".to_string())],
        })
        .await
        .expect("project_create failed");
    let project = expect_project_notify(&mut fixture.client, "project create").await;

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;

    write_skill(fixture.store_dir(), &skill, "Replay skill body");
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let _ = expect_next_event(&mut fixture.client, "SkillNotify upsert").await;

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: steering.clone(),
        })
        .await
        .expect("steering_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "SteeringNotify upsert").await;

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("ordered".to_string()),
            custom_agent_id: Some(custom_agent.id.clone()),
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/replay-order".to_string()],
                prompt: "order".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn ordered agent failed");
    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let _ = expect_turn_text(&mut fixture.client, "ordered turn").await;

    let (mut replay, bootstrap) = fixture.connect_with_bootstrap().await;
    assert!(bootstrap.projects.iter().any(|item| item.id == project.id));
    assert!(bootstrap.mcp_servers.contains(&mcp_server));
    assert!(bootstrap.skills.contains(&skill));
    assert!(bootstrap.steering.contains(&steering));
    assert!(bootstrap.custom_agents.contains(&custom_agent));
    assert!(bootstrap.agents.iter().any(|agent| agent.name == "ordered"));

    let env = expect_next_event(&mut replay, "ordered agent bootstrap").await;
    assert_eq!(env.kind, FrameKind::AgentStart);
}

#[tokio::test(start_paused = true)]
async fn spawn_with_custom_agent_resolves_expected_configuration() {
    let mut fixture = Fixture::new().await;
    ensure_dir("/tmp/spawn-project");
    let mcp_server = sample_mcp_server("docs", "docs-server");
    let skill = sample_skill("lint", "lint");
    let host_steering = Steering {
        id: SteeringId("host-zeta".to_string()),
        scope: SteeringScope::Host,
        title: "Zulu".to_string(),
        content: "host steering body".to_string(),
    };
    let mut custom_agent = sample_custom_agent(
        "reviewer",
        vec![skill.id.clone()],
        vec![mcp_server.id.clone()],
        ToolPolicy::Unrestricted,
    );

    custom_agent.hidden = true;

    fixture
        .client
        .project_create(ProjectCreatePayload {
            name: "Spawn Project".to_string(),
            roots: vec![ProjectRootPath("/tmp/spawn-project".to_string())],
        })
        .await
        .expect("project_create failed");
    let project = expect_project_notify(&mut fixture.client, "project create").await;
    let project_steering = Steering {
        id: SteeringId("project-alpha".to_string()),
        scope: SteeringScope::Project(project.id.clone()),
        title: "Alpha".to_string(),
        content: "project steering body".to_string(),
    };

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;

    write_skill(
        fixture.store_dir(),
        &skill,
        "Run cargo test -q before reporting completion.",
    );
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let _ = expect_next_event(&mut fixture.client, "SkillNotify upsert").await;

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: host_steering.clone(),
        })
        .await
        .expect("host steering upsert failed");
    let _ = expect_next_event(&mut fixture.client, "host SteeringNotify").await;

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: project_steering.clone(),
        })
        .await
        .expect("project steering upsert failed");
    let _ = expect_next_event(&mut fixture.client, "project SteeringNotify").await;

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("customized".to_string()),
            custom_agent_id: Some(custom_agent.id.clone()),
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/customized".to_string()],
                prompt: "hello".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let env = expect_next_event(&mut fixture.client, "NewAgent").await;
    let new_agent: NewAgentPayload = env.parse_payload().expect("parse NewAgentPayload");
    assert_eq!(new_agent.custom_agent_id, Some(custom_agent.id.clone()));

    let env = expect_next_event(&mut fixture.client, "AgentStart").await;
    let agent_start: AgentStartPayload = env.parse_payload().expect("parse AgentStartPayload");
    assert_eq!(agent_start.custom_agent_id, Some(custom_agent.id.clone()));

    let text = expect_turn_text(&mut fixture.client, "customized turn").await;
    assert!(text.contains("[startup_mcp_servers: tyde-agent-control(http), tyde-agent-await(http), tyde-config(http), docs-server(stdio)]"));
    assert!(text.contains("[instructions: reviewer instructions]"));
    // Claude discovers skills natively, so the custom agent's selection must
    // reach the backend by name while its body stays on disk until invoked.
    assert!(text.contains("[skills: lint]"));
    assert!(!text.contains("Run cargo test -q before reporting completion."));
    assert!(text.contains(&format!(
        "[steering: project steering body\\n\\n{}\\n\\nhost steering body]",
        fixture.bootstrap.steering[0].content.replace('\n', "\\n")
    )));
}

#[tokio::test(start_paused = true)]
async fn default_agent_resolves_all_current_skills_and_mcp_servers() {
    let mut fixture = Fixture::new().await;
    let mcp_server = sample_mcp_server("docs", "docs-server");
    let lint_skill = sample_skill("lint", "lint");
    let qa_skill = sample_skill("qa", "qa");

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;

    write_skill(
        fixture.store_dir(),
        &lint_skill,
        "Run cargo test -q before reporting completion.",
    );
    write_skill(
        fixture.store_dir(),
        &qa_skill,
        "Check the visible UI state before reporting completion.",
    );
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let _ = expect_next_event(&mut fixture.client, "lint SkillNotify upsert").await;
    let _ = expect_next_event(&mut fixture.client, "qa SkillNotify upsert").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("default-customized".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/default-customized".to_string()],
                prompt: "hello".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let env = expect_next_event(&mut fixture.client, "NewAgent").await;
    let new_agent: NewAgentPayload = env.parse_payload().expect("parse NewAgentPayload");
    assert_eq!(new_agent.custom_agent_id, None);

    let env = expect_next_event(&mut fixture.client, "AgentStart").await;
    let agent_start: AgentStartPayload = env.parse_payload().expect("parse AgentStartPayload");
    assert_eq!(agent_start.custom_agent_id, None);

    let text = expect_turn_text(&mut fixture.client, "default turn").await;
    assert!(text.contains("[startup_mcp_servers: tyde-agent-control(http), tyde-agent-await(http), tyde-config(http), docs-server(stdio)]"));
    // The Default agent still resolves every installed skill; Claude receives
    // them as names it can discover on demand, not as inlined bodies.
    assert!(text.contains("[skills: lint, qa]"));
    assert!(!text.contains("Run cargo test -q before reporting completion."));
    assert!(!text.contains("Check the visible UI state before reporting completion."));
}

#[tokio::test(start_paused = true)]
async fn generated_name_isolates_configured_http_mcp_from_setup() {
    let mut fixture = Fixture::new().await;
    let mcp_server = sample_http_mcp_server(
        "method-not-allowed",
        "method-not-allowed",
        "https://example.com/mcp",
    );

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: mcp_server.clone(),
        })
        .await
        .expect("mcp_server_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "McpServerNotify upsert").await;

    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: None,
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/generated-name-mcp-isolation".to_string()],
                prompt: "inspect endpoint isolation".to_string(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let env = expect_next_event(&mut fixture.client, "NewAgent").await;
    let new_agent: NewAgentPayload = env.parse_payload().expect("parse NewAgentPayload");
    assert_eq!(new_agent.name, "Inspect Endpoint Isolation");

    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "default turn").await;
    assert!(text.contains("method-not-allowed(http)"));
}

#[tokio::test(start_paused = true)]
async fn tool_policy_rejection_for_non_claude_backends() {
    let mut fixture = Fixture::new().await;
    let cases = vec![
        (
            "codex-allow",
            BackendKind::Codex,
            ToolPolicy::AllowList {
                tools: vec!["Read".to_string()],
            },
        ),
        (
            "kiro-deny",
            BackendKind::Kiro,
            ToolPolicy::DenyList {
                tools: vec!["Edit".to_string()],
            },
        ),
        (
            "antigravity-allow",
            BackendKind::Antigravity,
            ToolPolicy::AllowList {
                tools: vec!["Read".to_string()],
            },
        ),
        (
            "hermes-allow",
            BackendKind::Hermes,
            ToolPolicy::AllowList {
                tools: vec!["Read".to_string()],
            },
        ),
    ];

    for (id, backend_kind, tool_policy) in cases {
        let custom_agent = sample_custom_agent(id, Vec::new(), Vec::new(), tool_policy);
        fixture
            .client
            .custom_agent_upsert(CustomAgentUpsertPayload {
                custom_agent: custom_agent.clone(),
            })
            .await
            .expect("custom_agent_upsert failed");
        let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;

        fixture
            .client
            .spawn_agent(SpawnAgentPayload {
                launch_context: protocol::AgentLaunchContext::Standard,
                name: Some(id.to_string()),
                custom_agent_id: Some(custom_agent.id.clone()),
                parent_agent_id: None,
                project_id: None,
                params: SpawnAgentParams::New {
                    workspace_roots: vec!["/tmp/tool-policy".to_string()],
                    prompt: format!("spawn {id}"),
                    images: None,
                    backend_kind,
                    launch_profile_id: None,
                    cost_hint: None,
                    access_mode: Default::default(),
                    session_settings: None,
                },
            })
            .await
            .expect("spawn_agent should enqueue startup failure");

        let env = expect_next_event(&mut fixture.client, "NewAgent for tool policy failure").await;
        let new_agent: NewAgentPayload = env.parse_payload().expect("parse NewAgentPayload");
        let _ = expect_next_event(&mut fixture.client, "AgentStart for tool policy failure").await;
        let payload = expect_agent_error_containing(
            &mut fixture.client,
            &new_agent.instance_stream,
            "does not support tool policy",
            "AgentError for tool policy failure",
        )
        .await;
        assert!(payload.fatal);
        assert!(
            payload.message.contains("does not support tool policy"),
            "unexpected tool policy error: {}",
            payload.message
        );
    }
}

#[tokio::test(start_paused = true)]
async fn resume_re_resolves_deleted_custom_agent_with_warning() {
    let mut fixture = Fixture::new().await;
    let custom_agent = sample_custom_agent(
        "resume-agent",
        Vec::new(),
        Vec::new(),
        ToolPolicy::Unrestricted,
    );

    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify upsert").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("resumable".to_string()),
            custom_agent_id: Some(custom_agent.id.clone()),
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/resume-custom".to_string()],
                prompt: "first".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let first_turn = expect_turn_text(&mut fixture.client, "initial turn").await;
    assert!(first_turn.contains("[instructions: resume-agent instructions]"));

    fixture
        .client
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .expect("list_sessions failed");
    let session_list: protocol::SessionListPayload = fixture
        .next_frame_matching("SessionList", |env| env.kind == FrameKind::SessionList)
        .await
        .parse_payload()
        .expect("parse SessionListPayload");
    let session = session_list
        .sessions
        .first()
        .cloned()
        .expect("expected stored session");

    fixture
        .client
        .custom_agent_delete(CustomAgentDeletePayload {
            id: custom_agent.id.clone(),
        })
        .await
        .expect("custom_agent_delete failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify delete").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("resumed".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::Resume {
                session_id: session.id.clone(),
                prompt: Some("after resume".to_string()),
            },
        })
        .await
        .expect("resume spawn failed");

    let env = expect_next_event(&mut fixture.client, "resumed NewAgent").await;
    let new_agent: NewAgentPayload = env.parse_payload().expect("parse resumed NewAgentPayload");
    assert_eq!(new_agent.custom_agent_id, None);

    let env = expect_next_event(&mut fixture.client, "resumed AgentStart").await;
    let agent_start: AgentStartPayload = env
        .parse_payload()
        .expect("parse resumed AgentStartPayload");
    assert_eq!(agent_start.custom_agent_id, None);

    let warning = expect_agent_error_containing(
        &mut fixture.client,
        &new_agent.instance_stream,
        "was deleted; resuming without custom agent configuration",
        "resume warning",
    )
    .await;
    assert!(!warning.fatal);
    assert!(
        warning
            .message
            .contains("was deleted; resuming without custom agent configuration"),
        "unexpected warning: {}",
        warning.message
    );

    let resumed_turn = expect_turn_text(&mut fixture.client, "resumed turn").await;
    assert!(!resumed_turn.contains("[instructions:"));
    assert!(resumed_turn.contains("mock backend response to: after resume"));
}

#[tokio::test(start_paused = true)]
async fn reserved_mcp_name_returns_upsert_error() {
    let mut fixture = Fixture::new().await;
    let reserved_server = sample_mcp_server("debug-alias", "tyde-debug");

    fixture
        .client
        .mcp_server_upsert(McpServerUpsertPayload {
            mcp_server: reserved_server.clone(),
        })
        .await
        .expect("mcp_server_upsert command failed");
    let error = expect_command_error(&mut fixture.client, "reserved MCP server error").await;
    assert_eq!(error.operation, "mcp_server_upsert");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);
    assert!(
        error
            .message
            .contains("MCP server debug-alias name 'tyde-debug' is reserved")
    );
}

#[tokio::test(start_paused = true)]
async fn steering_ordering_combines_host_and_project_by_title() {
    let mut fixture = Fixture::new().await;
    assert_eq!(fixture.bootstrap.steering.len(), 1);
    let default = fixture.bootstrap.steering[0].clone();
    assert_eq!(default.id.0, "tyde-atomic-rule-guidance");
    assert_eq!(default.scope, SteeringScope::Host);
    assert!(default.content.contains("writing guideline, not a limit"));
    ensure_dir("/tmp/ordering-project");
    let host_steering = Steering {
        id: SteeringId("host-zulu".to_string()),
        scope: SteeringScope::Host,
        title: "Zulu".to_string(),
        content: "host zulu".to_string(),
    };

    fixture
        .client
        .project_create(ProjectCreatePayload {
            name: "Ordering Project".to_string(),
            roots: vec![ProjectRootPath("/tmp/ordering-project".to_string())],
        })
        .await
        .expect("project_create failed");
    let project = expect_project_notify(&mut fixture.client, "project create").await;
    let project_steering = Steering {
        id: SteeringId("project-alpha".to_string()),
        scope: SteeringScope::Project(project.id.clone()),
        title: "Alpha".to_string(),
        content: "project alpha".to_string(),
    };

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: host_steering,
        })
        .await
        .expect("host steering upsert failed");
    let _ = expect_next_event(&mut fixture.client, "host SteeringNotify").await;

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: project_steering,
        })
        .await
        .expect("project steering upsert failed");
    let _ = expect_next_event(&mut fixture.client, "project SteeringNotify").await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("ordered-steering".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/ordered-steering".to_string()],
                prompt: "steer".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "steering turn").await;
    assert!(text.contains(&format!(
        "[steering: project alpha\\n\\n{}\\n\\nhost zulu]",
        fixture.bootstrap.steering[0].content.replace('\n', "\\n")
    )));
    assert_eq!(text.matches(&default.content).count(), 1);

    let mut edited = default.clone();
    edited.content = "Keep related feedback together, with its exceptions.".into();
    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: edited.clone(),
        })
        .await
        .expect("edit shipped default");
    let _ = expect_next_event(&mut fixture.client, "default edit").await;
    let bootstrap = fixture.restart_host().await;
    assert!(bootstrap.steering.contains(&edited));
    assert_eq!(bootstrap.steering.len(), 3);

    // Help uses the same host steering as ordinary agents, not a fixed copy.
    for deleted in [false, true] {
        if deleted {
            fixture
                .client
                .steering_delete(SteeringDeletePayload {
                    id: default.id.clone(),
                })
                .await
                .expect("remove shipped default");
            let _ = expect_next_event(&mut fixture.client, "default delete").await;
            let bootstrap = fixture.restart_host().await;
            assert!(!bootstrap.steering.iter().any(|rule| rule.id == default.id));
            assert_eq!(bootstrap.steering.len(), 2);
        }
        let (help, _) = fixture
            .spawn_with(SpawnAgentPayload {
                launch_context: protocol::AgentLaunchContext::Standard,
                name: Some(format!("editable-default-help-{deleted}")),
                custom_agent_id: Some(CustomAgentId("tyde-help".into())),
                parent_agent_id: None,
                project_id: Some(project.id.clone()),
                params: SpawnAgentParams::New {
                    workspace_roots: vec!["/tmp/ordered-steering".into()],
                    prompt: "Explain steering".into(),
                    images: None,
                    backend_kind: BackendKind::Claude,
                    launch_profile_id: None,
                    cost_hint: None,
                    access_mode: Default::default(),
                    session_settings: None,
                },
            })
            .await;
        let turn = fixture.finish_turn(&help).await;
        let output = turn
            .chat_events()
            .into_iter()
            .filter_map(|event| match event {
                protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(output.contains(&edited.content), !deleted);
        assert!(!output.contains(&default.content));
        assert!(output.contains("project alpha"));
        assert!(output.contains("host zulu"));
    }

    // An existing installation has records but no default-initialization marker.
    let path = fixture.store_dir().join("steering.json");
    let mut legacy: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("read persisted steering"))
            .expect("parse persisted steering");
    legacy
        .as_object_mut()
        .expect("store object")
        .remove("initialized_defaults");
    fs::write(
        &path,
        serde_json::to_vec(&legacy).expect("encode legacy store"),
    )
    .expect("install legacy store");
    let upgraded = fixture.restart_host().await;
    assert!(upgraded.steering.contains(&default));
    assert_eq!(upgraded.steering.len(), 3);
    let reloaded = fixture.restart_host().await;
    assert_eq!(reloaded.steering, upgraded.steering);
}

/// Agents reach for another backend's CLI unless told otherwise, and a
/// shell-spawned agent never appears in Tyde. Every session that is handed the
/// agent-control MCP is handed the rule that goes with it, and a session
/// without those tools is not.
#[tokio::test(start_paused = true)]
async fn agent_control_spawn_steering_follows_the_agent_control_mcp() {
    let mut fixture = Fixture::new().await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("with-agent-control".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/agent-control-steering".to_string()],
                prompt: "spawn something".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");
    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "agent control steering turn").await;
    for instruction in [
        "Use Tyde MCP for cross-backend delegation, never shell CLIs unless explicitly requested.",
        "For your own backend, native subagents or Tyde are both fine",
        "native agent-count limits don't apply to Tyde",
        "`tyde_send_agent_message` steers into the child's running turn by default",
        "it interrupts when its backend can't steer",
        "`interrupt: true` always cancels that turn and sends next.",
        "`tyde_await_agents` with all pending child IDs: like select, it returns when any is ready",
        "Read ready children with `tyde_read_agent`",
        "then await remaining work. Don't poll or expect injected results.",
        "Close your agents when you no longer need them.",
    ] {
        assert!(
            text.contains(instruction),
            "missing agent-control instruction"
        );
    }
    assert!(
        text.contains("[startup_mcp_servers: tyde-agent-control(http)"),
        "agent control MCP is the precondition for this steering: {text}"
    );
    assert!(
        text.contains(&format!(
            "[builtin_steering: {}]",
            // The mock's startup summary renders newlines as literal \n.
            format!("{}\n\n{}", server::backend::AGENT_CONTROL_SPAWN_STEERING, "Tyde permissions are assigned by the human, independent of who created an agent or its parent. Before controlling Tyde, read current permissions using the attached server's self-query (tyde_get_permissions on agent-control; tyde_config_get_permissions on config) and obey its current role guidance. Ordinary agents work on their own task and children, not sideways build/commit coordination. Role changes are metadata, not steering entries or permission to interrupt anyone. Use tyde_request_permissions to ask the human for a different Tyde permission mode when needed. This guidance does not grant operating-system privileges or waive confirmations.").replace('\n', "\\n")
        )),
        "spawn config lost the agent-control steering: {text}"
    );

    let write_id = SettingsWriteId("disable-agent-control".to_string());
    fixture
        .client
        .settings_write(SettingsWritePayload {
            write_id: write_id.clone(),
            ops: vec![SettingOp::Replace {
                path: "/tyde_agent_control_mcp_enabled".to_string(),
                value: serde_json::Value::Bool(false),
                expected: SettingExpectation::Value {
                    value: serde_json::Value::Bool(true),
                },
            }],
        })
        .await
        .expect("settings_write failed");
    let _ = fixture::expect_settings_write_applied(
        &mut fixture.client,
        &write_id,
        "disable agent control MCP",
    )
    .await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("without-agent-control".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/agent-control-steering".to_string()],
                prompt: "spawn something".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("second spawn_agent failed");
    let _ = expect_next_event(&mut fixture.client, "second NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "second AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "disabled agent control turn").await;
    assert!(
        !text.contains("tyde-agent-control"),
        "agent control MCP survived the setting: {text}"
    );
    assert!(
        !text.contains("[builtin_steering:"),
        "steering about tools the session does not have: {text}"
    );
}

fn write_project_skill(workspace_dir: &Path, rel_dir: &str, skill_name: &str, body: &str) {
    let skill_dir = workspace_dir.join(rel_dir).join(skill_name);
    fs::create_dir_all(&skill_dir).unwrap_or_else(|err| {
        panic!(
            "create project skill dir {} failed: {err}",
            skill_dir.display()
        )
    });
    fs::write(skill_dir.join("SKILL.md"), body)
        .unwrap_or_else(|err| panic!("write project skill body failed: {err}"));
}

#[tokio::test(start_paused = true)]
async fn spawn_resolves_project_skills_from_workspace_root() {
    let mut fixture = Fixture::new().await;
    let workspace = tempfile::tempdir().expect("tempdir");
    let workspace_path = workspace.path();

    write_project_skill(
        workspace_path,
        ".agents/skills",
        "agent-tool",
        "Agent tool instructions",
    );
    write_project_skill(
        workspace_path,
        ".skills",
        "shared-helper",
        "Shared helper instructions",
    );

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("project-skills-agent".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec![workspace_path.to_string_lossy().to_string()],
                prompt: "run".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "turn text").await;
    assert!(text.contains("[skills: agent-tool, shared-helper]"));
}

#[tokio::test(start_paused = true)]
async fn project_skills_override_host_skills_on_name_collision() {
    let mut fixture = Fixture::new().await;
    let workspace = tempfile::tempdir().expect("tempdir");
    let workspace_path = workspace.path();

    let host_override = sample_skill("tool", "tool");
    let host_unique = sample_skill("host-only", "host-only");
    write_skill(fixture.store_dir(), &host_override, "Host tool body");
    write_skill(fixture.store_dir(), &host_unique, "Host unique body");

    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let _ = expect_next_event(&mut fixture.client, "SkillNotify 1").await;
    let _ = expect_next_event(&mut fixture.client, "SkillNotify 2").await;

    write_project_skill(
        workspace_path,
        ".agents/skills",
        "tool",
        "Project tool body override",
    );

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("override-agent".to_string()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec![workspace_path.to_string_lossy().to_string()],
                prompt: "run".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "turn text").await;
    assert!(text.contains("[skills: host-only, tool]"));
}

#[tokio::test(start_paused = true)]
async fn explicit_custom_agent_resolves_project_skills_alongside_selection() {
    let mut fixture = Fixture::new().await;
    let workspace = tempfile::tempdir().expect("tempdir");
    let workspace_path = workspace.path();

    let host_skill = sample_skill("host-skill", "host-skill");
    write_skill(fixture.store_dir(), &host_skill, "Host skill body");
    fixture
        .client
        .skill_refresh(SkillRefreshPayload::default())
        .await
        .expect("skill_refresh failed");
    let _ = expect_next_event(&mut fixture.client, "SkillNotify").await;

    let custom_agent = sample_custom_agent(
        "specialist",
        vec![host_skill.id.clone()],
        vec![],
        ToolPolicy::Unrestricted,
    );
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    let _ = expect_next_event(&mut fixture.client, "CustomAgentNotify").await;

    write_project_skill(
        workspace_path,
        ".agents/skills",
        "project-skill",
        "Project skill body",
    );

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("specialist-agent".to_string()),
            custom_agent_id: Some(custom_agent.id.clone()),
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec![workspace_path.to_string_lossy().to_string()],
                prompt: "run".to_string(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn_agent failed");

    let _ = expect_next_event(&mut fixture.client, "NewAgent").await;
    let _ = expect_next_event(&mut fixture.client, "AgentStart").await;
    let text = expect_turn_text(&mut fixture.client, "turn text").await;
    assert!(text.contains("[skills: host-skill, project-skill]"));
}
