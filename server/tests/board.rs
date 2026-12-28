mod fixture;

use fixture::{Fixture, TestAgent, next_frame_matching_on, send_host_payload};
use protocol::*;
use serde_json::{Value, json};

async fn state(
    f: &mut Fixture,
    predicate: impl Fn(&BoardStatePayload) -> bool,
) -> BoardStatePayload {
    state_on(&mut f.client, predicate).await
}
async fn state_on(
    client: &mut client::Connection,
    predicate: impl Fn(&BoardStatePayload) -> bool,
) -> BoardStatePayload {
    next_frame_matching_on(client, "board state", |frame| {
        frame.kind == FrameKind::BoardState
            && frame
                .parse_payload::<BoardStatePayload>()
                .is_ok_and(|board| predicate(&board))
    })
    .await
    .parse_payload()
    .expect("typed board state")
}
async fn send(f: &mut Fixture, command: BoardCommandPayload) {
    f.client
        .board_command(command)
        .await
        .expect("send typed board command");
}
async fn read(f: &mut Fixture, id: &ProjectId) -> BoardStatePayload {
    send(
        f,
        BoardCommandPayload::Read(BoardReadPayload {
            project_id: id.clone(),
        }),
    )
    .await;
    // Keep the primary viewer subscribed; a fresh viewer avoids queued snapshots.
    // Both connections must share the live registry, not start another host.
    let (mut client, _) = f.connect_with_bootstrap().await;
    send_host_payload(
        &mut client,
        FrameKind::BoardCommand,
        &BoardCommandPayload::Read(BoardReadPayload {
            project_id: id.clone(),
        }),
    )
    .await;
    next_frame_matching_on(&mut client, "fresh board subscription", |frame| {
        frame.kind == FrameKind::BoardState
    })
    .await
    .parse_payload()
    .expect("board subscription state")
}

async fn observe(f: &Fixture, id: &ProjectId) -> client::Connection {
    let (mut client, _) = f.connect_with_bootstrap().await;
    client
        .board_command(BoardCommandPayload::Read(BoardReadPayload {
            project_id: id.clone(),
        }))
        .await
        .expect("subscribe board observer");
    state_on(&mut client, |board| &board.project_id == id).await;
    client
}

