mod fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fixture::{Fixture, next_frame_matching_on};
use protocol::{
    AgentId, AgentStartPayload, BackendAccessMode, BackendKind, CommandErrorCode,
    CommandErrorPayload, CustomAgent, CustomAgentId, CustomAgentUpsertPayload, Envelope, FrameKind,
    GitBranchName, NewAgentPayload, NewTerminalPayload, Project, ProjectAddRootPayload,
    ProjectCreatePayload, ProjectDeletePayload, ProjectDeleteRootPayload, ProjectId,
    ProjectNotifyPayload, ProjectRootPath, ProjectSource, SpawnAgentParams, SpawnAgentPayload,
    Steering, SteeringId, SteeringScope, SteeringUpsertPayload, TeamCreatePayload,
    TeamMemberCreateSpec, TerminalCreatePayload, TerminalLaunchTarget, WorkbenchCreatePayload,
    WorkbenchRemovePayload,
};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, RawContent};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use server::backend::mock::{MockGateHandle, MockScript, MockTurn};

async fn expect_next_event(client: &mut client::Connection, context: &str) -> Envelope {
    next_frame_matching_on(client, context, |env| {
        !fixture::is_routine_control_plane_frame(env)
            && !matches!(
                env.kind,
                FrameKind::HostSettings
                    | FrameKind::BackendCapacity
                    | FrameKind::SessionList
                    | FrameKind::TaskTokenUsage
                    | FrameKind::WorkflowNotify
                    | FrameKind::AgentsViewPreferencesNotify
                    | FrameKind::AgentActivityStats
                    | FrameKind::AgentActivityChanged
                    | FrameKind::CustomAgentNotify
                    | FrameKind::SteeringNotify
                    | FrameKind::SkillNotify
                    | FrameKind::McpServerNotify
                    | FrameKind::ProjectBootstrap
                    | FrameKind::ProjectEvent
                    | FrameKind::ProjectFileList
                    | FrameKind::ProjectGitStatus
                    | FrameKind::CodeIntelOverview
                    | FrameKind::ChatEvent
                    | FrameKind::ContextCompactionCapability
                    | FrameKind::AgentBootstrap
                    | FrameKind::AgentStart
                    | FrameKind::NewAgent
                    | FrameKind::TerminalBootstrap
                    | FrameKind::TerminalStart
                    | FrameKind::NewTerminal
                    | FrameKind::TerminalOutput
                    | FrameKind::TerminalExit
                    | FrameKind::TerminalError
                    | FrameKind::AgentError
                    | FrameKind::AgentClosed
            )
    })
    .await
}

async fn expect_kind(client: &mut client::Connection, kind: FrameKind, context: &str) -> Envelope {
    fixture::next_logical_frame_matching_on(client, context, |env| env.kind == kind).await
}

async fn expect_project_notify(
    client: &mut client::Connection,
    context: &str,
) -> ProjectNotifyPayload {
    let env = expect_next_event(client, context).await;
    match env.kind {
        FrameKind::ProjectNotify => env.parse_payload().unwrap_or_else(|error| {
            panic!(
                "failed to parse ProjectNotifyPayload: context={context}, stream={}, kind={:?}, error={error}",
                env.stream, env.kind
            )
        }),
        FrameKind::CommandError => {
            let error: CommandErrorPayload = env.parse_payload().unwrap_or_else(|parse_error| {
                panic!(
                    "failed to parse CommandErrorPayload while waiting for ProjectNotify: context={context}, stream={}, kind={:?}, error={parse_error}",
                    env.stream, env.kind
                )
            });
            panic!(
                "expected ProjectNotify, got CommandError: context={context}, envelope_stream={}, stream={}, request_kind={:?}, operation={}, code={:?}, message={:?}, fatal={}",
                env.stream,
                error.stream,
                error.request_kind,
                error.operation,
                error.code,
                error.message,
                error.fatal
            );
        }
        kind => panic!(
            "expected ProjectNotify: context={context}, stream={}, kind={kind:?}",
            env.stream
        ),
    }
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

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("failed to run git {:?}: {}", args, err));
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_stdout(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout)
        .expect("git output UTF-8")
        .trim()
        .to_owned()
}

async fn call_agent_control(
    fixture: &Fixture,
    caller: &AgentId,
    name: &str,
    arguments: Value,
) -> (bool, String) {
    call_agent_control_optional(fixture, Some(caller), name, arguments).await
}

async fn call_agent_control_optional(
    fixture: &Fixture,
    caller: Option<&AgentId>,
    name: &str,
    arguments: Value,
) -> (bool, String) {
    let url = match name {
        "tyde_review" => {
            fixture
                .agent_control_caller(caller.expect("review caller"))
                .await
                .await_url
        }
        "tyde_preview_review" => {
            fixture
                .agent_control_caller(caller.expect("review caller"))
                .await
                .url
        }
        _ => fixture.agent_control_http_url().await,
    };
    let bearer = match caller {
        Some(caller) => {
            let caller_auth = fixture.agent_control_caller(caller).await;
            Some(
                caller_auth
                    .authorization
                    .strip_prefix("Bearer ")
                    .expect("bearer credential")
                    .to_owned(),
            )
        }
        None => None,
    };
    call_agent_control_request(url, bearer, name.to_owned(), arguments).await
}

async fn call_agent_control_request(
    url: String,
    bearer: Option<String>,
    name: String,
    arguments: Value,
) -> (bool, String) {
    let config = StreamableHttpClientTransportConfig::with_uri(url);
    let config = match bearer.as_deref() {
        Some(bearer) => config.auth_header(bearer),
        None => config,
    };
    let transport = StreamableHttpClientTransport::from_config(config);
    eprintln!("WORKBENCH MCP tool={name} phase=connecting");
    let service = ().serve(transport).await.expect("connect agent-control MCP");
    eprintln!("WORKBENCH MCP tool={name} phase=awaiting-tool-result");
    let result = service
        .call_tool(CallToolRequestParams {
            meta: None,
            name: name.clone().into(),
            arguments: Some(arguments.as_object().expect("object arguments").clone()),
            task: None,
        })
        .await
        .expect("call agent-control tool");
    eprintln!("WORKBENCH MCP tool={name} phase=tool-result-received");
    let RawContent::Text(text) = &result.content.first().expect("tool content").raw else {
        panic!("expected text tool result")
    };
    let response = (result.is_error.unwrap_or(false), text.text.clone());
    service.cancel().await.expect("cancel MCP client");
    eprintln!("WORKBENCH MCP tool={name} phase=client-cancelled");
    response
}

async fn assert_no_new_agent(client: &mut client::Connection, context: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return;
        };
        match tokio::time::timeout(remaining, client.next_event()).await {
            Ok(Ok(Some(env))) if env.kind == FrameKind::NewAgent => {
                panic!("unexpected NewAgent while {context}")
            }
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => panic!("connection closed while {context}"),
            Ok(Err(error)) => panic!("event error while {context}: {error:?}"),
            Err(_) => return,
        }
    }
}

async fn assert_no_project_upsert(client: &mut client::Connection, context: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return;
        };
        match tokio::time::timeout(remaining, client.next_event()).await {
            Ok(Ok(Some(env))) if env.kind == FrameKind::ProjectNotify => {
                let notify: ProjectNotifyPayload = env.parse_payload().expect("ProjectNotify");
                if matches!(notify, ProjectNotifyPayload::Upsert { .. }) {
                    panic!("unexpected project upsert while {context}");
                }
            }
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => panic!("connection closed while {context}"),
            Ok(Err(error)) => panic!("event error while {context}: {error:?}"),
            Err(_) => return,
        }
    }
}

fn init_git_repo(name: &str) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("create temp repo");
    git(repo.path(), &["init"]);
    git(repo.path(), &["config", "user.email", "tests@example.com"]);
    git(repo.path(), &["config", "user.name", "Tests"]);
    fs::write(repo.path().join("README.md"), format!("# {name}\n")).expect("write readme");
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-m", name]);
    repo
}

async fn create_project(client: &mut client::Connection, roots: Vec<&Path>) -> Project {
    client
        .project_create(ProjectCreatePayload {
            name: "Parent".to_owned(),
            roots: roots
                .into_iter()
                .map(|root| ProjectRootPath(root.to_string_lossy().to_string()))
                .collect(),
        })
        .await
        .expect("project_create failed");
    match expect_project_notify(client, "project create").await {
        ProjectNotifyPayload::Upsert { project } => project,
        other => panic!("expected project upsert, got {other:?}"),
    }
}

async fn create_workbench(
    client: &mut client::Connection,
    parent: &Project,
    branch: &str,
) -> Project {
    client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName(branch.to_owned()),
            name: branch.to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    match expect_project_notify(client, "workbench create").await {
        ProjectNotifyPayload::Upsert { project } => project,
        other => panic!("expected workbench upsert, got {other:?}"),
    }
}

fn project_roots(project: &Project) -> Vec<String> {
    project
        .root_paths()
        .into_iter()
        .map(|root| root.0)
        .collect()
}

fn expected_worktree_path(parent_root: &Path, encoded_branch: &str) -> PathBuf {
    let basename = parent_root
        .file_name()
        .and_then(|name| name.to_str())
        .expect("temp repo basename should be UTF-8");
    parent_root.with_file_name(format!("{}--{}", basename, encoded_branch))
}

async fn spawn_project_caller(
    client: &mut client::Connection,
    project: &Project,
    name: &str,
    access_mode: BackendAccessMode,
) -> NewAgentPayload {
    client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some(name.to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(project),
                prompt: "workbench caller".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode,
                session_settings: None,
            },
        })
        .await
        .expect("spawn project caller");
    let mut caller = None;
    next_frame_matching_on(client, name, |env| {
        if env.kind != FrameKind::NewAgent {
            return false;
        }
        let payload: NewAgentPayload = env.parse_payload().expect("NewAgent");
        if payload.name == name {
            caller = Some(payload);
            true
        } else {
            false
        }
    })
    .await;
    caller.expect("project caller NewAgent")
}

#[tokio::test]
async fn workbench_create_and_remove_round_trip_real_git_repo() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("round-trip");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;

    let workbench = create_workbench(&mut fixture.client, &parent, "feature/login").await;
    let expected_path = expected_worktree_path(repo.path(), "feature-login");

    match &workbench.source {
        ProjectSource::GitWorkbench {
            parent_project_id,
            branch,
            roots,
            ..
        } => {
            assert_eq!(parent_project_id, &parent.id);
            assert_eq!(branch.0, "feature/login");
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].parent_root.0, repo.path().to_string_lossy());
            assert_eq!(roots[0].worktree_root.0, expected_path.to_string_lossy());
        }
        other => panic!("expected GitWorkbench source, got {other:?}"),
    }
    assert!(expected_path.is_dir());
    let branch = Command::new("git")
        .arg("-C")
        .arg(&expected_path)
        .args(["branch", "--show-current"])
        .output()
        .expect("run git branch");
    assert!(branch.status.success());
    assert_eq!(
        String::from_utf8_lossy(&branch.stdout).trim(),
        "feature/login"
    );

    let first = fixture.spawn("same connection chat", "initial").await;
    fixture.finish_turn(&first).await;
    let second = fixture.spawn("second connection chat", "initial").await;
    fixture.finish_turn(&second).await;
    let (mut observer, bootstrap) = fixture.connect_with_bootstrap().await;
    let second_stream = bootstrap
        .agents
        .iter()
        .find(|agent| agent.agent_id == second.new_agent.agent_id)
        .unwrap()
        .instance_stream
        .clone();
    let hook = fixture.install_workbench_remove_test_hook();
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    hook.wait_until_reached().await;
    eprintln!("PROJECT MUTATION EVIDENCE: removal held before Git/cleanup; release is closed");
    fixture
        .mock(&second)
        .await
        .enqueue(MockTurn::text("second client completed while held"))
        .await;
    observer
        .send_message(&second_stream, "independent chat".into())
        .await
        .unwrap();
    fixture::next_logical_frame_matching_on(&mut observer, "second-client chat while removal held", |env| {
        env.stream == second_stream && env.kind == FrameKind::ChatEvent && matches!(env.parse_payload::<protocol::ChatEvent>().unwrap(), protocol::ChatEvent::StreamEnd(end) if end.message.content == "second client completed while held")
    }).await;
    eprintln!(
        "PROJECT MUTATION EVIDENCE: second client chat completed; same-connection heartbeat is next while release remains closed"
    );
    fixture
        .client
        .heartbeat(protocol::HeartbeatPayload {
            client_sent_at_ms: 7,
        })
        .await
        .unwrap();
    let heartbeat = expect_kind(
        &mut fixture.client,
        FrameKind::HeartbeatAck,
        "same-connection heartbeat while removal held",
    )
    .await;
    assert_eq!(
        heartbeat
            .parse_payload::<protocol::HeartbeatPayload>()
            .unwrap()
            .client_sent_at_ms,
        7
    );
    fixture
        .client
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .unwrap();
    expect_kind(
        &mut fixture.client,
        FrameKind::SessionList,
        "same-connection command while removal held",
    )
    .await;
    fixture
        .client
        .project_read_file(
            &parent.id,
            protocol::ProjectReadFilePayload {
                path: protocol::ProjectPath {
                    root: parent.root_paths()[0].clone(),
                    relative_path: "README.md".into(),
                },
            },
        )
        .await
        .unwrap();
    let read = expect_kind(
        &mut fixture.client,
        FrameKind::ProjectFileContents,
        "same-connection read while removal held",
    )
    .await
    .parse_payload::<protocol::ProjectFileContentsPayload>()
    .unwrap();
    assert_eq!(read.contents.as_deref(), Some("# round-trip\n"));
    fixture
        .mock(&first)
        .await
        .enqueue(MockTurn::text("same client completed while held"))
        .await;
    fixture
        .client
        .send_message(&first.stream, "same-connection chat".into())
        .await
        .unwrap();
    fixture::next_logical_frame_matching_on(&mut fixture.client, "same-connection chat while removal held", |env| {
        env.stream == first.stream && env.kind == FrameKind::ChatEvent && matches!(env.parse_payload::<protocol::ChatEvent>().unwrap(), protocol::ChatEvent::StreamEnd(end) if end.message.content == "same client completed while held")
    }).await;
    assert!(
        expected_path.is_dir(),
        "held operation must still be unfinished"
    );
    eprintln!(
        "PROJECT MUTATION EVIDENCE: both chats, same-connection heartbeat/command/read completed before release"
    );
    observer
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature-login".into()),
            name: "Conflicting worktree path".into(),
        })
        .await
        .unwrap();
    let conflict = expect_command_error(&mut observer, "held worktree root conflict").await;
    assert_eq!(conflict.code, CommandErrorCode::Conflict);
    assert!(
        conflict
            .message
            .contains(&format!("Workbench {:?} is being removed", workbench.name))
    );
    assert!(
        matches!(conflict.context, Some(protocol::CommandErrorContext::WorkbenchCreate { parent_project_id, branch }) if parent_project_id == parent.id && branch.0 == "feature-login")
    );

    let (mut reconnect, _) = fixture.connect_with_bootstrap().await;
    let replay = next_frame_matching_on(&mut reconnect, "current operation replay", |env| {
        env.kind == FrameKind::ProjectOperation && matches!(env.parse_payload::<protocol::ProjectOperationPayload>().unwrap().mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == workbench.id)
    }).await.parse_payload::<protocol::ProjectOperationPayload>().unwrap();
    assert_eq!(replay.host_id.0, protocol::LOCAL_HOST_ID);
    assert!(matches!(
        replay.state,
        protocol::ProjectOperationState::Admitted | protocol::ProjectOperationState::Running { .. }
    ));
    let (mut reconnect_again, _) = fixture.connect_with_bootstrap().await;
    let second_replay = next_frame_matching_on(
        &mut reconnect_again,
        "same current operation on reconnect",
        |env| {
            env.kind == FrameKind::ProjectOperation
                && env
                    .parse_payload::<protocol::ProjectOperationPayload>()
                    .unwrap()
                    .stream
                    == replay.stream
        },
    )
    .await
    .parse_payload::<protocol::ProjectOperationPayload>()
    .unwrap();
    assert!(matches!(
        second_replay.state,
        protocol::ProjectOperationState::Admitted | protocol::ProjectOperationState::Running { .. }
    ));
    drop(reconnect_again);
    fixture.client = reconnect;
    eprintln!(
        "PROJECT MUTATION EVIDENCE: conflicting admission rejected; reconnect replays current operation; submitting connection disconnected before release"
    );
    hook.resume();
    match expect_project_notify(&mut fixture.client, "workbench remove").await {
        ProjectNotifyPayload::Delete { project } => assert_eq!(project, workbench),
        other => panic!("expected workbench delete, got {other:?}"),
    }
    assert!(!expected_path.exists());
    let terminal =
        next_frame_matching_on(&mut fixture.client, "committed resource operation", |env| {
            env.kind == FrameKind::ProjectOperation
                && matches!(env.parse_payload::<protocol::ProjectOperationPayload>().unwrap(), protocol::ProjectOperationPayload { stream, state: protocol::ProjectOperationState::Committed { .. } | protocol::ProjectOperationState::Failed { .. }, .. } if stream == replay.stream)
        })
        .await
        .parse_payload::<protocol::ProjectOperationPayload>()
        .unwrap();
    assert!(
        matches!(terminal.state, protocol::ProjectOperationState::Committed { warnings } if warnings.is_empty())
    );
    let (mut settled, _) = fixture.connect_with_bootstrap().await;
    settled
        .heartbeat(protocol::HeartbeatPayload {
            client_sent_at_ms: 9,
        })
        .await
        .unwrap();
    loop {
        let env = settled
            .next_event()
            .await
            .unwrap()
            .expect("settled bootstrap connection");
        if env.kind == FrameKind::ProjectOperation {
            let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
            assert_ne!(
                operation.stream, replay.stream,
                "bootstrap must not replay terminal history"
            );
        }
        if env.kind == FrameKind::HeartbeatAck {
            break;
        }
    }
    eprintln!(
        "PROJECT MUTATION EVIDENCE: release completed real Git removal and typed commit; settled bootstrap contains no terminal history"
    );
}

#[tokio::test]
async fn workbench_create_rejects_path_collision_and_existing_branch() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("create-failures");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;

    let collision_path = expected_worktree_path(repo.path(), "feature-collision");
    fs::create_dir(&collision_path).expect("create collision path");
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature/collision".to_owned()),
            name: "feature/collision".to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    let error = expect_command_error(&mut fixture.client, "path collision").await;
    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("already exists"));

    git(repo.path(), &["branch", "already-there"]);
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("already-there".to_owned()),
            name: "already-there".to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    let error = expect_command_error(&mut fixture.client, "existing branch").await;
    assert!(
        matches!(&error.context, Some(protocol::CommandErrorContext::WorkbenchCreate { parent_project_id, branch })
        if parent_project_id == &parent.id && branch.0 == "already-there")
    );
    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("already exists"));

    let registered_path = expected_worktree_path(repo.path(), "feature-registered");
    fixture
        .client
        .project_create(ProjectCreatePayload {
            name: "Other project".to_owned(),
            roots: vec![ProjectRootPath(
                registered_path.to_string_lossy().to_string(),
            )],
        })
        .await
        .expect("project_create for registered path failed");
    match expect_project_notify(&mut fixture.client, "registered path project create").await {
        ProjectNotifyPayload::Upsert { .. } => {}
        other => panic!("expected project upsert, got {other:?}"),
    }
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature/registered".to_owned()),
            name: "feature/registered".to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    let error = expect_command_error(&mut fixture.client, "registered path collision").await;
    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("already registered"));

    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("bad branch".to_owned()),
            name: "bad branch".to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    let error = expect_command_error(&mut fixture.client, "invalid branch").await;
    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);
}

#[tokio::test]
async fn workbench_remove_rejects_dirty_worktree_unless_forced() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("dirty-remove");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let workbench = create_workbench(&mut fixture.client, &parent, "dirty-remove").await;
    let worktree_root = PathBuf::from(project_roots(&workbench)[0].clone());
    fs::write(worktree_root.join("dirty.txt"), "dirty\n").expect("write dirty file");

    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let mut failed = None;
    let mut error = None;
    while failed.is_none() || error.is_none() {
        let env = fixture
            .client
            .next_event()
            .await
            .unwrap()
            .expect("dirty removal outcome");
        if env.kind == FrameKind::ProjectOperation {
            let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
            if matches!(&operation.mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == workbench.id)
                && matches!(
                    operation.state,
                    protocol::ProjectOperationState::Failed { .. }
                )
            {
                failed = Some(operation);
            }
        } else if env.kind == FrameKind::CommandError {
            error = Some(env.parse_payload::<CommandErrorPayload>().unwrap());
        }
    }
    assert!(matches!(
        failed.unwrap().state,
        protocol::ProjectOperationState::Failed {
            code: CommandErrorCode::Conflict,
            cleanup_may_be_partial: false,
            ..
        }
    ));
    let error = error.unwrap();
    assert!(
        matches!(&error.context, Some(protocol::CommandErrorContext::WorkbenchRemove { project_id }) if project_id == &workbench.id)
    );
    assert_eq!(error.operation, "workbench_remove");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(
        error
            .message
            .contains(worktree_root.to_string_lossy().as_ref())
    );
    assert!(error.message.contains("?? dirty.txt"));
    assert!(worktree_root.join("dirty.txt").exists());

    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: true,
        })
        .await
        .expect("forced workbench_remove write failed");
    let deleted: ProjectNotifyPayload =
        expect_project_notify(&mut fixture.client, "forced dirty workbench remove").await;
    assert!(
        matches!(deleted, ProjectNotifyPayload::Delete { project } if project.id == workbench.id)
    );
    assert!(!worktree_root.exists());
}

#[tokio::test]
async fn workbench_blocks_parent_mutations_and_project_delete_on_workbench() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("parent-blockers");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let workbench = create_workbench(&mut fixture.client, &parent, "parent-blockers").await;

    fixture
        .client
        .project_delete(ProjectDeletePayload {
            id: parent.id.clone(),
        })
        .await
        .expect("project_delete write failed");
    let error = expect_command_error(&mut fixture.client, "parent delete blocked").await;
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("referenced by workbench"));

    fixture
        .client
        .project_add_root(ProjectAddRootPayload {
            id: parent.id.clone(),
            root: ProjectRootPath("/tmp/new-parent-root".to_owned()),
        })
        .await
        .expect("project_add_root write failed");
    let error = expect_command_error(&mut fixture.client, "parent add root blocked").await;
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("referenced by workbench"));

    fixture
        .client
        .project_delete_root(ProjectDeleteRootPayload {
            id: parent.id.clone(),
            root: parent.root_paths()[0].clone(),
        })
        .await
        .expect("project_delete_root write failed");
    let error = expect_command_error(&mut fixture.client, "parent delete root blocked").await;
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(error.message.contains("referenced by workbench"));

    fixture
        .client
        .project_add_root(ProjectAddRootPayload {
            id: workbench.id.clone(),
            root: ProjectRootPath("/tmp/new-workbench-root".to_owned()),
        })
        .await
        .expect("project_add_root workbench write failed");
    let error = expect_command_error(&mut fixture.client, "workbench add root blocked").await;
    assert_eq!(error.operation, "project_add_root");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);

    fixture
        .client
        .project_delete_root(ProjectDeleteRootPayload {
            id: workbench.id.clone(),
            root: workbench.root_paths()[0].clone(),
        })
        .await
        .expect("project_delete_root workbench write failed");
    let error = expect_command_error(&mut fixture.client, "workbench delete root blocked").await;
    assert_eq!(error.operation, "project_delete_root");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);

    fixture
        .client
        .project_delete(ProjectDeletePayload {
            id: workbench.id.clone(),
        })
        .await
        .expect("project_delete workbench write failed");
    let error = expect_command_error(&mut fixture.client, "project delete workbench").await;
    assert_eq!(error.operation, "project_delete");
    assert_eq!(error.code, CommandErrorCode::InvalidInput);
}

#[tokio::test]
async fn workbench_create_serializes_same_parent_same_branch() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("serialized-create");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let mut client_a = fixture.connect().await;
    let mut client_b = fixture.connect().await;

    let payload = WorkbenchCreatePayload {
        parent_project_id: parent.id.clone(),
        branch: GitBranchName("serialized-create".to_owned()),
        name: "serialized-create".to_owned(),
    };
    let (write_a, write_b) = tokio::join!(
        client_a.workbench_create(payload.clone()),
        client_b.workbench_create(payload)
    );
    write_a.expect("client A workbench_create write failed");
    write_b.expect("client B workbench_create write failed");

    let error = tokio::select! {
        error = expect_kind(&mut client_a, FrameKind::CommandError, "client A concurrent workbench conflict") => error,
        error = expect_kind(&mut client_b, FrameKind::CommandError, "client B concurrent workbench conflict") => error,
    }.parse_payload::<CommandErrorPayload>().unwrap();
    let created =
        match expect_project_notify(&mut fixture.client, "concurrent workbench create").await {
            ProjectNotifyPayload::Upsert { project } => project,
            other => panic!("expected workbench upsert, got {other:?}"),
        };
    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::Conflict);
    assert!(
        matches!(error.context, Some(protocol::CommandErrorContext::WorkbenchCreate { parent_project_id, branch }) if parent_project_id == parent.id && branch.0 == "serialized-create")
    );
    assert_eq!(created.parent_project_id(), Some(&parent.id));
    assert!(expected_worktree_path(repo.path(), "serialized-create").is_dir());
}

#[tokio::test]
async fn workbench_create_rolls_back_previously_created_roots_on_late_git_failure() {
    let mut fixture = Fixture::new().await;
    let repo_a = init_git_repo("rollback-a");
    let repo_b = init_git_repo("rollback-b");
    let parent = create_project(&mut fixture.client, vec![repo_a.path(), repo_b.path()]).await;
    let worktree_a = expected_worktree_path(repo_a.path(), "rollback-test");
    let heads_b = repo_b.path().join(".git/refs/heads");

    let original_perms = fs::metadata(&heads_b)
        .expect("stat refs heads")
        .permissions();
    let mut readonly_perms = original_perms.clone();
    readonly_perms.set_readonly(true);
    fs::set_permissions(&heads_b, readonly_perms).expect("make refs heads readonly");

    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("rollback-test".to_owned()),
            name: "rollback-test".to_owned(),
        })
        .await
        .expect("workbench_create write failed");
    let error = expect_command_error(&mut fixture.client, "rollback workbench create").await;

    fs::set_permissions(&heads_b, original_perms).expect("restore refs heads permissions");

    assert_eq!(error.operation, "workbench_create");
    assert_eq!(error.code, CommandErrorCode::Internal);
    assert!(!worktree_a.exists(), "first worktree should be rolled back");

    // Rollback must also delete the branch that `git worktree add -b`
    // created in repo A, otherwise retrying the identical create fails
    // the branch-exists preflight forever.
    let branch_check = Command::new("git")
        .arg("-C")
        .arg(repo_a.path())
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/rollback-test",
        ])
        .output()
        .expect("run git rev-parse for rolled-back branch");
    assert!(
        !branch_check.status.success(),
        "rollback should delete the branch created in repo A"
    );

    // With the branch gone, retrying the same create succeeds.
    let workbench = create_workbench(&mut fixture.client, &parent, "rollback-test").await;
    assert!(worktree_a.is_dir(), "retried create should make worktree A");
    assert!(
        expected_worktree_path(repo_b.path(), "rollback-test").is_dir(),
        "retried create should make worktree B"
    );
    match &workbench.source {
        ProjectSource::GitWorkbench { branch, .. } => assert_eq!(branch.0, "rollback-test"),
        other => panic!("expected GitWorkbench source, got {other:?}"),
    }
}

#[tokio::test]
async fn workbench_remove_succeeds_when_worktree_dir_was_deleted_out_of_band() {
    for residual_directory in [false, true] {
        let mut fixture = Fixture::new().await;
        let repo = init_git_repo("missing-worktree");
        let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
        let workbench = create_workbench(&mut fixture.client, &parent, "missing-worktree").await;
        let worktree_root = PathBuf::from(project_roots(&workbench)[0].clone());
        fs::remove_dir_all(&worktree_root).expect("remove worktree dir out of band");

        if residual_directory {
            fs::create_dir(&worktree_root).expect("recreate residual directory");
            fs::write(worktree_root.join("keep.txt"), "unsaved work").expect("write residual file");
        }

        // A worktree dir deleted out of band (manual `rm -rf`, or a half-failed
        // earlier removal) must not brick the record: removal succeeds, prunes
        // git's worktree bookkeeping, and deletes the store record.
        fixture
            .client
            .workbench_remove(WorkbenchRemovePayload {
                id: workbench.id.clone(),
                force: false,
            })
            .await
            .expect("workbench_remove write failed");
        let expected_stream = protocol::StreamPath(format!("/project/{}", workbench.id));
        let deleted_root = worktree_root.to_string_lossy();
        let mut tolerated_watcher_error = false;
        // The watcher can report the removed root before the host-stream delete.
        // Accept only that source-confirmed project-stream failure and still
        // require the matching delete notification.
        loop {
            let env = expect_next_event(&mut fixture.client, "missing worktree remove").await;
            match env.kind {
                FrameKind::ProjectNotify => {
                    let notify: ProjectNotifyPayload = env
                        .parse_payload()
                        .expect("parse ProjectNotifyPayload for missing worktree remove");
                    match notify {
                        ProjectNotifyPayload::Delete { project } if project.id == workbench.id => {
                            break;
                        }
                        other => panic!(
                            "expected matching workbench delete: context=missing worktree remove, stream={}, kind={:?}, payload={other:?}",
                            env.stream, env.kind
                        ),
                    }
                }
                FrameKind::CommandError => {
                    let error: CommandErrorPayload = env
                        .parse_payload()
                        .expect("parse CommandErrorPayload for missing worktree remove");
                    assert!(
                        !tolerated_watcher_error,
                        "received duplicate watcher error: context=missing worktree remove, envelope_stream={}, stream={}, request_kind={:?}, operation={}, code={:?}, message={:?}, fatal={}",
                        env.stream,
                        error.stream,
                        error.request_kind,
                        error.operation,
                        error.code,
                        error.message,
                        error.fatal
                    );
                    assert_eq!(env.stream, expected_stream, "unexpected envelope stream");
                    assert_eq!(error.stream, expected_stream, "unexpected payload stream");
                    assert_eq!(error.request_kind, FrameKind::ProjectFileList);
                    assert_eq!(error.operation, "project_watch");
                    assert_eq!(error.code, CommandErrorCode::Internal);
                    // Watcher startup reports a recoverable missing-root warning;
                    // a later refresh can instead terminate the project stream.
                    if !error.fatal {
                        assert!(error.message.ends_with(
                            "The project remains available; automatic recovery will retry in a few seconds."
                        ), "nonfatal watcher error must describe automatic recovery");
                    }
                    assert!(
                        error.message.contains(deleted_root.as_ref()),
                        "watcher error must name the exact deleted worktree path: path={deleted_root:?}, message={:?}",
                        error.message
                    );
                    tolerated_watcher_error = true;
                }
                kind => panic!(
                    "expected workbench delete: context=missing worktree remove, stream={}, kind={kind:?}",
                    env.stream
                ),
            }
        }

        let worktrees = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("run git worktree list");
        assert!(worktrees.status.success());
        assert!(
            !String::from_utf8_lossy(&worktrees.stdout)
                .contains(worktree_root.to_string_lossy().as_ref()),
            "git worktree bookkeeping should be pruned for the missing worktree"
        );
        if residual_directory {
            assert_eq!(
                fs::read_to_string(worktree_root.join("keep.txt"))
                    .expect("preserved residual file"),
                "unsaved work"
            );
        }
    }
}

