mod fixture;

use fixture::{Fixture, TestAgent, next_frame_matching_on, send_host_payload};
use protocol::*;
use server::backend::mock::{MockGateHandle, MockScript, MockTurn};

const CHAT: &str = "switching chat";

fn claude_profile(fixture: &Fixture) -> LaunchProfile {
    fixture
        .bootstrap
        .launch_profile_catalog
        .entries
        .iter()
        .find_map(|entry| match entry {
            LaunchProfileEntry::Ready { profile }
                if profile.backend_kind == BackendKind::Claude =>
            {
                Some(profile.clone())
            }
            _ => None,
        })
        .expect("Claude launch profile")
}

fn chat_payload(
    name: &str,
    backend_kind: BackendKind,
    parent_agent_id: Option<AgentId>,
) -> SpawnAgentPayload {
    SpawnAgentPayload {
        launch_context: AgentLaunchContext::Standard,
        name: Some(name.into()),
        custom_agent_id: None,
        parent_agent_id,
        project_id: None,
        params: SpawnAgentParams::New {
            workspace_roots: vec!["/tmp/test".into()],
            prompt: "opening request".into(),
            images: None,
            backend_kind,
            launch_profile_id: None,
            cost_hint: None,
            access_mode: Default::default(),
            session_settings: None,
        },
    }
}

async fn request_switch(fixture: &mut Fixture, agent: &TestAgent) {
    let profile = claude_profile(fixture);
    fixture
        .client
        .switch_agent_backend(
            &agent.stream,
            SwitchAgentBackendPayload {
                backend_kind: profile.backend_kind,
                launch_profile_id: profile.id,
            },
        )
        .await
        .expect("request backend switch");
}

async fn switch_notice(
    fixture: &mut Fixture,
    status: AgentCompactStatus,
) -> AgentCompactNotifyPayload {
    let notice: AgentCompactNotifyPayload =
        next_frame_matching_on(&mut fixture.client, "backend switch notice", |frame| {
            frame.kind == FrameKind::AgentCompactNotify
        })
        .await
        .parse_payload()
        .expect("backend switch notice");
    assert_eq!(notice.status, status, "{:?}", notice.message);
    assert_eq!(notice.switch_to, Some(BackendKind::Claude));
    notice
}

async fn message_queued(fixture: &mut Fixture, stream: &StreamPath, text: &str) {
    fixture
        .next_frame_matching("queued message", |frame| {
            &frame.stream == stream
                && frame.kind == FrameKind::QueuedMessages
                && frame
                    .parse_payload::<QueuedMessagesPayload>()
                    .is_ok_and(|queue| queue.messages.iter().any(|entry| entry.message == text))
        })
        .await;
}