async fn lanes(
    f: &mut Fixture,
    board: &BoardStatePayload,
    lanes: Vec<BoardLane>,
) -> BoardStatePayload {
    send(
        f,
        BoardCommandPayload::Lanes(BoardLanesPayload {
            project_id: board.project_id.clone(),
            expected_version: board.version,
            lanes,
        }),
    )
    .await;
    state(f, |next| next.version == board.version + 1).await
}
#[track_caller]
fn card<'a>(board: &'a BoardStatePayload, id: &BoardCardId) -> &'a BoardCard {
    board
        .cards
        .iter()
        .find(|card| &card.id == id)
        .expect("board card")
}
async fn move_card(
    f: &mut Fixture,
    board: &BoardStatePayload,
    id: &BoardCardId,
    destination: BoardDestination,
) -> BoardStatePayload {
    let version = card(board, id).version;
    send(
        f,
        BoardCommandPayload::Move(BoardMovePayload {
            project_id: board.project_id.clone(),
            card_id: id.clone(),
            destination,
            expected_version: version,
            position: Some(7),
            note: Some("Ready for review".into()),
        }),
    )
    .await;
    state(f, |next| {
        next.cards
            .iter()
            .any(|card| &card.id == id && card.version == version + 1)
    })
    .await
}
async fn spawn(f: &mut Fixture, project: &ProjectId, name: &str) -> (TestAgent, String) {
    let gate = server::backend::mock::MockGateHandle::new();
    let reservation = f
        .reserve_next_mock_launch(
            name,
            server::backend::mock::MockScript::one(server::backend::mock::MockTurn::gated_echo(
                &gate,
            ))
            .with_unbounded_echo()
            .with_compaction_coordinator(
                server::backend::compaction::BackendCompactionCoordinator::LegacyReplacement,
            ),
        )
        .await;
    let (agent, _) = f
        .spawn_with(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some(name.into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp".into()],
                prompt: "Show configuration".into(),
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
    gate.wait_until_entered().await;
    let reply = f
        .next_chat_event_matching(&agent, "launch configuration", |event| {
            matches!(event, ChatEvent::StreamEnd(_))
        })
        .await;
    let ChatEvent::StreamEnd(reply) = reply else {
        unreachable!()
    };
    gate.release_one();
    f.next_chat_event_matching(&agent, "launch settled", |event| {
        matches!(event, ChatEvent::TypingStatusChanged(false))
    })
    .await;
    let text = reply.message.content;
    (agent, text)
}
async fn rpc(caller: &server::AgentControlMcpCaller, method: &str, params: Value) -> Value {
    let response = reqwest::Client::new()
        .post(&caller.url)
        .header("Authorization", &caller.authorization)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .expect("MCP HTTP exchange");
    assert!(response.status().is_success());
    let body = response.text().await.expect("MCP response body");
    let data = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("MCP event data");
    serde_json::from_str(data).expect("MCP JSON")
}
async fn tools(caller: &server::AgentControlMcpCaller) -> Vec<String> {
    rpc(caller, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .expect("tool list")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| name.starts_with("tyde_board_"))
        .map(str::to_owned)
        .collect()
}
async fn role(f: &mut Fixture, agent: &TestAgent, access: AgentTydePermissions) {
    f.client
        .set_agent_tyde_permissions(&agent.stream, access, None)
        .await
        .expect("set role");
    next_frame_matching_on(&mut f.client, "role changed", |frame| {
        frame.kind == FrameKind::AgentTydePermissionsChanged
    })
    .await;
}

async fn compact(f: &mut Fixture, agent: &TestAgent) -> TestAgent {
    let old = agent.new_agent.agent_id.clone();
    f.client
        .compact_agent(&agent.stream, AgentCompactPayload::default())
        .await
        .expect("compact card");
    let mut replacement = None;
    next_frame_matching_on(&mut f.client, "board compaction", |frame| {
        if frame.kind == FrameKind::NewAgent {
            let agent: NewAgentPayload = frame.parse_payload().expect("replacement agent");
            if agent.agent_id != old {
                replacement = Some(agent);
            }
        }
        if frame.kind == FrameKind::AgentCompactNotify {
            let notice: AgentCompactNotifyPayload =
                frame.parse_payload().expect("compaction notice");
            assert_ne!(
                notice.status,
                AgentCompactStatus::Failed,
                "card compaction must succeed"
            );
            if notice.status == AgentCompactStatus::Completed {
                assert!(
                    notice.new_agent_id.as_ref().is_some_and(|id| id != &old),
                    "legacy replacement compaction must advertise a new agent"
                );
                return true;
            }
            return false;
        }
        false
    })
    .await;
    next_frame_matching_on(&mut f.client, "old card agent closed", |frame| {
        frame.kind == FrameKind::AgentClosed
            && frame
                .parse_payload::<AgentClosedPayload>()
                .is_ok_and(|closed| closed.agent_id == old)
    })
    .await;
    let replacement = replacement.expect("replacement advertised");
    TestAgent {
        stream: replacement.instance_stream.clone(),
        new_agent: replacement,
    }
}
async fn move_project(f: &mut Fixture, agent: &TestAgent, project: &ProjectId) {
    f.client
        .move_agent(protocol::types::AgentMovePayload {
            request_id: "board-project-transfer".into(),
            agent_id: agent.new_agent.agent_id.clone(),
            project_id: Some(project.clone()),
        })
        .await
        .expect("move project");
    let result: protocol::types::AgentMoveResultPayload =
        next_frame_matching_on(&mut f.client, "project transfer", |frame| {
            frame.kind == FrameKind::AgentMoveResult
        })
        .await
        .parse_payload()
        .expect("project move result");
    assert!(result.result.is_ok(), "project transfer must succeed");
}

#[tokio::test]
async fn board_lanes_cards_tools_steering_and_restart() {
    let mut f = Fixture::new_with_store_files(
        r#"{"records":{"saved":{"id":"saved","backend_kind":"claude","workspace_roots":["/tmp"],"created_at_ms":1,"updated_at_ms":1}}}"#,
        r#"{"version":2,"records":{}}"#,
    )
    .await;
    let root = tempfile::tempdir().expect("project root");
    for args in [
        vec!["init"],
        vec![
            "-c",
            "user.name=Board test",
            "-c",
            "user.email=board@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "Initial",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .expect("initialize project repository")
                .status
                .success()
        );
    }
    f.client
        .project_create(ProjectCreatePayload {
            name: "Board".into(),
            roots: vec![ProjectRootPath(root.path().to_string_lossy().into_owned())],
        })
        .await
        .expect("create project");
    let frame = next_frame_matching_on(&mut f.client, "project", |frame| {
        frame.kind == FrameKind::ProjectNotify
    })
    .await;
    let ProjectNotifyPayload::Upsert { project } = frame.parse_payload().expect("project notify")
    else {
        panic!("project upsert")
    };
    let mut deleting = f.connect().await;
    let (entered, writing) = tokio::sync::oneshot::channel();
    let (release, settle) = std::sync::mpsc::channel();
    let commit = f.on_next_session_commit(move || {
        entered.send(()).expect("observe session write");
        let _ = settle.recv();
    });
    deleting
        .delete_session(DeleteSessionPayload {
            session_id: SessionId("saved".into()),
        })
        .await
        .expect("delete imported session");
    writing.await.expect("session writer holds its transaction");

    // A second SQLite writer, as used by the old board path, cannot
    // begin while the session transaction is still open.
    {
        let db = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
            &f.session_store_path(),
        ))
        .expect("open competing connection");
        db.busy_timeout(std::time::Duration::ZERO)
            .expect("disable busy retry for contention probe");
        let error = db
            .execute_batch("BEGIN IMMEDIATE")
            .expect_err("session transaction excludes a second SQLite writer");
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
    }

    let mut queued = f
        .host_for_test()
        .subscribe_queued_board_apply_for_test()
        .await;
    send(
        &mut f,
        BoardCommandPayload::Read(BoardReadPayload {
            project_id: project.id.clone(),
        }),
    )
    .await;
    let board_response =
        |frame: &Envelope| matches!(frame.kind, FrameKind::BoardState | FrameKind::BoardError);
    tokio::select! {
        event = queued.changed() => event.expect("board waits on the shared writer"),
        frame = next_frame_matching_on(&mut f.client, "premature board response", board_response) => {
            panic!("board returned {:?} instead of queueing behind session storage", frame.kind);
        }
    }
    // The viewer can still browse committed sessions on the very same
    // connection, but cannot delete the project under the pending command.
    f.client
        .list_sessions(ListSessionsPayload::default())
        .await
        .expect("browse during queued board read");
    let before: SessionListPayload =
        next_frame_matching_on(&mut f.client, "unblocked session list", |frame| {
            frame.kind == FrameKind::SessionList
        })
        .await
        .parse_payload()
        .expect("session list before commit");
    assert!(
        before
            .sessions
            .iter()
            .any(|session| session.id.0 == "saved")
    );
    f.client
        .project_delete(ProjectDeletePayload {
            id: project.id.clone(),
        })
        .await
        .expect("request deletion during board read");
    let refused: CommandErrorPayload =
        next_frame_matching_on(
            &mut f.client,
            "project in use by pending board command",
            |frame| {
                (frame.kind == FrameKind::CommandError
                    && frame
                        .parse_payload::<CommandErrorPayload>()
                        .is_ok_and(|error| error.request_kind == FrameKind::ProjectDelete))
                    || (frame.kind == FrameKind::ProjectOperation
                        && frame.parse_payload::<ProjectOperationPayload>().is_ok_and(
                            |operation| matches!(operation.mutation, ProjectMutation::Delete(_)),
                        ))
            },
        )
        .await
        .parse_payload()
        .expect("project deletion must conflict with board read");
    assert_eq!(refused.code, CommandErrorCode::Conflict);
    f.client
        .project_rename(ProjectRenamePayload {
            id: project.id.clone(),
            name: "Renamed board".into(),
        })
        .await
        .expect("rename with a parked board reader");
    let renamed = next_frame_matching_on(&mut f.client, "rename does not need exclusive board access", |frame| {
        frame.kind == FrameKind::CommandError ||
            (frame.kind == FrameKind::ProjectNotify && matches!(frame.parse_payload::<ProjectNotifyPayload>(),
                Ok(ProjectNotifyPayload::Upsert { project: entry }) if entry.id == project.id && entry.name == "Renamed board"))
    }).await;
    assert_eq!(renamed.kind, FrameKind::ProjectNotify);
    release.send(()).expect("release session commit");
    drop(commit);
    let frame =
        next_frame_matching_on(&mut f.client, "board after session commit", board_response).await;
    assert_eq!(frame.kind, FrameKind::BoardState);
    let mut board: BoardStatePayload = frame
        .parse_payload()
        .expect("board state after session commit");

    deleting
        .list_sessions(ListSessionsPayload::default())
        .await
        .expect("list after session commit");
    let sessions: SessionListPayload =
        next_frame_matching_on(&mut deleting, "settled session deletion", |frame| {
            frame.kind == FrameKind::SessionList
        })
        .await
        .parse_payload()
        .expect("session list after deletion");
    assert!(sessions.sessions.is_empty());

    assert_eq!(
        board
            .lanes
            .iter()
            .map(|lane| lane.name.as_str())
            .collect::<Vec<_>>(),
        ["Active", "Done"]
    );
    assert!(!board.customized);
    f.client
        .workbench_create(WorkbenchCreatePayload {
            parent_project_id: project.id.clone(),
            branch: GitBranchName("board-flow".into()),
            name: "Board workbench".into(),
        })
        .await
        .expect("create workbench");
    let frame = next_frame_matching_on(&mut f.client,"workbench",|frame| frame.kind == FrameKind::ProjectNotify && frame.parse_payload::<ProjectNotifyPayload>().is_ok_and(|p| matches!(p,ProjectNotifyPayload::Upsert { project: p } if p.parent_project_id() == Some(&project.id)))).await;
    let ProjectNotifyPayload::Upsert { project: workbench } =
        frame.parse_payload().expect("workbench notify")
    else {
        panic!("workbench upsert")
    };
    let (mut a, before) = spawn(&mut f, &project.id, "Card A").await;
    assert!(!before.contains("Lanes. Call tyde_board_read"));
    let caller = f.agent_control_caller(&a.new_agent.agent_id).await;
    assert!(tools(&caller).await.is_empty());
    role(&mut f, &a, AgentTydePermissions::Orchestrator).await;
    assert_eq!(tools(&caller).await, ["tyde_board_lanes"]);
    let mut unchanged_lanes = board.lanes.clone();
    unchanged_lanes[0].instructions = Some("  ".into());
    let unchanged = rpc(
        &caller,
        "tools/call",
        json!({"name":"tyde_board_lanes","arguments":{"lanes":unchanged_lanes}}),
    )
    .await;
    assert_ne!(unchanged["result"]["isError"], true);
    assert_eq!(tools(&caller).await, ["tyde_board_lanes"]);
    let mut edited = board.lanes.clone();
    edited[0].name = "In Progress".into();
    edited[0].instructions = Some("Keep work scoped.".into());
    board = lanes(&mut f, &board, edited).await;
    for (name, expected) in [
        ("   ", "Lane names can't be blank"),
        ("active", "Lane names must be unique"),
    ] {
        let mut rejected = board.lanes.clone();
        rejected[1].name = name.to_owned();
        rejected[0].name = "Active".to_owned();
        send(
            &mut f,
            BoardCommandPayload::Lanes(BoardLanesPayload {
                project_id: board.project_id.clone(),
                expected_version: board.version,
                lanes: rejected,
            }),
        )
        .await;
        let error: BoardErrorPayload =
            next_frame_matching_on(&mut f.client, "rejected lane name", |frame| {
                frame.kind == FrameKind::BoardError
            })
            .await
            .parse_payload()
            .expect("typed lane error");
        assert_eq!(error.code, BoardErrorCode::InvalidInput);
        assert_eq!(error.message, expected);
    }
    assert!(board.customized);
    let inventory = tools(&caller).await;
    assert_eq!(inventory.len(), 3);
    let (b, after) = spawn(&mut f, &workbench.id, "Card B").await;
    assert!(after.contains("Lanes. Call tyde_board_read to see which one you're in.\\n\\nIn Progress: Keep work scoped."));
    let b_caller = f.agent_control_caller(&b.new_agent.agent_id).await;
    // Reads publish nothing: the next state an observer sees must be a change.
    let (mut observer, _) = f.connect_with_bootstrap().await;
    observer
        .board_command(BoardCommandPayload::Read(BoardReadPayload {
            project_id: project.id.clone(),
        }))
        .await
        .expect("subscribe board observer");
    let observed =
        serde_json::to_value(state_on(&mut observer, |board| board.project_id == project.id).await)
            .expect("observed board json");
    let inventory = tools(&b_caller).await;
    assert!(
        inventory.contains(&"tyde_board_read".into())
            && inventory.contains(&"tyde_board_move".into())
    );
    assert!(!inventory.contains(&"tyde_board_lanes".into()));
    let read_response = rpc(
        &b_caller,
        "tools/call",
        json!({"name":"tyde_board_read","arguments":{}}),
    )
    .await;
    let own: BoardToolReadResult = serde_json::from_str(
        read_response["result"]["content"][0]["text"]
            .as_str()
            .expect("board tool text"),
    )
    .expect("typed own-card read");
    assert!(
        own.board
            .cards
            .iter()
            .any(|card| card.id == own.own_card_id && card.agent_id == b.new_agent.agent_id)
    );
    let denied = rpc(&b_caller,"tools/call",json!({"name":"tyde_board_move","arguments":{"card_id":a.new_agent.agent_id.0,"destination":{"kind":"lane","name":"Done"}}})).await;
    assert_eq!(denied["result"]["isError"], true);
    board = read(&mut f, &project.id).await;
    let aid = BoardCardId(a.new_agent.agent_id.0.clone());
    let bid = BoardCardId(b.new_agent.agent_id.0.clone());
    assert!(board.cards.iter().all(|card| !card.retained));
    board = move_card(
        &mut f,
        &board,
        &aid,
        BoardDestination::Lane {
            name: "Done".into(),
        },
    )
    .await;
    let mut previous = observed;
    loop {
        let next = state_on(&mut observer, |_| true).await;
        let json = serde_json::to_value(&next).expect("next board json");
        assert_ne!(json, previous, "reads re-published an unchanged board");
        if card(&next, &aid).location == card(&board, &aid).location {
            break;
        }
        previous = json;
    }
    drop(observer);
    assert_eq!(card(&board, &aid).history.len(), 1);
    assert!(matches!(
        card(&board, &aid).history[0].actor,
        BoardActor::User
    ));
    send(
        &mut f,
        BoardCommandPayload::Move(BoardMovePayload {
            project_id: project.id.clone(),
            card_id: aid.clone(),
            destination: BoardDestination::Lane {
                name: "In Progress".into(),
            },
            note: None,
            position: None,
            expected_version: 0,
        }),
    )
    .await;
    let error: BoardErrorPayload = next_frame_matching_on(&mut f.client, "stale move", |frame| {
        frame.kind == FrameKind::BoardError
    })
    .await
    .parse_payload()
    .expect("typed stale error");
    assert_eq!(error.code, BoardErrorCode::StaleVersion);
    board = move_card(
        &mut f,
        &board,
        &bid,
        BoardDestination::Parent {
            card_id: aid.clone(),
        },
    )
    .await;
    assert_eq!(
        card(&board, &bid).location,
        BoardLocation::Parent {
            card_id: aid.clone()
        }
    );
    eprintln!("BOARD FLOW phase=retained_compaction");
    let prior = card(&board, &aid).clone();
    let mut observer = observe(&f, &project.id).await;
    // The resumed session inherits its coordinator from this replacement.
    let replacement = f
        .reserve_next_mock_launch(
            "Card A",
            server::backend::mock::MockScript::new()
                .with_unbounded_echo()
                .with_compaction_coordinator(
                    server::backend::compaction::BackendCompactionCoordinator::LegacyReplacement,
                ),
        )
        .await;
    let old_agent = a.new_agent.agent_id.clone();
    a = compact(&mut f, &a).await;
    drop(replacement);
    board = state_on(&mut observer, |next| {
        next.cards
            .iter()
            .any(|card| card.id == aid && card.agent_id == a.new_agent.agent_id)
            && !next
                .live_agents
                .iter()
                .any(|agent| agent.agent_id == old_agent)
    })
    .await;
    let rotated = card(&board, &aid);
    assert!(rotated.history == prior.history && rotated.location == prior.location);
    assert_eq!(rotated.version, prior.version);
    assert_eq!(rotated.position, prior.position);
    assert_eq!(
        card(&board, &bid).location,
        BoardLocation::Parent {
            card_id: aid.clone()
        }
    );
    for destination in [
        BoardDestination::Parent {
            card_id: bid.clone(),
        },
        BoardDestination::Lane {
            name: "Missing".into(),
        },
    ] {
        send(
            &mut f,
            BoardCommandPayload::Move(BoardMovePayload {
                project_id: project.id.clone(),
                card_id: aid.clone(),
                destination,
                note: None,
                position: None,
                expected_version: card(&board, &aid).version,
            }),
        )
        .await;
        let error: BoardErrorPayload =
            next_frame_matching_on(&mut f.client, "invalid destination", |frame| {
                frame.kind == FrameKind::BoardError
            })
            .await
            .parse_payload()
            .expect("typed destination error");
        assert!(matches!(
            error.code,
            BoardErrorCode::InvalidInput | BoardErrorCode::NotFound
        ));
        if error.code == BoardErrorCode::NotFound {
            assert!(error.message.contains("In Progress") && error.message.contains("Done"));
        }
    }
    board = move_card(
        &mut f,
        &board,
        &aid,
        BoardDestination::Lane {
            name: "In Progress".into(),
        },
    )
    .await;
    assert_eq!(
        card(&board, &bid).location,
        BoardLocation::Parent {
            card_id: aid.clone()
        }
    );
    board = move_card(
        &mut f,
        &board,
        &bid,
        BoardDestination::Lane {
            name: "Done".into(),
        },
    )
    .await;
    assert_eq!(
        card(&board, &bid).location,
        BoardLocation::Lane {
            project_id: board.project_id.clone(),
            lane_id: board.lanes[1].id.clone()
        }
    );
    // The MCP own-card path uses the credential, not an argument supplied by the model.
    let result = rpc(&b_caller,"tools/call",json!({"name":"tyde_board_move","arguments":{"destination":{"kind":"lane","name":"Done"},"note":"Own move"}})).await;
    assert_ne!(result["result"]["isError"], true);
    board = state(&mut f, |next| {
        next.cards
            .iter()
            .find(|card| card.id == bid)
            .and_then(|card| card.history.last())
            .is_some_and(|movement| movement.note.as_deref() == Some("Own move"))
    })
    .await;
    assert!(matches!(
        card(&board, &bid).history.last().expect("tool move").actor,
        BoardActor::Agent { .. }
    ));
    let mut remaining = vec![board.lanes[0].clone()];
    remaining[0].instructions = None;
    board = lanes(&mut f, &board, remaining).await;
    assert_eq!(
        card(&board, &bid).location,
        BoardLocation::Lane {
            project_id: board.project_id.clone(),
            lane_id: board.lanes[0].id.clone()
        }
    );
    let (mut c, cleared) = spawn(&mut f, &project.id, "Never moved").await;
    eprintln!("BOARD FLOW phase=untouched_compaction");
    let cid = BoardCardId(c.new_agent.agent_id.0.clone());
    c = compact(&mut f, &c).await;
    board = state_on(&mut observer, |next| {
        next.cards
            .iter()
            .any(|card| card.id == cid && card.agent_id == c.new_agent.agent_id)
    })
    .await;
    assert!(!card(&board, &cid).retained && card(&board, &cid).history.is_empty());
    assert!(!cleared.contains("Lanes. Call tyde_board_read"));
    let prior = card(&board, &aid).clone();
    for agent in [&a, &b, &c] {
        f.client
            .close_agent(&agent.stream)
            .await
            .expect("close agent");
        next_frame_matching_on(&mut f.client, "closed", |frame| {
            frame.kind == FrameKind::AgentClosed
                && frame
                    .parse_payload::<AgentClosedPayload>()
                    .is_ok_and(|closed| closed.agent_id == agent.new_agent.agent_id)
        })
        .await;
    }
    board = state_on(&mut observer, |next| next.live_agents.is_empty()).await;
    assert!(board.cards.is_empty() && board.navigation.is_empty());
    eprintln!("BOARD FLOW phase=resume");
    let session = prior.session_id.clone().expect("retained session");
    // Restart disconnects every board viewer; resume/compaction must not depend on subscriptions.
    drop(observer);
    f.restart_host().await;
    let resume_gate = server::backend::mock::MockGateHandle::new();
    let reservation = f
        .reserve_next_mock_launch(
            "Resumed card A",
            server::backend::mock::MockScript::one(
                server::backend::mock::MockTurn::text_after_gate("Resume ready", &resume_gate),
            )
            .with_unbounded_echo()
            .with_compaction_coordinator(
                server::backend::compaction::BackendCompactionCoordinator::LegacyReplacement,
            ),
        )
        .await;
    let (mut resumed, _) = f
        .spawn_with(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some("Resumed card A".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::Resume {
                session_id: session.clone(),
                prompt: Some("Continue".into()),
            },
        })
        .await;
    drop(reservation);
    eprintln!("BOARD FLOW phase=resume_attached");
    resume_gate.wait_until_entered().await;
    resume_gate.release_one();
    f.finish_turn(&resumed)
        .await
        .assert_stream_end_contains("Resume ready");
    eprintln!("BOARD FLOW phase=resume_turn_completed");
    let gate = server::backend::mock::MockGateHandle::new();
    let replacement = f
        .reserve_next_mock_launch(
            "Resumed card A",
            server::backend::mock::MockScript::one(
                server::backend::mock::MockTurn::text_after_gate("Replacement ready", &gate),
            )
            .with_unbounded_echo()
            .with_compaction_coordinator(
                server::backend::compaction::BackendCompactionCoordinator::LegacyReplacement,
            ),
        )
        .await;
    resumed = compact(&mut f, &resumed).await;
    drop(replacement);
    gate.wait_until_entered().await;
    gate.release_one();
    f.finish_turn(&resumed)
        .await
        .assert_stream_end_contains("Replacement ready");
    let reopened = read(&mut f, &project.id).await;
    assert_eq!(reopened.cards.len(), 1);
    assert!(card(&reopened, &aid).agent_id == resumed.new_agent.agent_id);
    assert!(card(&reopened, &aid).history == prior.history);
    send(
        &mut f,
        BoardCommandPayload::Read(BoardReadPayload {
            project_id: project.id.clone(),
        }),
    )
    .await;
    board = state(&mut f, |next| {
        next.cards
            .iter()
            .any(|card| card.id == aid && card.agent_id == resumed.new_agent.agent_id)
    })
    .await;
    assert_eq!(board.cards.len(), 1);
    assert!(card(&board, &aid).history == prior.history);
    let caller = f.agent_control_caller(&resumed.new_agent.agent_id).await;
    let result = rpc(&caller,"tools/call",json!({"name":"tyde_board_move","arguments":{"destination":{"kind":"lane","name":"In Progress"}}})).await;
    assert_ne!(result["result"]["isError"], true);
    board = state(&mut f, |next| {
        next.cards
            .iter()
            .any(|card| card.id == aid && card.version == prior.version + 1)
    })
    .await;
    eprintln!("BOARD FLOW phase=project_transfer");
    let before_transfer = card(&board, &aid).history.len();
    let other_root = tempfile::tempdir().expect("second project root");
    f.client
        .project_create(ProjectCreatePayload {
            name: "Other Board".into(),
            roots: vec![ProjectRootPath(
                other_root.path().to_string_lossy().into_owned(),
            )],
        })
        .await
        .expect("second project");
    let frame = next_frame_matching_on(&mut f.client,"second project",|frame| frame.kind == FrameKind::ProjectNotify && frame.parse_payload::<ProjectNotifyPayload>().is_ok_and(|p| matches!(p,ProjectNotifyPayload::Upsert { project } if project.name == "Other Board"))).await;
    let ProjectNotifyPayload::Upsert { project: other } =
        frame.parse_payload().expect("second project")
    else {
        panic!("project upsert")
    };
    read(&mut f, &other.id).await;
    let mut original_observer = observe(&f, &project.id).await;
    let mut other_observer = observe(&f, &other.id).await;
    move_project(&mut f, &resumed, &other.id).await;
    state_on(&mut original_observer, |next| {
        !next.cards.iter().any(|card| card.id == aid)
    })
    .await;
    let transferred = state_on(&mut other_observer, |next| {
        next.cards.iter().any(|card| card.id == aid)
    })
    .await;
    assert_eq!(card(&transferred, &aid).history.len(), before_transfer + 1);
    let transfer = card(&transferred, &aid)
        .history
        .last()
        .expect("project transfer history");
    assert!(
        matches!(&transfer.from, BoardLocation::Lane { project_id, .. } if project_id == &project.id)
    );
    assert!(
        matches!(&transfer.to, BoardLocation::Lane { project_id, .. } if project_id == &other.id)
    );
    let transferred = move_card(
        &mut f,
        &transferred,
        &aid,
        BoardDestination::Lane {
            name: "Done".into(),
        },
    )
    .await;
    assert_eq!(card(&transferred, &aid).history.len(), before_transfer + 2);
    move_project(&mut f, &resumed, &project.id).await;
    state_on(&mut other_observer, |next| {
        !next.cards.iter().any(|card| card.id == aid)
    })
    .await;
    board = state_on(&mut original_observer, |next| {
        next.cards.iter().any(|card| card.id == aid)
    })
    .await;
    assert_eq!(card(&board, &aid).history.len(), before_transfer + 3);
    let database = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &f.session_store_path(),
    ))
    .expect("open compaction storage boundary");
    database.execute_batch("CREATE TRIGGER fail_board_rotation BEFORE UPDATE ON board_cards BEGIN SELECT RAISE(ABORT,'injected board commit failure'); END;").expect("inject board transaction failure");
    f.client
        .compact_agent(&resumed.stream, AgentCompactPayload::default())
        .await
        .expect("request failing atomic compaction");
    let failure: AgentCompactNotifyPayload =
        next_frame_matching_on(&mut f.client, "atomic compaction failure", |frame| {
            frame.kind == FrameKind::AgentCompactNotify
                && frame
                    .parse_payload::<AgentCompactNotifyPayload>()
                    .is_ok_and(|notice| notice.status == AgentCompactStatus::Failed)
        })
        .await
        .parse_payload()
        .expect("typed compaction failure");
    assert!(
        failure
            .message
            .as_ref()
            .is_some_and(|message| message.contains("compaction metadata failed"))
    );
    database
        .execute_batch("DROP TRIGGER fail_board_rotation;")
        .expect("remove injected failure");
    f.client
        .send_message(&resumed.stream, "Continue after failed compaction".into())
        .await
        .expect("original card reservation released");
    f.finish_turn(&resumed)
        .await
        .assert_stream_end_contains("Continue after failed compaction");
    eprintln!("BOARD FLOW phase=closed_parent");
    let (child, _) = spawn(&mut f, &project.id, "Card D").await;
    let did = BoardCardId(child.new_agent.agent_id.0.clone());
    board = read(&mut f, &project.id).await;
    assert!(board.cards.iter().any(|card| card.id == did));
    board = move_card(
        &mut f,
        &board,
        &did,
        BoardDestination::Parent {
            card_id: aid.clone(),
        },
    )
    .await;
    let parent_location = card(&board, &aid).location.clone();
    let mut closed_viewer = observe(&f, &project.id).await;
    f.client
        .close_agent(&resumed.stream)
        .await
        .expect("close resumed card");
    board = state_on(&mut closed_viewer, |next| {
        !next.cards.iter().any(|card| card.id == aid)
    })
    .await;
    assert!(!board.navigation.iter().any(|entry| entry.card_id == aid));
    assert_eq!(card(&board, &did).location, parent_location);
    next_frame_matching_on(&mut f.client, "resumed card closed", |frame| {
        frame.kind == FrameKind::AgentClosed
            && frame
                .parse_payload::<AgentClosedPayload>()
                .is_ok_and(|closed| closed.agent_id == resumed.new_agent.agent_id)
    })
    .await;
    let (parent, _) = spawn(&mut f, &project.id, "Card E").await;
    let eid = BoardCardId(parent.new_agent.agent_id.0.clone());
    let (target, _) = spawn(&mut f, &project.id, "Card F").await;
    let fid = BoardCardId(target.new_agent.agent_id.0.clone());
    board = read(&mut f, &project.id).await;
    assert!(board.cards.iter().any(|card| card.id == eid));
    assert!(board.cards.iter().any(|card| card.id == fid));
    // D is shown in a lane, so it accepts a child even though it is stored under closed A.
    board = move_card(
        &mut f,
        &board,
        &eid,
        BoardDestination::Parent {
            card_id: did.clone(),
        },
    )
    .await;
    assert_eq!(card(&board, &did).location, parent_location);
    f.client
        .close_agent(&parent.stream)
        .await
        .expect("close nested child");
    board = state_on(&mut closed_viewer, |next| {
        next.cards.iter().any(|card| card.id == fid)
            && !next.cards.iter().any(|card| card.id == eid)
    })
    .await;
    // E is hidden, so D shows no child and can nest under F.
    board = move_card(
        &mut f,
        &board,
        &did,
        BoardDestination::Parent {
            card_id: fid.clone(),
        },
    )
    .await;
    assert_eq!(
        card(&board, &did).location,
        BoardLocation::Parent {
            card_id: fid.clone()
        }
    );
    eprintln!("BOARD FLOW phase=restart");
    // D and F are still open. Host bootstrap can report zero agents and
    // restoration can publish both before the next board read.
    let sessions = [&did, &fid].map(|id| card(&board, id).session_id.clone().expect("open card"));
    let restore = server::new_spawn_operation_test_gate();
    let restart = f
        .restart_host_with_runtime_config(|config| {
            config.restoration_snapshot_test_gate = Some(restore.shared());
        })
        .await;
    restore.wait_until_entered().await;
    board = read(&mut f, &project.id).await;
    assert!(board.cards.is_empty() && board.live_agents.is_empty());
    restore.release_one();
    let restored = f.restored_agents(&restart, &sessions).await;
    board = read(&mut f, &project.id).await;
    eprintln!(
        "BOARD FLOW phase=restored cards={} live={}",
        board.cards.len(),
        board.live_agents.len()
    );
    assert_eq!(board.cards.len(), 2);
    assert_eq!(board.live_agents.len(), 2);
    for (id, session) in [&did, &fid].into_iter().zip(&sessions) {
        assert!(card(&board, id).agent_id == restored[session].agent_id);
    }
    assert!(card(&board, &did).location == BoardLocation::Parent { card_id: fid });
    let database = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &f.session_store_path(),
    ))
    .expect("open board storage boundary");
    database
        .execute(
            "UPDATE board_cards SET record='invalid-json' WHERE id=?",
            [&aid.0],
        )
        .expect("inject storage decode failure");
    f.client
        .spawn_agent(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some("Error notification trigger".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec![],
                prompt: "Ready".into(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .expect("trigger live board publication");
    let error: BoardErrorPayload =
        next_frame_matching_on(&mut f.client, "subscription storage failure", |frame| {
            frame.kind == FrameKind::BoardError
        })
        .await
        .parse_payload()
        .expect("typed subscription failure");
    assert_eq!(error.code, BoardErrorCode::Storage);
}

struct BoardWait {
    response: reqwest::Response,
    buffered: String,
}
impl BoardWait {
    async fn event(&mut self) -> Value {
        loop {
            if let Some(end) = self.buffered.find("\n\n") {
                let frame: String = self.buffered.drain(..end + 2).collect();
                if let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) {
                    return serde_json::from_str(data).expect("board await SSE JSON");
                }
            } else {
                let chunk = self
                    .response
                    .chunk()
                    .await
                    .expect("board await SSE chunk")
                    .expect("board await stream remains open");
                self.buffered
                    .push_str(std::str::from_utf8(&chunk).expect("SSE UTF-8"));
            }
        }
    }
    async fn result(mut self) -> Value {
        loop {
            let event = self.event().await;
            if event.get("id").is_some() {
                return event;
            }
        }
    }
}
async fn waiting(
    caller: &server::AgentControlMcpCaller,
    scope: Value,
    members: Value,
) -> BoardWait {
    let response = reqwest::Client::new()
        .post(&caller.await_url)
        .header("Authorization", &caller.authorization)
        .header("Accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"tyde_await_board","arguments":{"scope":scope,"members":members},
                "_meta":{"progressToken":"board-membership"}
            }}),
        )
        .send()
        .await
        .expect("open board wait");
    assert!(response.status().is_success());
    let mut wait = BoardWait {
        response,
        buffered: String::new(),
    };
    let ready = wait.event().await;
    assert_eq!(
        ready["method"], "notifications/progress",
        "wait must reach its unchanged snapshot"
    );
    wait
}
fn membership(response: Value) -> AwaitBoardResult {
    assert_ne!(
        response["result"]["isError"], true,
        "board await must succeed"
    );
    serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("membership response text"),
    )
    .expect("typed board membership")
}