#[tokio::test]
async fn workbench_remove_cascades_team_member_reference() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("team-blocker");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let workbench = create_workbench(&mut fixture.client, &parent, "team-blocker").await;

    fixture
        .client
        .replace_setting(
            "/enabled_backends",
            vec![BackendKind::Claude],
            Vec::<BackendKind>::new(),
        )
        .await
        .expect("set enabled backends failed");
    let custom_agent = CustomAgent {
        hidden: false,
        id: CustomAgentId("workbench-team-agent".to_owned()),
        name: "Workbench team agent".to_owned(),
        description: "workbench team agent".to_owned(),
        instructions: None,
        skill_ids: Vec::new(),
        mcp_server_ids: Vec::new(),
    };
    fixture
        .client
        .custom_agent_upsert(CustomAgentUpsertPayload {
            custom_agent: custom_agent.clone(),
        })
        .await
        .expect("custom_agent_upsert failed");
    fixture
        .client
        .team_create(TeamCreatePayload {
            name: "Workbench team".to_owned(),
            manager: TeamMemberCreateSpec {
                name: "manager".to_owned(),
                description: "manager description".to_owned(),
                profile: None,
                custom_agent_id: Some(custom_agent.id.clone()),
                backend_kind: BackendKind::Claude,
                cost_hint: None,
                project_ids: vec![workbench.id.clone()],
            },
        })
        .await
        .expect("team_create failed");

    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let deleted: ProjectNotifyPayload = expect_kind(
        &mut fixture.client,
        FrameKind::ProjectNotify,
        "workbench delete",
    )
    .await
    .parse_payload()
    .expect("parse ProjectNotify");
    assert!(
        matches!(deleted, ProjectNotifyPayload::Delete { project } if project.id == workbench.id)
    );
    let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    assert!(
        bootstrap
            .team_members
            .iter()
            .all(|member| !member.project_ids.contains(&workbench.id))
    );
}

#[tokio::test]
async fn lifecycle_completion_does_not_wait_for_unrelated_teardown() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("cleanup-usage-owner");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let workbench = create_workbench(&mut fixture.client, &parent, "cleanup-usage").await;
    let other_repo = init_git_repo("unrelated-usage-owner");
    let other = create_project(&mut fixture.client, vec![other_repo.path()]).await;
    let spawn =
        |name: &str, project: &Project, parent_agent_id: Option<AgentId>| SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some(name.to_owned()),
            custom_agent_id: None,
            parent_agent_id,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(project),
                prompt: "Ready".into(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        };
    let (caller, caller_start) = fixture
        .spawn_with(spawn("cleanup-caller", &parent, None))
        .await;
    fixture.finish_turn(&caller).await;
    let (saved, saved_start) = fixture
        .spawn_with(spawn(
            "cleanup-saved",
            &workbench,
            Some(caller_start.agent_id.clone()),
        ))
        .await;
    fixture.finish_turn(&saved).await;
    let (failed, _) = call_agent_control(
        &fixture,
        &caller_start.agent_id,
        "tyde_close_agent",
        json!({"agent_id": saved_start.agent_id}),
    )
    .await;
    assert!(!failed, "prepare the ordinary saved workbench session");
    fixture::next_logical_frame_matching_on(
        &mut fixture.client,
        "prepared saved agent closure",
        |env| {
            env.kind == FrameKind::AgentClosed
                && env
                    .parse_payload::<protocol::AgentClosedPayload>()
                    .is_ok_and(|closed| closed.agent_id == saved_start.agent_id)
        },
    )
    .await;
    let (child, child_start) = fixture
        .spawn_with(spawn(
            "cleanup-child",
            &parent,
            Some(caller_start.agent_id.clone()),
        ))
        .await;
    fixture.finish_turn(&child).await;
    let teardown = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "unrelated-teardown",
            MockScript::one(MockTurn::text("Ready")).with_shutdown_gate(&teardown),
        )
        .await;
    let (unrelated, unrelated_start) = fixture
        .spawn_with(spawn("unrelated-teardown", &other, None))
        .await;
    fixture.finish_turn(&unrelated).await;
    drop(reservation);
    let (mut teardown_client, teardown_bootstrap) = fixture.connect_with_bootstrap().await;
    let teardown_stream = teardown_bootstrap
        .agents
        .iter()
        .find(|agent| agent.agent_id == unrelated_start.agent_id)
        .expect("unrelated actor is advertised to its teardown connection")
        .instance_stream
        .clone();
    fixture::next_frame_matching_on(&mut teardown_client, "attach teardown control", |env| {
        env.kind == FrameKind::AgentBootstrap && env.stream == teardown_stream
    })
    .await;
    let host = fixture.host_for_test();
    host.synchronize_task_usage_refresh_for_test().await;
    teardown_client.close_agent(&teardown_stream).await.unwrap();
    teardown.wait_until_entered().await;
    fixture
        .mock(&caller)
        .await
        .enqueue(MockTurn::text("Still available"))
        .await;
    fixture
        .client
        .send_message(&caller.stream, "Continue".into())
        .await
        .unwrap();
    fixture.finish_turn(&caller).await;
    // Retired handles no longer queue usage reads behind native shutdown:
    // accounting observes their published checkpoint or explicit unavailable state.
    host.synchronize_task_usage_refresh_for_test().await;
    let (mut inventory_client, inventory) = fixture::connect_host(host.clone()).await;
    let advertised = inventory
        .agents
        .iter()
        .map(|agent| &agent.agent_id)
        .collect::<std::collections::HashSet<_>>();
    assert!(
        advertised
            == [&caller_start.agent_id, &child_start.agent_id]
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
        "desktop inventory excludes both retired agents while unrelated native shutdown remains held"
    );
    inventory_client
        .heartbeat(protocol::HeartbeatPayload {
            client_sent_at_ms: 984_370,
        })
        .await
        .unwrap();
    fixture::next_logical_frame_matching_on(
        &mut inventory_client,
        "new desktop connection works before unrelated accounting replies",
        |env| {
            env.kind == FrameKind::HeartbeatAck
                && env
                    .parse_payload::<protocol::HeartbeatPayload>()
                    .is_ok_and(|heartbeat| heartbeat.client_sent_at_ms == 984_370)
        },
    )
    .await;
    let (failed, _) = call_agent_control(
        &fixture,
        &caller_start.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": workbench.id}),
    )
    .await;
    assert!(!failed, "normal MCP removal must complete successfully");
    assert!(!Path::new(&project_roots(&workbench)[0]).exists());
    let (failed, _) = call_agent_control(
        &fixture,
        &caller_start.agent_id,
        "tyde_close_agent",
        json!({"agent_id": child_start.agent_id}),
    )
    .await;
    assert!(!failed, "normal MCP close must complete successfully");
    fixture::next_logical_frame_matching_on(&mut fixture.client, "canonical removal settlement", |env| {
        env.kind == FrameKind::ProjectOperation
            && env.parse_payload::<protocol::ProjectOperationPayload>().is_ok_and(|operation| {
                matches!(operation.mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == workbench.id)
                    && matches!(operation.state, protocol::ProjectOperationState::Committed { .. })
            })
    }).await;
    let (failed, _) = call_agent_control(&fixture, &caller_start.agent_id, "tyde_create_workbench",
        json!({"parent_project_id": parent.id, "branch": "cleanup-after-removal", "name": "cleanup-after-removal", "action": "create_only"})).await;
    assert!(
        !failed,
        "normal same-family workbench creation is admitted after cleanup"
    );
    let replacement = fixture::next_logical_frame_matching_on(&mut fixture.client, "replacement workbench publication", |env| {
        env.kind == FrameKind::ProjectNotify
            && env.parse_payload::<ProjectNotifyPayload>().is_ok_and(|change| {
                matches!(change, ProjectNotifyPayload::Upsert { project }
                    if matches!(&project.source, ProjectSource::GitWorkbench { branch, .. } if branch.0 == "cleanup-after-removal"))
            })
    }).await.parse_payload::<ProjectNotifyPayload>().unwrap();
    let ProjectNotifyPayload::Upsert {
        project: replacement,
    } = replacement
    else {
        unreachable!("matched replacement workbench upsert")
    };
    assert!(replacement.parent_project_id() == Some(&parent.id));
    teardown.release_one();
    host.synchronize_task_usage_refresh_for_test().await;
    // Removal is immediate; previous control waits may already consume accounting.
    // Keep the unread observer for live fanout and fetch a fresh protocol snapshot.
    let mut accounting = Vec::new();
    for client in [&mut inventory_client] {
        client
            .list_sessions(protocol::ListSessionsPayload {
                scope: Some(protocol::SessionListScope::RootSessions),
                limit: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut latest = None;
        loop {
            let event =
                fixture::next_logical_frame_matching_on(client, "usage publication fence", |env| {
                    (env.kind == FrameKind::TaskTokenUsage
                        && env
                            .parse_payload::<protocol::TaskTokenUsagePayload>()
                            .is_ok_and(|usage| usage.root_agent_id == caller_start.agent_id))
                        || (env.kind == FrameKind::SessionList
                            && env
                                .parse_payload::<protocol::SessionListPayload>()
                                .is_ok_and(|list| {
                                    list.page.scope == protocol::SessionListScope::RootSessions
                                        && list.page.limit == Some(1)
                                }))
                })
                .await;
            if event.kind == FrameKind::SessionList {
                break;
            }
            latest = Some(
                event
                    .parse_payload::<protocol::TaskTokenUsagePayload>()
                    .unwrap(),
            );
        }
        accounting.push(latest.expect("accounting publication precedes its protocol fence"));
    }
    accounting.extend(
        fixture
            .task_usage_snapshot()
            .await
            .into_iter()
            .filter(|usage| usage.root_agent_id == caller_start.agent_id),
    );
    assert_eq!(
        accounting.len(),
        2,
        "live and fresh clients both observe accounting"
    );
    for usage in accounting {
        assert!(
            usage
                .breakdown
                .iter()
                .any(|entry| entry.agent_id == saved_start.agent_id
                    && matches!(&entry.navigation, protocol::TaskUsageNavigation::SavedSession { session_id }
                        if Some(session_id) == saved_start.session_id.as_ref())),
            "a saved session outlives its workbench and stays navigable"
        );
        assert!(
            usage
                .breakdown
                .iter()
                .any(|entry| entry.agent_id == child_start.agent_id
                    && !matches!(entry.navigation, protocol::TaskUsageNavigation::LiveAgent)),
            "closed agent accounting must no longer navigate to a live agent"
        );
        eprintln!(
            "CLEANUP USAGE: background accounting reached an existing or fresh client before its same-lane fence"
        );
    }
    let (failed, _) = call_agent_control(
        &fixture,
        &caller_start.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": replacement.id}),
    )
    .await;
    assert!(!failed, "owned replacement workbench cleanup completes");
}

#[tokio::test]
async fn workbench_remove_relocates_agents_and_sessions_to_parent() {
    let mut fixture = Fixture::new().await;

    let agent_repo = init_git_repo("agent-blocker");
    let agent_parent = create_project(&mut fixture.client, vec![agent_repo.path()]).await;
    let agent_workbench =
        create_workbench(&mut fixture.client, &agent_parent, "agent-blocker").await;
    let parent_roots = project_roots(&agent_parent);
    let spawn = |name: &str, parent_agent_id: Option<AgentId>| SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::Standard,
        name: Some(name.to_owned()),
        custom_agent_id: None,
        parent_agent_id,
        project_id: Some(agent_workbench.id.clone()),
        params: SpawnAgentParams::New {
            workspace_roots: project_roots(&agent_workbench),
            prompt: "Ready".into(),
            images: None,
            backend_kind: BackendKind::Claude,
            launch_profile_id: None,
            cost_hint: None,
            access_mode: Default::default(),
            session_settings: None,
        },
    };
    let (owner, owner_start) = fixture.spawn_with(spawn("workbench-owner", None)).await;
    fixture.finish_turn(&owner).await;
    let (child, child_start) = fixture
        .spawn_with(spawn("workbench-child", Some(owner_start.agent_id.clone())))
        .await;
    fixture.finish_turn(&child).await;
    let busy = MockGateHandle::new();
    fixture
        .mock(&owner)
        .await
        .enqueue(MockTurn::gated_text("Owner working in workbench", &busy))
        .await;
    fixture
        .client
        .send_message(&owner.stream, "Keep working".into())
        .await
        .unwrap();
    busy.wait_until_entered().await;

    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: agent_workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let mut failure = None;
    let mut child_moves = Vec::new();
    next_frame_matching_on(&mut fixture.client, "busy owner blocks workbench removal", |env| {
        assert_ne!(env.kind, FrameKind::AgentClosed, "workbench removal must not close agents");
        if env.kind == FrameKind::AgentProjectChanged {
            let start: AgentStartPayload = env.parse_payload().unwrap();
            assert_eq!(start.agent_id, child_start.agent_id, "the busy owner never moves");
            child_moves.push((start.project_id, start.workspace_roots));
            return false;
        }
        if env.kind != FrameKind::ProjectOperation {
            return false;
        }
        let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
        if !matches!(&operation.mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == agent_workbench.id) {
            return false;
        }
        assert!(
            !matches!(operation.state, protocol::ProjectOperationState::Committed { .. }),
            "a busy agent must block removal instead of being closed"
        );
        if let protocol::ProjectOperationState::Failed { message, .. } = operation.state {
            failure = Some(message);
            true
        } else {
            false
        }
    })
    .await;
    let failure = failure.unwrap();
    assert!(
        failure.contains("workbench-owner"),
        "removal names the busy agent: {failure}"
    );
    assert_eq!(
        child_moves,
        vec![
            (Some(agent_parent.id.clone()), parent_roots.clone()),
            (
                Some(agent_workbench.id.clone()),
                project_roots(&agent_workbench)
            ),
        ],
        "a failed removal returns already-moved children to their owner's workbench"
    );
    assert!(
        Path::new(&project_roots(&agent_workbench)[0]).exists(),
        "failed removal keeps the worktree"
    );

    busy.release_one();
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &owner.stream,
        "workbench owner idle",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: agent_workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let mut moved = Vec::new();
    let mut deleted = false;
    next_frame_matching_on(
        &mut fixture.client,
        "agents move to parent before workbench delete",
        |env| {
            assert_ne!(
                env.kind,
                FrameKind::AgentClosed,
                "workbench removal must not close agents"
            );
            match env.kind {
                FrameKind::AgentProjectChanged => {
                    let start: AgentStartPayload = env.parse_payload().unwrap();
                    assert!(!deleted, "agents move before the workbench is deleted");
                    assert_eq!(start.project_id.as_ref(), Some(&agent_parent.id));
                    assert_eq!(start.workspace_roots, parent_roots);
                    moved.push(start.agent_id);
                }
                FrameKind::ProjectNotify => {
                    deleted |= matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                    ProjectNotifyPayload::Delete { project } if project.id == agent_workbench.id);
                }
                _ => {}
            }
            deleted
        },
    )
    .await;
    assert_eq!(
        moved,
        vec![child_start.agent_id.clone(), owner_start.agent_id.clone()],
        "children move before their owner"
    );
    let live = fixture.agent_ids().await;
    assert!(live.contains(&owner_start.agent_id) && live.contains(&child_start.agent_id));
    let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    for agent in [&owner_start, &child_start] {
        let session = bootstrap
            .sessions
            .iter()
            .find(|session| session.user_alias.as_deref() == Some(agent.name.as_str()))
            .unwrap_or_else(|| panic!("{} session survives workbench removal", agent.name));
        assert_eq!(session.project_id.as_ref(), Some(&agent_parent.id));
        assert_eq!(session.workspace_roots, parent_roots);
    }

    let terminal_repo = init_git_repo("terminal-blocker");
    let terminal_parent = create_project(&mut fixture.client, vec![terminal_repo.path()]).await;
    let terminal_workbench =
        create_workbench(&mut fixture.client, &terminal_parent, "terminal-blocker").await;
    fixture
        .client
        .terminal_create(TerminalCreatePayload {
            target: TerminalLaunchTarget::Project {
                project_id: terminal_workbench.id.clone(),
                root: terminal_workbench.root_paths()[0].clone(),
                relative_cwd: None,
            },
            cols: 80,
            rows: 24,
        })
        .await
        .expect("terminal_create failed");
    let _new_terminal: NewTerminalPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewTerminal,
        "workbench terminal NewTerminal",
    )
    .await
    .parse_payload()
    .expect("parse NewTerminal");
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: terminal_workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let deleted: ProjectNotifyPayload = expect_kind(
        &mut fixture.client,
        FrameKind::ProjectNotify,
        "terminal workbench delete",
    )
    .await
    .parse_payload()
    .expect("parse terminal workbench delete");
    assert!(
        matches!(deleted, ProjectNotifyPayload::Delete { project } if project.id == terminal_workbench.id)
    );

    let session_repo = init_git_repo("session-blocker");
    let session_parent = create_project(&mut fixture.client, vec![session_repo.path()]).await;
    let session_workbench =
        create_workbench(&mut fixture.client, &session_parent, "session-blocker").await;
    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("workbench-session-agent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(session_workbench.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&session_workbench),
                prompt: "persist session".to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn session agent");
    let new_agent: NewAgentPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewAgent,
        "session agent NewAgent",
    )
    .await
    .parse_payload()
    .expect("parse NewAgent");
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::ChatEvent,
        "session agent ChatEvent",
    )
    .await;
    fixture
        .client
        .close_agent(&new_agent.instance_stream)
        .await
        .expect("close session agent");
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::AgentClosed,
        "session agent closed",
    )
    .await;
    fixture::send_host_payload(
        &mut fixture.client,
        FrameKind::SetAgentsViewPreferences,
        &protocol::SetAgentsViewPreferencesPayload {
            update: protocol::AgentsViewPreferencesUpdate::SetSortMode {
                sort_mode: protocol::AgentSortMode::NameAsc,
            },
        },
    )
    .await;
    next_frame_matching_on(
        &mut fixture.client,
        "annotation persistence fence after close",
        |env| {
            env.kind == FrameKind::AgentsViewPreferencesNotify
                && env
                    .parse_payload::<protocol::AgentsViewPreferencesNotifyPayload>()
                    .unwrap()
                    .snapshot
                    .preferences
                    .sort_mode
                    == protocol::AgentSortMode::NameAsc
        },
    )
    .await;
    let annotation_path = fixture.store_dir().join("agents_view_preferences.json");
    let saved_annotations = fs::read(&annotation_path).unwrap();
    fs::write(&annotation_path, "invalid annotation storage").unwrap();
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: session_workbench.id.clone(),
            force: false,
        })
        .await
        .unwrap();
    let mut terminal = None;
    let mut failure = None;
    while terminal.is_none() || failure.is_none() {
        let env = fixture
            .client
            .next_event()
            .await
            .unwrap()
            .expect("required cleanup failure");
        if env.kind == FrameKind::ProjectOperation {
            let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
            if matches!(operation.mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == session_workbench.id)
            {
                match operation.state {
                    protocol::ProjectOperationState::Committed { .. } => {
                        panic!("corrupt required annotation storage must block catalog Delete")
                    }
                    protocol::ProjectOperationState::Failed {
                        cleanup_may_be_partial,
                        ..
                    } => {
                        assert!(cleanup_may_be_partial);
                        terminal = Some(());
                    }
                    _ => {}
                }
            }
        } else if env.kind == FrameKind::CommandError {
            failure = Some(env.parse_payload::<CommandErrorPayload>().unwrap());
        }
    }
    let (_, incomplete) = fixture.connect_with_bootstrap().await;
    assert!(
        incomplete
            .projects
            .iter()
            .any(|project| project.id == session_workbench.id)
    );
    let relocated = incomplete
        .sessions
        .iter()
        .find(|session| session.user_alias.as_deref() == Some("workbench-session-agent"))
        .expect("failed removal keeps the saved session");
    assert_eq!(relocated.project_id.as_ref(), Some(&session_parent.id));
    assert_eq!(relocated.workspace_roots, project_roots(&session_parent));
    fs::write(&annotation_path, saved_annotations).unwrap();
    eprintln!(
        "PROJECT MUTATION EVIDENCE: corrupt required annotations reject deletion; catalog remains for explicit repair/retry and sessions stay in the parent"
    );
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: session_workbench.id.clone(),
            force: false,
        })
        .await
        .expect("workbench_remove write failed");
    let deleted: ProjectNotifyPayload = expect_kind(
        &mut fixture.client,
        FrameKind::ProjectNotify,
        "session workbench delete",
    )
    .await
    .parse_payload()
    .expect("parse session workbench delete");
    assert!(
        matches!(deleted, ProjectNotifyPayload::Delete { project } if project.id == session_workbench.id)
    );
    let (_, bootstrap) = fixture.connect_fresh_host_with_bootstrap().await;
    assert!(
        bootstrap
            .sessions
            .iter()
            .all(|session| session.project_id.as_ref() != Some(&session_workbench.id))
    );
    assert!(bootstrap.sessions.iter().any(|session| {
        session.user_alias.as_deref() == Some("workbench-session-agent")
            && session.project_id.as_ref() == Some(&session_parent.id)
    }));
}

#[tokio::test]
async fn workbench_agents_inherit_parent_project_steering() {
    let mut fixture = Fixture::new().await;
    let repo = init_git_repo("steering-parent");
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let workbench = create_workbench(&mut fixture.client, &parent, "steering-child").await;

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: Steering {
                id: SteeringId("workbench-steering".to_owned()),
                scope: SteeringScope::Project(workbench.id.clone()),
                title: "Workbench steering".to_owned(),
                content: "workbench-only steering body".to_owned(),
            },
        })
        .await
        .expect("steering_upsert write failed");
    let rejected: CommandErrorPayload = expect_kind(
        &mut fixture.client,
        FrameKind::CommandError,
        "workbench-scoped steering is rejected",
    )
    .await
    .parse_payload()
    .expect("parse CommandError");
    assert!(
        rejected.message.contains("top-level project"),
        "workbench steering rejection must name the top-level project: {}",
        rejected.message
    );

    fixture
        .client
        .steering_upsert(SteeringUpsertPayload {
            steering: Steering {
                id: SteeringId("parent-steering".to_owned()),
                scope: SteeringScope::Project(parent.id.clone()),
                title: "Parent steering".to_owned(),
                content: "parent project steering body".to_owned(),
            },
        })
        .await
        .expect("parent steering_upsert failed");
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::SteeringNotify,
        "parent steering notify",
    )
    .await;

    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("workbench-steering-agent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(workbench.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&workbench),
                prompt: "hello".to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("spawn workbench agent");
    let delta = next_frame_matching_on(
        &mut fixture.client,
        "workbench agent reports its resolved steering",
        |env| {
            env.kind == FrameKind::ChatEvent
                && matches!(
                    env.parse_payload::<protocol::ChatEvent>(),
                    Ok(protocol::ChatEvent::StreamDelta(_))
                )
        },
    )
    .await;
    let Ok(protocol::ChatEvent::StreamDelta(delta)) = delta.parse_payload() else {
        unreachable!("matched a StreamDelta");
    };
    assert!(
        delta.text.contains("parent project steering body"),
        "a workbench agent must receive its parent project's steering: {}",
        delta.text
    );
}