fn transcript_text(bootstrap: &AgentBootstrapPayload) -> String {
    bootstrap
        .events
        .iter()
        .filter_map(|event| match event {
            AgentBootstrapEvent::ChatEvent(event) => Some(event),
            _ => None,
        })
        .filter_map(|event| match event {
            ChatEvent::MessageAdded(message) => Some(message.content.clone()),
            ChatEvent::StreamEnd(end) => Some(end.message.content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn chat_moves_to_another_backend_mid_turn() {
    let mut fixture = Fixture::new_with_mock_backend_for_enabled_backends(vec![
        BackendKind::Claude,
        BackendKind::Codex,
    ])
    .await;
    fixture
        .host_for_test()
        .set_session_schema_ready_for_test(BackendKind::Codex)
        .await;
    let launch = fixture
        .reserve_next_mock_launch(
            CHAT,
            MockScript::one(MockTurn::text("first answer from the old backend"))
                .then(MockTurn::held_text("unfinished work"))
                .with_unbounded_echo(),
        )
        .await;
    let (old, _) = fixture
        .spawn_with(chat_payload(CHAT, BackendKind::Codex, None))
        .await;
    drop(launch);
    fixture.finish_turn(&old).await;
    let old_session = fixture
        .read_persisted_sessions()
        .into_iter()
        .find(|session| session.backend_kind == BackendKind::Codex)
        .expect("old session")
        .id;
    let (child, _) = fixture
        .spawn_with(chat_payload(
            "child",
            BackendKind::Claude,
            Some(old.new_agent.agent_id.clone()),
        ))
        .await;
    fixture.finish_turn(&child).await;
    send_host_payload(
        &mut fixture.client,
        FrameKind::SetAgentPins,
        &SetAgentPinsPayload {
            update: AgentPinsUpdate::Pin {
                target: AgentAnnotationTarget::Session {
                    host_id: HostFilterId(LOCAL_HOST_ID.into()),
                    session_id: old_session.clone(),
                },
            },
        },
    )
    .await;
    fixture
        .client
        .send_message(&old.stream, "do the long task".into())
        .await
        .expect("start the interrupted turn");
    fixture
        .next_chat_event_matching(&old, "turn under way", |event| {
            matches!(event, ChatEvent::StreamDelta(_))
        })
        .await;
    fixture
        .client
        .send_message(&old.stream, "queued before the switch".into())
        .await
        .expect("queue a message");
    message_queued(&mut fixture, &old.stream, "queued before the switch").await;

    // A target that cannot start leaves the old agent working its queue.
    let doomed = fixture
        .reserve_next_mock_spawn_failure(CHAT, "no usage left")
        .await;
    request_switch(&mut fixture, &old).await;
    switch_notice(&mut fixture, AgentCompactStatus::Started).await;
    let refusal = switch_notice(&mut fixture, AgentCompactStatus::Failed).await;
    assert!(
        refusal
            .message
            .as_ref()
            .is_some_and(|message| message.contains("no usage left")),
        "{:?}",
        refusal.message
    );
    drop(doomed);
    fixture
        .next_chat_event_matching(&old, "old agent answers its queue", |event| {
            matches!(event, ChatEvent::StreamEnd(end)
                if end.message.content.contains("queued before the switch"))
        })
        .await;
    fixture
        .next_chat_event_matching(&old, "old agent settles", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;

    let mock = fixture.mock(&old).await;
    mock.enqueue(MockTurn::held_text("more unfinished work"))
        .await;
    fixture
        .client
        .send_message(&old.stream, "keep going".into())
        .await
        .expect("start another turn");
    fixture
        .next_chat_event_matching(&old, "second turn under way", |event| {
            matches!(event, ChatEvent::StreamDelta(_))
        })
        .await;
    fixture
        .client
        .send_message(&old.stream, "carry me over".into())
        .await
        .expect("queue a message for the new backend");
    message_queued(&mut fixture, &old.stream, "carry me over").await;
    let gate = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            CHAT,
            MockScript::one(MockTurn::gated_echo(&gate)).with_unbounded_echo(),
        )
        .await;
    let startup = fixture
        .host_for_test()
        .install_agent_startup_backend_ready_test_gate(CHAT);
    request_switch(&mut fixture, &old).await;
    switch_notice(&mut fixture, AgentCompactStatus::Started).await;
    let new_agent: NewAgentPayload =
        next_frame_matching_on(&mut fixture.client, "replacement agent", |frame| {
            frame.kind == FrameKind::NewAgent
        })
        .await
        .parse_payload()
        .expect("NewAgent");
    startup.wait_until_entered().await;
    // A second request is refused and leaves the running switch alone: the old
    // agent keeps holding the queue the new backend receives below.
    request_switch(&mut fixture, &old).await;
    switch_notice(&mut fixture, AgentCompactStatus::Started).await;
    let refusal = switch_notice(&mut fixture, AgentCompactStatus::Failed).await;
    assert_eq!(
        refusal.message.as_deref(),
        Some("This chat is already switching backends")
    );
    startup.release_one();
    let mut child_parent = None;
    let mut child_saved = false;
    let mut shown = String::new();
    let mut closed = Vec::new();
    let mut pins = Vec::new();
    let mut completed = None;
    next_frame_matching_on(&mut fixture.client, "chat moved", |frame| {
        match frame.kind {
            FrameKind::AgentParentChanged => {
                let change: AgentParentChangedPayload =
                    frame.parse_payload().expect("parent change");
                assert_eq!(change.agent_id, child.new_agent.agent_id);
                child_parent = Some(change.parent_agent_id);
                // The child announces the move on its own stream once saved.
                child_saved |= frame.stream == child.stream;
            }
            FrameKind::AgentBootstrap if frame.stream == new_agent.instance_stream => {
                shown.push_str(&transcript_text(
                    &frame.parse_payload().expect("replacement bootstrap"),
                ));
            }
            FrameKind::ChatEvent if frame.stream == new_agent.instance_stream => {
                if let ChatEvent::StreamEnd(end) = frame.parse_payload().expect("chat event") {
                    shown.push_str(&end.message.content);
                }
            }
            FrameKind::AgentsViewPreferencesNotify => {
                pins = frame
                    .parse_payload::<AgentsViewPreferencesNotifyPayload>()
                    .expect("preferences")
                    .snapshot
                    .pins
                    .pinned;
            }
            FrameKind::AgentCompactNotify => {
                let notice: AgentCompactNotifyPayload = frame.parse_payload().expect("notice");
                assert_ne!(
                    notice.status,
                    AgentCompactStatus::Failed,
                    "{:?}",
                    notice.message
                );
                if notice.status == AgentCompactStatus::Completed {
                    completed = Some(notice);
                }
            }
            FrameKind::AgentClosed => {
                closed.push(
                    frame
                        .parse_payload::<AgentClosedPayload>()
                        .expect("closed")
                        .agent_id,
                );
            }
            _ => {}
        }
        child_saved && shown.contains(".jsonl`") && closed.contains(&old.new_agent.agent_id)
    })
    .await;
    drop(reservation);
    let new_id = new_agent.agent_id.clone();
    let completed = completed.expect("the switch completes before the old agent closes");
    assert_eq!(completed.new_agent_id.as_ref(), Some(&new_id));
    assert_eq!(completed.message, None, "everything followed the chat");
    let new_session = completed.new_session_id.expect("new session");
    assert_eq!(new_agent.backend_kind, BackendKind::Claude);
    assert_eq!(new_agent.name, CHAT);
    assert_eq!(new_agent.origin, AgentOrigin::User);
    assert!(!closed.contains(&new_id), "only the old agent closes");
    assert_eq!(child_parent.as_ref(), Some(&new_id));
    assert_eq!(
        pins,
        [AgentAnnotationTarget::Session {
            host_id: HostFilterId(LOCAL_HOST_ID.into()),
            session_id: new_session.clone(),
        }],
        "the pin follows the chat"
    );

    assert!(
        shown.contains("first answer from the old backend"),
        "the chat opens with its history"
    );

    // The new backend is told where the old transcript is, then takes the queue.
    let moved = TestAgent {
        stream: new_agent.instance_stream.clone(),
        new_agent,
    };
    gate.wait_until_entered().await;
    let path = shown
        .split('`')
        .find(|part| part.ends_with(".jsonl"))
        .expect("handoff names the transcript");
    let transcript = std::fs::read_to_string(path).expect("transcript is readable");
    for text in ["first answer from the old backend", "more unfinished work"] {
        assert!(transcript.contains(text), "transcript keeps {text:?}");
    }
    gate.release_one();
    fixture
        .next_chat_event_matching(&moved, "queued message reaches the new backend", |event| {
            matches!(event, ChatEvent::StreamEnd(end)
                if end.message.content.contains("carry me over"))
        })
        .await;
    fixture
        .next_chat_event_matching(&moved, "new backend settles", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;

    // After a restart the chat is still the new backend's, with its history.
    let child_session = fixture
        .read_persisted_sessions()
        .into_iter()
        .find(|session| session.parent_id.as_ref() == Some(&new_session))
        .expect("the child is saved under the new session")
        .id;
    fixture.restart_host().await;
    let bootstrap = fixture.bootstrap.clone();
    let mut agents = bootstrap.agents;
    let mut history = None;
    while agents.len() < 2 || history.is_none() {
        let frame = next_frame_matching_on(&mut fixture.client, "restored chat", |frame| {
            matches!(frame.kind, FrameKind::NewAgent | FrameKind::AgentBootstrap)
        })
        .await;
        if frame.kind == FrameKind::NewAgent {
            agents.push(frame.parse_payload().expect("restored agent"));
        } else {
            let text = transcript_text(&frame.parse_payload().expect("restored transcript"));
            if text.contains("carry me over") {
                history = Some(text);
            }
        }
    }
    assert_eq!(agents.len(), 2, "the old chat stays closed");
    let chat = agents
        .iter()
        .find(|agent| agent.name == CHAT)
        .expect("restored chat");
    assert_eq!(chat.backend_kind, BackendKind::Claude);
    assert_eq!(chat.session_id.as_ref(), Some(&new_session));
    let restored_child = agents
        .iter()
        .find(|agent| agent.session_id.as_ref() == Some(&child_session))
        .expect("restored child");
    assert_eq!(
        restored_child.parent_agent_id.as_ref(),
        Some(&chat.agent_id)
    );
    let history = history.expect("restored history");
    for text in ["first answer from the old backend", "more unfinished work"] {
        assert!(history.contains(text), "the chat still shows {text:?}");
    }
}