#[tokio::test]
async fn board_membership_waits_are_scoped_event_driven_and_cancelled() {
    let mut f = Fixture::new().await;
    f.client
        .project_create(ProjectCreatePayload {
            name: "Membership".into(),
            roots: vec![ProjectRootPath("/tmp".into())],
        })
        .await
        .expect("create membership project");
    let ProjectNotifyPayload::Upsert { project } =
        next_frame_matching_on(&mut f.client, "membership project", |frame| {
            frame.kind == FrameKind::ProjectNotify
        })
        .await
        .parse_payload()
        .expect("project notify")
    else {
        panic!("project upsert")
    };
    let (a, _) = spawn(&mut f, &project.id, "Watcher").await;
    let caller = f.agent_control_caller(&a.new_agent.agent_id).await;
    let mut await_caller = caller.clone();
    await_caller.url = caller.await_url.clone();
    assert!(
        !rpc(&await_caller, "tools/list", json!({})).await["result"]["tools"]
            .as_array()
            .expect("await tools")
            .iter()
            .any(|tool| tool["name"] == "tyde_await_board")
    );
    let original = read(&mut f, &project.id).await;
    let mut configured = original.lanes.clone();
    configured[0].name = "In Progress".into();
    configured[1].name = "Pending Merge".into();
    let mut board = lanes(&mut f, &original, configured).await;
    assert!(
        rpc(&await_caller, "tools/list", json!({})).await["result"]["tools"]
            .as_array()
            .expect("await tools")
            .iter()
            .any(|tool| tool["name"] == "tyde_await_board")
    );
    assert!(
        !rpc(&caller, "tools/list", json!({})).await["result"]["tools"]
            .as_array()
            .expect("control tools")
            .iter()
            .any(|tool| tool["name"] == "tyde_await_board")
    );
    let lane = json!({"kind":"lane","lane_id":board.lanes[1].id});
    let wait = waiting(&caller, lane.clone(), json!([])).await;
    let (b, _) = spawn(&mut f, &project.id, "Worker").await;
    board = read(&mut f, &project.id).await;
    let bid = board
        .cards
        .iter()
        .find(|card| card.agent_id == b.new_agent.agent_id)
        .expect("worker card")
        .id
        .clone();
    // Unrelated lane membership and lane renaming must not complete the wait.
    let mut renamed = board.lanes.clone();
    renamed[1].name = "Ready".into();
    board = lanes(&mut f, &board, renamed).await;
    board = move_card(
        &mut f,
        &board,
        &bid,
        BoardDestination::Lane {
            name: "Ready".into(),
        },
    )
    .await;
    let entered = membership(wait.result().await);
    assert_eq!(entered.members.as_slice(), std::slice::from_ref(&bid));
    assert_eq!(entered.added.as_slice(), std::slice::from_ref(&bid));
    assert!(entered.removed.is_empty());
    // A change made before the next call must return immediately, not be lost.
    let immediate = membership(
        rpc(
            &await_caller,
            "tools/call",
            json!({
                "name":"tyde_await_board","arguments":{"scope":lane,"members":[]}
            }),
        )
        .await,
    );
    assert_eq!(immediate.members, entered.members);
    let wait = waiting(&caller, lane.clone(), json!([bid])).await;
    let aid = board
        .cards
        .iter()
        .find(|card| card.agent_id == a.new_agent.agent_id)
        .expect("watcher card")
        .id
        .clone();
    board = move_card(
        &mut f,
        &board,
        &aid,
        BoardDestination::Parent {
            card_id: bid.clone(),
        },
    )
    .await;
    let nested = membership(wait.result().await);
    assert_eq!(nested.added.as_slice(), std::slice::from_ref(&aid));
    assert_eq!(nested.members.len(), 2);
    let wait = waiting(&caller, lane.clone(), json!(nested.members)).await;
    board = move_card(
        &mut f,
        &board,
        &bid,
        BoardDestination::Lane {
            name: "In Progress".into(),
        },
    )
    .await;
    let left = membership(wait.result().await);
    assert!(left.members.is_empty());
    assert_eq!(left.removed.len(), 2);
    let baseline: Vec<_> = board.cards.iter().map(|card| card.id.clone()).collect();
    let wait = waiting(&caller, json!({"kind":"board"}), json!(baseline)).await;
    board = move_card(
        &mut f,
        &board,
        &aid,
        BoardDestination::Lane {
            name: "In Progress".into(),
        },
    )
    .await;
    let (c, _) = spawn(&mut f, &project.id, "New member").await;
    let born = membership(wait.result().await);
    assert_eq!(born.added.len(), 1);
    let cid = born.added[0].clone();
    let wait = waiting(&caller, json!({"kind":"board"}), json!(born.members)).await;
    f.client
        .close_agent(&c.stream)
        .await
        .expect("close untouched member");
    let closed = membership(wait.result().await);
    assert_eq!(closed.removed, [cid]);
    assert!(closed.added.is_empty());
    let wait = waiting(&caller, lane.clone(), json!([])).await;
    let retained_lanes = vec![board.lanes[0].clone()];
    board = lanes(&mut f, &board, retained_lanes).await;
    assert_eq!(board.lanes.len(), 1);
    assert_eq!(wait.result().await["result"]["isError"], true);
    let invalid = rpc(
        &await_caller,
        "tools/call",
        json!({
            "name":"tyde_await_board","arguments":{"scope":{"kind":"board"},"members":[aid,aid]}
        }),
    )
    .await;
    assert_eq!(invalid["result"]["isError"], true);
    let current = read(&mut f, &project.id).await;
    let ids: Vec<_> = current.cards.iter().map(|card| card.id.clone()).collect();
    let wait = waiting(&caller, json!({"kind":"board"}), json!(ids)).await;
    f.client
        .close_agent(&a.stream)
        .await
        .expect("close waiting caller");
    assert_eq!(wait.result().await["result"]["isError"], true);
}