#[tokio::test]
async fn agent_control_creates_lists_and_spawns_workbenches() {
    let repo = init_git_repo("agent-control-workbench");
    let mut fixture = Fixture::new().await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("workbench-orchestrator".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&parent),
                prompt: "orchestrate workbenches".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await
        .expect("spawn orchestrator");
    let mut orchestrator = None;
    next_frame_matching_on(&mut fixture.client, "orchestrator", |env| {
        if env.kind != FrameKind::NewAgent {
            return false;
        }
        let agent: NewAgentPayload = env.parse_payload().expect("NewAgent");
        if agent.name == "workbench-orchestrator" {
            orchestrator = Some(agent);
            true
        } else {
            false
        }
    })
    .await;
    let orchestrator = orchestrator.expect("orchestrator NewAgent");

    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "list failed: {body}");
    let listed: Value = serde_json::from_str(&body).expect("list JSON");
    assert_eq!(listed["caller_project_id"], parent.id.0);
    assert_eq!(listed["projects"].as_array().expect("projects").len(), 1);

    let first_commit = git_stdout(repo.path(), &["rev-parse", "HEAD"]);
    fs::write(repo.path().join("second.txt"), "second commit").expect("second content");
    git(repo.path(), &["add", "second.txt"]);
    git(repo.path(), &["commit", "-m", "second"]);
    let base_head = git_stdout(repo.path(), &["rev-parse", "HEAD"]);
    fs::write(repo.path().join("dirty.txt"), "not copied").expect("dirty parent");
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_create_workbench",
        json!({
            "parent_project_id": parent.id.0, "branch": "feature/mcp-default"
        }),
    )
    .await;
    assert!(!is_error, "create failed: {body}");
    let created: Value = serde_json::from_str(&body).expect("create JSON");
    let workbench_id = created["project_id"]
        .as_str()
        .expect("project id")
        .to_owned();
    let root = &created["roots"][0];
    assert_eq!(created["entry_scheduled"], false);
    assert_eq!(root["base_commit"], base_head);
    assert_eq!(root["parent_root_dirty"], true);
    let worktree_root = root["worktree_root"]
        .as_str()
        .expect("worktree root")
        .to_owned();
    assert!(!Path::new(&worktree_root).join("dirty.txt").exists());
    let ProjectNotifyPayload::Upsert { project: workbench } =
        expect_project_notify(&mut fixture.client, "MCP workbench upsert").await
    else {
        panic!("expected workbench upsert")
    };
    let ProjectSource::GitWorkbench {
        parent_project_id,
        branch,
        roots,
        ..
    } = &workbench.source
    else {
        panic!("expected GitWorkbench source")
    };
    assert_eq!(parent_project_id, &parent.id);
    assert_eq!(branch.0, "feature/mcp-default");
    assert_eq!(roots[0].parent_root.0, repo.path().display().to_string());
    assert_eq!(roots[0].worktree_root.0, worktree_root);

    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_spawn_agent",
        json!({
            "project_id": workbench_id, "prompt": "work in isolation", "backend_kind": "codex"
        }),
    )
    .await;
    assert!(!is_error, "derived-root spawn failed: {body}");
    let spawned: NewAgentPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewAgent,
        "derived-root NewAgent",
    )
    .await
    .parse_payload()
    .expect("NewAgent payload");
    assert_eq!(spawned.project_id.as_ref(), Some(&workbench.id));
    assert_eq!(
        spawned.parent_agent_id.as_ref(),
        Some(&orchestrator.agent_id)
    );
    assert_eq!(spawned.workspace_roots, vec![worktree_root.clone()]);
    let started: AgentStartPayload = expect_kind(
        &mut fixture.client,
        FrameKind::AgentStart,
        "derived-root AgentStart",
    )
    .await
    .parse_payload()
    .expect("AgentStart payload");
    assert_eq!(started.project_id.as_ref(), Some(&workbench.id));
    assert_eq!(
        started.parent_agent_id.as_ref(),
        Some(&orchestrator.agent_id)
    );
    assert_eq!(started.workspace_roots, vec![worktree_root.clone()]);

    let (is_error, body) = call_agent_control(
        &fixture,
        &spawned.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "spawned worker self-query failed");
    let worker_scope: Value = serde_json::from_str(&body).expect("worker scope JSON");
    assert!(
        worker_scope["caller_project_id"] == workbench.id.0,
        "caller identity must match the spawned worker, not its canonical parent"
    );
    let worker_projects = worker_scope["projects"]
        .as_array()
        .expect("worker projects");
    assert_eq!(worker_projects.len(), 2);
    for expected in [&parent.id, &workbench.id] {
        assert!(
            worker_projects
                .iter()
                .any(|project| project["project_id"] == expected.0),
            "reporting the actual caller must preserve canonical parent/workbench visibility"
        );
    }

    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_spawn_agent",
        json!({
            "project_id": workbench_id, "workspace_roots": [repo.path()],
            "prompt": "escape", "backend_kind": "codex"
        }),
    )
    .await;
    assert!(is_error, "mismatched roots unexpectedly spawned: {body}");
    assert!(body.contains("authoritative roots"));
    assert_no_new_agent(&mut fixture.client, "rejecting mismatched roots").await;

    // global=true lets the agent discover another project and start an
    // independent top-level agent there instead of a child in its own project.
    let other_repo = init_git_repo("agent-control-other-project");
    let other = create_project(&mut fixture.client, vec![other_repo.path()]).await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "scoped list failed: {body}");
    let scoped: Value = serde_json::from_str(&body).expect("scoped list JSON");
    assert!(
        scoped["projects"]
            .as_array()
            .expect("scoped projects")
            .iter()
            .all(|project| project["project_id"] != other.id.0),
        "default listing must stay within the caller's project"
    );
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_list_workbenches",
        json!({ "global": true }),
    )
    .await;
    assert!(!is_error, "global list failed: {body}");
    let global: Value = serde_json::from_str(&body).expect("global list JSON");
    assert_eq!(global["caller_project_id"], parent.id.0);
    let global_ids = global["projects"]
        .as_array()
        .expect("global projects")
        .iter()
        .filter_map(|project| project["project_id"].as_str())
        .collect::<Vec<_>>();
    for expected in [&parent.id, &workbench.id, &other.id] {
        assert!(
            global_ids.contains(&expected.0.as_str()),
            "global listing must include every host project"
        );
    }
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_spawn_agent",
        json!({
            "project_id": other.id.0, "prompt": "work elsewhere",
            "backend_kind": "codex", "global": true
        }),
    )
    .await;
    assert!(!is_error, "global spawn failed: {body}");
    let top_level: NewAgentPayload =
        expect_kind(&mut fixture.client, FrameKind::NewAgent, "global NewAgent")
            .await
            .parse_payload()
            .expect("global NewAgent payload");
    assert_eq!(top_level.project_id.as_ref(), Some(&other.id));
    assert_eq!(top_level.parent_agent_id, None);
    assert_eq!(top_level.workspace_roots, project_roots(&other));
    let top_level_start: AgentStartPayload = expect_kind(
        &mut fixture.client,
        FrameKind::AgentStart,
        "global AgentStart",
    )
    .await
    .parse_payload()
    .expect("global AgentStart payload");
    assert_eq!(top_level_start.project_id.as_ref(), Some(&other.id));
    assert_eq!(top_level_start.parent_agent_id, None);
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_spawn_agent",
        json!({"prompt": "inherit parent project", "backend_kind": "codex"}),
    )
    .await;
    assert!(!is_error, "parent-project inheritance failed: {body}");
    let inherited_spawn: NewAgentPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewAgent,
        "inherited-project NewAgent",
    )
    .await
    .parse_payload()
    .expect("inherited-project payload");
    assert_eq!(inherited_spawn.project_id.as_ref(), Some(&parent.id));
    assert_eq!(
        inherited_spawn.parent_agent_id.as_ref(),
        Some(&orchestrator.agent_id)
    );
    assert_eq!(inherited_spawn.workspace_roots, project_roots(&parent));
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::AgentStart,
        "inherited-project AgentStart",
    )
    .await;

    let projectless_parent_root = tempfile::tempdir().expect("projectless parent root");
    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("projectless-parent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec![projectless_parent_root.path().display().to_string()],
                prompt: "projectless parent".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await
        .expect("spawn projectless parent");
    let projectless_parent: NewAgentPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewAgent,
        "projectless parent NewAgent",
    )
    .await
    .parse_payload()
    .expect("projectless parent payload");
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::AgentStart,
        "projectless parent AgentStart",
    )
    .await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &projectless_parent.agent_id,
        "tyde_spawn_agent",
        json!({"prompt": "missing roots", "backend_kind": "codex"}),
    )
    .await;
    assert!(
        is_error,
        "projectless rootless spawn unexpectedly succeeded: {body}"
    );
    assert_no_new_agent(&mut fixture.client, "rejecting projectless rootless spawn").await;

    let explicit_root = tempfile::tempdir().expect("explicit projectless root");
    let explicit_root_path = explicit_root.path().display().to_string();
    let (is_error, body) = call_agent_control(
        &fixture,
        &projectless_parent.agent_id,
        "tyde_spawn_agent",
        json!({
            "workspace_roots": [explicit_root_path],
            "prompt": "valid projectless explicit root",
            "backend_kind": "codex"
        }),
    )
    .await;
    assert!(!is_error, "projectless explicit-root spawn failed: {body}");
    let explicit_spawn: NewAgentPayload = expect_kind(
        &mut fixture.client,
        FrameKind::NewAgent,
        "projectless explicit-root NewAgent",
    )
    .await
    .parse_payload()
    .expect("projectless explicit-root payload");
    assert_eq!(explicit_spawn.project_id, None);
    assert_eq!(
        explicit_spawn.parent_agent_id.as_ref(),
        Some(&projectless_parent.agent_id)
    );
    assert_eq!(explicit_spawn.workspace_roots, vec![explicit_root_path]);
    let _ = expect_kind(
        &mut fixture.client,
        FrameKind::AgentStart,
        "projectless explicit-root AgentStart",
    )
    .await;

    for arguments in [
        json!({"parent_project_id": parent.id.0, "branch": "feature/invalid", "base_ref": "--help"}),
        json!({"parent_project_id": parent.id.0, "branch": "feature/blank-name", "name": "   "}),
    ] {
        let (is_error, body) = call_agent_control(
            &fixture,
            &orchestrator.agent_id,
            "tyde_create_workbench",
            arguments,
        )
        .await;
        assert!(is_error, "invalid create unexpectedly succeeded: {body}");
    }
    let (is_error, body) = call_agent_control(&fixture, &orchestrator.agent_id,
        "tyde_create_workbench", json!({
            "parent_project_id": parent.id.0, "branch": "feature/historical", "base_ref": first_commit
        })).await;
    assert!(!is_error, "historical create failed: {body}");
    let historical: Value = serde_json::from_str(&body).expect("historical JSON");
    assert_eq!(historical["roots"][0]["base_commit"], first_commit);
    let historical_root = historical["roots"][0]["worktree_root"]
        .as_str()
        .expect("root");
    assert_eq!(
        git_stdout(Path::new(historical_root), &["rev-parse", "HEAD"]),
        first_commit
    );
    assert!(!Path::new(historical_root).join("second.txt").exists());
    let _ = expect_project_notify(&mut fixture.client, "historical upsert").await;

    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "recovery list failed: {body}");
    let recovery: Value = serde_json::from_str(&body).expect("recovery list JSON");
    assert_eq!(recovery["projects"].as_array().expect("projects").len(), 3);
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_create_workbench",
        json!({
            "parent_project_id": parent.id.0, "branch": "feature/mcp-default"
        }),
    )
    .await;
    assert!(is_error, "duplicate create unexpectedly succeeded: {body}");
    let (is_error, body) = call_agent_control(
        &fixture,
        &orchestrator.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "post-conflict list failed: {body}");
    let post_conflict: Value = serde_json::from_str(&body).expect("post-conflict JSON");
    assert_eq!(
        post_conflict["projects"]
            .as_array()
            .expect("projects")
            .iter()
            .filter(|project| project["branch"] == "feature/mcp-default")
            .count(),
        1
    );
    fixture
        .host_for_test()
        .stop_workflow_watcher_for_test()
        .await
        .unwrap();
    let (is_error, body) = call_agent_control(&fixture, &orchestrator.agent_id, "tyde_create_workbench", json!({"parent_project_id": parent.id.0, "branch": "workflow-publication-error", "action": "create_only"})).await;
    assert!(
        is_error && body.contains("Catalog committed"),
        "MCP must distinguish a durable commit from failed derived work"
    );
    let (_, bootstrap) = fixture.connect_with_bootstrap().await;
    let committed = bootstrap.projects.into_iter().find(|project| matches!(&project.source, ProjectSource::GitWorkbench { branch, .. } if branch.0 == "workflow-publication-error")).expect("durably committed workbench must remain authoritative");
    fixture.relaunch_host_after_kill().await;
    // Restored agents hold their project family until every one of them is
    // reconstructed. None starts before that, and an agent stream opens only
    // once its agent has started, so the first one marks the family free for
    // the removal below.
    let mut replay = None;
    let mut restored = false;
    while replay.is_none() || !restored {
        let env = fixture
            .client
            .next_event()
            .await
            .unwrap()
            .expect("relaunch replay and restored agents");
        match env.kind {
            FrameKind::ProjectOperation => {
                let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
                if matches!(operation.mutation, protocol::ProjectMutation::CreateWorkbench(ref payload) if payload.branch.0 == "workflow-publication-error")
                    && matches!(
                        operation.state,
                        protocol::ProjectOperationState::Committed { .. }
                    )
                {
                    replay = Some(operation);
                }
            }
            FrameKind::AgentBootstrap => restored = true,
            _ => {}
        }
    }
    let replay = replay.expect("durable creation warning replay");
    assert!(
        matches!(replay.state, protocol::ProjectOperationState::Committed { warnings } if warnings.iter().any(|warning| warning.stage == protocol::ProjectOperationStage::Workflow)),
        "restart must retain the actual settled creation warning, not replay clean success"
    );
    fixture
        .host_for_test()
        .stop_workflow_watcher_for_test()
        .await
        .unwrap();
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: committed.id.clone(),
            force: false,
        })
        .await
        .unwrap();
    let mut deleted = false;
    let mut warning = false;
    let mut reported = false;
    while !deleted || !warning || !reported {
        let env = fixture
            .client
            .next_event()
            .await
            .unwrap()
            .expect("post-commit deletion outcome");
        match env.kind {
            FrameKind::ProjectNotify => {
                deleted |= matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(), ProjectNotifyPayload::Delete { project } if project.id == committed.id);
            }
            FrameKind::ProjectOperation => {
                let operation: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
                if matches!(operation.mutation, protocol::ProjectMutation::RemoveWorkbench(payload) if payload.id == committed.id)
                {
                    match operation.state {
                        protocol::ProjectOperationState::Committed { warnings } => {
                            assert!(warnings.iter().any(|warning| warning.stage
                                == protocol::ProjectOperationStage::Workflow));
                            warning = true;
                        }
                        protocol::ProjectOperationState::Failed { .. } => panic!(
                            "derived failure must not turn durable deletion into failed mutation"
                        ),
                        _ => {}
                    }
                }
            }
            FrameKind::CommandError => {
                let error: CommandErrorPayload = env.parse_payload().unwrap();
                assert!(
                    !matches!(error.code, protocol::CommandErrorCode::Conflict),
                    "removal was refused: {}",
                    error.message
                );
                reported |= error.message.contains("Catalog committed")
                    && matches!(error.context, Some(protocol::CommandErrorContext::ProjectMutationCommitted { mutation: protocol::ProjectMutation::RemoveWorkbench(payload), warnings }) if payload.id == committed.id && warnings.iter().any(|warning| warning.stage == protocol::ProjectOperationStage::Workflow));
            }
            _ => {}
        }
    }
    assert!(!expected_worktree_path(repo.path(), "workflow-publication-error").exists());
    eprintln!(
        "PROJECT MUTATION EVIDENCE: stopped real workflow owner reports explicit post-commit MCP/connection errors; catalog create/delete remain authoritative"
    );
}

#[tokio::test]
async fn agent_control_workbenches_enforce_auth_access_and_scope() {
    let repo = init_git_repo("scope-parent");
    let other_repo = init_git_repo("scope-other");
    let mut fixture =
        Fixture::new_with_mock_backend_for_enabled_backends(vec![BackendKind::Codex]).await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let other = create_project(&mut fixture.client, vec![other_repo.path()]).await;
    let removable = create_workbench(&mut fixture.client, &parent, "feature/mcp-remove").await;
    let readonly_removable =
        create_workbench(&mut fixture.client, &parent, "feature/read-only-remove").await;
    let other_workbench =
        create_workbench(&mut fixture.client, &other, "feature/out-of-scope-remove").await;
    let removable_root = PathBuf::from(project_roots(&removable)[0].clone());
    let readonly_removable_root = PathBuf::from(project_roots(&readonly_removable)[0].clone());
    fs::write(removable_root.join("uncommitted.txt"), "discard me\n")
        .expect("write dirty MCP workbench file");

    for (tool, arguments) in [
        ("tyde_move_to_project", json!({"project_id": other.id.0})),
        ("tyde_list_workbenches", json!({})),
        (
            "tyde_create_workbench",
            json!({
                "parent_project_id": parent.id.0, "branch": "feature/no-auth"
            }),
        ),
        (
            "tyde_remove_workbench",
            json!({"project_id": removable.id.0}),
        ),
    ] {
        let (is_error, body) = call_agent_control_optional(&fixture, None, tool, arguments).await;
        assert!(is_error, "unauthenticated {tool} succeeded: {body}");
    }
    assert!(!expected_worktree_path(repo.path(), "feature-no-auth").exists());

    let read_only = spawn_project_caller(
        &mut fixture.client,
        &parent,
        "read-only-workbench-caller",
        BackendAccessMode::ReadOnly,
    )
    .await;
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &read_only.instance_stream,
        "read-only caller idle",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &read_only.agent_id,
        "tyde_list_workbenches",
        json!({}),
    )
    .await;
    assert!(!is_error, "read-only list failed: {body}");
    let (is_error, body) = call_agent_control(
        &fixture,
        &read_only.agent_id,
        "tyde_create_workbench",
        json!({"parent_project_id": parent.id.0, "branch": "feature/read-only"}),
    )
    .await;
    assert!(!is_error, "read-only guidance mode create failed: {body}");
    assert!(expected_worktree_path(repo.path(), "feature-read-only").exists());
    let (is_error, body) = call_agent_control(
        &fixture,
        &read_only.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": readonly_removable.id.0}),
    )
    .await;
    assert!(!is_error, "read-only guidance mode remove failed: {body}");
    assert!(
        !readonly_removable_root.exists(),
        "workbench was not removed"
    );

    let caller = spawn_project_caller(
        &mut fixture.client,
        &parent,
        "scoped-workbench-caller",
        BackendAccessMode::Unrestricted,
    )
    .await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_create_workbench",
        json!({"parent_project_id": other.id.0, "branch": "feature/out-of-scope"}),
    )
    .await;
    assert!(is_error, "out-of-scope create succeeded: {body}");
    assert!(body.contains("outside caller project scope"));
    assert!(!expected_worktree_path(other_repo.path(), "feature-out-of-scope").exists());
    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": other_workbench.id.0}),
    )
    .await;
    assert!(is_error, "out-of-scope remove succeeded: {body}");
    assert!(body.contains("outside caller project scope"));

    let self_caller = spawn_project_caller(
        &mut fixture.client,
        &removable,
        "self-removing-workbench-caller",
        BackendAccessMode::Unrestricted,
    )
    .await;
    // NewAgent precedes startup. Forced removal must move this resident
    // back to the parent, which the actor rejects until it is ready.
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &self_caller.instance_stream,
        "workbench resident idle before removal",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &self_caller.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": removable.id.0}),
    )
    .await;
    assert!(is_error, "self workbench remove succeeded: {body}");
    assert!(body.contains("caller's active workbench"));

    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": removable.id.0}),
    )
    .await;
    assert!(is_error, "safe dirty remove succeeded: {body}");
    assert!(body.contains("?? uncommitted.txt"));
    assert!(removable_root.join("uncommitted.txt").exists());

    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": removable.id.0, "force": true}),
    )
    .await;
    assert!(!is_error, "scoped removal must move the idle resident");
    let removed: Value = serde_json::from_str(&body).expect("remove JSON");
    assert_eq!(removed["project_id"], removable.id.0);
    assert_eq!(removed["removed"], true);
    let deleted: ProjectNotifyPayload = expect_kind(
        &mut fixture.client,
        FrameKind::ProjectNotify,
        "MCP workbench delete",
    )
    .await
    .parse_payload()
    .expect("parse MCP workbench delete");
    assert!(
        matches!(deleted, ProjectNotifyPayload::Delete { project } if project.id == removable.id)
    );

    let busy = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Moving child",
            MockScript::one(MockTurn::gated_text("Child working before move", &busy)),
        )
        .await;
    let (failed, _) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_spawn_agent",
        json!({
            "name": "Moving child", "prompt": "Work for the parent", "backend_kind": "codex"
        }),
    )
    .await;
    assert!(!failed, "spawn controlled child");
    let child = expect_kind(&mut fixture.client, FrameKind::NewAgent, "moving child")
        .await
        .parse_payload::<NewAgentPayload>()
        .unwrap();
    let child_start = fixture::next_logical_frame_matching_on(
        &mut fixture.client,
        "moving child registered session",
        |env| {
            env.stream == child.instance_stream
                && env.kind == FrameKind::AgentStart
                && env
                    .parse_payload::<AgentStartPayload>()
                    .unwrap()
                    .session_id
                    .is_some()
        },
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(child_start.agent_id, child.agent_id);
    drop(reservation);
    busy.wait_until_entered().await;
    let (failed, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_move_to_project",
        json!({
            "agent_id": child.agent_id.0, "project_id": other_workbench.id.0
        }),
    )
    .await;
    assert!(
        failed && body.contains("finished"),
        "controlled move must preserve the idle boundary"
    );
    busy.release_one();
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &child.instance_stream,
        "child idle",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;
    for (moving_caller, target) in [
        (None, &child.agent_id),
        (Some(&read_only.agent_id), &child.agent_id),
        (Some(&child.agent_id), &caller.agent_id),
        (Some(&caller.agent_id), &read_only.agent_id),
    ] {
        let (failed, _) = call_agent_control_optional(
            &fixture,
            moving_caller,
            "tyde_move_to_project",
            json!({
                "agent_id": target.0, "project_id": other_workbench.id.0
            }),
        )
        .await;
        assert!(
            failed,
            "move must authenticate and retain control ownership, even for top-level ordinary Agents"
        );
    }
    let (failed, _) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_move_to_project",
        json!({
            "agent_id": child.agent_id.0, "project_id": "missing-project"
        }),
    )
    .await;
    assert!(
        failed,
        "authorized control cannot create a missing destination"
    );
    let (_, before) = fixture.connect_with_bootstrap().await;
    let before = before
        .agents
        .iter()
        .find(|entry| entry.agent_id == child.agent_id)
        .unwrap();
    assert_eq!(
        before.project_id,
        Some(parent.id.clone()),
        "denied moves must not mutate assignment"
    );
    assert_eq!(
        before.tyde_permissions,
        protocol::AgentTydePermissions::Agent
    );
    let (mut observer, bootstrap) = fixture.connect_with_bootstrap().await;
    let observer_child = &bootstrap
        .agents
        .iter()
        .find(|agent| agent.agent_id == child.agent_id)
        .expect("observer knows the controlled child")
        .instance_stream;
    // A live-move assertion needs an attached subscriber, not just a completed
    // handshake: replay admission may still be waiting on another snapshot.
    fixture::next_frame_matching_on(
        &mut observer,
        "observer child attached before live move",
        |env| env.kind == FrameKind::AgentBootstrap && &env.stream == observer_child,
    )
    .await;
    eprintln!("CROSS-PROJECT CHILD MOVE: observer child bootstrap completed before movement");
    for destination in [Some(&other), Some(&other_workbench), None] {
        let project_id = destination.map(|project| project.id.clone());
        let roots = destination.map_or_else(|| project_roots(&other_workbench), project_roots);
        let (failed, body) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_move_to_project",
            json!({
                "agent_id": child.agent_id.0, "project_id": project_id
            }),
        )
        .await;
        eprintln!(
            "CROSS-PROJECT CHILD MOVE: destination_assigned={} succeeded={}",
            project_id.is_some(),
            !failed
        );
        assert!(
            !failed,
            "an owned child must be movable across project boundaries"
        );
        let result: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            result["entry_scheduled"], false,
            "controlled idle moves must not create an automatic turn"
        );
        let moved = expect_kind(
            &mut fixture.client,
            FrameKind::AgentProjectChanged,
            "controlled child move",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(moved.agent_id, child.agent_id);
        assert_eq!(moved.project_id, project_id);
        assert_eq!(moved.workspace_roots, roots);
        assert!(
            moved.session_id == child_start.session_id,
            "child conversation is preserved"
        );
        assert_eq!(moved.parent_agent_id, Some(caller.agent_id.clone()));
        assert_eq!(
            moved.tyde_permissions,
            protocol::AgentTydePermissions::Agent
        );
        let broadcast = expect_kind(
            &mut observer,
            FrameKind::AgentProjectChanged,
            "controlled child move observer",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(broadcast.project_id, project_id);
        assert_eq!(broadcast.workspace_roots, roots);
        fixture
            .mock_by_id(&child.agent_id)
            .await
            .enqueue(MockTurn::workspace_roots())
            .await;
        let (failed, _) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_send_agent_message",
            json!({
                "agent_id": child.agent_id.0, "message": "Report the effective workspace"
            }),
        )
        .await;
        assert!(
            !failed,
            "cross-project child remains controllable by its parent"
        );
        // The launch client's buffered bootstrap can still contain an earlier turn.
        // This observer consumed its bootstrap before moving and now sees only live reports.
        let turn = fixture::finish_turn_on(&mut observer, observer_child).await;
        let reported = turn
            .chat_events()
            .into_iter()
            .find_map(|event| match event {
                protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                _ => None,
            })
            .expect("child workspace report");
        let reported: Vec<String> = serde_json::from_str(&reported).unwrap();
        assert_eq!(
            reported, roots,
            "controlled child execution must use destination roots"
        );
        let (_, state) = fixture.connect_with_bootstrap().await;
        let saved = state
            .sessions
            .iter()
            .find(|saved| Some(&saved.id) == child_start.session_id.as_ref())
            .unwrap();
        assert_eq!(saved.project_id, project_id);
        assert_eq!(saved.workspace_roots, roots);
        let parent_state = state
            .agents
            .iter()
            .find(|entry| entry.agent_id == caller.agent_id)
            .unwrap();
        assert_eq!(parent_state.project_id, Some(parent.id.clone()));
        assert_eq!(
            parent_state.tyde_permissions,
            protocol::AgentTydePermissions::Agent
        );
    }
    let caller_stream = caller.instance_stream.clone();
    for (role, destination) in [
        (protocol::AgentTydePermissions::Orchestrator, &other),
        (protocol::AgentTydePermissions::Root, &parent),
    ] {
        fixture
            .client
            .set_agent_tyde_permissions(&caller_stream, role, None)
            .await
            .unwrap();
        expect_kind(
            &mut fixture.client,
            FrameKind::AgentTydePermissionsChanged,
            "human-assigned move authority",
        )
        .await;
        let (failed, _) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_move_to_project",
            json!({
                "agent_id": read_only.agent_id.0, "project_id": destination.id.0
            }),
        )
        .await;
        assert!(
            !failed,
            "explicit higher role must retain existing host-wide agent scope"
        );
        let moved = expect_kind(
            &mut fixture.client,
            FrameKind::AgentProjectChanged,
            "higher role move",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(moved.project_id, Some(destination.id.clone()));
        assert_eq!(
            moved.tyde_permissions,
            protocol::AgentTydePermissions::Agent
        );
    }
    fixture
        .client
        .set_agent_tyde_permissions(&caller_stream, protocol::AgentTydePermissions::Agent, None)
        .await
        .unwrap();
    expect_kind(
        &mut fixture.client,
        FrameKind::AgentTydePermissionsChanged,
        "restored ordinary role",
    )
    .await;
    let (failed, _) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_move_to_project",
        json!({
            "agent_id": read_only.agent_id.0, "project_id": other.id.0
        }),
    )
    .await;
    assert!(
        failed,
        "a move must not retain authority after human role revocation"
    );
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: other_workbench.id.clone(),
            force: false,
        })
        .await
        .unwrap();
    let mut child_relocated = false;
    next_frame_matching_on(
        &mut fixture.client,
        "child leaves the removed workspace for its parent project",
        |env| {
            assert_ne!(
                env.kind,
                FrameKind::AgentClosed,
                "removal must not close agents"
            );
            if env.kind == FrameKind::AgentProjectChanged {
                let start: AgentStartPayload = env.parse_payload().unwrap();
                if start.agent_id == child.agent_id {
                    assert_eq!(start.project_id.as_ref(), Some(&other.id));
                    assert_eq!(start.workspace_roots, project_roots(&other));
                    child_relocated = true;
                }
            }
            env.kind == FrameKind::ProjectNotify
                && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                    ProjectNotifyPayload::Delete { project } if project.id == other_workbench.id)
        },
    )
    .await;
    assert!(
        child_relocated,
        "the child moves before its workspace is deleted"
    );
    let (_, state) = fixture.connect_with_bootstrap().await;
    assert!(
        state
            .agents
            .iter()
            .any(|entry| entry.agent_id == child.agent_id
                && entry.project_id.as_ref() == Some(&other.id)),
        "removing the child's workspace keeps it running in the parent project"
    );
    assert!(
        state
            .agents
            .iter()
            .any(|entry| entry.agent_id == caller.agent_id),
        "removing the child's workspace must not close its parent in another project"
    );
}

#[tokio::test]
async fn agent_control_multi_root_preflight_and_removed_spawn_are_atomic() {
    let first = init_git_repo("multi-first");
    let second = init_git_repo("multi-second");
    git(first.path(), &["branch", "first-only-base"]);
    let mut fixture = Fixture::new().await;
    let parent = create_project(&mut fixture.client, vec![first.path(), second.path()]).await;
    let caller = spawn_project_caller(
        &mut fixture.client,
        &parent,
        "multi-root-caller",
        BackendAccessMode::Unrestricted,
    )
    .await;
    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_create_workbench",
        json!({
            "parent_project_id": parent.id.0,
            "branch": "feature/multi-fail",
            "base_ref": "first-only-base"
        }),
    )
    .await;
    assert!(
        is_error,
        "multi-root preflight unexpectedly succeeded: {body}"
    );
    assert!(body.contains(&second.path().display().to_string()));
    for root in [first.path(), second.path()] {
        assert!(!expected_worktree_path(root, "feature-multi-fail").exists());
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/feature/multi-fail",
            ])
            .status()
            .expect("git show-ref");
        assert!(!output.success());
    }
    assert_no_project_upsert(&mut fixture.client, "rejecting multi-root preflight").await;

    let removable = create_workbench(&mut fixture.client, &parent, "feature/removed").await;
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: removable.id.clone(),
            force: false,
        })
        .await
        .expect("remove workbench");
    let ProjectNotifyPayload::Delete { project } =
        expect_project_notify(&mut fixture.client, "removed workbench delete").await
    else {
        panic!("expected workbench delete")
    };
    assert_eq!(project.id, removable.id);
    let (is_error, body) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_spawn_agent",
        json!({
            "project_id": removable.id.0,
            "prompt": "must not register",
            "backend_kind": "codex"
        }),
    )
    .await;
    assert!(is_error, "spawn into removed workbench succeeded: {body}");
    assert!(body.contains("missing project"));
    assert_no_new_agent(&mut fixture.client, "rejecting removed-workbench spawn").await;

    let shared = init_git_repo("shared-common-directory");
    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    git(
        shared.path(),
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let linked_registration = git_stdout(shared.path(), &["worktree", "list", "--porcelain"]);
    let linked_project = create_project(&mut fixture.client, vec![shared.path(), &linked]).await;
    for attempt in 0..2 {
        fixture
            .client
            .workbench_create(WorkbenchCreatePayload {
                parent_project_id: linked_project.id.clone(),
                branch: GitBranchName("shared-claim".into()),
                name: "Shared claim".into(),
            })
            .await
            .unwrap();
        let error = expect_command_error(
            &mut fixture.client,
            "linked roots rejected before ownership writes",
        )
        .await;
        assert_eq!(
            git_stdout(shared.path(), &["worktree", "list", "--porcelain"]),
            linked_registration,
            "preflight must preserve existing linked registrations and permit the same explicit request again"
        );
        assert!(
            git_stdout(
                shared.path(),
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/tyde/workbench-creation/",
                    "refs/heads/shared-claim"
                ]
            )
            .is_empty(),
            "unsupported shared branch ownership must never acquire refs"
        );
        assert!(!expected_worktree_path(shared.path(), "shared-claim").exists());
        assert!(!expected_worktree_path(&linked, "shared-claim").exists());
        assert_eq!(
            error.code,
            CommandErrorCode::InvalidInput,
            "linked-root attempt {attempt}"
        );
        assert!(error.message.contains("distinct Git common directories"));
    }
}

#[tokio::test]
async fn workbench_creation_bindings_and_removal_are_resource_scoped() {
    let repo = init_git_repo("remove-spawn-race");
    let mut fixture = Fixture::new_with_settings_file(&json!({"settings": {
        "enabled_backends": ["codex"], "default_backend": "codex",
        "review": {"enabled": true, "aspects": {
            "correctness": {"name": "Correctness", "instructions": "Review product correctness", "enabled": true}
        }}
    }}).to_string()).await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let caller = spawn_project_caller(
        &mut fixture.client,
        &parent,
        "remove-spawn-race-caller",
        BackendAccessMode::Unrestricted,
    )
    .await;
    let entry_gate = MockGateHandle::new();
    let entry_launch = fixture
        .reserve_next_mock_launch(
            "Sibling entrant",
            MockScript::one(MockTurn::gated_text("Ready to enter", &entry_gate))
                .then(MockTurn::text("Settled in sibling")),
        )
        .await;
    let entrant = spawn_project_caller(
        &mut fixture.client,
        &parent,
        "Sibling entrant",
        BackendAccessMode::Unrestricted,
    )
    .await;
    entry_gate.wait_until_entered().await;
    drop(entry_launch);
    let workbench = create_workbench(&mut fixture.client, &parent, "feature/remove-spawn").await;
    let (author_agent, author_start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Sibling review author".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(workbench.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&workbench),
                prompt: "Review author".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    fixture.finish_turn(&author_agent).await;
    let author = author_agent.new_agent;
    assert!(
        author_start.session_id.is_some(),
        "author native session established"
    );
    let (failed, body) = call_agent_control(
        &fixture,
        &author.agent_id,
        "tyde_preview_review",
        json!({"mode": "single_reviewer"}),
    )
    .await;
    assert!(!failed, "native-fork review preview must succeed");
    let plan: protocol::ReviewPlan = serde_json::from_str(&body).expect("typed review plan");
    assert!(
        plan.unavailable_reason.is_none(),
        "native-fork review must be available"
    );
    assert_eq!(plan.aspects.len(), 1);
    assert_eq!(plan.assignments.len(), 1);
    let assignment = &plan.assignments[0];
    assert!(
        matches!(
            &plan.fork_capability,
            protocol::ReviewForkCapability::Supported { session_id, backend_kind, .. }
                if Some(session_id) == author_start.session_id.as_ref()
                    && *backend_kind == BackendKind::Codex
        ),
        "author native session must be resumable"
    );
    assert!(
        assignment.fork_from_session_id == author_start.session_id,
        "review must fork the established author session"
    );
    assert_eq!(
        assignment.target,
        protocol::ReviewReviewerTarget::ForkCurrentAgent
    );
    assert_eq!(assignment.backend_kind, BackendKind::Codex);
    assert!(
        assignment.aspects == plan.aspects,
        "native-fork reviewer must use the canonical aspect"
    );
    eprintln!(
        "CATALOG BINDING EVIDENCE: canonical aspect enabled; idle author resumable; native-fork assignment validated"
    );
    let workbench_root = Path::new(&workbench.root_paths()[0].0).to_owned();
    fs::write(workbench_root.join("README.md"), "Review sibling changes\n").unwrap();
    let (creation_reached, creation_release) = fixture
        .host_for_test()
        .hold_next_workbench_creation_for_test()
        .await;
    let (mut creator, _) = fixture.connect_with_bootstrap().await;
    creator
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature/held-creation".into()),
            name: "Held sibling creation".into(),
        })
        .await
        .unwrap();
    creation_reached
        .await
        .expect("real sibling Git creation reached");
    assert!(expected_worktree_path(repo.path(), "feature-held-creation").exists());
    eprintln!("CATALOG BINDING EVIDENCE: sibling creation held after real Git worktree-add");

    let (failed, body) = call_agent_control(
        &fixture,
        &author.agent_id,
        "tyde_review",
        json!({"request_id": "sibling-create-review", "mode": "single_reviewer"}),
    )
    .await;
    assert!(
        !failed,
        "sibling review request must succeed during creation; catalog_conflict={}",
        body.contains("being removed or mutated by an admitted operation")
    );
    let result: Value = serde_json::from_str(&body).unwrap();
    let review_id: protocol::ReviewId =
        serde_json::from_value(result["review_id"].clone()).expect("review identity");
    fixture
        .client
        .review_subscribe(&review_id, protocol::ReviewSubscribePayload::default())
        .await
        .expect("subscribe to held-create review result");
    let review = next_frame_matching_on(&mut fixture.client, "held-create review result", |env| {
        env.kind == FrameKind::ReviewBootstrap
            && env
                .parse_payload::<protocol::ReviewBootstrapPayload>()
                .is_ok_and(|payload| payload.review.id == review_id)
    })
    .await
    .parse_payload::<protocol::ReviewBootstrapPayload>()
    .expect("typed review result")
    .review;
    let catalog_conflict =
        review.ai_reviewer.error.as_deref().is_some_and(|error| {
            error.contains("being removed or mutated by an admitted operation")
        });
    eprintln!(
        "CATALOG BINDING EVIDENCE: held-create review completed={}; catalog_conflict={catalog_conflict}",
        result["status"] == "completed"
            && review.ai_reviewer.status == protocol::ReviewAiReviewerStatus::Completed
    );
    assert!(
        result["status"] == "completed"
            && review.ai_reviewer.status == protocol::ReviewAiReviewerStatus::Completed,
        "native-fork review of an existing sibling must complete before creation is released; catalog_conflict={catalog_conflict}"
    );
    assert!(review.ai_reviewer.error.is_none());
    let (_, snapshot) = fixture.connect_with_bootstrap().await;
    assert!(snapshot.agents.iter().any(|agent| {
        agent.name == "Review: Fork current agent"
            && agent.parent_agent_id.as_ref() == Some(&author.agent_id)
            && agent.project_id.as_ref() == Some(&workbench.id)
            && agent.workspace_roots == project_roots(&workbench)
    }));
    eprintln!(
        "CATALOG BINDING EVIDENCE: native-fork reviewer registered in existing sibling before creation release"
    );

    let (binding_gate, _, _) = fixture
        .host_for_test()
        .install_next_agent_creation_reply_test_gate()
        .await;
    let auth = fixture.agent_control_caller(&caller.agent_id).await;
    let target = workbench.id.clone();
    let child = tokio::spawn(async move {
        call_agent_control_request(
            auth.url,
            Some(auth.authorization.strip_prefix("Bearer ").unwrap().to_owned()),
            "tyde_spawn_agent".into(),
            json!({"project_id": target.0, "name": "Sibling concurrent child", "prompt": "Ready", "backend_kind": "codex"}),
        )
        .await
    });
    binding_gate.wait_until_entered().await;
    creator
        .project_rename(protocol::ProjectRenamePayload {
            id: parent.id.clone(),
            name: "Must remain protected".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        expect_command_error(&mut creator, "mutation during held creation")
            .await
            .code,
        CommandErrorCode::Conflict
    );
    creator
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature/conflicting-creation".into()),
            name: "Must remain protected".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        expect_command_error(&mut creator, "second creation during held creation")
            .await
            .code,
        CommandErrorCode::Conflict
    );
    creation_release.send(()).expect("release actual creation");
    let ProjectNotifyPayload::Upsert {
        project: first_sibling,
    } = expect_project_notify(&mut creator, "first sibling committed").await
    else {
        panic!("created sibling must publish")
    };
    let second_sibling = create_workbench(&mut creator, &parent, "feature/binding-first").await;
    creator
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: false,
        })
        .await
        .unwrap();
    assert_eq!(
        expect_command_error(&mut creator, "removal during held binding")
            .await
            .code,
        CommandErrorCode::Conflict
    );
    assert!(workbench_root.exists());
    eprintln!(
        "CATALOG BINDING EVIDENCE: creation admitted with sibling binding held; mutation/removal conflicts preserved"
    );
    binding_gate.release_one();
    let (failed, body) = child.await.expect("sibling spawn completed");
    assert!(!failed, "sibling spawn must succeed during creation");
    let result: Value = serde_json::from_str(&body).unwrap();
    let (_, snapshot) = fixture.connect_with_bootstrap().await;
    assert!(snapshot.agents.iter().any(|agent| {
        Some(agent.agent_id.0.as_str()) == result["agent_id"].as_str()
            && agent.project_id.as_ref() == Some(&workbench.id)
            && agent.workspace_roots == project_roots(&workbench)
    }));
    eprintln!(
        "CATALOG BINDING EVIDENCE: direct spawn registered in existing sibling after reverse-order creation"
    );
    git(&workbench_root, &["restore", "README.md"]);
    let mut entrant_viewer = std::mem::replace(&mut fixture.client, creator);
    let hook = fixture.install_workbench_remove_test_hook();
    let (mut remove_client, _) = fixture.connect_with_bootstrap().await;
    remove_client
        .workbench_remove(WorkbenchRemovePayload {
            id: workbench.id.clone(),
            force: false,
        })
        .await
        .expect("send concurrent remove");
    (hook.wait_until_reached()).await;

    let third_sibling =
        create_workbench(&mut fixture.client, &parent, "feature/removal-in-flight").await;
    assert!(expected_worktree_path(repo.path(), "feature-removal-in-flight").exists());
    let (failed, _) = call_agent_control(
        &fixture,
        &entrant.agent_id,
        "tyde_move_to_project",
        json!({"project_id": third_sibling.id.0}),
    )
    .await;
    assert!(!failed, "entry into the new sibling must schedule");
    entry_gate.release_one();
    fixture::next_logical_frame_matching_on(
        &mut fixture.client,
        "scheduled sibling entry while removal is held",
        |env| {
            if env.kind == FrameKind::AgentError && env.stream == entrant.instance_stream {
                panic!("scheduled sibling entry failed while removal is held");
            }
            env.kind == FrameKind::AgentProjectChanged
                && env.parse_payload::<AgentStartPayload>().is_ok_and(|start| {
                    start.agent_id == entrant.agent_id
                        && start.project_id.as_ref() == Some(&third_sibling.id)
                        && start.workspace_roots == project_roots(&third_sibling)
                })
        },
    )
    .await;
    // Entry continues automatically; the sibling can be removed once it settles.
    fixture::next_chat_event_matching_on(
        &mut entrant_viewer,
        &entrant.instance_stream,
        "entrant continuation in the new sibling",
        |event| matches!(event, protocol::ChatEvent::StreamEnd(end) if end.message.content == "Settled in sibling"),
    )
    .await;
    fixture::next_chat_event_matching_on(
        &mut entrant_viewer,
        &entrant.instance_stream,
        "entrant settles in the new sibling",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;

    let removal_message = format!("Workbench {:?} is being removed", workbench.name);

    let caller_auth = fixture.agent_control_caller(&caller.agent_id).await;
    let bearer = caller_auth
        .authorization
        .strip_prefix("Bearer ")
        .expect("bearer credential")
        .to_owned();
    let url = fixture.agent_control_http_url().await;
    let project_id = workbench.id.0.clone();
    let spawn_task = tokio::spawn(async move {
        call_agent_control_request(
            url,
            Some(bearer),
            "tyde_spawn_agent".to_owned(),
            json!({
                "project_id": project_id,
                "prompt": "race removal",
                "backend_kind": "codex"
            }),
        )
        .await
    });
    hook.wait_until_spawn_waiting().await;
    let (is_error, body) = spawn_task.await.expect("spawn task join");
    assert!(is_error, "spawn must reject while removal is still held");
    assert!(
        body.contains(&removal_message),
        "binding admission must identify the held removal"
    );
    hook.resume();

    let mut relocated = 0;
    next_frame_matching_on(&mut fixture.client, "concurrent remove winner", |env| {
        if env.kind == FrameKind::AgentProjectChanged {
            let start: AgentStartPayload = env.parse_payload().unwrap();
            assert_eq!(start.project_id.as_ref(), Some(&parent.id));
            relocated += 1;
            return false;
        }
        assert_ne!(
            env.kind,
            FrameKind::NewAgent,
            "losing concurrent spawn must not register"
        );
        env.kind == FrameKind::ProjectNotify
            && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                ProjectNotifyPayload::Delete { project } if project.id == workbench.id)
    })
    .await;
    assert!(
        relocated > 0,
        "workbench agents move to the parent before Delete"
    );
    assert_no_new_agent(
        &mut fixture.client,
        "verifying losing concurrent spawn did not register",
    )
    .await;
    drop(hook);
    eprintln!(
        "CATALOG BINDING EVIDENCE: held removal rejected MCP spawn; removal completed without losing spawn registration"
    );
    for sibling in [first_sibling, second_sibling, third_sibling] {
        fixture
            .client
            .workbench_remove(WorkbenchRemovePayload {
                id: sibling.id.clone(),
                force: false,
            })
            .await
            .unwrap();
        next_frame_matching_on(&mut fixture.client, "sibling cleanup", |env| {
            if env.kind == FrameKind::AgentProjectChanged {
                let start: AgentStartPayload = env.parse_payload().unwrap();
                assert_eq!(start.project_id.as_ref(), Some(&parent.id));
                return false;
            }
            env.kind == FrameKind::ProjectNotify
                && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                    ProjectNotifyPayload::Delete { project } if project.id == sibling.id)
        })
        .await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_continuation_cannot_revoke_a_workbench_restart_boundary() {
    use server::backend::mock::MockResumeLaunch;
    for finishes_while_stopping in [false, true] {
        let repo = init_git_repo("entry-native-continuation");
        let mut fixture =
            Fixture::new_with_mock_backend_for_enabled_backends(vec![BackendKind::Codex]).await;
        fixture
            .host_for_test()
            .set_session_schema_ready_for_test(BackendKind::Codex)
            .await;
        let write = fixture
            .client
            .replace_setting(
                "/workbenches/engine",
                protocol::WorkbenchEngine::Bubblewrap,
                protocol::WorkbenchEngine::Native,
            )
            .await
            .unwrap();
        let applied = next_frame_matching_on(&mut fixture.client, "select restart engine", |env| {
            env.kind == FrameKind::SettingsWriteResult
                && env
                    .parse_payload::<protocol::SettingsWriteResultPayload>()
                    .unwrap()
                    .write_id
                    == write
        })
        .await
        .parse_payload::<protocol::SettingsWriteResultPayload>()
        .unwrap();
        assert!(applied.applied, "Bubblewrap engine must be selected");
        let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
        let initial = MockGateHandle::new();
        let provider = MockGateHandle::new();
        let shutdown = MockGateHandle::new();
        let source_finished = MockGateHandle::new();
        let destination = MockGateHandle::new();
        let goal = protocol::NativeGoal {
            objective: "Finish in the assigned workbench".to_owned(),
            status: protocol::GoalStatus::Active,
            token_budget: None,
            tokens_used: None,
            time_used_seconds: None,
        };
        let reservation = fixture
            .reserve_next_mock_launch(
                "Native entry",
                MockScript::one(
                    MockTurn::entry_then_provider_turn(
                        &initial,
                        &provider,
                        finishes_while_stopping.then_some(&source_finished),
                    )
                    .starting_with_goal(goal.clone()),
                )
                .with_shutdown_gate(&shutdown)
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::gated_launch_binding(&destination),
                ))),
            )
            .await;
        let (agent, start) = fixture
            .spawn_with(SpawnAgentPayload {
                launch_context: protocol::AgentLaunchContext::Standard,
                name: Some("Native entry".to_owned()),
                custom_agent_id: None,
                parent_agent_id: None,
                project_id: Some(parent.id.clone()),
                params: SpawnAgentParams::New {
                    workspace_roots: project_roots(&parent),
                    prompt: "Enter the workbench".to_owned(),
                    images: None,
                    backend_kind: BackendKind::Codex,
                    launch_profile_id: None,
                    cost_hint: None,
                    access_mode: BackendAccessMode::Unrestricted,
                    session_settings: None,
                },
            })
            .await;
        drop(reservation);
        initial.wait_until_entered().await;
        let grant = fixture
            .host_for_test()
            .install_project_entry_grant_test_gate(start.agent_id.clone());
        let (failed, created) = call_agent_control(
            &fixture,
            &start.agent_id,
            "tyde_create_workbench",
            json!({
                "parent_project_id": parent.id, "branch": "feature/goal-entry", "action": "enter"
            }),
        )
        .await;
        assert!(!failed, "self entry must schedule");
        let created: Value = serde_json::from_str(&created).expect("created workbench");
        let workbench = ProjectId(created["project_id"].as_str().unwrap().to_owned());
        assert_eq!(created["entry_scheduled"], true);
        initial.release_one();
        grant.wait_until_entered().await;
        provider.wait_until_entered().await;
        fixture
            .next_chat_event_matching(&agent, "provider began before grant", |event| {
                matches!(event, protocol::ChatEvent::StreamDelta(delta) if delta.text == "Source goal continuation")
            })
            .await;
        grant.release_one();
        shutdown.wait_until_entered().await;
        let (_, before) = fixture.connect_with_bootstrap().await;
        let source = before
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap();
        assert_eq!(source.project_id, Some(parent.id.clone()));
        assert!(source.session_id == start.session_id);
        provider.release_one();
        if finishes_while_stopping {
            source_finished.wait_until_entered().await;
            source_finished.release_one();
        }
        shutdown.release_one();
        let source_end = fixture
            .next_chat_event_matching(&agent, "source response settled before entry", |event| {
                matches!(event, protocol::ChatEvent::StreamEnd(end) if end.message.content == "Source goal continuation")
            })
            .await;
        let protocol::ChatEvent::StreamEnd(source_end) = source_end else {
            unreachable!()
        };
        assert!(
            source_end
                .message
                .reasoning
                .as_ref()
                .is_some_and(|reasoning| reasoning.text == "Source continuation reasoning")
        );
        let declared: Vec<_> = source_end
            .message
            .tool_calls
            .iter()
            .map(|tool| tool.tool_call_id.as_str())
            .collect();
        if finishes_while_stopping {
            assert!(declared.is_empty());
        } else {
            assert_eq!(declared, ["source-command"]);
            let completed = fixture
                .next_chat_event_matching(&agent, "backend cancels its open tool", |event| {
                    matches!(event, protocol::ChatEvent::ToolExecutionCompleted(done) if done.tool_call_id == "source-command")
                })
                .await;
            assert!(matches!(
                completed,
                protocol::ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
                    outcome: protocol::ToolExecutionOutcome::Cancelled { message },
                    ..
                }) if message == "mock backend session closed"
            ));
        }
        let moved = expect_kind(
            &mut fixture.client,
            FrameKind::AgentProjectChanged,
            "native goal entry",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(moved.project_id, Some(workbench.clone()));
        assert!(moved.session_id == start.session_id);
        assert_eq!(moved.tyde_permissions, start.tyde_permissions);
        destination.wait_until_entered().await;
        destination.release_one();
        let turn = fixture.finish_turn(&agent).await;
        assert!(
            turn.chat_events().iter().any(|event| matches!(event,
                protocol::ChatEvent::StreamEnd(end) if end.message.content.contains("project=")
            )),
            "same session must continue in its destination"
        );
        let (mut replay_client, after) = fixture.connect_with_bootstrap().await;
        let replay_stream = &after
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap()
            .instance_stream;
        let replay = next_frame_matching_on(
            &mut replay_client,
            "source response survives reattach",
            |env| env.kind == FrameKind::AgentBootstrap && &env.stream == replay_stream,
        )
        .await
        .parse_payload::<protocol::AgentBootstrapPayload>()
        .unwrap();
        let source_responses: Vec<_> =
            replay
                .events
                .iter()
                .filter_map(|event| match event {
                    protocol::AgentBootstrapEvent::ChatEvent(protocol::ChatEvent::StreamEnd(
                        end,
                    )) if end.message.content == "Source goal continuation" => Some(&end.message),
                    _ => None,
                })
                .collect();
        assert_eq!(
            source_responses.len(),
            1,
            "source response must replay exactly once"
        );
        assert!(
            source_responses[0]
                .reasoning
                .as_ref()
                .is_some_and(|reasoning| reasoning.text == "Source continuation reasoning")
        );
        let cancellations: Vec<_> = replay
            .events
            .iter()
            .filter_map(|event| match event {
                protocol::AgentBootstrapEvent::ChatEvent(
                    protocol::ChatEvent::OperationCancelled(cancelled),
                ) => Some(cancelled.message.as_str()),
                _ => None,
            })
            .collect();
        let tool_outcomes: Vec<_> = replay
            .events
            .iter()
            .filter_map(|event| match event {
                protocol::AgentBootstrapEvent::ChatEvent(
                    protocol::ChatEvent::ToolExecutionCompleted(done),
                ) if done.tool_call_id == "source-command" => Some(&done.outcome),
                _ => None,
            })
            .collect();
        if finishes_while_stopping {
            assert!(cancellations.is_empty(), "{cancellations:?}");
            assert!(tool_outcomes.is_empty());
        } else {
            assert_eq!(cancellations, ["mock backend session closed"]);
            assert_eq!(
                tool_outcomes,
                [&protocol::ToolExecutionOutcome::Cancelled {
                    message: "mock backend session closed".to_owned()
                }]
            );
        }
        let saved = after
            .sessions
            .iter()
            .find(|session| Some(&session.id) == start.session_id.as_ref())
            .unwrap();
        assert_eq!(saved.project_id, Some(workbench.clone()));
        assert_eq!(saved.workspace_roots, moved.workspace_roots);
        fixture.client.close_agent(&agent.stream).await.unwrap();
        expect_kind(&mut fixture.client, FrameKind::AgentClosed, "entry cleanup").await;
        fixture
            .client
            .workbench_remove(WorkbenchRemovePayload {
                id: workbench,
                force: false,
            })
            .await
            .unwrap();
        expect_project_notify(&mut fixture.client, "workbench cleanup").await;
    }
}