fn lane_message(event: &ChatEvent) -> Option<&ChatMessage> {
    match event {
        ChatEvent::MessageAdded(message)
            if matches!(message.sender, MessageSender::User)
                || message.origin == Some(MessageOrigin::LaneKeepWorking) =>
        {
            Some(message)
        }
        _ => None,
    }
}
async fn next_lane_message(f: &mut Fixture, agent: &TestAgent, context: &str) -> ChatMessage {
    let event = f
        .next_chat_event_matching(agent, context, |event| lane_message(event).is_some())
        .await;
    lane_message(&event).expect("lane message").clone()
}
#[track_caller]
fn assert_lane_wake(message: &ChatMessage) {
    assert!(matches!(message.sender, MessageSender::System));
    assert_eq!(message.origin, Some(MessageOrigin::LaneKeepWorking));
    assert_eq!(
        message.content,
        "Lane \"In Progress\" doesn't allow going idle. Keep working on your task."
    );
}
async fn idle(f: &mut Fixture, agent: &TestAgent, context: &str) {
    f.next_chat_event_matching(agent, context, |event| {
        matches!(event, ChatEvent::TypingStatusChanged(false))
    })
    .await;
}

#[tokio::test]
async fn keep_working_lane_wakes_idle_agents_until_stopped_or_moved() {
    use server::backend::mock::{MockGateHandle, MockScript, MockTurn};
    let mut f = Fixture::new().await;
    f.client
        .project_create(ProjectCreatePayload {
            name: "Keep working".into(),
            roots: vec![ProjectRootPath("/tmp".into())],
        })
        .await
        .expect("create project");
    let ProjectNotifyPayload::Upsert { project } =
        next_frame_matching_on(&mut f.client, "project", |frame| {
            frame.kind == FrameKind::ProjectNotify
        })
        .await
        .parse_payload()
        .expect("project notify")
    else {
        panic!("project upsert")
    };
    let gate = MockGateHandle::new();
    let reservation = f
        .reserve_next_mock_launch(
            "Worker",
            MockScript::one(MockTurn::echo())
                .then(MockTurn::echo())
                .then(MockTurn::held_echo())
                .then(MockTurn::echo())
                .then(MockTurn::gated_echo(&gate))
                .then(MockTurn::echo())
                .with_user_bubbles(),
        )
        .await;
    let (agent, _) = f
        .spawn_with(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some("Worker".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp".into()],
                prompt: "Implement the feature".into(),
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
    let first = next_lane_message(&mut f, &agent, "task prompt").await;
    assert_eq!(first.content, "Implement the feature");
    idle(&mut f, &agent, "task turn settled").await;

    // Board edits go through a second connection so the agent stream on the
    // primary client keeps every chat event in order.
    let mut admin = observe(&f, &project.id).await;
    admin
        .board_command(BoardCommandPayload::Read(BoardReadPayload {
            project_id: project.id.clone(),
        }))
        .await
        .expect("read board");
    let board = state_on(&mut admin, |board| board.project_id == project.id).await;
    let mut configured = board.lanes.clone();
    configured[0].name = "In Progress".into();
    configured[0].keep_working = true;
    admin
        .board_command(BoardCommandPayload::Lanes(BoardLanesPayload {
            project_id: board.project_id.clone(),
            expected_version: board.version,
            lanes: configured,
        }))
        .await
        .expect("enable keep working");
    let board = state_on(&mut admin, |next| next.version == board.version + 1).await;
    assert!(board.lanes[0].keep_working);
    assert!(!board.lanes[1].keep_working);

    // Turning the lane on wakes the already-idle agent, and every later idle
    // edge wakes it again.
    assert_lane_wake(&next_lane_message(&mut f, &agent, "wake on lane enable").await);
    idle(&mut f, &agent, "first wake settled").await;
    assert_lane_wake(&next_lane_message(&mut f, &agent, "wake on idle").await);

    // Stop is respected until a person speaks again.
    f.client
        .interrupt(&agent.stream)
        .await
        .expect("stop the woken agent");
    idle(&mut f, &agent, "stopped").await;
    f.client
        .send_message(&agent.stream, "probe after stop".into())
        .await
        .expect("send probe after stop");
    let probe = next_lane_message(&mut f, &agent, "probe after stop").await;
    assert!(matches!(probe.sender, MessageSender::User));
    assert_eq!(probe.content, "probe after stop");
    idle(&mut f, &agent, "probe settled").await;
    assert_lane_wake(&next_lane_message(&mut f, &agent, "wake after user message").await);

    // Leaving the lane ends the wakes.
    gate.wait_until_entered().await;
    let card_id = board
        .cards
        .iter()
        .find(|card| card.agent_id == agent.new_agent.agent_id)
        .expect("worker card")
        .id
        .clone();
    let version = card(&board, &card_id).version;
    admin
        .board_command(BoardCommandPayload::Move(BoardMovePayload {
            project_id: board.project_id.clone(),
            card_id: card_id.clone(),
            destination: BoardDestination::Lane {
                name: board.lanes[1].name.clone(),
            },
            expected_version: version,
            position: None,
            note: None,
        }))
        .await
        .expect("move worker out of keep-working lane");
    state_on(&mut admin, |next| {
        next.cards
            .iter()
            .any(|card| card.id == card_id && card.version == version + 1)
    })
    .await;
    gate.release_one();
    idle(&mut f, &agent, "last woken turn settled").await;
    f.client
        .send_message(&agent.stream, "probe after move".into())
        .await
        .expect("send probe after move");
    let probe = next_lane_message(&mut f, &agent, "probe after move").await;
    assert!(matches!(probe.sender, MessageSender::User));
    assert_eq!(probe.content, "probe after move");
    idle(&mut f, &agent, "probe after move settled").await;

    // With nobody watching the board, a newly spawned agent still lands in
    // the keep-working first lane and is woken on its first idle.
    drop(admin);
    let errors = MockGateHandle::new();
    let reservation = f
        .reserve_next_mock_launch(
            "Newcomer",
            MockScript::one(MockTurn::error_before_typing("limit", "first", &errors))
                .then(MockTurn::error_before_typing("other", "second", &errors))
                .then(MockTurn::held_echo())
                .with_user_bubbles(),
        )
        .await;
    let (newcomer, _) = f
        .spawn_with(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some("Newcomer".into()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp".into()],
                prompt: "Start the next task".into(),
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
    let first = next_lane_message(&mut f, &newcomer, "newcomer task prompt").await;
    assert_eq!(first.content, "Start the next task");
    tokio::time::pause();
    for seconds in [1, 2] {
        errors.wait_until_entered().await;
        let released = tokio::time::Instant::now();
        errors.release_one();
        idle(&mut f, &newcomer, "turn with an error settled").await;
        assert_lane_wake(&next_lane_message(&mut f, &newcomer, "unwatched board wake").await);
        assert!(released.elapsed() >= std::time::Duration::from_secs(seconds));
    }
}

async fn agent_lanes(
    client: &mut client::Connection,
    context: &str,
    predicate: impl Fn(&AgentLanes) -> bool,
) -> AgentLanes {
    next_frame_matching_on(client, context, |frame| {
        frame.kind == FrameKind::AgentLanes
            && frame
                .parse_payload::<AgentLanes>()
                .is_ok_and(|lanes| predicate(&lanes))
    })
    .await
    .parse_payload()
    .expect("typed agent lanes")
}

/// Lists that span projects learn every agent's lane without opening a board.
#[tokio::test]
async fn agent_lanes_reach_clients_that_open_no_board() {
    let mut f = Fixture::new().await;
    f.client
        .project_create(ProjectCreatePayload {
            name: "Lanes".into(),
            roots: vec![ProjectRootPath("/tmp".into())],
        })
        .await
        .expect("create project");
    let ProjectNotifyPayload::Upsert { project } =
        next_frame_matching_on(&mut f.client, "project", |frame| {
            frame.kind == FrameKind::ProjectNotify
        })
        .await
        .parse_payload()
        .expect("project notify")
    else {
        panic!("project upsert")
    };
    let (mut watcher, bootstrap) = f.connect_with_bootstrap().await;
    assert_eq!(bootstrap.agent_lanes, AgentLanes::default());

    let (parent, _) = spawn(&mut f, &project.id, "Parent").await;
    let (sibling, _) = spawn(&mut f, &project.id, "Sibling").await;
    let (child, _) = f
        .spawn_with(SpawnAgentPayload {
            launch_context: AgentLaunchContext::Standard,
            name: Some("Child".into()),
            custom_agent_id: None,
            parent_agent_id: Some(parent.new_agent.agent_id.clone()),
            project_id: Some(project.id.clone()),
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp".into()],
                prompt: "Help".into(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await;
    let started = agent_lanes(&mut watcher, "three placed agents", |lanes| {
        lanes.agents.len() == 3
    })
    .await;
    assert_eq!(started.lanes, ["Active", "Done"]);
    assert!(started.agents.values().all(|lane| lane == "Active"));

    let board = read(&mut f, &project.id).await;
    let mut configured = board.lanes.clone();
    configured[1].position = 2;
    configured.insert(
        1,
        BoardLane {
            id: BoardLaneId("review".into()),
            name: "Review".into(),
            position: 1,
            instructions: None,
            keep_working: false,
        },
    );
    let board = lanes(&mut f, &board, configured).await;
    agent_lanes(&mut watcher, "added lane", |lanes| {
        lanes.lanes == ["Active", "Review", "Done"]
    })
    .await;

    let card_id = board
        .cards
        .iter()
        .find(|card| card.agent_id == parent.new_agent.agent_id)
        .expect("parent card")
        .id
        .clone();
    move_card(
        &mut f,
        &board,
        &card_id,
        BoardDestination::Lane {
            name: "Done".into(),
        },
    )
    .await;
    let moved = agent_lanes(&mut watcher, "moved card", |lanes| {
        lanes
            .agents
            .get(&parent.new_agent.agent_id)
            .is_some_and(|lane| lane == "Done")
    })
    .await;
    assert_eq!(
        moved.agents[&child.new_agent.agent_id], "Done",
        "a sub-agent follows the chat above it"
    );
    assert_eq!(moved.agents[&sibling.new_agent.agent_id], "Active");

    let (_client, bootstrap) = f.connect_with_bootstrap().await;
    assert_eq!(
        bootstrap.agent_lanes, moved,
        "a new client starts with the current lanes"
    );

    // An unreadable board is reported instead of leaving old lanes in place.
    let db = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &f.session_store_path(),
    ))
    .expect("open board storage");
    let saved: String = db
        .query_row(
            "SELECT record FROM board_lanes WHERE id='review'",
            [],
            |row| row.get(0),
        )
        .expect("saved lane");
    for (record, name, readable) in [
        ("broken", "Renamed", false),
        (&saved, "Renamed again", true),
    ] {
        db.execute(
            "UPDATE board_lanes SET record=? WHERE id='review'",
            [record],
        )
        .expect("edit saved lane");
        f.client
            .set_agent_name(&sibling.stream, name.into())
            .await
            .expect("rename agent");
        let published = agent_lanes(&mut watcher, "lanes after storage edit", |lanes| {
            lanes.error.is_none() == readable
        })
        .await;
        if readable {
            assert_eq!(published, moved);
        } else {
            assert!(published.lanes.is_empty() && published.agents.is_empty());
        }
    }
}