#[tokio::test]
async fn agent_enters_its_workbench_at_turn_boundary_and_reviews_that_project() {
    let repo = init_git_repo("self-entry");
    let extra = init_git_repo("self-entry-extra");
    let unrelated_repo = init_git_repo("unrelated-entry");
    let mut fixture =
        Fixture::new_with_mock_backend_for_enabled_backends(vec![BackendKind::Codex]).await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let parent = create_project(&mut fixture.client, vec![repo.path(), extra.path()]).await;
    let unrelated = create_project(&mut fixture.client, vec![unrelated_repo.path()]).await;
    let config_url = fixture.config_mcp_http_url().await;
    for (name, arguments) in [
        (
            "tyde_config_upsert_review_aspect",
            json!({"aspect": {
                "name": "Workspace", "description": "Workspace ownership", "instructions": "Review the frozen changes", "enabled": true
            }}),
        ),
        (
            "tyde_config_set_setting",
            json!({"setting": {"setting": "review_team", "team": {"layout": "per_reviewer", "reviewers": [
                {"id": "entry-reviewer", "name": "Entry", "target": {"kind": "explicit", "backend_kind": "codex", "session_settings": {}}}
            ]}}}),
        ),
    ] {
        let (failed, _) =
            call_agent_control_request(config_url.clone(), None, name.to_owned(), arguments).await;
        assert!(!failed, "entry review configuration failed");
    }
    let controller_reservation = fixture
        .reserve_next_mock_launch("Entry controller", MockScript::one(MockTurn::text("Ready")))
        .await;
    let (controller, controller_start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Entry controller".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&parent),
                prompt: "Control the diagnostic flow".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    drop(controller_reservation);
    fixture.finish_turn(&controller).await;
    let initial = MockGateHandle::new();
    let continued = MockGateHandle::new();
    let shutdown = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Entering worker",
            MockScript::one(MockTurn::held_text("Active turn before MCP cancellation"))
                .then(MockTurn::held_text(
                    "Active turn before configuration cancellation",
                ))
                .then(MockTurn::async_question_request(
                    "entry-unanswered-question",
                    &initial,
                ))
                .with_mid_turn_steering()
                .with_shutdown_gate(&shutdown)
                .with_user_bubbles(),
        )
        .await;
    let (agent, start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Entering worker".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&parent),
                prompt: "Work in an isolated workbench".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    fixture
        .next_chat_event_matching(&agent, "first held turn active", |event| {
            matches!(event, protocol::ChatEvent::TypingStatusChanged(true))
        })
        .await;
    let auth = fixture
        .agent_control_caller(&controller_start.agent_id)
        .await;
    let bearer = auth
        .authorization
        .strip_prefix("Bearer ")
        .expect("controller credential")
        .to_owned();
    for (url, name, global) in [
        (
            fixture.agent_control_http_url().await,
            "tyde_send_agent_message",
            true,
        ),
        (config_url.clone(), "tyde_config_send_agent_message", false),
    ] {
        let mut arguments = json!({"agent_id": start.agent_id, "message": "Continue after cancellation", "interrupt": true});
        if global {
            arguments["global"] = json!(true);
        }
        let (failed, _) =
            call_agent_control_request(url, Some(bearer.clone()), name.to_owned(), arguments).await;
        assert!(!failed, "active MCP delivery must be accepted");
        fixture
            .next_chat_event_matching(&agent, "interrupted held turn idle", |event| {
                matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
            })
            .await;
        fixture
            .next_chat_event_matching(&agent, "replacement turn active", |event| {
                matches!(event, protocol::ChatEvent::TypingStatusChanged(true))
            })
            .await;
    }
    initial.wait_until_entered().await;
    fixture
        .next_chat_event_matching(
            &agent,
            "nonblocking question registered before entry",
            |event| {
                matches!(event, protocol::ChatEvent::ToolRequest(request)
                if matches!(request.tool_type, protocol::ToolRequestType::AskUserQuestion {
                    mode: protocol::UserQuestionMode::NonBlocking, ..
                }))
            },
        )
        .await;
    let diagnostic_mock = fixture.mock(&agent).await;
    let active_requests = diagnostic_mock.requests().await;
    assert_eq!(
        active_requests
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Interrupt))
            .count(),
        2,
        "each active interrupt surface must reach Backend::interrupt"
    );
    let (failed, _) = call_agent_control_request(
        fixture.agent_control_http_url().await,
        Some(bearer.clone()),
        "tyde_send_agent_message".to_owned(),
        json!({"agent_id": start.agent_id, "message": "Steer the current turn", "global": true}),
    )
    .await;
    assert!(!failed, "native steer admitted");
    assert_eq!(
        diagnostic_mock
            .requests()
            .await
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Steer(_)))
            .count(),
        1
    );
    eprintln!("ENTRY DIAGNOSTIC active surfaces: backend_interrupts=2 native_steers=1");
    diagnostic_mock
        .enqueue_all([
            MockTurn::gated_text("Working inside the workbench", &continued),
            MockTurn::workspace_roots(),
            MockTurn::workspace_roots(),
        ])
        .await;
    let mut observer = fixture.connect().await;
    let (failed, created) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_create_workbench",
        json!({
            "parent_project_id": parent.id.0, "branch": "feature/self-entry", "action": "enter"
        }),
    )
    .await;
    assert!(!failed, "create and enter failed");
    let created: Value = serde_json::from_str(&created).expect("entry JSON");
    assert_eq!(created["entry_scheduled"], true);
    let workbench_id = ProjectId(created["project_id"].as_str().unwrap().to_owned());
    let roots: Vec<String> = created["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root["worktree_root"].as_str().unwrap().to_owned())
        .collect();
    let (_, before) = fixture.connect_with_bootstrap().await;
    let before = before
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .unwrap();
    assert_eq!(
        before.project_id,
        Some(parent.id.clone()),
        "pending entry must not relabel a running turn"
    );
    assert_eq!(before.workspace_roots, project_roots(&parent));
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_review",
        json!({"request_id": "workbench-review"}),
    )
    .await;
    assert!(failed, "pending entry must not review the old project");
    fixture
        .client
        .send_message(&agent.stream, "Ordinary queued work".to_owned())
        .await
        .unwrap();
    let ordinary = fixture.expect_queued_messages(&agent, 1).await;
    assert!(ordinary.messages[0].queued_for_project_move);
    initial.release_one();
    fixture
        .next_chat_event_matching(
            &agent,
            "idle with unanswered nonblocking question",
            |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
        )
        .await;
    // Queueing and move admission alone must not cancel the unanswered card.
    fixture.mock(&agent).await;
    let held_requests = diagnostic_mock.requests_after_commands().await;
    assert_eq!(
        held_requests
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Interrupt))
            .count(),
        2
    );
    assert_eq!(
        held_requests
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Input(_)))
            .count(),
        2
    );
    // The caller is answered once the message is sent, which is after the
    // destination continuation.
    let retained_global = tokio::spawn(call_agent_control_request(
        fixture.agent_control_http_url().await,
        Some(bearer.clone()),
        "tyde_send_agent_message".to_owned(),
        json!({"agent_id": start.agent_id, "message": "Retained global input", "interrupt": true, "global": true}),
    ));
    fixture
        .next_chat_event_matching(&agent, "global interruption retires question", |event| {
            matches!(event, protocol::ChatEvent::ToolExecutionCompleted(completion)
            if completion.tool_call_id == "entry-unanswered-question"
                && matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. }))
        })
        .await;
    let changed = expect_kind(
        &mut fixture.client,
        FrameKind::AgentProjectChanged,
        "workbench entry",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(changed.agent_id, start.agent_id);
    assert!(
        changed.session_id == start.session_id,
        "entry preserves the conversation"
    );
    assert_eq!(changed.project_id, Some(workbench_id.clone()));
    assert_eq!(changed.workspace_roots, roots);
    let broadcast = expect_kind(
        &mut observer,
        FrameKind::AgentProjectChanged,
        "second client entry",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(broadcast.project_id, changed.project_id);
    assert_eq!(broadcast.workspace_roots, changed.workspace_roots);
    let released = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(released.messages[0].id, ordinary.messages[0].id);
    assert!(!released.messages[0].queued_for_project_move);
    continued.wait_until_entered().await;
    let before_dispatch = diagnostic_mock.requests().await;
    assert_eq!(
        before_dispatch
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Input(_)))
            .count(),
        3,
        "only the system continuation may start before retained input"
    );
    assert!(!before_dispatch.iter().any(|request| matches!(request,
        server::backend::mock::MockRequest::Input(payload)
            if payload.message == "Retained global input" || payload.message == "Ordinary queued work")));

    let (_, after) = fixture.connect_with_bootstrap().await;
    let saved = after
        .sessions
        .iter()
        .find(|saved| Some(&saved.id) == start.session_id.as_ref())
        .unwrap();
    assert_eq!(saved.project_id, Some(workbench_id.clone()));
    assert_eq!(saved.workspace_roots, roots);
    continued.release_one();
    let continuation = fixture.finish_turn(&agent).await;
    assert!(
        continuation
            .chat_events()
            .iter()
            .any(|event| matches!(event,
        protocol::ChatEvent::MessageAdded(message)
            if matches!(message.sender, protocol::MessageSender::System)
                && message.origin == Some(protocol::MessageOrigin::System))),
        "Workbench entry continuation is a Tyde system message, not human input"
    );

    assert!(
        continuation
            .chat_events()
            .iter()
            .any(|event| matches!(event, protocol::ChatEvent::TypingStatusChanged(true))),
        "entry must start a client-visible continuation turn without user input"
    );
    assert!(
        continuation
            .chat_events()
            .iter()
            .any(|event| matches!(event,
        protocol::ChatEvent::StreamEnd(end)
            if matches!(end.message.sender, protocol::MessageSender::Assistant { .. })
                && end.message.content == "Working inside the workbench")),
        "the client must receive the automatic continuation's assistant output"
    );

    for _ in 0..2 {
        let delivered = fixture.finish_turn(&agent).await;
        let reported = delivered
            .chat_events()
            .into_iter()
            .find_map(|event| match event {
                protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                _ => None,
            })
            .expect("destination input roots");
        assert!(
            serde_json::from_str::<Vec<String>>(&reported).unwrap() == roots,
            "retained input must execute only in destination"
        );
    }
    let (failed, _) = retained_global
        .await
        .expect("retained global delivery task");
    assert!(!failed, "idle explicit interrupt must deliver the message");
    fixture.mock(&agent).await;
    let delivered_requests = diagnostic_mock.requests_after_commands().await;
    assert_eq!(
        delivered_requests
            .iter()
            .filter(|request| matches!(request, server::backend::mock::MockRequest::Interrupt))
            .count(),
        3
    );
    for message in ["Retained global input", "Ordinary queued work"] {
        assert_eq!(
            delivered_requests
                .iter()
                .filter(|request| matches!(request,
            server::backend::mock::MockRequest::Input(payload) if payload.message == message))
                .count(),
            1,
            "each retained payload must be dispatched exactly once"
        );
    }
    assert_eq!(ordinary.messages.len(), 1);

    // Each recovery surface needs its own unanswered card: the first
    // successful cancellation releases entry before the next delivery.
    for case in 0..4 {
        let question = MockGateHandle::new();
        let answer_turn = MockGateHandle::new();
        let continuation_gate = MockGateHandle::new();
        let question_id = format!("entry-recovery-question-{case}");
        let retained = format!("Retained recovery input {case}");
        let scheduled = case != 3;
        let typed_answer = case == 2;
        let destination = if case == 1 {
            workbench_id.clone()
        } else {
            parent.id.clone()
        };
        let destination_roots = if case == 1 {
            roots.clone()
        } else {
            project_roots(&parent)
        };
        let requests_before = diagnostic_mock.requests_after_commands().await.len();
        let mut turns = vec![MockTurn::async_question_request(&question_id, &question)];
        if typed_answer {
            turns.push(MockTurn::gated_text("Answer accepted", &answer_turn));
        }
        if scheduled {
            turns.push(MockTurn::gated_text(
                "Destination continuation",
                &continuation_gate,
            ));
        }
        turns.push(MockTurn::workspace_roots());
        diagnostic_mock.enqueue_all(turns).await;
        fixture
            .client
            .send_message(
                &agent.stream,
                "Post another asynchronous question".to_owned(),
            )
            .await
            .unwrap();
        question.wait_until_entered().await;
        fixture.next_chat_event_matching(&agent, "fresh unanswered card", |event| {
            matches!(event, protocol::ChatEvent::ToolRequest(request) if request.tool_call_id == question_id)
        }).await;
        if scheduled {
            let (failed, _) = call_agent_control(
                &fixture,
                &start.agent_id,
                "tyde_move_to_project",
                json!({"project_id": destination}),
            )
            .await;
            assert!(
                !failed,
                "entry must be scheduled without cancelling the card"
            );
        }
        question.release_one();
        fixture
            .next_chat_event_matching(&agent, "unanswered async question idle", |event| {
                matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
            })
            .await;
        let queued = if case == 1 || typed_answer {
            fixture
                .client
                .send_message(&agent.stream, retained.clone())
                .await
                .unwrap();
            Some(fixture.expect_queued_messages(&agent, 1).await)
        } else {
            None
        };
        fixture.mock(&agent).await;
        let held = diagnostic_mock.requests_after_commands().await;
        assert_eq!(
            held.len(),
            requests_before + 1,
            "idle question and pending move must not dispatch or cancel queued input"
        );
        let mut cancelling_delivery = None;
        match case {
            0 | 3 => {
                let (url, name, global) = if case == 0 {
                    (config_url.clone(), "tyde_config_send_agent_message", false)
                } else {
                    (
                        fixture.agent_control_http_url().await,
                        "tyde_send_agent_message",
                        true,
                    )
                };
                let mut arguments =
                    json!({"agent_id": start.agent_id, "message": retained, "interrupt": true});
                if global {
                    arguments["global"] = json!(true);
                }
                cancelling_delivery = Some(tokio::spawn(call_agent_control_request(
                    url,
                    Some(bearer.clone()),
                    name.to_owned(),
                    arguments,
                )));
            }
            1 => fixture
                .client
                .send_queued_message_now(
                    &agent.stream,
                    protocol::SendQueuedMessageNowPayload {
                        id: queued.as_ref().unwrap().messages[0].id.clone(),
                    },
                )
                .await
                .unwrap(),
            2 => fixture
                .client
                .send_message_payload(
                    &agent.stream,
                    protocol::SendMessagePayload {
                        message: "Answer".to_owned(),
                        images: None,
                        origin: None,
                        tool_response: Some(protocol::SendMessageToolResponse::AskUserQuestion {
                            tool_call_id: question_id.clone(),
                            answer: "Answer".to_owned(),
                            structured_answers: None,
                        }),
                    },
                )
                .await
                .unwrap(),
            _ => unreachable!(),
        }
        fixture.next_chat_event_matching(&agent, "question terminal outcome", |event| {
            matches!(event, protocol::ChatEvent::ToolExecutionCompleted(completion)
                if completion.tool_call_id == question_id && if typed_answer {
                    matches!(completion.outcome, protocol::ToolExecutionOutcome::Succeeded { .. })
                } else { matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. }) })
        }).await;
        if typed_answer {
            answer_turn.wait_until_entered().await;
            answer_turn.release_one();
            fixture.finish_turn(&agent).await;
        }
        if scheduled {
            let changed = expect_kind(
                &mut fixture.client,
                FrameKind::AgentProjectChanged,
                "question recovery entry",
            )
            .await
            .parse_payload::<AgentStartPayload>()
            .unwrap();
            assert!(changed.project_id == Some(destination.clone()));
            assert!(changed.workspace_roots == destination_roots);
            assert!(changed.session_id == start.session_id);
            let broadcast = expect_kind(
                &mut observer,
                FrameKind::AgentProjectChanged,
                "question recovery broadcast",
            )
            .await
            .parse_payload::<AgentStartPayload>()
            .unwrap();
            assert!(broadcast.project_id == Some(destination.clone()));
            continuation_gate.wait_until_entered().await;
            let admitted = diagnostic_mock.requests().await;
            let before_input = &admitted[requests_before..];
            assert_eq!(
                before_input
                    .iter()
                    .filter(|request| matches!(request,
                server::backend::mock::MockRequest::Input(payload) if payload.message == retained))
                    .count(),
                0,
                "retained input cannot run before the destination continuation"
            );
            assert_eq!(
                before_input
                    .iter()
                    .filter(|request| matches!(
                        request,
                        server::backend::mock::MockRequest::Interrupt
                    ))
                    .count(),
                usize::from(!typed_answer),
                "each explicit cancellation reaches Backend once; typed answers never interrupt"
            );
            let (_, persisted) = fixture.connect_with_bootstrap().await;
            assert!(
                persisted
                    .sessions
                    .iter()
                    .any(|session| Some(&session.id) == start.session_id.as_ref()
                        && session.project_id == Some(destination.clone())
                        && session.workspace_roots == destination_roots)
            );
            continuation_gate.release_one();
            fixture.finish_turn(&agent).await;
        }
        if !scheduled {
            fixture
                .next_chat_event_matching(&agent, "idle cancellation acknowledged", |event| {
                    matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
                })
                .await;
        }
        let delivered = fixture.finish_turn(&agent).await;
        let reported = delivered
            .chat_events()
            .into_iter()
            .find_map(|event| match event {
                protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                _ => None,
            })
            .expect("recovered input workspace report");
        assert!(
            serde_json::from_str::<Vec<String>>(&reported).unwrap() == destination_roots,
            "recovered input must use actual destination roots"
        );
        if let Some(delivery) = cancelling_delivery {
            let (failed, _) = delivery.await.expect("cancelling delivery task");
            assert!(!failed, "explicit idle cancellation must deliver its input");
        }
        fixture.mock(&agent).await;
        let final_requests = diagnostic_mock.requests_after_commands().await;
        let final_requests = &final_requests[requests_before..];
        assert_eq!(
            final_requests
                .iter()
                .filter(|request| matches!(request,
            server::backend::mock::MockRequest::Input(payload) if payload.message == retained))
                .count(),
            1,
            "each recovered input is dispatched exactly once"
        );
        assert_eq!(
            final_requests
                .iter()
                .filter(|request| matches!(request, server::backend::mock::MockRequest::Interrupt))
                .count(),
            usize::from(!typed_answer)
        );
        eprintln!(
            "ENTRY RECOVERY case={case} scheduled={scheduled} typed_answer={typed_answer} delivered_once=true destination_roots=true"
        );
    }

    let (mut replay_client, replay_host) = fixture.connect_with_bootstrap().await;
    let replay_stream = &replay_host
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .expect("recovered agent descriptor")
        .instance_stream;
    let replay = fixture::next_frame_matching_on(
        &mut replay_client,
        "recovered conversation replay",
        |env| env.kind == FrameKind::AgentBootstrap && &env.stream == replay_stream,
    )
    .await
    .parse_payload::<protocol::AgentBootstrapPayload>()
    .unwrap();
    // AgentBootstrap is deliberately only the last 15 messages. Fetch its
    // typed prior-history cursor rather than claiming it is a full replay.
    let before_seq = replay
        .events
        .iter()
        .find_map(|event| match event {
            protocol::AgentBootstrapEvent::HasPriorHistory { before_seq, .. } => Some(*before_seq),
            _ => None,
        })
        .expect("coarse flow exceeds initial history tail");
    replay_client
        .fetch_session_history(
            replay_stream,
            protocol::FetchSessionHistoryPayload {
                agent_id: start.agent_id.clone(),
                request_id: protocol::HistoryPageRequestId(uuid::Uuid::new_v4().to_string()),
                before_seq: Some(before_seq),
                limit: 200,
            },
        )
        .await
        .unwrap();
    let prior =
        fixture::next_frame_matching_on(&mut replay_client, "recovered prior history", |env| {
            env.kind == FrameKind::SessionHistory && &env.stream == replay_stream
        })
        .await
        .parse_payload::<protocol::SessionHistoryPayload>()
        .unwrap();
    assert!(
        !prior.has_more_before,
        "bounded coarse flow history must be complete"
    );
    let replay_events: Vec<_> = prior
        .events
        .into_iter()
        .chain(replay.events.into_iter().filter_map(|event| match event {
            protocol::AgentBootstrapEvent::ChatEvent(event) => Some(event),
            _ => None,
        }))
        .collect();
    for message in [
        "Retained global input".to_owned(),
        "Ordinary queued work".to_owned(),
    ]
    .into_iter()
    .chain((0..4).map(|case| format!("Retained recovery input {case}")))
    {
        assert_eq!(
            replay_events
                .iter()
                .filter(|event| matches!(event,
            protocol::ChatEvent::MessageAdded(entry)
                if entry.content == message))
                .count(),
            1,
            "client replay must contain each recovered input exactly once"
        );
    }
    for (question_id, succeeded) in [("entry-unanswered-question".to_owned(), false)]
        .into_iter()
        .chain((0..4).map(|case| (format!("entry-recovery-question-{case}"), case == 2)))
    {
        let outcomes: Vec<_> = replay_events
            .iter()
            .filter_map(|event| match event {
                protocol::ChatEvent::ToolExecutionCompleted(completion)
                    if completion.tool_call_id == question_id =>
                {
                    Some(&completion.outcome)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes.len(),
            1,
            "client replay must retire each question exactly once"
        );
        assert!(if succeeded {
            matches!(
                outcomes[0],
                protocol::ToolExecutionOutcome::Succeeded { .. }
            )
        } else {
            matches!(
                outcomes[0],
                protocol::ToolExecutionOutcome::Cancelled { .. }
            )
        });
    }
    drop(replay_client);

    let unrelated_workbench =
        create_workbench(&mut fixture.client, &unrelated, "feature/cross-project").await;
    let mut previous_project = Some(parent.id.clone());
    let mut previous_roots = project_roots(&parent);
    for destination in [Some(&unrelated), None, Some(&unrelated_workbench)] {
        let finishing = MockGateHandle::new();
        fixture
            .mock(&agent)
            .await
            .enqueue_all([
                MockTurn::gated_text("Finishing before cross-project entry", &finishing),
                MockTurn::workspace_roots(),
            ])
            .await;
        fixture
            .client
            .send_message(
                &agent.stream,
                "Continue in the selected destination".to_owned(),
            )
            .await
            .unwrap();
        finishing.wait_until_entered().await;
        let project_id = destination.map(|project| project.id.clone());
        let expected_roots = destination.map_or_else(|| previous_roots.clone(), project_roots);
        let (failed, body) = call_agent_control(
            &fixture,
            &start.agent_id,
            "tyde_move_to_project",
            json!({"project_id": project_id}),
        )
        .await;
        eprintln!(
            "CROSS-PROJECT SELF MOVE: destination_assigned={} scheduled={} ancestry_rejection={}",
            project_id.is_some(),
            !failed,
            body.contains("Destination is outside caller project scope")
        );
        assert!(
            !failed,
            "an existing unrelated project/workbench or Home must be enterable"
        );
        let (_, pending) = fixture.connect_with_bootstrap().await;
        let pending = pending
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap();
        assert_eq!(
            pending.project_id, previous_project,
            "self move must wait for turn completion"
        );
        assert_eq!(pending.workspace_roots, previous_roots);
        let (failed, _) = call_agent_control(
            &fixture,
            &start.agent_id,
            "tyde_review",
            json!({"request_id": "pending-cross-project"}),
        )
        .await;
        assert!(
            failed,
            "pending cross-project entry cannot review the source"
        );
        finishing.release_one();
        let moved = expect_kind(
            &mut fixture.client,
            FrameKind::AgentProjectChanged,
            "cross-project self entry",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(moved.project_id, project_id);
        assert_eq!(moved.workspace_roots, expected_roots);
        assert!(
            moved.session_id == start.session_id,
            "cross-project entry preserves conversation identity"
        );
        assert_eq!(moved.parent_agent_id, start.parent_agent_id);
        assert_eq!(moved.tyde_permissions, start.tyde_permissions);
        let broadcast = expect_kind(
            &mut observer,
            FrameKind::AgentProjectChanged,
            "cross-project observer",
        )
        .await
        .parse_payload::<AgentStartPayload>()
        .unwrap();
        assert_eq!(broadcast.project_id, project_id);
        assert_eq!(broadcast.workspace_roots, expected_roots);
        let turn = fixture.finish_turn(&agent).await;
        let reported = turn
            .chat_events()
            .into_iter()
            .find_map(|event| match event {
                protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                _ => None,
            })
            .expect("continuation workspace report");
        let reported: Vec<String> = serde_json::from_str(&reported).expect("workspace roots JSON");
        assert_eq!(
            reported, expected_roots,
            "resumed execution must use the actual destination roots"
        );
        let (_, persisted) = fixture.connect_with_bootstrap().await;
        let saved = persisted
            .sessions
            .iter()
            .find(|saved| Some(&saved.id) == start.session_id.as_ref())
            .unwrap();
        assert_eq!(saved.project_id, project_id);
        assert_eq!(saved.workspace_roots, expected_roots);
        previous_project = project_id;
        previous_roots = expected_roots;
    }
    let review_project_id = unrelated_workbench.id.clone();
    let review_roots = project_roots(&unrelated_workbench);
    fs::write(
        Path::new(&review_roots[0]).join("README.md"),
        "# Cross-project workbench changes\n",
    )
    .unwrap();
    next_frame_matching_on(&mut fixture.client, "workbench reviewable changes", |env| {
        env.stream.0 == format!("/project/{}", review_project_id.0)
            && env.kind == FrameKind::ProjectGitStatus
            && env
                .parse_payload::<protocol::ProjectGitStatusPayload>()
                .unwrap()
                .roots
                .iter()
                .any(|root| {
                    root.root.0 == review_roots[0]
                        && root.files.iter().any(|file| {
                            file.relative_path == "README.md" && file.unstaged.is_some()
                        })
                })
    })
    .await;
    let reviewer_gate = MockGateHandle::new();
    let reviewer_reservation = fixture
        .reserve_next_mock_launch(
            "Review: Entry",
            MockScript::one(MockTurn::gated_text(
                "Reviewing the workbench",
                &reviewer_gate,
            )),
        )
        .await;
    let review_caller = fixture.agent_control_caller(&start.agent_id).await;
    let call = tokio::spawn(async move {
        call_agent_control_request(
            review_caller.await_url,
            Some(
                review_caller
                    .authorization
                    .strip_prefix("Bearer ")
                    .unwrap()
                    .to_owned(),
            ),
            "tyde_review".to_owned(),
            json!({"request_id": "entered-review"}),
        )
        .await
    });
    let reviewer = next_frame_matching_on(&mut fixture.client, "workbench reviewer", |env| {
        env.kind == FrameKind::NewAgent
            && env.parse_payload::<NewAgentPayload>().unwrap().name == "Review: Entry"
    })
    .await
    .parse_payload::<NewAgentPayload>()
    .unwrap();
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &reviewer.instance_stream,
        "entered project reviewer busy",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(true)),
    )
    .await;
    let (failed, summaries) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_list_reviews",
        json!({"limit": 1}),
    )
    .await;
    assert!(!failed);
    let summaries: Value = serde_json::from_str(&summaries).unwrap();
    let review_id = protocol::ReviewId(
        summaries["items"][0]["review_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    fixture
        .client
        .review_subscribe(&review_id, protocol::ReviewSubscribePayload::default())
        .await
        .unwrap();
    let snapshot = expect_kind(
        &mut fixture.client,
        FrameKind::ReviewBootstrap,
        "entered project review",
    )
    .await
    .parse_payload::<protocol::ReviewBootstrapPayload>()
    .unwrap()
    .review;
    assert_eq!(snapshot.project_id, review_project_id);
    assert!(
        snapshot
            .diffs
            .iter()
            .any(|diff| diff.root.0 == review_roots[0]),
        "review must freeze the workbench's actual changes"
    );
    assert_eq!(reviewer.project_id, Some(review_project_id.clone()));
    assert_eq!(reviewer.parent_agent_id, Some(start.agent_id.clone()));
    reviewer_gate.wait_until_entered().await;
    reviewer_gate.release_one();
    fixture::next_chat_event_matching_on(
        &mut fixture.client,
        &reviewer.instance_stream,
        "entered project reviewer idle",
        |event| matches!(event, protocol::ChatEvent::TypingStatusChanged(false)),
    )
    .await;
    fixture
        .client
        .close_agent(&reviewer.instance_stream)
        .await
        .unwrap();
    next_frame_matching_on(&mut fixture.client, "reviewer closed", |env| {
        env.kind == FrameKind::AgentClosed
    })
    .await;
    drop(reviewer_reservation);
    let (failed, body) = call.await.unwrap();
    assert!(!failed);
    let review: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(review["status"], "completed");

    let drain = MockGateHandle::new();
    fixture
        .mock(&agent)
        .await
        .enqueue(
            MockTurn::text("Started a background command")
                .with_background_task_until("move-background", &drain),
        )
        .await;
    fixture
        .client
        .send_message(&agent.stream, "Run a background command".to_owned())
        .await
        .unwrap();
    let background_work = |active: bool| {
        let agent_id = start.agent_id.clone();
        move |env: &Envelope| {
            env.kind == FrameKind::AgentBackgroundWorkNotify
                && env
                    .parse_payload::<protocol::AgentBackgroundWorkNotifyPayload>()
                    .is_ok_and(|p| p.agent_id == agent_id && p.has_background_work == active)
        }
    };
    next_frame_matching_on(
        &mut fixture.client,
        "background command running",
        background_work(true),
    )
    .await;
    for (tool, input) in [
        ("tyde_move_to_project", json!({"project_id": parent.id.0})),
        (
            "tyde_create_workbench",
            json!({"parent_project_id": parent.id.0, "branch": "feature/blocked-entry", "action": "enter"}),
        ),
    ] {
        let (failed, body) = call_agent_control(&fixture, &start.agent_id, tool, input).await;
        assert!(
            failed,
            "{tool} must reject entry while a background command runs"
        );
        assert!(
            body.contains("background commands"),
            "{tool} rejection must name the running background work: {body}"
        );
    }
    assert!(
        !expected_worktree_path(repo.path(), "feature-blocked-entry").exists(),
        "a rejected entry must not create its workbench"
    );
    drain.release_one();
    next_frame_matching_on(
        &mut fixture.client,
        "background command finished",
        background_work(false),
    )
    .await;

    let started = MockGateHandle::new();
    let drain = MockGateHandle::new();
    fixture
        .mock(&agent)
        .await
        .enqueue_all([
            MockTurn::gated_background_task_wait(&started, "late-background", &drain),
            MockTurn::text("Background work cancelled the entry"),
        ])
        .await;
    fixture
        .client
        .send_message(
            &agent.stream,
            "Schedule entry, then run a command".to_owned(),
        )
        .await
        .unwrap();
    started.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": parent.id.0}),
    )
    .await;
    assert!(!failed, "entry schedules before background work starts");
    started.release_one();
    let error = expect_kind(
        &mut fixture.client,
        FrameKind::AgentError,
        "scheduled entry blocked by later background work",
    )
    .await
    .parse_payload::<protocol::AgentErrorPayload>()
    .unwrap();
    assert!(!error.fatal);
    assert!(
        error.message.contains("background commands"),
        "the blocked entry must fail visibly: {}",
        error.message
    );
    drain.release_one();
    let continuation = fixture.finish_turn(&agent).await;
    assert!(
        continuation
            .chat_events()
            .iter()
            .any(|event| matches!(event,
            protocol::ChatEvent::MessageAdded(message)
                if message.origin == Some(protocol::MessageOrigin::System)
                    && message.content.contains("cancelled your scheduled project entry"))),
        "the agent learns its entry was cancelled"
    );
    let (_, unchanged) = fixture.connect_with_bootstrap().await;
    assert_ne!(
        unchanged
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap()
            .project_id,
        Some(parent.id.clone()),
        "cancelled entry leaves the agent in place"
    );

    let returned = MockGateHandle::new();
    fixture
        .mock(&agent)
        .await
        .enqueue(MockTurn::gated_text(
            "Back in the parent project",
            &returned,
        ))
        .await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": parent.id.0}),
    )
    .await;
    assert!(!failed, "return to parent failed");
    let moved = expect_kind(
        &mut fixture.client,
        FrameKind::AgentProjectChanged,
        "parent return",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(moved.project_id, Some(parent.id.clone()));
    assert_eq!(moved.workspace_roots, project_roots(&parent));
    assert!(
        moved.session_id == start.session_id,
        "return preserves the conversation"
    );
    returned.wait_until_entered().await;
    let (failed, body) = call_agent_control(&fixture, &start.agent_id, "tyde_create_workbench", json!({
        "parent_project_id": parent.id.0, "branch": "feature/coordinator", "action": "create_only"
    })).await;
    assert!(!failed, "create only failed");
    let created: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(created["entry_scheduled"], false);
    let (_, unchanged) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        unchanged
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap()
            .project_id,
        Some(parent.id.clone()),
        "coordinators must stay in their project"
    );
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_remove_workbench",
        json!({"project_id": workbench_id.0, "force": true}),
    )
    .await;
    assert!(!failed, "returning to parent must allow workbench cleanup");
    returned.release_one();
    fixture
        .next_chat_event_matching(&agent, "parent continuation idle", |event| {
            matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
        })
        .await;

    let stop_question = MockGateHandle::new();
    fixture
        .mock(&agent)
        .await
        .enqueue(MockTurn::async_question_request(
            "entry-stop-question",
            &stop_question,
        ))
        .await;
    fixture
        .client
        .send_message(&agent.stream, "Continue in the parent".to_owned())
        .await
        .unwrap();
    fixture
        .next_chat_event_matching(&agent, "cancellable turn active", |event| {
            matches!(event, protocol::ChatEvent::TypingStatusChanged(true))
        })
        .await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": created["project_id"]}),
    )
    .await;
    assert!(!failed, "schedule existing workbench entry");
    stop_question.wait_until_entered().await;
    stop_question.release_one();
    fixture
        .next_chat_event_matching(&agent, "stop question survives normal idle", |event| {
            matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
        })
        .await;
    fixture.client.interrupt(&agent.stream).await.unwrap();
    let cancelled = expect_kind(
        &mut fixture.client,
        FrameKind::AgentError,
        "cancelled project entry",
    )
    .await
    .parse_payload::<protocol::AgentErrorPayload>()
    .unwrap();
    assert!(cancelled.message.contains("entry cancelled"));
    fixture
        .next_chat_event_matching(&agent, "Stop retires the unanswered question", |event| {
            matches!(event, protocol::ChatEvent::ToolExecutionCompleted(completion)
            if completion.tool_call_id == "entry-stop-question"
                && matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. }))
        })
        .await;
    eprintln!("ENTRY DIAGNOSTIC Stop while idle: move_cancelled=true question_cancelled=true");
    fixture
        .next_chat_event_matching(&agent, "cancelled turn idle", |event| {
            matches!(event, protocol::ChatEvent::TypingStatusChanged(false))
        })
        .await;
    let (_, cancelled) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        cancelled
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap()
            .project_id,
        Some(parent.id.clone()),
        "Stop must cancel entry and its automatic continuation"
    );

    let removal = MockGateHandle::new();
    fixture
        .mock(&agent)
        .await
        .enqueue_all([
            MockTurn::gated_text("Current turn before removed destination", &removal),
            MockTurn::text("Reporting the explicit entry failure"),
        ])
        .await;
    fixture
        .client
        .send_message(&agent.stream, "Check destination removal".to_owned())
        .await
        .unwrap();
    removal.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": created["project_id"]}),
    )
    .await;
    assert!(!failed, "schedule entry before removal");
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: ProjectId(created["project_id"].as_str().unwrap().to_owned()),
            force: false,
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut fixture.client, "pending destination removed", |env| {
        env.kind == FrameKind::ProjectNotify && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
            ProjectNotifyPayload::Delete { project } if project.id.0 == created["project_id"].as_str().unwrap())
    }).await;
    removal.release_one();
    let failed = expect_kind(
        &mut fixture.client,
        FrameKind::AgentError,
        "removed destination entry error",
    )
    .await
    .parse_payload::<protocol::AgentErrorPayload>()
    .unwrap();
    assert!(failed.message.contains("removed before entry"));
    assert!(!failed.fatal);
    fixture.finish_turn(&agent).await;
    let (_, unchanged) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        unchanged
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id)
            .unwrap()
            .project_id,
        Some(parent.id.clone()),
        "failed entry must never relabel the agent"
    );

    use server::backend::WorkspaceRelocationError;

    let destination = create_workbench(&mut fixture.client, &parent, "feature/readiness").await;
    let mock = fixture.mock(&agent).await;
    let rejecting = MockGateHandle::new();
    mock.enqueue_all([
        MockTurn::gated_text("Finishing before rejected relocation", &rejecting),
        MockTurn::text("Reporting the rejected relocation"),
    ])
    .await;
    mock.set_workspace_relocation_results(vec![
        Err(WorkspaceRelocationError::Rejected(
            "Destination rejected before mutation: PRIVATE_RELOCATION_DETAIL".to_owned(),
        )),
        Err(WorkspaceRelocationError::Rejected(
            "Restoration was never admissible".to_owned(),
        )),
    ])
    .await;
    fixture
        .client
        .send_message(&agent.stream, "Try the rejected destination".to_owned())
        .await
        .unwrap();
    rejecting.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": destination.id.0}),
    )
    .await;
    assert!(!failed, "schedule preflight rejection");
    rejecting.release_one();
    let rejected = expect_kind(
        &mut fixture.client,
        FrameKind::AgentError,
        "preflight rejection remains recoverable",
    )
    .await
    .parse_payload::<protocol::AgentErrorPayload>()
    .unwrap();
    assert!(
        !rejected.fatal,
        "a rejected move cannot terminate the conversation"
    );
    assert!(rejected.message.contains("before mutation"));
    let failure_turn = fixture.finish_turn(&agent).await;
    assert!(
        failure_turn
            .chat_events()
            .iter()
            .any(|event| matches!(event,
                protocol::ChatEvent::MessageAdded(message)
                    if matches!(message.sender, protocol::MessageSender::System)
                        && message.origin == Some(protocol::MessageOrigin::System)
                        && message.content.contains("workspace are unchanged")
                        && !message.content.contains("PRIVATE_RELOCATION_DETAIL")
            )),
        "entry failure must not submit private backend details as conversation input"
    );
    let (_, unchanged) = fixture.connect_with_bootstrap().await;
    let live = unchanged
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .expect("rejected agent is still alive");
    assert_eq!(live.project_id, Some(parent.id.clone()));
    assert_eq!(live.workspace_roots, project_roots(&parent));
    let saved = unchanged
        .sessions
        .iter()
        .find(|session| Some(&session.id) == start.session_id.as_ref())
        .unwrap();
    assert_eq!(saved.project_id, Some(parent.id.clone()));
    assert_eq!(saved.workspace_roots, project_roots(&parent));

    let finishing = MockGateHandle::new();
    let background = MockGateHandle::new();
    let relocated = MockGateHandle::new();
    mock.enqueue_all([
        MockTurn::gated_text(
            "Finishing before native completion continuation",
            &finishing,
        ),
        MockTurn::gated_text("Native background completion continuation", &background),
        MockTurn::gated_text("Continuing in the relocated workspace", &relocated),
    ])
    .await;
    mock.set_workspace_relocation_results(vec![Err(WorkspaceRelocationError::Busy), Ok(())])
        .await;
    fixture
        .client
        .send_message(
            &agent.stream,
            "Move after background work settles".to_owned(),
        )
        .await
        .unwrap();
    finishing.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": destination.id.0}),
    )
    .await;
    assert!(
        !failed,
        "schedule relocation across native background continuation"
    );
    finishing.release_one();
    background.wait_until_entered().await;
    let (_, pending) = fixture.connect_with_bootstrap().await;
    let live = pending
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .expect("busy agent is still alive");
    assert_eq!(
        live.project_id,
        Some(parent.id.clone()),
        "busy move cannot relabel the conversation"
    );
    assert_eq!(live.workspace_roots, project_roots(&parent));
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_review",
        json!({"request_id": "workbench-review"}),
    )
    .await;
    assert!(
        failed,
        "busy relocation must retain its movement reservation"
    );
    background.release_one();
    let moved = expect_kind(
        &mut fixture.client,
        FrameKind::AgentProjectChanged,
        "relocation after background continuation",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(moved.project_id, Some(destination.id.clone()));
    assert_eq!(moved.workspace_roots, project_roots(&destination));
    assert!(
        moved.session_id == start.session_id,
        "native continuation relocation preserves conversation identity"
    );
    relocated.wait_until_entered().await;
    relocated.release_one();
    fixture.finish_turn(&agent).await;

    eprintln!("WORKSPACE MOVE PHASE: uncertain phase begin");
    for restoration_succeeds in [true, false] {
        let finishing = MockGateHandle::new();
        mock.enqueue(MockTurn::gated_text(
            "Finishing before uncertain relocation",
            &finishing,
        ))
        .await;
        if restoration_succeeds {
            mock.enqueue(MockTurn::workspace_roots()).await;
        }
        mock.set_workspace_relocation_results(vec![
            Err(WorkspaceRelocationError::OutcomeUnknown(
                "Native relocation outcome was not confirmed".to_owned(),
            )),
            if restoration_succeeds {
                Ok(())
            } else {
                Err(WorkspaceRelocationError::Rejected(
                    "Original workspace could not be restored".to_owned(),
                ))
            },
        ])
        .await;
        fixture
            .client
            .send_message(&agent.stream, "Try the uncertain destination".to_owned())
            .await
            .unwrap();
        finishing.wait_until_entered().await;
        let (failed, _) = call_agent_control(
            &fixture,
            &start.agent_id,
            "tyde_move_to_project",
            json!({"project_id": parent.id.0}),
        )
        .await;
        assert!(!failed, "schedule uncertain relocation");
        finishing.release_one();
        let error = expect_kind(
            &mut fixture.client,
            FrameKind::AgentError,
            "uncertain relocation",
        )
        .await
        .parse_payload::<protocol::AgentErrorPayload>()
        .unwrap();
        assert_eq!(
            error.fatal, !restoration_succeeds,
            "only an unreconciled native workspace can terminate the conversation"
        );
        let state = if restoration_succeeds {
            eprintln!("WORKSPACE MOVE PHASE: await native workspace report");
            let reported = fixture.finish_turn(&agent).await;
            let effective = reported
                .frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::ChatEvent)
                .map(|frame| frame.parse_payload::<protocol::ChatEvent>().unwrap())
                .find_map(|event| match event {
                    protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
                    _ => None,
                })
                .expect("native workspace report");
            let effective: Vec<String> =
                serde_json::from_str(&effective).expect("native workspace roots JSON");
            assert_eq!(
                effective,
                project_roots(&destination),
                "restoration must repair the effective native workspace, not just server metadata"
            );
            fixture.connect_with_bootstrap().await.1
        } else {
            eprintln!("WORKSPACE MOVE PHASE: await native shutdown");
            shutdown.wait_until_entered().await;
            eprintln!("WORKSPACE MOVE PHASE: native shutdown entered");
            // Bootstrap attaches to the actor, which cannot serve commands while
            // its native shutdown is gated. Release that boundary before attaching.
            shutdown.release_one();
            let (_, stopped) = fixture.connect_with_bootstrap().await;
            assert!(
                stopped
                    .agents
                    .iter()
                    .any(|entry| entry.agent_id == start.agent_id),
                "internal shutdown does not remove the stopped card"
            );
            eprintln!("WORKSPACE MOVE PHASE: await mock cleanliness after release");
            mock.assert_clean().await;
            eprintln!("WORKSPACE MOVE PHASE: restart after internal shutdown");
            let restored = server::new_spawn_operation_test_gate();
            let restarted = fixture
                .restart_host_with_runtime_config_before_connect(
                    |config| config.restoration_complete_test_gate = Some(restored.shared()),
                    async {
                        restored.wait_until_entered().await;
                        restored.release_one();
                    },
                )
                .await;
            assert!(
                !restarted
                    .agents
                    .iter()
                    .any(|entry| entry.agent_id == start.agent_id
                        || entry.session_id == start.session_id),
                "fatal internal shutdown must withdraw recovery before host restart"
            );
            restarted
        };
        let live = state
            .agents
            .iter()
            .find(|entry| entry.agent_id == start.agent_id);
        assert_eq!(live.is_some(), restoration_succeeds);
        if let Some(live) = live {
            assert_eq!(live.project_id, Some(destination.id.clone()));
            assert_eq!(live.workspace_roots, project_roots(&destination));
        }
        let saved = state
            .sessions
            .iter()
            .find(|session| Some(&session.id) == start.session_id.as_ref())
            .unwrap();
        assert_eq!(saved.project_id, Some(destination.id.clone()));
        assert_eq!(saved.workspace_roots, project_roots(&destination));
        assert!(
            saved.resumable,
            "failed relocation must preserve accessible saved history"
        );
    }
    mock.assert_clean().await;
}

#[tokio::test]
async fn native_children_follow_entry_and_preserve_held_input() {
    use server::backend::mock::MockRequest;
    let repo = init_git_repo("native-child-entry");
    let mut fixture =
        Fixture::new_with_mock_backend_for_enabled_backends(vec![BackendKind::Codex]).await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let source = create_project(&mut fixture.client, vec![repo.path()]).await;
    let destination =
        create_workbench(&mut fixture.client, &source, "feature/native-child-entry").await;
    let gate = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Delegating worker",
            MockScript::one(MockTurn::gated_text_then_native_child(
                "Delegated a check",
                "helper",
                "Check the build",
                &gate,
            ))
            .then(MockTurn::text("Continuing in the destination"))
            .then(MockTurn::workspace_roots()),
        )
        .await;
    let (agent, start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Delegating worker".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(source.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&source),
                prompt: "Delegate, then move".into(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    gate.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": destination.id.0}),
    )
    .await;
    assert!(!failed);
    fixture
        .client
        .send_message(&agent.stream, "Ordinary work after the move".into())
        .await
        .unwrap();
    next_frame_matching_on(&mut fixture.client, "input held behind entry", |env| {
        env.kind == FrameKind::QueuedMessages
            && env.stream == agent.stream
            && env
                .parse_payload::<protocol::QueuedMessagesPayload>()
                .is_ok_and(|payload| {
                    payload
                        .messages
                        .iter()
                        .any(|entry| entry.message == "Ordinary work after the move")
                })
    })
    .await;
    gate.release_one();
    let moved = expect_kind(
        &mut fixture.client,
        FrameKind::AgentProjectChanged,
        "native subtree entered destination",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    // The native child's projection commits before the owner's move is published.
    assert_eq!(moved.origin, protocol::AgentOrigin::BackendNative);
    assert_eq!(moved.parent_agent_id.as_ref(), Some(&start.agent_id));
    assert_eq!(moved.project_id, Some(destination.id.clone()));
    assert_eq!(moved.workspace_roots, project_roots(&destination));
    let parent = expect_kind(
        &mut fixture.client,
        FrameKind::AgentProjectChanged,
        "owner entered destination",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(parent.agent_id, start.agent_id);
    assert_eq!(parent.session_id, start.session_id);
    assert_eq!(parent.workspace_roots, project_roots(&destination));
    fixture.finish_turn(&agent).await;
    let delivered = fixture.finish_turn(&agent).await;
    let reported = delivered
        .chat_events()
        .into_iter()
        .find_map(|event| match event {
            protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&reported).unwrap(),
        project_roots(&destination)
    );
    let (_, snapshot) = fixture.connect_with_bootstrap().await;
    let moved_agents = snapshot
        .agents
        .iter()
        .filter(|entry| {
            entry.agent_id == start.agent_id
                || entry.parent_agent_id.as_ref() == Some(&start.agent_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(moved_agents.len(), 2);
    assert!(
        moved_agents
            .iter()
            .all(|entry| entry.project_id == Some(destination.id.clone())
                && entry.workspace_roots == project_roots(&destination))
    );
    let mock = fixture.mock(&agent).await;
    let inputs = mock
        .requests()
        .await
        .into_iter()
        .filter_map(|request| match request {
            MockRequest::Input(input) => Some(input.message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[0].starts_with("Tyde has moved this conversation into project "));
    assert_eq!(inputs[1], "Ordinary work after the move");
    mock.assert_clean().await;
}

/// The provider resumes before its child is published, so the parent's finished
/// progress and the child's first event can arrive in either order. The server
/// settles registration before it releases that first child event.
async fn wait_for_native_child_settled(fixture: &mut Fixture, parent: &fixture::TestAgent) {
    let mut child = None;
    let mut streams = Vec::new();
    while child
        .as_ref()
        .is_none_or(|prefix: &String| !streams.iter().any(|path: &String| path.starts_with(prefix)))
    {
        let env = next_frame_matching_on(&mut fixture.client, "native child settled", |env| {
            env.kind == FrameKind::ChatEvent
        })
        .await;
        if env.stream != parent.stream {
            streams.push(env.stream.0);
        } else if let protocol::ChatEvent::ToolProgress(progress) =
            env.parse_payload().expect("parse parent ChatEvent")
            && let protocol::ToolProgressUpdate::SubAgent(reported) = &progress.update
            && reported.completed
        {
            child = Some(format!("/agent/{}/", reported.agent_id));
        }
    }
}

#[tokio::test]
async fn immediate_entry_waits_for_native_registration_publication() {
    let repo = init_git_repo("native-registration-entry");
    let mut fixture =
        Fixture::new_with_mock_backend_for_enabled_backends(vec![BackendKind::Codex]).await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let source = create_project(&mut fixture.client, vec![repo.path()]).await;
    let destination = create_workbench(
        &mut fixture.client,
        &source,
        "feature/native-registration-entry",
    )
    .await;
    let native = MockGateHandle::new();
    let native_after_entry = MockGateHandle::new();
    let relocation = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Late metadata",
            MockScript::one(MockTurn::text("Ready").with_late_native_child(&native))
                .then(MockTurn::workspace_roots())
                .then(
                    MockTurn::text("Ready for entry race")
                        .with_native_child_after_entry_begins(&native_after_entry),
                )
                .then(MockTurn::text("Continued after entry race"))
                .then(MockTurn::workspace_roots())
                .with_workspace_relocation_gate(&relocation),
        )
        .await;
    let (agent, start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Late metadata".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(source.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&source),
                prompt: "Delegate".into(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    fixture.finish_turn(&agent).await;
    native.wait_until_entered().await;
    fixture
        .next_chat_event_matching(&agent, "native tool already completed", |event| {
            matches!(event, protocol::ChatEvent::ToolExecutionCompleted(_))
        })
        .await;
    let (publication, _, _) = fixture
        .host_for_test()
        .install_next_agent_creation_reply_test_gate()
        .await;
    native.release_one();
    publication.wait_until_entered().await;
    fixture
        .client
        .move_agent(protocol::types::AgentMovePayload {
            request_id: "pending-native-registration".into(),
            agent_id: start.agent_id.clone(),
            project_id: Some(destination.id.clone()),
        })
        .await
        .unwrap();
    let refused = expect_kind(
        &mut fixture.client,
        FrameKind::AgentMoveResult,
        "pending registration blocks immediate entry",
    )
    .await
    .parse_payload::<protocol::types::AgentMoveResultPayload>()
    .unwrap();
    assert!(refused.result.is_err());
    let (_, snapshot) = fixture.connect_with_bootstrap().await;
    assert!(
        snapshot
            .agents
            .iter()
            .all(|entry| entry.project_id == Some(source.id.clone()))
    );
    publication.release_one();
    wait_for_native_child_settled(&mut fixture, &agent).await;
    fixture
        .client
        .move_agent(protocol::types::AgentMovePayload {
            request_id: "settled-native-registration".into(),
            agent_id: start.agent_id.clone(),
            project_id: Some(destination.id.clone()),
        })
        .await
        .unwrap();
    relocation.wait_until_entered().await;
    relocation.release_one();
    let moved = expect_kind(
        &mut fixture.client,
        FrameKind::AgentMoveResult,
        "settled registration permits immediate entry",
    )
    .await
    .parse_payload::<protocol::types::AgentMoveResultPayload>()
    .unwrap()
    .result
    .unwrap();
    assert_eq!(moved.agent_id, start.agent_id);
    assert_eq!(moved.session_id, start.session_id);
    assert_eq!(moved.project_id, Some(destination.id.clone()));
    fixture
        .client
        .send_message(&agent.stream, "Report destination".into())
        .await
        .unwrap();
    let reported = fixture
        .finish_turn(&agent)
        .await
        .chat_events()
        .into_iter()
        .find_map(|event| match event {
            protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&reported).unwrap(),
        project_roots(&destination)
    );
    fixture
        .client
        .send_message(&agent.stream, "Begin reverse registration race".into())
        .await
        .unwrap();
    fixture.finish_turn(&agent).await;
    native_after_entry.wait_until_entered().await;
    let (failed, _) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": source.id.0}),
    )
    .await;
    assert!(!failed);
    relocation.wait_until_entered().await;
    fixture
        .client
        .send_message(&agent.stream, "Report after callback-entry race".into())
        .await
        .unwrap();
    native_after_entry.release_one();
    wait_for_native_child_settled(&mut fixture, &agent).await;
    // This completion happened before Busy, so entry must not lose its wake.
    relocation.release_one_busy();
    relocation.wait_until_entered().await;
    relocation.release_one();
    next_frame_matching_on(
        &mut fixture.client,
        "owner enters after late native registration",
        |env| {
            env.kind == FrameKind::AgentProjectChanged
                && env.parse_payload::<AgentStartPayload>().is_ok_and(|entry| {
                    entry.agent_id == start.agent_id && entry.project_id == Some(source.id.clone())
                })
        },
    )
    .await;
    fixture.finish_turn(&agent).await;
    let reported = fixture
        .finish_turn(&agent)
        .await
        .chat_events()
        .into_iter()
        .find_map(|event| match event {
            protocol::ChatEvent::StreamEnd(end) => Some(end.message.content),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&reported).unwrap(),
        project_roots(&source)
    );
    let (_, snapshot) = fixture.connect_with_bootstrap().await;
    let subtree = snapshot
        .agents
        .iter()
        .filter(|entry| {
            entry.agent_id == start.agent_id
                || entry.parent_agent_id.as_ref() == Some(&start.agent_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(subtree.len(), 3);
    assert!(
        subtree
            .iter()
            .all(|entry| entry.project_id == Some(source.id.clone())
                && entry.workspace_roots == project_roots(&source))
    );
    let mock = fixture.mock(&agent).await;
    let deliveries = mock.requests().await.into_iter().filter(|request| matches!(request,
        server::backend::mock::MockRequest::Input(input) if input.message == "Report after callback-entry race")).count();
    assert_eq!(deliveries, 1);
    mock.assert_clean().await;
    let (mut input_client, input_bootstrap) = fixture.connect_with_bootstrap().await;
    let input_stream = input_bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .unwrap()
        .instance_stream
        .clone();
    fixture::send_load_agent_on(&mut input_client, &input_stream).await;
    fixture::next_frame_matching_on(
        &mut input_client,
        "attach checked-input connection before entry",
        |env| env.kind == FrameKind::AgentBootstrap && env.stream == input_stream,
    )
    .await;
    let (mut close_client, close_bootstrap) = fixture.connect_with_bootstrap().await;
    let close_stream = close_bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .unwrap()
        .instance_stream
        .clone();
    fixture::send_load_agent_on(&mut close_client, &close_stream).await;
    fixture::next_frame_matching_on(
        &mut close_client,
        "attach close connection before entry",
        |env| env.kind == FrameKind::AgentBootstrap && env.stream == close_stream,
    )
    .await;
    let buffered = fixture
        .host_for_test()
        .install_project_move_delivery_test_gate("Late metadata");
    fixture
        .client
        .move_agent(protocol::types::AgentMovePayload {
            request_id: "entry-closed-mid-move".into(),
            agent_id: start.agent_id.clone(),
            project_id: Some(destination.id.clone()),
        })
        .await
        .unwrap();
    relocation.wait_until_entered().await;
    input_client
        .human_input(
            &input_stream,
            protocol::HumanInputPayload {
                request_status: false,
                id: protocol::HumanInputId("entry-held-delivery".into()),
                action: protocol::HumanInputAction::InterruptAndSend,
                input: protocol::SendMessagePayload {
                    message: "Must reject after native failure".into(),
                    images: None,
                    origin: None,
                    tool_response: None,
                },
            },
        )
        .await
        .unwrap();
    buffered.wait_until_entered().await;
    eprintln!("ENTRY TERMINAL phase=checked-delivery-buffered");
    close_client.close_agent(&close_stream).await.unwrap();
    mock.close_stream().await;
    eprintln!("ENTRY TERMINAL phase=backend-output-closed");
    let failed_move = fixture
        .next_frame_matching("pending move fails on backend closure", |env| {
            env.kind == FrameKind::AgentMoveResult
                && env
                    .parse_payload::<protocol::types::AgentMoveResultPayload>()
                    .is_ok_and(|result| result.request_id == "entry-closed-mid-move")
        })
        .await
        .parse_payload::<protocol::types::AgentMoveResultPayload>()
        .unwrap();
    assert!(failed_move.result.is_err());
    let refused = fixture::next_frame_matching_on(
        &mut input_client,
        "buffered checked delivery settles on backend closure",
        |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|status| {
                        status.id.0 == "entry-held-delivery"
                            && matches!(status.status, protocol::HumanInputStatus::Refused { .. })
                    })
        },
    )
    .await
    .parse_payload::<protocol::HumanInputStatusPayload>()
    .unwrap();
    assert_eq!(refused.agent_id, start.agent_id);
    fixture::next_frame_matching_on(
        &mut close_client,
        "pending close settles on backend closure",
        |env| {
            env.kind == FrameKind::AgentClosed
                && env
                    .parse_payload::<protocol::AgentClosedPayload>()
                    .is_ok_and(|closed| closed.agent_id == start.agent_id)
        },
    )
    .await;
}

#[tokio::test]
async fn bubblewrap_engine_settings_terminal_boundary_and_replay() {
    use protocol::{
        WorkbenchAvailability, WorkbenchEngine, WorkbenchEnvironment, WorkbenchInitialization,
    };

    let mut fixture = Fixture::new().await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    assert_eq!(
        fixture.bootstrap.settings.workbenches.engine,
        WorkbenchEngine::Native
    );
    let repo = init_git_repo("bubblewrap-boundary");
    fs::write(repo.path().join(".gitignore"), "/build-output/\n").expect("ignore build output");
    git(repo.path(), &["add", ".gitignore"]);
    git(
        repo.path(),
        &["commit", "-m", "Ignore private build output"],
    );
    let remote = tempfile::tempdir().expect("bare remote");
    git(remote.path(), &["init", "--bare", "-q"]);
    git(
        repo.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let parent_readme = "# bubblewrap-boundary\nparent work in progress\n";
    let artifact = "parent build output\n";
    fs::write(repo.path().join("README.md"), parent_readme).expect("unstaged parent edit");
    fs::write(repo.path().join("staged.txt"), "staged parent file\n").expect("staged file");
    git(repo.path(), &["add", "staged.txt"]);
    fs::write(repo.path().join("notes.txt"), "untracked parent notes\n").expect("untracked file");
    fs::create_dir(repo.path().join("build-output")).expect("ignored output directory");
    fs::write(repo.path().join("build-output/artifact.bin"), artifact).expect("ignored artifact");
    let parent_status = git_stdout(
        repo.path(),
        &["status", "--porcelain=v1", "--untracked-files=all"],
    );
    let parent_index = git_stdout(repo.path(), &["ls-files", "--stage"]);
    let parent_head = git_stdout(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(
        parent_status.lines().count(),
        3,
        "parent must carry unstaged, staged and untracked changes"
    );
    let logical = fs::canonicalize(repo.path())
        .expect("canonical parent")
        .to_str()
        .expect("UTF-8 parent path")
        .to_owned();
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let write_id = fixture
        .client
        .replace_setting(
            "/workbenches/engine",
            WorkbenchEngine::Bubblewrap,
            WorkbenchEngine::Native,
        )
        .await
        .expect("write engine setting with CAS");
    let result = next_frame_matching_on(&mut fixture.client, "engine setting result", |env| {
        env.kind == FrameKind::SettingsWriteResult
            && env
                .parse_payload::<protocol::SettingsWriteResultPayload>()
                .unwrap()
                .write_id
                == write_id
    })
    .await
    .parse_payload::<protocol::SettingsWriteResultPayload>()
    .unwrap();
    assert!(
        result.applied && result.field_errors.is_empty(),
        "engine setting must apply cleanly"
    );
    let (_, configured) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        configured.settings.workbenches.engine,
        WorkbenchEngine::Bubblewrap
    );
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("feature/bubblewrap-boundary".to_owned()),
            name: "Bubblewrap boundary".to_owned(),
        })
        .await
        .expect("request real engine workbench");
    let created = next_frame_matching_on(&mut fixture.client, "engine create outcome", |env| {
        matches!(env.kind, FrameKind::ProjectNotify | FrameKind::CommandError)
    })
    .await;
    if created.kind == FrameKind::CommandError {
        let error = created.parse_payload::<CommandErrorPayload>().unwrap();
        assert_eq!(error.request_kind, FrameKind::WorkbenchCreate);
        assert_eq!(error.code, CommandErrorCode::InvalidInput);
        assert!(!error.fatal);
        let WorkbenchAvailability::Unsupported { reason, message } =
            &configured.workbench_support.bubblewrap
        else {
            panic!(
                "available Bubblewrap must clone the parent: reason={:?} message={}",
                error.workbench_reason, error.message
            );
        };
        assert_ne!(*reason, protocol::WorkbenchUnsupportedReason::NotProbed);
        assert_eq!(error.workbench_reason, Some(*reason));
        assert!(
            !message.is_empty() && error.message.contains(message),
            "unsupported engine must report its probed prerequisite failure"
        );
        eprintln!("Bubblewrap boundary explicitly unsupported: {reason:?}");
        let (_, replay) = fixture.connect_with_bootstrap().await;
        assert!(
            !replay
                .projects
                .iter()
                .any(|project| project.parent_project_id() == Some(&parent.id)),
            "failed setup must not register a Native substitute"
        );
        assert!(
            !expected_worktree_path(repo.path(), "feature-bubblewrap-boundary").exists(),
            "unsupported setup must roll back its real worktree"
        );
        assert_eq!(
            git_stdout(
                repo.path(),
                &["status", "--porcelain=v1", "--untracked-files=all"]
            ),
            parent_status,
            "failed setup must leave the parent's dirty state alone"
        );
        assert_eq!(
            replay.settings.workbenches.engine,
            WorkbenchEngine::Bubblewrap
        );
        return;
    }
    let ProjectNotifyPayload::Upsert { project } = created.parse_payload().unwrap() else {
        panic!("engine create must upsert its authoritative project");
    };
    let ProjectSource::GitWorkbench { environment, .. } = &project.source else {
        panic!("engine create must produce a Git workbench");
    };
    let WorkbenchEnvironment::Bubblewrap {
        manifest_path,
        logical_root,
        initialization,
        ..
    } = environment
    else {
        panic!("Bubblewrap selection cannot route through Native");
    };
    assert_eq!(
        logical_root.0, logical,
        "the view must present the clone at its parent's path"
    );
    assert!(matches!(
        initialization,
        WorkbenchInitialization::Captured { .. }
    ));
    let environment_directory = PathBuf::from(&manifest_path.0)
        .parent()
        .expect("environment directory")
        .to_path_buf();
    let root = project.root_paths()[0].clone();
    let child = PathBuf::from(&root.0);
    for file in [
        "README.md",
        "staged.txt",
        "notes.txt",
        "build-output/artifact.bin",
    ] {
        assert_eq!(
            fs::read(child.join(file)).expect("captured child file"),
            fs::read(repo.path().join(file)).expect("parent file"),
            "capture must carry the parent's dirty, untracked and ignored content"
        );
    }
    assert_eq!(
        git_stdout(
            &child,
            &["status", "--porcelain=v1", "--untracked-files=all"]
        ),
        parent_status,
        "capture must reproduce the parent's staged, unstaged and untracked state"
    );
    assert_eq!(git_stdout(&child, &["rev-parse", "HEAD"]), parent_head);
    assert_eq!(
        git_stdout(&child, &["symbolic-ref", "--short", "HEAD"]),
        "feature/bubblewrap-boundary"
    );
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: project.id.clone(),
            force: false,
        })
        .await
        .expect("request unforced removal of a dirty clone");
    let refused = next_frame_matching_on(&mut fixture.client, "dirty removal outcome", |env| {
        env.kind == FrameKind::CommandError
            || (env.kind == FrameKind::ProjectNotify
                && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                ProjectNotifyPayload::Delete { project: deleted } if deleted.id == project.id))
    })
    .await;
    assert_eq!(
        refused.kind,
        FrameKind::CommandError,
        "removing a dirty clone must require force"
    );
    assert_eq!(
        refused.parse_payload::<CommandErrorPayload>().unwrap().code,
        CommandErrorCode::Conflict
    );
    assert_eq!(
        git_stdout(
            &child,
            &["status", "--porcelain=v1", "--untracked-files=all"]
        ),
        parent_status,
        "a refused removal must leave the clone untouched"
    );
    let (caller, caller_start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("execution-path-caller".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: project_roots(&project),
                prompt: "workbench caller".to_owned(),
                images: None,
                backend_kind: BackendKind::Codex,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: BackendAccessMode::Unrestricted,
                session_settings: None,
            },
        })
        .await;
    assert!(
        caller_start.session_id.is_some(),
        "MCP caller must acknowledge its persisted session before spawning a child"
    );
    fixture.finish_turn(&caller).await;
    let caller = caller.new_agent;
    for (path, cause) in [
        (format!("{logical}/../boundary-outside"), "parent traversal"),
        (
            format!("{logical}/dir/../../boundary-outside"),
            "parent traversal",
        ),
        ("/mnt/tyde-git".to_owned(), "Engine-only"),
        ("/mnt/tyde-git/0/worktrees".to_owned(), "Engine-only"),
        ("/mnt/tyde-workspace".to_owned(), "Engine-only"),
        ("/mnt/tyde-runtime/private".to_owned(), "Engine-only"),
        ("/mnt//tyde-runtime/private".to_owned(), "Engine-only"),
        ("/mnt/tyde-producer-receipts".to_owned(), "Engine-only"),
        ("/mnt".to_owned(), "Engine-only"),
    ] {
        let (is_error, body) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_spawn_agent",
            json!({
                "workspace_roots": [path],
                "prompt": "must not register an execution-only host root",
                "backend_kind": "codex"
            }),
        )
        .await;
        assert!(
            is_error && body.contains(cause),
            "MCP must reject unrepresentable host path {path} with {cause}"
        );
    }
    let (is_error, _) = call_agent_control(
        &fixture,
        &caller.agent_id,
        "tyde_spawn_agent",
        json!({
            "workspace_roots": [format!("{logical}//./")],
            "prompt": "inherit the explicitly mapped host workspace",
            "backend_kind": "codex"
        }),
    )
    .await;
    assert!(!is_error, "MCP must map an ordinary logical workspace root");
    let mapped = expect_kind(&mut fixture.client, FrameKind::NewAgent, "mapped MCP child")
        .await
        .parse_payload::<NewAgentPayload>()
        .expect("mapped MCP child payload");
    assert_eq!(mapped.workspace_roots, vec![root.0.clone()]);
    assert_eq!(mapped.project_id, Some(project.id.clone()));
    assert!(
        mapped.parent_agent_id.as_ref() == Some(&caller.agent_id),
        "MCP child must preserve its authenticated caller as parent"
    );
    // Removal relocates live agents, which requires them to be idle.
    fixture::finish_turn_on(&mut fixture.client, &mapped.instance_stream).await;
    for agent_id in [&caller.agent_id, &mapped.agent_id] {
        let (failed, body) =
            call_agent_control(&fixture, agent_id, "tyde_list_workbenches", json!({})).await;
        assert!(!failed, "Bubblewrap worker self-query failed");
        let scope: Value = serde_json::from_str(&body).expect("Bubblewrap scope JSON");
        assert!(
            scope["caller_project_id"] == project.id.0,
            "Bubblewrap caller identity must not be replaced by its Native parent"
        );
        let own = scope["projects"]
            .as_array()
            .expect("scoped projects")
            .iter()
            .find(|entry| entry["project_id"] == project.id.0)
            .expect("caller workbench remains visible");
        assert_eq!(own["environment"]["kind"], "bubblewrap");
    }
    let (_, replay) = fixture.connect_with_bootstrap().await;
    assert!(
        replay.projects.iter().any(|entry| entry == &project),
        "replay must carry the same typed environment and host root"
    );
    fixture
        .client
        .terminal_create(TerminalCreatePayload {
            target: TerminalLaunchTarget::Project {
                project_id: project.id.clone(),
                root: root.clone(),
                relative_cwd: None,
            },
            cols: 120,
            rows: 30,
        })
        .await
        .expect("create real engine terminal");
    let terminal = next_frame_matching_on(&mut fixture.client, "engine terminal", |env| {
        matches!(env.kind, FrameKind::NewTerminal | FrameKind::CommandError)
    })
    .await;
    assert_eq!(
        terminal.kind,
        FrameKind::NewTerminal,
        "engine terminal creation must succeed"
    );
    let terminal = terminal.parse_payload::<NewTerminalPayload>().unwrap();
    let bootstrap =
        next_frame_matching_on(&mut fixture.client, "engine terminal bootstrap", |env| {
            env.stream == terminal.stream
                && matches!(
                    env.kind,
                    FrameKind::TerminalBootstrap
                        | FrameKind::TerminalError
                        | FrameKind::TerminalExit
                )
        })
        .await;
    assert_eq!(
        bootstrap.kind,
        FrameKind::TerminalBootstrap,
        "engine terminal must bootstrap"
    );
    let bootstrap = bootstrap
        .parse_payload::<protocol::TerminalBootstrapPayload>()
        .unwrap();
    assert_eq!(bootstrap.start.project_id, Some(project.id.clone()));
    assert_eq!(bootstrap.start.root, Some(root.clone()));
    let expected = json!({
        "root": logical,
        "status": parent_status,
        "branch": "feature/bubblewrap-boundary",
        "artifact": artifact,
        "host_namespace": fs::read_link("/proc/self/ns/mnt")
            .expect("host namespace")
            .to_string_lossy(),
    });
    let script = format!(
        r#"import json, os, subprocess
expected = json.loads(r'''{expected}''')
root = expected['root']
def git(*args):
    return subprocess.run(['git', *args], check=True, capture_output=True, text=True).stdout
artifact = os.path.join(root, 'build-output', 'artifact.bin')
with open(artifact) as reader:
    ignored = reader.read() == expected['artifact']
with open('/dev/null', 'r+b', buffering=0) as device:
    sample = b'native device probe'
    devices = device.write(sample) == len(sample) and device.read(1) == b''
evidence = {{
    'cwd': os.getcwd() == root,
    'namespace': os.readlink('/proc/self/ns/mnt') != expected['host_namespace'],
    'devices': devices,
    'root_env': os.environ.get('TYDE_WORKBENCH_ROOT') == root,
    'status': git('status', '--porcelain=v1', '--untracked-files=all').strip() == expected['status'],
    'branch': git('symbolic-ref', '--short', 'HEAD').strip() == expected['branch'],
    'ignored': ignored,
}}
with open(artifact, 'w') as writer:
    writer.write('rebuilt in workbench\n')
with open(os.path.join(root, 'README.md'), 'w') as writer:
    writer.write('edited in engine terminal\n')
git('add', '-A')
git('commit', '-qm', 'Commit from the workbench view')
git('push', '-q', 'origin', expected['branch'])
evidence['committed'] = git('status', '--porcelain=v1', '--untracked-files=all').strip() == ''
# Frame machine-readable output after Bash's bracketed-paste CSI plus bare CR.
print('\n' + json.dumps({{'boundary': evidence}}))
"#
    );
    fixture
        .client
        .terminal_send(
            &terminal.terminal_id,
            protocol::TerminalSendPayload {
                data: format!("python3 - <<'TYDE_BOUNDARY_PY'\n{script}TYDE_BOUNDARY_PY\nstatus=$?; printf '\\n{{\"boundary_command_finished\":%s}}\\n' \"$status\"\n"),
            },
        )
        .await
        .expect("run namespace boundary command");
    let mut output = String::new();
    loop {
        let event = next_frame_matching_on(&mut fixture.client, "engine command output", |env| {
            env.stream == terminal.stream
                && matches!(
                    env.kind,
                    FrameKind::TerminalOutput | FrameKind::TerminalError | FrameKind::TerminalExit
                )
        })
        .await;
        assert_eq!(
            event.kind,
            FrameKind::TerminalOutput,
            "terminal must remain running through command completion"
        );
        output.push_str(
            &event
                .parse_payload::<protocol::TerminalOutputPayload>()
                .unwrap()
                .data,
        );
        let records = output
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        if let Some(completed) = records
            .iter()
            .find(|record| record.get("boundary_command_finished").is_some())
        {
            assert_eq!(
                completed["boundary_command_finished"], 0,
                "boundary command failed before producing its assertion record:\n{output}"
            );
            let evidence = records
                .iter()
                .find_map(|value| value["boundary"].as_object())
                .expect("completed boundary command must emit its assertion record");
            let failed = evidence
                .iter()
                .filter(|(_, held)| held.as_bool() != Some(true))
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>();
            assert!(
                evidence.len() == 8 && failed.is_empty(),
                "actual terminal output must establish every boundary; failed={failed:?}"
            );
            break;
        }
    }
    // A shell job inherits the terminal its runtime owns without leading that
    // session, so a nested engine launch must not claim it.
    fixture
        .client
        .terminal_send(
            &terminal.terminal_id,
            protocol::TerminalSendPayload {
                data: "printf '\\n'; python3 /mnt/tyde-runtime/runner.py probe; printf '\\n{\"nested_probe_finished\":%s}\\n' \"$?\"\n".to_owned(),
            },
        )
        .await
        .expect("run nested engine probe");
    let mut output = String::new();
    loop {
        let event = next_frame_matching_on(&mut fixture.client, "nested probe output", |env| {
            env.stream == terminal.stream
                && matches!(
                    env.kind,
                    FrameKind::TerminalOutput | FrameKind::TerminalError | FrameKind::TerminalExit
                )
        })
        .await;
        assert_eq!(
            event.kind,
            FrameKind::TerminalOutput,
            "terminal must remain running through the nested probe"
        );
        output.push_str(
            &event
                .parse_payload::<protocol::TerminalOutputPayload>()
                .unwrap()
                .data,
        );
        let records = output
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        if let Some(completed) = records
            .iter()
            .find(|record| record.get("nested_probe_finished").is_some())
        {
            assert_eq!(
                completed["nested_probe_finished"], 0,
                "nested probe failed:\n{output}"
            );
            let probe = records
                .iter()
                .find(|record| record.get("bubblewrap").is_some())
                .expect("nested probe must report its capabilities");
            let expected = match &configured.workbench_support.nested_namespaces {
                WorkbenchAvailability::Available => json!({"kind": "available"}),
                WorkbenchAvailability::Unsupported { .. } => json!("namespace_denied"),
            };
            let observed = match probe["bubblewrap"]["kind"].as_str() {
                Some("available") => probe["bubblewrap"].clone(),
                _ => probe["bubblewrap"]["reason"].clone(),
            };
            assert_eq!(
                observed, expected,
                "a workbench terminal must support exactly the host's nested namespaces:\n{output}"
            );
            break;
        }
    }
    assert_eq!(
        fs::read_to_string(child.join("README.md")).expect("terminal-edited clone"),
        "edited in engine terminal\n"
    );
    assert_eq!(
        fs::read_to_string(child.join("build-output/artifact.bin")).expect("clone artifact"),
        "rebuilt in workbench\n"
    );
    let parent_unchanged = |phase: &str| {
        assert_eq!(
            fs::read_to_string(repo.path().join("README.md")).expect("parent source"),
            parent_readme,
            "{phase}: workbench writes must not alter the parent checkout"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("build-output/artifact.bin"))
                .expect("parent ignored artifact"),
            artifact,
            "{phase}: the parent's ignored output must stay intact"
        );
        assert_eq!(
            git_stdout(repo.path(), &["ls-files", "--stage"]),
            parent_index,
            "{phase}: the parent index must be unchanged"
        );
        assert_eq!(
            git_stdout(
                repo.path(),
                &["status", "--porcelain=v1", "--untracked-files=all"]
            ),
            parent_status,
            "{phase}: the parent status must be unchanged"
        );
        assert_eq!(git_stdout(repo.path(), &["rev-parse", "HEAD"]), parent_head);
    };
    parent_unchanged("after view commit");
    let pushed = git_stdout(
        remote.path(),
        &["rev-parse", "refs/heads/feature/bubblewrap-boundary"],
    );
    assert_eq!(pushed, git_stdout(&child, &["rev-parse", "HEAD"]));
    assert_eq!(
        git_stdout(remote.path(), &["rev-parse", &format!("{pushed}^")]),
        parent_head,
        "the view commit must build on the captured base"
    );
    assert_eq!(
        git_stdout(remote.path(), &["ls-tree", "-r", "--name-only", &pushed]),
        ".gitignore\nREADME.md\nnotes.txt\nstaged.txt",
        "the pushed commit must carry the captured changes but no ignored output"
    );
    assert_eq!(
        git_stdout(remote.path(), &["show", &format!("{pushed}:README.md")]),
        "edited in engine terminal"
    );
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: project.id.clone(),
            force: false,
        })
        .await
        .expect("remove clean engine workbench and terminal");
    let removed = next_frame_matching_on(&mut fixture.client, "engine removed", |env| {
        env.kind == FrameKind::CommandError
            || (env.kind == FrameKind::ProjectNotify
                && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(),
                ProjectNotifyPayload::Delete { project: deleted } if deleted.id == project.id))
    })
    .await;
    assert_eq!(
        removed.kind,
        FrameKind::ProjectNotify,
        "a committed clone with only ignored output must remove without force: {}",
        removed.payload
    );
    assert!(
        !child.exists(),
        "remove must delete the clone including its ignored output"
    );
    assert!(
        !environment_directory.exists(),
        "remove must finish engine cleanup"
    );
    parent_unchanged("after removal");
    let (_, replay) = fixture.connect_with_bootstrap().await;
    assert!(!replay.projects.iter().any(|entry| entry.id == project.id));
    assert!(replay.projects.iter().any(|entry| entry.id == parent.id));
    assert_eq!(
        replay.settings.workbenches.engine,
        WorkbenchEngine::Bubblewrap
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn running_agent_restarts_across_bubblewrap_boundary() {
    use protocol::{ChatEvent, MessageSender, WorkbenchAvailability, WorkbenchEngine};
    use server::backend::mock::{MockResumeLaunch, launch_binding_report};

    const RELAUNCH_FAILURE: &str = "destination backend refused to launch";
    const ENTRY_FAILED: &str = "Tyde could not enter the destination project";
    const MOVED: &str = "Tyde has moved this conversation into project";

    fn resumed_in(project: &ProjectId, roots: &[String]) -> String {
        launch_binding_report(Some(project), roots)
    }

    fn system_continuations(turn: &fixture::Turn) -> Vec<(usize, &'static str)> {
        turn.chat_events()
            .iter()
            .enumerate()
            .filter_map(|(index, event)| match event {
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, MessageSender::System) =>
                {
                    [ENTRY_FAILED, MOVED]
                        .into_iter()
                        .find(|known| message.content.contains(known))
                        .map(|known| (index, known))
                }
                _ => None,
            })
            .collect()
    }

    fn assert_restarts_stayed_busy(turn: &fixture::Turn, expected: &[&str]) {
        let events = turn.chat_events();
        let continuations = system_continuations(turn);
        let delivered: Vec<&str> = continuations.iter().map(|(_, known)| *known).collect();
        let last_continuation = continuations.last().map(|(index, _)| *index);
        let last_end = events
            .iter()
            .rposition(|event| matches!(event, ChatEvent::StreamEnd(_)));
        let idle = events
            .iter()
            .position(|event| matches!(event, ChatEvent::TypingStatusChanged(false)));
        let order: Vec<String> = turn
            .frames
            .iter()
            .map(|env| {
                if env.kind != FrameKind::ChatEvent {
                    return format!("{:?}", env.kind);
                }
                match env.parse_payload::<ChatEvent>().expect("parse ChatEvent") {
                    ChatEvent::TypingStatusChanged(active) => format!("Typing({active})"),
                    ChatEvent::MessageAdded(message) => {
                        format!("MessageAdded({:?})", message.sender)
                    }
                    ChatEvent::StreamStart(_) => "StreamStart".to_owned(),
                    ChatEvent::StreamDelta(_) => "StreamDelta".to_owned(),
                    ChatEvent::StreamEnd(_) => "StreamEnd".to_owned(),
                    _ => "OtherChatEvent".to_owned(),
                }
            })
            .collect();
        assert!(
            delivered == expected
                && matches!((last_continuation, last_end, idle), (Some(continuation), Some(end), Some(idle)) if continuation < end && end < idle),
            "every restart must stay busy until its continuation finishes: {delivered:?}; order: {order:?}"
        );
    }

    let repo = init_git_repo("bubblewrap-restart");
    // Grok can move inside one engine but cannot restart, so it reaches the
    // restart gate rather than the older gate for backends that cannot move.
    let mut fixture = Fixture::new_with_mock_backend_for_enabled_backends(vec![
        BackendKind::Claude,
        BackendKind::Grok,
    ])
    .await;
    assert!(
        matches!(
            fixture.bootstrap.workbench_support.bubblewrap,
            WorkbenchAvailability::Available
        ),
        "restart regression requires Linux Bubblewrap with unprivileged namespaces; capability={:?}",
        fixture.bootstrap.workbench_support.bubblewrap
    );
    for kind in [BackendKind::Claude, BackendKind::Grok] {
        fixture
            .host_for_test()
            .set_session_schema_ready_for_test(kind)
            .await;
    }
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let parent_roots = project_roots(&parent);
    let write = fixture
        .client
        .replace_setting(
            "/workbenches/engine",
            WorkbenchEngine::Bubblewrap,
            WorkbenchEngine::Native,
        )
        .await
        .expect("select Bubblewrap engine");
    let applied = next_frame_matching_on(&mut fixture.client, "restart engine setting", |env| {
        env.kind == FrameKind::SettingsWriteResult
            && env
                .parse_payload::<protocol::SettingsWriteResultPayload>()
                .unwrap()
                .write_id
                == write
    })
    .await;
    assert!(
        applied
            .parse_payload::<protocol::SettingsWriteResultPayload>()
            .unwrap()
            .applied
    );

    let initial = MockGateHandle::new();
    let recovered = MockGateHandle::new();
    let inside = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Restarting agent",
            MockScript::one(MockTurn::gated_text("Before entry", &initial))
                .with_user_bubbles()
                .with_resume_launch(MockResumeLaunch::Fail(RELAUNCH_FAILURE.to_owned()))
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::gated_launch_binding(&recovered),
                )))
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::gated_launch_binding(&inside),
                )))
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::launch_binding(),
                ))),
        )
        .await;
    let (agent, start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Restarting agent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: parent_roots.clone(),
                prompt: "Work across the boundary".to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    initial.wait_until_entered().await;

    let (mut observer, bootstrap) = fixture.connect_with_bootstrap().await;
    let observer_stream = bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .expect("observer knows the restarting agent")
        .instance_stream
        .clone();
    next_frame_matching_on(&mut observer, "observer attached", |env| {
        env.kind == FrameKind::AgentBootstrap && env.stream == observer_stream
    })
    .await;

    let (failed, created) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_create_workbench",
        json!({
            "parent_project_id": parent.id.0, "branch": "feature/bubblewrap-restart", "action": "enter"
        }),
    )
    .await;
    assert!(
        !failed,
        "a running agent must be able to enter a Bubblewrap workbench: {created}"
    );
    let created: Value = serde_json::from_str(&created).expect("entry JSON");
    assert_eq!(created["entry_scheduled"], true);
    let workbench_id = ProjectId(created["project_id"].as_str().unwrap().to_owned());
    let workbench_roots: Vec<String> = created["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root["worktree_root"].as_str().unwrap().to_owned())
        .collect();

    // The first destination launch fails: the session returns to the source.
    initial.release_one();
    recovered.wait_until_entered().await;
    let (_, after_failure) = fixture.connect_with_bootstrap().await;
    let summary = after_failure
        .agents
        .iter()
        .find(|entry| entry.agent_id == start.agent_id)
        .expect("failed entry keeps the agent");
    assert_eq!(summary.project_id, Some(parent.id.clone()));
    assert_eq!(summary.workspace_roots, parent_roots);

    // The continuation of the failed entry retries explicitly by moving itself.
    let (failed, moved) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": workbench_id.0}),
    )
    .await;
    assert!(!failed, "self move into Bubblewrap must schedule: {moved}");
    assert_eq!(
        serde_json::from_str::<Value>(&moved).expect("move JSON")["entry_scheduled"],
        true
    );
    recovered.release_one();
    inside.wait_until_entered().await;
    let entered = expect_kind(
        &mut observer,
        FrameKind::AgentProjectChanged,
        "Bubblewrap entry",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(
        entered.project_id,
        Some(workbench_id.clone()),
        "the failed relaunch must not have published a project change"
    );
    assert_eq!(entered.agent_id, start.agent_id);
    assert!(entered.session_id == start.session_id);
    assert_eq!(entered.workspace_roots, workbench_roots);
    let (_, inside_bootstrap) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        inside_bootstrap
            .agents
            .iter()
            .filter(|entry| entry.agent_id == start.agent_id
                && entry.project_id == Some(workbench_id.clone()))
            .count(),
        1,
    );
    assert_eq!(
        inside_bootstrap.agents.len(),
        1,
        "restart must not create another agent card"
    );

    let (failed, moved) = call_agent_control(
        &fixture,
        &start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": parent.id.0}),
    )
    .await;
    assert!(
        !failed,
        "self move out of Bubblewrap must schedule: {moved}"
    );
    inside.release_one();
    let whole_flow = fixture.finish_turn(&agent).await;
    let failed_launch = format!(
        "{RELAUNCH_FAILURE}: {}",
        resumed_in(&workbench_id, &workbench_roots)
    );
    assert!(
        whole_flow
            .frames
            .iter()
            .filter(|env| env.kind == FrameKind::AgentError)
            .map(|env| env.parse_payload::<protocol::AgentErrorPayload>().unwrap())
            .any(|error| !error.fatal && error.message.contains(&failed_launch)),
        "a failed relaunch must be reported explicitly and leave the agent usable"
    );
    let replies: Vec<String> = whole_flow
        .chat_events()
        .into_iter()
        .filter_map(|event| match event {
            ChatEvent::StreamEnd(end) => Some(end.message.content),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies,
        [
            "Before entry".to_owned(),
            resumed_in(&parent.id, &parent_roots),
            resumed_in(&workbench_id, &workbench_roots),
            resumed_in(&parent.id, &parent_roots),
        ],
        "each restart must resume the session inside its own binding"
    );
    assert_restarts_stayed_busy(&whole_flow, &[ENTRY_FAILED, MOVED, MOVED]);
    let returned = expect_kind(
        &mut observer,
        FrameKind::AgentProjectChanged,
        "Bubblewrap exit",
    )
    .await
    .parse_payload::<AgentStartPayload>()
    .unwrap();
    assert_eq!(returned.project_id, Some(parent.id.clone()));
    assert_eq!(returned.agent_id, start.agent_id);
    assert!(returned.session_id == start.session_id);
    assert_eq!(returned.workspace_roots, parent_roots);

    let unsupported_gate = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Unsupported agent",
            MockScript::one(MockTurn::gated_text("Stays put", &unsupported_gate)),
        )
        .await;
    let (_unsupported, unsupported) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Unsupported agent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: parent_roots.clone(),
                prompt: "Try to cross the boundary".to_owned(),
                images: None,
                backend_kind: BackendKind::Grok,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    unsupported_gate.wait_until_entered().await;
    for (tool, arguments) in [
        (
            "tyde_create_workbench",
            json!({"parent_project_id": parent.id.0, "branch": "feature/unsupported-restart", "action": "enter"}),
        ),
        (
            "tyde_move_to_project",
            json!({"project_id": workbench_id.0}),
        ),
    ] {
        let (failed, body) =
            call_agent_control(&fixture, &unsupported.agent_id, tool, arguments).await;
        assert!(
            failed && body.contains("cannot restart a conversation"),
            "{tool} must reject a backend without restart support: {body}"
        );
    }
    unsupported_gate.release_one();

    // Stop gives up on a destination that never comes up and resumes the
    // source; Close during the next hung relaunch leaves the session there.
    let before_hang = MockGateHandle::new();
    let hung = MockGateHandle::new();
    let close_hung = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Cancelled restart agent",
            MockScript::one(MockTurn::gated_text("Before the hang", &before_hang))
                .with_user_bubbles()
                .with_resume_launch(MockResumeLaunch::hang(&hung))
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::launch_binding(),
                )))
                .with_resume_launch(MockResumeLaunch::hang(&close_hung))
                .with_resume_launch(MockResumeLaunch::Script(MockScript::one(
                    MockTurn::launch_binding(),
                ))),
        )
        .await;
    let (cancelled_agent, cancelled_start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Cancelled restart agent".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(parent.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: parent_roots.clone(),
                prompt: "Move and get stuck".to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    let cancelled_session = cancelled_start
        .session_id
        .clone()
        .expect("cancelled restart session identity");
    before_hang.wait_until_entered().await;
    let (failed, moved) = call_agent_control(
        &fixture,
        &cancelled_start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": workbench_id.0}),
    )
    .await;
    assert!(!failed, "hanging move must schedule: {moved}");
    before_hang.release_one();
    hung.wait_until_entered().await;
    fixture
        .client
        .interrupt(&cancelled_agent.stream)
        .await
        .unwrap();
    let stopped = fixture.finish_turn(&cancelled_agent).await;
    assert_eq!(
        system_continuations(&stopped),
        Vec::new(),
        "a stopped restart must not start another turn"
    );
    let cancelled_stream = cancelled_agent.stream.clone();
    // AgentError has its own output lane, so it can land on either side of the idle.
    let cancelled_error = match stopped
        .frames
        .iter()
        .find(|env| env.kind == FrameKind::AgentError)
    {
        Some(env) => env.clone(),
        None => {
            fixture
                .next_frame_matching("stopped restart reports cancellation", |env| {
                    env.kind == FrameKind::AgentError && env.stream == cancelled_stream
                })
                .await
        }
    }
    .parse_payload::<protocol::AgentErrorPayload>()
    .unwrap();
    assert!(!cancelled_error.fatal);
    assert_eq!(
        cancelled_error.message,
        "Project entry cancelled. Your project is unchanged."
    );
    // Reading the control queues behind any held command, so a Stop replayed
    // after its restart was cancelled has reached the backend by now.
    assert_eq!(
        fixture
            .mock_by_id(&cancelled_start.agent_id)
            .await
            .unawaited_interrupt_requests(),
        0,
        "the Stop that cancelled the restart must not reach the restored backend"
    );
    let (_, after_stop) = fixture.connect_with_bootstrap().await;
    let summary = after_stop
        .agents
        .iter()
        .find(|entry| entry.agent_id == cancelled_start.agent_id)
        .expect("Stop keeps the agent");
    assert_eq!(summary.project_id, Some(parent.id.clone()));
    assert_eq!(summary.workspace_roots, parent_roots);
    fixture
        .client
        .send_message(
            &cancelled_agent.stream,
            "Report where you resumed".to_owned(),
        )
        .await
        .unwrap();
    fixture
        .finish_turn(&cancelled_agent)
        .await
        .assert_stream_end_contains(&resumed_in(&parent.id, &parent_roots));

    let (failed, moved) = call_agent_control(
        &fixture,
        &cancelled_start.agent_id,
        "tyde_move_to_project",
        json!({"project_id": workbench_id.0}),
    )
    .await;
    assert!(!failed, "the stopped agent can try again: {moved}");
    close_hung.wait_until_entered().await;
    fixture
        .client
        .close_agent(&cancelled_agent.stream)
        .await
        .unwrap();
    let mut delivered_continuation = false;
    let mut removed = false;
    let mut cancellation = None;
    fixture
        .next_frame_matching("closed restart finishes the agent", |env| {
            if env.stream == cancelled_stream
                && env.kind == FrameKind::ChatEvent
                && matches!(
                    env.parse_payload::<ChatEvent>(),
                    Ok(ChatEvent::MessageAdded(message))
                        if matches!(message.sender, MessageSender::System)
                )
            {
                delivered_continuation = true;
            }
            if env.stream == cancelled_stream && env.kind == FrameKind::AgentError {
                cancellation = Some(
                    env.parse_payload::<protocol::AgentErrorPayload>()
                        .expect("close cancellation error"),
                );
            }
            removed |= env.kind == FrameKind::AgentClosed
                && env
                    .parse_payload::<protocol::AgentClosedPayload>()
                    .is_ok_and(|closed| closed.agent_id == cancelled_start.agent_id);
            // Removal precedes teardown; consume the cancelled restart's own
            // terminal error before asking the strict spawn helper for a new card.
            removed && cancellation.is_some()
        })
        .await;
    let cancellation = cancellation.expect("close reports cancelled project entry");
    assert!(!cancellation.fatal);
    assert_eq!(
        cancellation.message,
        "Project entry cancelled. Your project is unchanged."
    );
    assert!(
        !delivered_continuation,
        "a cancelled restart must not start another turn"
    );
    // Close left the session stopped in its source, so the last scripted resume
    // is still unused and only opens where the session was moved back to.
    let (resumed, _) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Resumed after Close".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::Resume {
                session_id: cancelled_session,
                prompt: Some("Report where you resumed".to_owned()),
            },
        })
        .await;
    fixture
        .finish_turn(&resumed)
        .await
        .assert_stream_end_contains(&resumed_in(&parent.id, &parent_roots));

    // Leaving Bubblewrap needs a restart even when new workbenches are native,
    // and the refusal comes before a workbench exists.
    let inside_gate = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Unsupported agent inside",
            MockScript::one(MockTurn::gated_text("Stays inside", &inside_gate)),
        )
        .await;
    let (_inside_agent, inside_start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("Unsupported agent inside".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(workbench_id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: workbench_roots.clone(),
                prompt: "Try to leave the boundary".to_owned(),
                images: None,
                backend_kind: BackendKind::Grok,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await;
    drop(reservation);
    inside_gate.wait_until_entered().await;
    let write = fixture
        .client
        .replace_setting(
            "/workbenches/engine",
            WorkbenchEngine::Native,
            WorkbenchEngine::Bubblewrap,
        )
        .await
        .expect("select native engine");
    let applied = next_frame_matching_on(&mut fixture.client, "native engine setting", |env| {
        env.kind == FrameKind::SettingsWriteResult
            && env
                .parse_payload::<protocol::SettingsWriteResultPayload>()
                .unwrap()
                .write_id
                == write
    })
    .await;
    assert!(
        applied
            .parse_payload::<protocol::SettingsWriteResultPayload>()
            .unwrap()
            .applied
    );
    let (failed, body) = call_agent_control(
        &fixture,
        &inside_start.agent_id,
        "tyde_create_workbench",
        json!({"parent_project_id": parent.id.0, "branch": "feature/leaves-bubblewrap", "action": "enter"}),
    )
    .await;
    assert!(
        failed && body.contains("cannot restart a conversation"),
        "leaving Bubblewrap must reject a backend without restart support: {body}"
    );
    assert_eq!(
        git_stdout(
            repo.path(),
            &["branch", "--list", "feature/leaves-bubblewrap"]
        ),
        "",
        "the refused entry must not create a workbench"
    );
    inside_gate.release_one();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_service_lifecycle_preserves_command_outcomes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut fixture = Fixture::new().await;
    assert!(
        matches!(
            fixture.bootstrap.workbench_support.bubblewrap,
            protocol::WorkbenchAvailability::Available
        ),
        "service lifecycle regression requires Linux Bubblewrap with unprivileged user/mount namespaces; capability={:?}",
        fixture.bootstrap.workbench_support.bubblewrap
    );
    let control = tempfile::Builder::new()
        .prefix("tyde-service-")
        .tempdir_in("/tmp")
        .expect("owned control directory");
    let service_listener = tokio::net::UnixListener::bind(control.path().join("service"))
        .expect("service exit control");
    let descendant_listener = tokio::net::UnixListener::bind(control.path().join("descendant"))
        .expect("descendant event control");
    let repo = init_git_repo("service-failure");
    fs::create_dir(repo.path().join(".tyde")).expect("project configuration directory");
    fs::write(repo.path().join(".tyde/workbench.json"), serde_json::to_vec(&json!({"environment":{"CONTROL_DIR":control.path()},"services":[{"name":"required","command":["python3","service.py"],"environment":{},"ready_notification":"ready.sock","stop_command":[]}]})).unwrap()).expect("generic service configuration");
    fs::write(
        repo.path().join("service.py"),
        r#"import os,pathlib,socket
runtime=pathlib.Path(os.environ['TYDE_WORKBENCH_RUNTIME'])
(runtime/'service.pid').write_text(str(os.getpid()))
with socket.socket(socket.AF_UNIX) as control:
 control.connect(os.environ['CONTROL_DIR']+'/service')
 with socket.socket(socket.AF_UNIX) as ready:
  ready.connect(str(runtime/'ready.sock'));ready.sendall(b'actual-ready')
 assert control.recv(1)==b'X'
"#,
    )
    .expect("real foreground service");
    fs::write(repo.path().join("command.py"), r#"import os,pathlib,select,socket,sys
assert os.tcgetpgrp(0)==os.getpgrp(), 'native command must own the terminal before input'
read,write=os.pipe()
if os.fork():
 os.close(write);assert os.read(read,1)==b'R';os._exit(int(sys.argv[1]))
os.close(read)
parent=os.pidfd_open(os.getppid())
service=os.pidfd_open(int(pathlib.Path(os.environ['TYDE_WORKBENCH_RUNTIME']+'/service.pid').read_text()))
os.write(write,b'R');os.close(write)
select.select([parent],[],[])
with socket.socket(socket.AF_UNIX) as control:
 control.connect(os.environ['CONTROL_DIR']+'/descendant');control.sendall(b'P')
 if sys.argv[2]=='0':
  assert control.recv(1)==b'R'
  os._exit(42)
 select.select([service],[],[])
os._exit(0)
"#).expect("command with real owned descendant");
    git(repo.path(), &["add", "."]);
    git(
        repo.path(),
        &["commit", "-m", "Explicit service failure workload"],
    );
    let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
    let write = fixture
        .client
        .replace_setting(
            "/workbenches/engine",
            protocol::WorkbenchEngine::Bubblewrap,
            protocol::WorkbenchEngine::Native,
        )
        .await
        .expect("select engine");
    let result = next_frame_matching_on(&mut fixture.client, "service engine setting", |e| {
        e.kind == FrameKind::SettingsWriteResult
            && e.parse_payload::<protocol::SettingsWriteResultPayload>()
                .unwrap()
                .write_id
                == write
    })
    .await;
    assert!(
        result
            .parse_payload::<protocol::SettingsWriteResultPayload>()
            .unwrap()
            .applied
    );
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id,
            branch: GitBranchName("qa-service-failure".into()),
            name: "Service failure".into(),
        })
        .await
        .expect("create service workbench");
    let result = next_frame_matching_on(&mut fixture.client, "service workbench", |e| {
        matches!(e.kind, FrameKind::ProjectNotify | FrameKind::CommandError)
    })
    .await;
    assert_eq!(
        result.kind,
        FrameKind::ProjectNotify,
        "service lifecycle regression requires working Bubblewrap namespaces; creation must succeed, reason={:?}",
        (result.kind == FrameKind::CommandError).then(|| result
            .parse_payload::<CommandErrorPayload>()
            .unwrap()
            .workbench_reason)
    );
    let ProjectNotifyPayload::Upsert { project } = result.parse_payload().unwrap() else {
        panic!("workbench upsert required")
    };
    let root = project.root_paths()[0].clone();
    for (foreground, fail_service) in [(0, false), (23, false), (0, true)] {
        fixture
            .client
            .terminal_create(TerminalCreatePayload {
                target: TerminalLaunchTarget::Project {
                    project_id: project.id.clone(),
                    root: root.clone(),
                    relative_cwd: None,
                },
                cols: 100,
                rows: 25,
            })
            .await
            .expect("real engine terminal");
        let terminal = expect_kind(
            &mut fixture.client,
            FrameKind::NewTerminal,
            "service terminal",
        )
        .await
        .parse_payload::<NewTerminalPayload>()
        .unwrap();
        expect_kind(
            &mut fixture.client,
            FrameKind::TerminalBootstrap,
            "service terminal bootstrap",
        )
        .await;
        fixture
            .client
            .terminal_send(
                &terminal.terminal_id,
                protocol::TerminalSendPayload {
                    data: format!(
                        "exec python3 command.py {foreground} {}\n",
                        u8::from(fail_service)
                    ),
                },
            )
            .await
            .expect("execute real command");
        let (mut service, _) = tokio::select! {
            accepted = service_listener.accept() => accepted.expect("owned service control connection"),
            event = next_frame_matching_on(&mut fixture.client, "service startup outcome", |event| {
                event.stream == terminal.stream && matches!(event.kind, FrameKind::TerminalExit | FrameKind::TerminalError)
            }) => panic!("runtime exited before its required service connected: {:?}", event.kind),
        };
        let (mut descendant, _) = tokio::select! {
            accepted = descendant_listener.accept() => accepted.expect("owned descendant control connection"),
            event = next_frame_matching_on(&mut fixture.client, "descendant startup outcome", |event| {
                event.stream == terminal.stream && matches!(event.kind, FrameKind::TerminalExit | FrameKind::TerminalError)
            }) => panic!("runtime exited before its owned descendant connected: {:?}", event.kind),
        };
        assert_eq!(
            descendant
                .read_u8()
                .await
                .expect("foreground completed event"),
            b'P'
        );
        if fail_service {
            service
                .write_all(b"X")
                .await
                .expect("request actual required-service exit after foreground settled");
        } else {
            descendant
                .write_all(b"R")
                .await
                .expect("release adopted descendant with its own nonzero status");
        }
        let mut output = String::new();
        let exit = loop {
            let event = next_frame_matching_on(
                &mut fixture.client,
                "service failure terminal outcome",
                |e| {
                    e.stream == terminal.stream
                        && matches!(
                            e.kind,
                            FrameKind::TerminalOutput
                                | FrameKind::TerminalExit
                                | FrameKind::TerminalError
                        )
                },
            )
            .await;
            match event.kind {
                FrameKind::TerminalOutput => output.push_str(
                    &event
                        .parse_payload::<protocol::TerminalOutputPayload>()
                        .unwrap()
                        .data,
                ),
                FrameKind::TerminalExit => {
                    break event
                        .parse_payload::<protocol::TerminalExitPayload>()
                        .unwrap();
                }
                _ => panic!("terminal transport failed instead of completing the runtime"),
            }
        };
        assert_eq!(
            descendant
                .read_u8()
                .await
                .expect_err("owned descendant must close")
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        eprintln!(
            "SERVICE FAILURE boundary: exit_code={:?} typed_failure={} output_bytes={}",
            exit.exit_code,
            output.contains("\"reason\": \"runtime_service_failed\""),
            output.len()
        );
        if fail_service {
            assert_ne!(
                exit.exit_code,
                Some(0),
                "required service exit after foreground completion must fail the environment"
            );
            assert!(
                output.contains("\"reason\": \"runtime_service_failed\""),
                "actual terminal output must surface the typed runtime service failure"
            );
        } else {
            // A shell owns its outcome; unrelated adopted exit statuses must not
            // turn an otherwise successful check into a failure when sccache runs.
            assert_eq!(exit.exit_code, Some(foreground));
            assert!(!output.contains("\"reason\": \"runtime_service_failed\""));
        }
    }
    fixture
        .client
        .workbench_remove(WorkbenchRemovePayload {
            id: project.id.clone(),
            force: true,
        })
        .await
        .expect("cleanup failed-runtime workbench");
    next_frame_matching_on(&mut fixture.client,"service workbench removed",|e|e.kind==FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>().unwrap(),ProjectNotifyPayload::Delete {project:p} if p.id==project.id)).await;
    assert!(!Path::new(&root.0).exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_multiroot_capture_reuse_and_independence() {
    use protocol::{WorkbenchEngine, WorkbenchEnvironment, WorkbenchInitialization};

    // A host compiler-cache daemon runs outside the view, where a logical
    // parent path names the parent's files, so these builds compile locally.
    const CARGO: &str = "env -u CARGO_BUILD_RUSTC_WRAPPER -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET_DIR RUSTC_WRAPPER= cargo";
    const STATUS: &[&str] = &["status", "--porcelain=v1", "--untracked-files=all"];

    async fn terminal(client: &mut client::Connection, project: &Project) -> NewTerminalPayload {
        client
            .terminal_create(TerminalCreatePayload {
                target: TerminalLaunchTarget::Project {
                    project_id: project.id.clone(),
                    root: project.root_paths()[0].clone(),
                    relative_cwd: None,
                },
                cols: 160,
                rows: 40,
            })
            .await
            .unwrap();
        let terminal = expect_kind(client, FrameKind::NewTerminal, "project terminal")
            .await
            .parse_payload()
            .unwrap();
        expect_kind(client, FrameKind::TerminalBootstrap, "terminal bootstrap").await;
        terminal
    }

    async fn command(
        client: &mut client::Connection,
        terminal: &NewTerminalPayload,
        command: &str,
    ) {
        client.terminal_send(&terminal.terminal_id, protocol::TerminalSendPayload {
            data: format!("{command}\nstatus=$?; printf '\\n{{\"build_finished\":%s}}\\n' \"$status\"\n"),
        }).await.unwrap();
        let mut output = String::new();
        loop {
            let event = next_frame_matching_on(client, "explicit command completion", |env| {
                env.stream == terminal.stream
                    && matches!(
                        env.kind,
                        FrameKind::TerminalOutput
                            | FrameKind::TerminalError
                            | FrameKind::TerminalExit
                    )
            })
            .await;
            assert_eq!(
                event.kind,
                FrameKind::TerminalOutput,
                "terminal must remain usable"
            );
            output.push_str(
                &event
                    .parse_payload::<protocol::TerminalOutputPayload>()
                    .unwrap()
                    .data,
            );
            if let Some(record) = output
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|value| value.get("build_finished").is_some())
            {
                assert_eq!(
                    record["build_finished"], 0,
                    "explicit command must succeed:\n{output}"
                );
                return;
            }
        }
    }

    async fn remove(client: &mut client::Connection, project: &Project) {
        client
            .workbench_remove(WorkbenchRemovePayload {
                id: project.id.clone(),
                force: true,
            })
            .await
            .unwrap();
        let event = next_frame_matching_on(client, "dirty clone removal", |env| env.kind == FrameKind::CommandError || (env.kind == FrameKind::ProjectNotify && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(), ProjectNotifyPayload::Delete { project: removed } if removed.id == project.id))).await;
        assert_eq!(
            event.kind,
            FrameKind::ProjectNotify,
            "forced removal of a dirty clone must succeed"
        );
        assert!(
            project
                .root_paths()
                .iter()
                .all(|root| !Path::new(&root.0).exists()),
            "removal must delete every clone root including its build output"
        );
    }

    fn run(binary: &Path) -> String {
        let output = Command::new(binary).output().expect("run built binary");
        assert!(output.status.success());
        String::from_utf8(output.stdout).expect("UTF-8 binary output")
    }

    let workspace = tempfile::tempdir().unwrap();
    let workspace_path = fs::canonicalize(workspace.path()).unwrap();
    let rust = workspace_path.join("rust");
    let shared = workspace_path.join("shared");
    for root in [&rust, &shared] {
        fs::create_dir_all(root.join("src")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "tests@example.com"]);
        git(root, &["config", "user.name", "Tests"]);
        fs::write(root.join(".gitignore"), "/target/\n/Cargo.lock\n").unwrap();
    }
    fs::write(rust.join("Cargo.toml"), "[package]\nname='reuse_app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nreuse_shared={path='../shared'}\n").unwrap();
    fs::write(
        rust.join("src/main.rs"),
        "fn main() { println!(\"{}\", reuse_shared::value()); }\n",
    )
    .unwrap();
    fs::write(
        shared.join("Cargo.toml"),
        "[package]\nname='reuse_shared'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(shared.join("src/lib.rs"), "pub fn value() -> u32 { 42 }\n").unwrap();
    for root in [&rust, &shared] {
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "Committed source"]);
    }
    let parent_lib = "pub fn value() -> u32 { 43 }\n";
    fs::write(shared.join("src/lib.rs"), parent_lib).unwrap();
    fs::write(rust.join("notes.txt"), "untracked parent notes\n").unwrap();

    let mut fixture = Fixture::new().await;
    let parent = create_project(&mut fixture.client, vec![rust.as_path(), shared.as_path()]).await;
    let parent_terminal = terminal(&mut fixture.client, &parent).await;
    command(
        &mut fixture.client,
        &parent_terminal,
        &format!("{CARGO} build --offline && (cd ../shared && {CARGO} build --offline)"),
    )
    .await;
    let parent_binary = fs::read(rust.join("target/debug/reuse_app")).unwrap();
    assert_eq!(run(&rust.join("target/debug/reuse_app")), "43\n");
    let parent_status = [&rust, &shared].map(|root| git_stdout(root, STATUS));
    assert!(parent_status.iter().all(|status| !status.is_empty()));
    fixture
        .client
        .replace_setting(
            "/workbenches/engine",
            WorkbenchEngine::Bubblewrap,
            WorkbenchEngine::Native,
        )
        .await
        .unwrap();
    expect_kind(
        &mut fixture.client,
        FrameKind::SettingsWriteResult,
        "select engine",
    )
    .await;
    fixture
        .client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: parent.id.clone(),
            branch: GitBranchName("capture-edited".into()),
            name: "Edited view".into(),
        })
        .await
        .unwrap();
    let event = next_frame_matching_on(&mut fixture.client, "captured creation", |env| {
        matches!(env.kind, FrameKind::ProjectNotify | FrameKind::CommandError)
    })
    .await;
    if event.kind == FrameKind::CommandError {
        let error = event.parse_payload::<CommandErrorPayload>().unwrap();
        panic!(
            "multiroot capture requires working Bubblewrap namespaces: reason={:?} message={}",
            error.workbench_reason, error.message
        );
    }
    let ProjectNotifyPayload::Upsert { project: edited } = event.parse_payload().unwrap() else {
        panic!("created workbench")
    };
    let sibling = create_workbench(&mut fixture.client, &parent, "capture-sibling").await;
    for project in [&edited, &sibling] {
        let ProjectSource::GitWorkbench {
            environment:
                WorkbenchEnvironment::Bubblewrap {
                    logical_root,
                    additional_roots,
                    build_blockers,
                    initialization: WorkbenchInitialization::Captured { .. },
                    ..
                },
            ..
        } = &project.source
        else {
            panic!("multiroot workbench must be a captured Bubblewrap clone");
        };
        assert_eq!(
            [logical_root.0.as_str()]
                .into_iter()
                .chain(additional_roots.iter().map(|root| root.0.as_str()))
                .collect::<Vec<_>>(),
            [rust.to_str().unwrap(), shared.to_str().unwrap()],
            "each root must be viewed at its own parent path"
        );
        assert!(build_blockers.is_empty());
        let roots = project.root_paths();
        for (index, root) in roots.iter().enumerate() {
            let root = Path::new(&root.0);
            assert!(root.join("target/debug").is_dir(), "build output captured");
            assert_eq!(
                git_stdout(root, STATUS),
                parent_status[index],
                "dirty state captured"
            );
        }
        assert_eq!(
            fs::read(Path::new(&roots[0].0).join("target/debug/reuse_app")).unwrap(),
            parent_binary
        );
        assert_eq!(
            fs::read_to_string(Path::new(&roots[1].0).join("src/lib.rs")).unwrap(),
            parent_lib
        );
    }
    let view = terminal(&mut fixture.client, &edited).await;
    command(
        &mut fixture.client,
        &view,
        &format!("{CARGO} build --offline --message-format=json > target/reuse.jsonl"),
    )
    .await;
    let edited_roots = edited.root_paths();
    let edited_rust = PathBuf::from(&edited_roots[0].0);
    let mut units = fs::read_to_string(edited_rust.join("target/reuse.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("complete Cargo JSON record"))
        .filter(|record| record["reason"] == "compiler-artifact")
        .map(|record| json!({"target": record["target"]["name"], "fresh": record["fresh"]}))
        .collect::<Vec<_>>();
    units.sort_by(|a, b| a["target"].as_str().cmp(&b["target"].as_str()));
    assert_eq!(
        units,
        [
            json!({"target": "reuse_app", "fresh": true}),
            json!({"target": "reuse_shared", "fresh": true}),
        ],
        "the captured parent build must be fresh in the view"
    );
    command(
        &mut fixture.client,
        &view,
        &format!("printf 'pub fn value() -> u32 {{ 44 }}\\n' > ../shared/src/lib.rs && {CARGO} build --offline && target/debug/reuse_app > target/edited.txt"),
    )
    .await;
    assert_eq!(
        fs::read_to_string(edited_rust.join("target/edited.txt")).unwrap(),
        "44\n",
        "a view edit to a sibling root must rebuild against that root's clone"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&edited_roots[1].0).join("src/lib.rs")).unwrap(),
        "pub fn value() -> u32 { 44 }\n"
    );
    let sibling_roots = sibling.root_paths();
    for (source, binary, owner) in [
        (
            shared.clone(),
            rust.join("target/debug/reuse_app"),
            "parent",
        ),
        (
            PathBuf::from(&sibling_roots[1].0),
            Path::new(&sibling_roots[0].0).join("target/debug/reuse_app"),
            "sibling",
        ),
    ] {
        assert_eq!(
            fs::read_to_string(source.join("src/lib.rs")).unwrap(),
            parent_lib,
            "a view edit must not reach the {owner} source"
        );
        assert_eq!(
            fs::read(&binary).unwrap(),
            parent_binary,
            "a view build must not reach the {owner} output"
        );
    }
    remove(&mut fixture.client, &edited).await;
    remove(&mut fixture.client, &sibling).await;
    assert_eq!(
        [&rust, &shared].map(|root| git_stdout(root, STATUS)),
        parent_status
    );
    assert_eq!(run(&rust.join("target/debug/reuse_app")), "43\n");
    assert!(
        shared.join("target/debug").is_dir(),
        "removal must not delete the parent's ignored output"
    );
}

#[tokio::test]
async fn interrupted_creation_rolls_back_before_identical_retry() {
    for prepared in [false, true] {
        let repo = init_git_repo("creation-crash");
        let aliases = tempfile::tempdir().unwrap();
        let ancestor = aliases.path().join("source-parent");
        #[cfg(unix)]
        std::os::unix::fs::symlink(repo.path().parent().unwrap(), &ancestor).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(repo.path().parent().unwrap(), &ancestor).unwrap();
        let aliased_repo = ancestor.join(repo.path().file_name().unwrap());
        let mut fixture = Fixture::new_with_settings_file(&json!({"settings": {"workbenches": {"engine": if prepared { "bubblewrap" } else { "native" }}}}).to_string()).await;
        let second = init_git_repo("creation-crash-second");
        let parent = create_project(&mut fixture.client, vec![&aliased_repo, second.path()]).await;
        let caller = spawn_project_caller(
            &mut fixture.client,
            &parent,
            "creation witness",
            BackendAccessMode::Unrestricted,
        )
        .await;
        let (reached, release) = if prepared {
            fixture
                .host_for_test()
                .hold_prepared_workbench_creation_for_test()
                .await
        } else {
            fixture
                .host_for_test()
                .hold_next_workbench_creation_for_test()
                .await
        };
        fixture
            .client
            .workbench_create(WorkbenchCreatePayload {
                parent_project_id: parent.id.clone(),
                branch: GitBranchName("crash-owned".into()),
                name: "Interrupted".into(),
            })
            .await
            .expect("send creation");
        reached.await.expect("Git completed before crash");
        let root = expected_worktree_path(repo.path(), "crash-owned");
        assert!(root.exists(), "real Git side effect reached");
        let other_root = expected_worktree_path(second.path(), "crash-owned");
        let (failed, listed) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_list_workbenches",
            json!({}),
        )
        .await;
        assert!(!failed, "typed creation witness must be available");
        let listed: Value = serde_json::from_str(&listed).expect("typed workbench list");
        let intent: protocol::WorkbenchCreationIntent =
            serde_json::from_value(listed["interrupted_creations"][0].clone())
                .expect("durable ownership intent exposed over MCP");
        let environment = intent
            .environment_directory
            .map(|path| PathBuf::from(path.0));
        let mut staging = None;
        if prepared {
            assert!(
                environment
                    .as_ref()
                    .is_some_and(|path| path.join("manifest.json").exists()),
                "real environment preparation completed before crash"
            );
            let directory = environment.as_ref().unwrap();
            fs::remove_file(directory.join("manifest.json"))
                .expect("interrupt the disposable environment before manifest completion");
            let claim = intent
                .operation
                .0
                .strip_prefix("/project-operation/")
                .unwrap();
            let path = directory.parent().unwrap().join(format!(".claim-{claim}"));
            fs::rename(directory, &path)
                .expect("preserve the actual acquired directory at the pre-rename boundary");
            staging = Some(path);
        } else {
            fs::remove_dir_all(&root).expect("remove only the disposable owned source");
            assert!(
                git_stdout(repo.path(), &["worktree", "list", "--porcelain"])
                    .contains(root.to_str().unwrap()),
                "real Git registration survives the missing directory"
            );
        }
        fixture
            .host_for_test()
            .crash_project_catalog_for_test()
            .await;
        drop(release);
        fixture.relaunch_host_after_kill().await;
        let recovered =
            next_frame_matching_on(&mut fixture.client, "durable recovery settlement", |env| {
                env.kind == FrameKind::ProjectOperation
                    && env
                        .parse_payload::<protocol::ProjectOperationPayload>()
                        .is_ok_and(|operation| {
                            operation.stream == intent.operation
                                && match operation.state {
                                    protocol::ProjectOperationState::Failed {
                                        cleanup_may_be_partial: false,
                                        ..
                                    } => true,
                                    protocol::ProjectOperationState::Failed {
                                        ref message, ..
                                    } => message.contains("Source is not the claimed Git worktree"),
                                    _ => false,
                                }
                        })
            })
            .await
            .parse_payload::<protocol::ProjectOperationPayload>()
            .unwrap();
        assert!(
            matches!(
                recovered.state,
                protocol::ProjectOperationState::Failed {
                    cleanup_may_be_partial: false,
                    ..
                }
            ),
            "canonical identity must recover an untouched source reached through a symlinked parent ancestor"
        );
        assert!(
            !root.exists() && !other_root.exists(),
            "all owned roots rolled back before retry"
        );
        assert!(
            environment.as_ref().is_none_or(|path| !path.exists()),
            "owned environment rolled back before retry"
        );
        assert!(
            staging.as_ref().is_none_or(|path| !path.exists()),
            "owned pre-rename staging directory is recovered without a complete manifest"
        );
        assert!(
            !git_stdout(repo.path(), &["worktree", "list", "--porcelain"])
                .contains(root.to_str().unwrap()),
            "rollback settles the exact Git registration even without its source directory"
        );
        let replacement = create_workbench(&mut fixture.client, &parent, "crash-owned").await;
        assert!(
            replacement.is_workbench(),
            "identical create succeeds after owned recovery"
        );
        let bootstrap = fixture.relaunch_host_after_kill().await;
        assert!(
            bootstrap
                .projects
                .iter()
                .any(|project| project.id == replacement.id),
            "catalog commit survives restart without rollback"
        );
        fixture
            .client
            .workbench_remove(WorkbenchRemovePayload {
                id: replacement.id,
                force: false,
            })
            .await
            .unwrap();
        // Bubblewrap publishes intermediate Removing upserts before final Delete.
        next_frame_matching_on(&mut fixture.client, "disposable replacement deleted", |env| {
            env.kind == FrameKind::ProjectNotify && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(), ProjectNotifyPayload::Delete { project } if project.root_paths().iter().any(|path| Path::new(&path.0) == root))
        }).await;
        assert!(!root.exists(), "disposable worktree removed");
        eprintln!(
            "CREATION CRASH EVIDENCE: real Git add, actor loss, fresh protocol host, identical create and removal"
        );
    }
}

#[tokio::test]
async fn interrupted_creation_preserves_unowned_paths_and_supports_explicit_recovery() {
    for (environment_replacement, relocated) in [(false, false), (false, true), (true, false)] {
        let repo = init_git_repo("creation-ownership");
        git(repo.path(), &["branch", "protected"]);
        let protected = git_stdout(repo.path(), &["rev-parse", "protected"]);
        let mut fixture = Fixture::new_with_settings_file(&json!({"settings": {"workbenches": {"engine": if environment_replacement { "bubblewrap" } else { "native" }}}}).to_string()).await;
        let parent = create_project(&mut fixture.client, vec![repo.path()]).await;
        let caller = spawn_project_caller(
            &mut fixture.client,
            &parent,
            "ownership witness",
            BackendAccessMode::Unrestricted,
        )
        .await;
        if environment_replacement {
            let (reached, release) = fixture
                .host_for_test()
                .hold_next_workbench_creation_for_test()
                .await;
            fixture
                .client
                .workbench_create(WorkbenchCreatePayload {
                    parent_project_id: parent.id.clone(),
                    branch: GitBranchName("occupied-environment".into()),
                    name: "Occupied environment".into(),
                })
                .await
                .unwrap();
            reached.await.expect("hold before environment acquisition");
            let (failed, listed) = call_agent_control(
                &fixture,
                &caller.agent_id,
                "tyde_list_workbenches",
                json!({}),
            )
            .await;
            assert!(!failed);
            let listed: Value = serde_json::from_str(&listed).unwrap();
            let intent: protocol::WorkbenchCreationIntent =
                serde_json::from_value(listed["interrupted_creations"][0].clone()).unwrap();
            let directory = PathBuf::from(intent.environment_directory.unwrap().0);
            fs::create_dir_all(directory.parent().unwrap()).unwrap();
            fs::create_dir(&directory).unwrap();
            let sentinel = b"foreign occupant\x00\xff\n";
            let foreign_claim = br#"{"claim":"different-owner"}"#;
            fs::write(directory.join("unknown"), sentinel).unwrap();
            fs::write(directory.join("claim.json"), foreign_claim).unwrap();
            release
                .send(())
                .expect("resume real prepare with occupied path");
            let rejected = next_frame_matching_on(
                &mut fixture.client,
                "occupied environment creation rejected",
                |env| {
                    env.kind == FrameKind::ProjectOperation
                        && env
                            .parse_payload::<protocol::ProjectOperationPayload>()
                            .is_ok_and(|progress| {
                                progress.stream == intent.operation
                                    && matches!(
                                        progress.state,
                                        protocol::ProjectOperationState::Failed { .. }
                                            | protocol::ProjectOperationState::Committed { .. }
                                    )
                            })
                },
            )
            .await;
            assert!(matches!(
                rejected
                    .parse_payload::<protocol::ProjectOperationPayload>()
                    .unwrap()
                    .state,
                protocol::ProjectOperationState::Failed {
                    cleanup_may_be_partial: true,
                    ..
                }
            ));
            assert_eq!(fs::read(directory.join("unknown")).unwrap(), sentinel);
            assert_eq!(
                fs::read(directory.join("claim.json")).unwrap(),
                foreign_claim
            );
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
            let claim = intent
                .operation
                .0
                .strip_prefix("/project-operation/")
                .unwrap();
            assert!(
                !directory
                    .parent()
                    .unwrap()
                    .join(format!(".claim-{claim}"))
                    .exists(),
                "failed acquisition removes only its own staging directory"
            );
            fs::remove_file(directory.join("unknown")).unwrap();
            fs::remove_file(directory.join("claim.json")).unwrap();
            fs::remove_dir(&directory).unwrap();
            fixture
                .client
                .workbench_recover(protocol::WorkbenchRecoverPayload {
                    operation: intent.operation.clone(),
                    parent_project_id: parent.id.clone(),
                })
                .await
                .unwrap();
            let recovered = next_frame_matching_on(
                &mut fixture.client,
                "recover after disposable occupant removal",
                |env| {
                    env.kind == FrameKind::ProjectOperation
                        && env.parse_payload::<protocol::ProjectOperationPayload>().is_ok_and(
                            |progress| {
                                matches!(progress.mutation, protocol::ProjectMutation::RecoverWorkbench(ref payload) if payload.operation == intent.operation)
                                    && matches!(progress.state, protocol::ProjectOperationState::Failed { .. } | protocol::ProjectOperationState::Committed { .. })
                            },
                        )
                },
            )
            .await;
            assert!(matches!(
                recovered
                    .parse_payload::<protocol::ProjectOperationPayload>()
                    .unwrap()
                    .state,
                protocol::ProjectOperationState::Committed { .. }
            ));
        }
        let (reached, release) = if environment_replacement {
            fixture
                .host_for_test()
                .hold_prepared_workbench_creation_for_test()
                .await
        } else {
            fixture
                .host_for_test()
                .hold_next_workbench_creation_for_test()
                .await
        };
        fixture
            .client
            .workbench_create(WorkbenchCreatePayload {
                parent_project_id: parent.id.clone(),
                branch: GitBranchName("owned-recovery".into()),
                name: "Ownership".into(),
            })
            .await
            .unwrap();
        reached.await.expect("real worktree creation");
        let admitted = next_frame_matching_on(&mut fixture.client, "creation operation identity", |env| {
        env.kind == FrameKind::ProjectOperation && env.parse_payload::<protocol::ProjectOperationPayload>().is_ok_and(|operation| matches!(operation.mutation, protocol::ProjectMutation::CreateWorkbench(ref payload) if payload.branch.0 == "owned-recovery"))
    }).await;
        let operation: protocol::ProjectOperationPayload = admitted.parse_payload().unwrap();
        let source = expected_worktree_path(repo.path(), "owned-recovery");
        let (failed, listed) = call_agent_control(
            &fixture,
            &caller.agent_id,
            "tyde_list_workbenches",
            json!({}),
        )
        .await;
        assert!(!failed, "typed ownership witness must be available");
        let listed: Value = serde_json::from_str(&listed).expect("typed workbench list");
        let intent: protocol::WorkbenchCreationIntent =
            serde_json::from_value(listed["interrupted_creations"][0].clone())
                .expect("durable creation intent exposed over MCP");
        let mut root = if environment_replacement {
            PathBuf::from(
                intent
                    .environment_directory
                    .expect("prepared environment path")
                    .0,
            )
        } else {
            source.clone()
        };
        let preserved_environment = root.with_extension("preserved-owned-environment");
        let owned_branch = git_stdout(
            repo.path(),
            &["show-ref", "--verify", "refs/heads/owned-recovery"],
        );
        let owner_ref = format!(
            "refs/tyde/workbench-creation/{}",
            operation
                .stream
                .0
                .strip_prefix("/project-operation/")
                .unwrap()
        );
        let owned_claim = git_stdout(repo.path(), &["show-ref", "--verify", &owner_ref]);
        if relocated {
            let moved = source.with_extension("relocated-owned-source");
            git(
                repo.path(),
                &[
                    "worktree",
                    "move",
                    source.to_str().unwrap(),
                    moved.to_str().unwrap(),
                ],
            );
            root = moved;
        } else if environment_replacement {
            fs::rename(&root, &preserved_environment)
                .expect("preserve disposable owned environment including its internal claim");
        } else {
            git(repo.path(), &["worktree", "remove", root.to_str().unwrap()]);
        }
        if !relocated {
            fs::create_dir(&root).unwrap();
        }
        fs::write(root.join("unknown"), "preserve").unwrap();
        fixture
            .host_for_test()
            .crash_project_catalog_for_test()
            .await;
        drop(release);
        let bootstrap = fixture.relaunch_host_after_kill().await;
        assert_eq!(
            bootstrap.projects.len(),
            1,
            "unknown source must never become a registered project"
        );
        // A reconnect after settlement replays the retained ownership conflict,
        // not the live worker's path-specific error text.
        let settled =
            next_frame_matching_on(&mut fixture.client, "replacement recovery settled", |env| {
                env.kind == FrameKind::ProjectOperation
                    && env
                        .parse_payload::<protocol::ProjectOperationPayload>()
                        .is_ok_and(|progress| {
                            progress.stream == operation.stream
                                && matches!(
                                    progress.mutation,
                                    protocol::ProjectMutation::RecoverWorkbench(ref payload)
                                        if payload.operation == operation.stream
                                            && payload.parent_project_id == parent.id
                                )
                                && matches!(
                                    progress.state,
                                    protocol::ProjectOperationState::Failed { .. }
                                        | protocol::ProjectOperationState::Committed { .. }
                                )
                        })
            })
            .await;
        let settled: protocol::ProjectOperationPayload = settled.parse_payload().unwrap();
        if relocated {
            assert_eq!(
                git_stdout(
                    repo.path(),
                    &["show-ref", "--verify", "refs/heads/owned-recovery"]
                ),
                owned_branch,
                "recovery must preserve the branch still registered in a relocated worktree"
            );
            assert_eq!(
                git_stdout(repo.path(), &["show-ref", "--verify", &owner_ref]),
                owned_claim,
                "relocated worktree ownership proof must remain available for explicit recovery"
            );
            assert!(
                git_stdout(repo.path(), &["worktree", "list", "--porcelain"])
                    .contains(root.to_str().unwrap()),
                "relocated registration must remain untouched"
            );
        }
        assert!(
            matches!(
                settled.state,
                protocol::ProjectOperationState::Failed {
                    code: protocol::CommandErrorCode::Conflict,
                    cleanup_may_be_partial: true,
                    ..
                }
            ),
            "replacement ownership conflict must retain the creation intent"
        );
        assert_eq!(
            fs::read_to_string(root.join("unknown")).unwrap(),
            "preserve"
        );
        assert_eq!(
            git_stdout(repo.path(), &["rev-parse", "protected"]),
            protected,
            "unrelated protected ref untouched"
        );
        fixture
            .client
            .workbench_recover(protocol::WorkbenchRecoverPayload {
                operation: operation.stream.clone(),
                parent_project_id: ProjectId("not-owner".into()),
            })
            .await
            .unwrap();
        expect_command_error(&mut fixture.client, "wrong recovery parent").await;
        fixture
            .client
            .workbench_create(WorkbenchCreatePayload {
                parent_project_id: parent.id.clone(),
                branch: GitBranchName("owned-recovery".into()),
                name: "Must remain reserved".into(),
            })
            .await
            .unwrap();
        expect_command_error(
            &mut fixture.client,
            "retained intent protects owned resources",
        )
        .await;
        if environment_replacement {
            for contents in [r#"{"claim":"different-owner"}"#, "malformed claim document"] {
                fs::write(root.join("claim.json"), contents).unwrap();
                fixture
                    .client
                    .workbench_recover(protocol::WorkbenchRecoverPayload {
                        operation: operation.stream.clone(),
                        parent_project_id: parent.id.clone(),
                    })
                    .await
                    .unwrap();
                let rejected = next_frame_matching_on(
                    &mut fixture.client,
                    "unowned internal environment claim rejected",
                    |env| {
                        env.kind == FrameKind::ProjectOperation
                            && env.parse_payload::<protocol::ProjectOperationPayload>().is_ok_and(
                                |progress| {
                                    progress.stream != operation.stream
                                        && matches!(progress.mutation, protocol::ProjectMutation::RecoverWorkbench(ref payload) if payload.operation == operation.stream)
                                        && matches!(progress.state, protocol::ProjectOperationState::Failed { .. } | protocol::ProjectOperationState::Committed { .. })
                                },
                            )
                    },
                )
                .await;
                assert!(matches!(
                    rejected
                        .parse_payload::<protocol::ProjectOperationPayload>()
                        .unwrap()
                        .state,
                    protocol::ProjectOperationState::Failed {
                        cleanup_may_be_partial: true,
                        ..
                    }
                ));
                assert_eq!(
                    fs::read_to_string(root.join("unknown")).unwrap(),
                    "preserve"
                );
                assert_eq!(
                    fs::read_to_string(root.join("claim.json")).unwrap(),
                    contents
                );
            }
            fs::remove_file(root.join("claim.json")).unwrap();
        }
        fs::remove_file(root.join("unknown")).unwrap();
        if relocated {
            git(
                repo.path(),
                &[
                    "worktree",
                    "move",
                    root.to_str().unwrap(),
                    source.to_str().unwrap(),
                ],
            );
        } else {
            fs::remove_dir(&root).unwrap();
        }
        if environment_replacement {
            fs::rename(&preserved_environment, &root)
                .expect("restore only the preserved owned environment");
            fs::remove_file(root.join("manifest.json"))
                .expect("owned incomplete environment still supports explicit recovery");
        }
        fixture
            .client
            .workbench_recover(protocol::WorkbenchRecoverPayload {
                operation: operation.stream.clone(),
                parent_project_id: parent.id.clone(),
            })
            .await
            .unwrap();
        let mut original_settled = false;
        next_frame_matching_on(&mut fixture.client, "explicit recovery and original operation completed", |env| {
            if env.kind != FrameKind::ProjectOperation { return false; }
            let progress: protocol::ProjectOperationPayload = env.parse_payload().unwrap();
            if progress.stream == operation.stream {
                original_settled |= matches!(progress.state, protocol::ProjectOperationState::Failed { cleanup_may_be_partial: false, .. });
            }
            matches!(progress.mutation, protocol::ProjectMutation::RecoverWorkbench(ref payload) if payload.operation == operation.stream)
                && matches!(progress.state, protocol::ProjectOperationState::Committed { .. })
        }).await;
        assert!(
            original_settled,
            "explicit recovery must publish settlement on the original operation before its own completion, without reconnecting"
        );
        let replacement = create_workbench(&mut fixture.client, &parent, "owned-recovery").await;
        fixture
            .client
            .workbench_remove(WorkbenchRemovePayload {
                id: replacement.id.clone(),
                force: false,
            })
            .await
            .unwrap();
        next_frame_matching_on(&mut fixture.client, "recovered replacement deleted", |env| {
            env.kind == FrameKind::ProjectNotify && matches!(env.parse_payload::<ProjectNotifyPayload>().unwrap(), ProjectNotifyPayload::Delete { project } if project.id == replacement.id)
        }).await;
        assert_eq!(
            git_stdout(repo.path(), &["rev-parse", "protected"]),
            protected
        );
        eprintln!(
            "CREATION OWNERSHIP EVIDENCE: unknown source/environment replacement preserved, wrong-parent recovery refused, retained intent blocks conflicting CREATE, explicit owned recovery permits retry"
        );
    }
}
