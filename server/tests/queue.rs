mod fixture;

use fixture::{Fixture, TestAgent};
use protocol::{
    AgentActivity, AgentActivityChangedPayload, AgentErrorPayload, BackendKind,
    CancelQueuedMessagePayload, ChatEvent, EditQueuedMessagePayload, FrameKind, ImageData,
    MessageOrigin, QueuedMessageId, QueuedMessagesPayload, SendMessagePayload,
    SendMessageToolResponse, SendQueuedMessageNowPayload, SpawnAgentParams, SpawnAgentPayload,
    StreamPath,
};
use server::backend::mock::{MockGateHandle, MockRequest, MockScript, MockTurn};

fn activity_edge(env: &protocol::Envelope, agent: &TestAgent) -> Option<AgentActivity> {
    (env.stream == agent.stream && env.kind == FrameKind::AgentActivityChanged).then(|| {
        env.parse_payload::<AgentActivityChangedPayload>()
            .expect("parse AgentActivityChanged")
            .activity
    })
}

/// Wait until `agent` has asked the user a question and stopped typing, and
/// the server has published that it is awaiting the user's answer.
async fn expect_live_question_awaiting_user(
    fixture: &mut Fixture,
    agent: &TestAgent,
) -> protocol::ToolRequest {
    let mut request = None;
    let mut paused = false;
    let mut activity = None;
    while !(request.is_some() && paused && activity == Some(AgentActivity::AwaitingUser)) {
        let env = fixture
            .next_frame_matching("question awaiting the user", |env| {
                env.stream == agent.stream
            })
            .await;
        if let Some(edge) = activity_edge(&env, agent) {
            activity = Some(edge);
            continue;
        }
        if env.kind != FrameKind::ChatEvent {
            continue;
        }
        match env.parse_payload::<ChatEvent>().expect("parse ChatEvent") {
            ChatEvent::ToolRequest(pending) => request = Some(pending),
            ChatEvent::TypingStatusChanged(false) => paused = true,
            ChatEvent::ToolExecutionCompleted(completion) => assert!(
                request
                    .as_ref()
                    .is_none_or(|pending| pending.tool_call_id != completion.tool_call_id),
                "question completed before it was answered or cancelled"
            ),
            _ => {}
        }
    }
    request.expect("question request")
}

/// Cancel `agent` while it awaits the user and assert the pending card is
/// retired as cancelled before the server settles the agent back to idle.
async fn cancel_question_awaiting_user(
    fixture: &mut Fixture,
    agent: &TestAgent,
    request: &protocol::ToolRequest,
) {
    fixture
        .client
        .interrupt(&agent.stream)
        .await
        .expect("cancel while awaiting the user");
    let mut cancelled = 0;
    loop {
        let env = fixture
            .next_frame_matching("cancelled question settles idle", |env| {
                env.stream == agent.stream
            })
            .await;
        if let Some(edge) = activity_edge(&env, agent) {
            assert_ne!(
                edge,
                AgentActivity::Thinking,
                "cancelling a pending question must not start work"
            );
            if edge == AgentActivity::Idle {
                break;
            }
            continue;
        }
        if env.kind == FrameKind::ChatEvent
            && let Ok(ChatEvent::ToolExecutionCompleted(completion)) =
                env.parse_payload::<ChatEvent>()
            && completion.tool_call_id == request.tool_call_id
        {
            assert!(
                matches!(
                    completion.outcome,
                    protocol::ToolExecutionOutcome::Cancelled { .. }
                ),
                "a cancelled question must be retired as cancelled, got {:?}",
                completion.outcome
            );
            cancelled += 1;
        }
    }
    assert_eq!(
        cancelled, 1,
        "cancel must retire the pending card exactly once before idle"
    );
}

async fn assert_queue_not_emptied_before_next_typing_true(
    client: &mut client::Connection,
    agent_stream: &StreamPath,
    context: &str,
) {
    fixture::next_frame_matching_on(client, context, |env| {
        if env.stream != *agent_stream {
            return false;
        }
        match env.kind {
            FrameKind::QueuedMessages => {
                let payload: QueuedMessagesPayload =
                    env.parse_payload().expect("parse QueuedMessagesPayload");
                assert!(
                    !payload.messages.is_empty(),
                    "stale TypingStatusChanged(false) drained the queue before the next turn became busy"
                );
                false
            }
            FrameKind::ChatEvent => {
                let event: ChatEvent = env.parse_payload().expect("parse ChatEvent");
                matches!(event, ChatEvent::TypingStatusChanged(true))
            }
            _ => false,
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn exit_plan_mode_tool_response_resumes_and_drains_queue() {
    let mut fixture = Fixture::new().await;
    let agent = fixture
        .spawn_scripted(
            "exit-plan-mode",
            MockScript::one(MockTurn::exit_plan_request(
                "epm-queue-drain",
                "# Plan\n\nApprove the mock plan.",
            ))
            .then(MockTurn::text(
                "mock backend response to: mock ExitPlanMode approved",
            ))
            .then(MockTurn::text(
                "mock backend response to: queued while ExitPlanMode is pending",
            )),
        )
        .await;

    let request = fixture
        .expect_paused_tool_request(&agent, "ExitPlanMode")
        .await;
    let protocol::ToolRequestType::ExitPlanMode { plan, plan_path } = &request.tool_type else {
        panic!("expected ExitPlanMode tool request");
    };
    assert_eq!(plan.as_deref(), Some("# Plan\n\nApprove the mock plan."));
    assert_eq!(plan_path.as_deref(), Some("/tmp/mock/mock-plan.md"));

    fixture
        .client
        .send_message(
            &agent.stream,
            "queued while ExitPlanMode is pending".to_owned(),
        )
        .await
        .expect("send queued message while waiting for ExitPlanMode");
    let queued = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(
        queued.messages[0].message,
        "queued while ExitPlanMode is pending"
    );

    fixture
        .client
        .human_input(
            &agent.stream,
            protocol::HumanInputPayload {
                request_status: false,
                id: protocol::HumanInputId("invalid-interrupt-approval".to_owned()),
                action: protocol::HumanInputAction::InterruptAndSend,
                input: SendMessagePayload {
                    message: String::new(),
                    images: None,
                    origin: None,
                    tool_response: Some(SendMessageToolResponse::ExitPlanMode {
                        tool_call_id: request.tool_call_id.clone(),
                        decision: protocol::ExitPlanModeDecision::Approve,
                        feedback: None,
                    }),
                },
            },
        )
        .await
        .unwrap();
    let rejection = fixture
        .next_frame_matching("reject interrupting approval", |env| {
            env.kind == FrameKind::CommandError
        })
        .await
        .parse_payload::<protocol::CommandErrorPayload>()
        .unwrap();
    assert_eq!(rejection.request_kind, FrameKind::HumanInput);
    assert!(rejection.message.contains("cannot carry a tool response"));
    assert!(!rejection.fatal);

    fixture.approve_exit_plan_mode(&agent, &request).await;

    let approval_turn = fixture.finish_turn(&agent).await;
    approval_turn.assert_tool_completed(&request.tool_call_id);
    approval_turn.assert_stream_end_contains("mock ExitPlanMode approved");

    let drain_turn = fixture.finish_turn(&agent).await;
    drain_turn.assert_stream_end_contains("mock backend response to: queued while ExitPlanMode");
    assert!(
        approval_turn.saw_queue_drained() || drain_turn.saw_queue_drained(),
        "queue never reported empty after ExitPlanMode approval"
    );

    let gate = MockGateHandle::new();
    let cancel_blocking_gate = MockGateHandle::new();
    let cancel_async_gate = MockGateHandle::new();
    let structured_gate = MockGateHandle::new();
    let structured_questions = vec![
        protocol::AskUserQuestion {
            id: Some(protocol::UserQuestionId("colors".to_owned())),
            question: "Choose colors".to_owned(),
            header: None,
            options: ["BLUE", "GREEN", "RED"]
                .into_iter()
                .map(|label| protocol::AskUserQuestionOption {
                    label: label.to_owned(),
                    description: None,
                })
                .collect(),
            multi_select: true,
            answer_schema: Some(protocol::UserQuestionAnswerSchema {
                min_selections: Some(1),
                max_selections: Some(2),
                max_free_text_chars: Some(8),
                max_note_chars: Some(4),
            }),
        },
        protocol::AskUserQuestion {
            id: Some(protocol::UserQuestionId("shape".to_owned())),
            question: "Describe a shape".to_owned(),
            header: None,
            options: Vec::new(),
            multi_select: false,
            answer_schema: Some(protocol::UserQuestionAnswerSchema {
                min_selections: None,
                max_selections: None,
                max_free_text_chars: Some(8),
                max_note_chars: Some(4),
            }),
        },
    ];
    let question = fixture
        .spawn_scripted(
            "blocking-question",
            MockScript::one(MockTurn::blocking_question_request(
                "blocking-question",
                &gate,
            ))
            .then(MockTurn::text("answer accepted"))
            .then(MockTurn::text("queued question follow-up"))
            .then(MockTurn::blocking_question_request(
                "cancelled-blocking-question",
                &cancel_blocking_gate,
            ))
            .then(MockTurn::async_question_request(
                "cancelled-async-question",
                &cancel_async_gate,
            ))
            .then(MockTurn::structured_question_request(
                "structured-question",
                structured_questions.clone(),
                &structured_gate,
            ))
            .then(MockTurn::text("structured answer accepted"))
            .then(MockTurn::text("structured question follow-up")),
        )
        .await;
    gate.wait_until_entered().await;
    gate.release_one();
    let request = expect_live_question_awaiting_user(&mut fixture, &question).await;
    assert!(matches!(
        request.tool_type,
        protocol::ToolRequestType::AskUserQuestion {
            mode: protocol::UserQuestionMode::Blocking,
            ..
        }
    ));
    fixture
        .client
        // Automatic follow-ups must not dismiss a question on the user's behalf.
        .send_message_payload(
            &question.stream,
            SendMessagePayload {
                message: "queued question follow-up".to_owned(),
                images: None,
                origin: Some(MessageOrigin::Supervisor),
                tool_response: None,
            },
        )
        .await
        .expect("send during blocking question");
    fixture.expect_queued_messages(&question, 1).await;
    // The turn stays open (the follow-up above queued behind the answer), but
    // the backend has stopped typing. A reconnecting client must see the same
    // awaiting-user state the live stream already reported: not thinking, and
    // not idle either, or it hides that the user owes an answer.
    let (mut mobile, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
        fixture.host_for_test(),
        "blocking-question-phone",
    )
    .await;
    let descriptor = bootstrap
        .agents
        .iter()
        .find(|agent| agent.agent_id == question.new_agent.agent_id)
        .expect("blocking question descriptor");
    assert_eq!(
        descriptor.activity,
        protocol::AgentActivity::AwaitingUser,
        "HostBootstrap must report a turn awaiting the user's answer as awaiting the user"
    );
    let question_stream = descriptor.instance_stream.clone();
    fixture::send_load_agent_on(&mut mobile, &question_stream).await;
    let agent_bootstrap: protocol::AgentBootstrapPayload =
        fixture::next_frame_matching_on(&mut mobile, "blocking question bootstrap", |env| {
            env.kind == FrameKind::AgentBootstrap && env.stream == question_stream
        })
        .await
        .parse_payload()
        .expect("parse blocking question AgentBootstrap");
    assert_eq!(
        agent_bootstrap.activity,
        protocol::AgentActivity::AwaitingUser,
        "AgentBootstrap must report a turn awaiting the user's answer as awaiting the user"
    );
    assert!(agent_bootstrap.events.iter().any(|event| matches!(event,
        protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolRequest(pending))
            if pending.tool_call_id == request.tool_call_id)));
    drop(mobile);
    fixture
        .client
        .send_message_payload(
            &question.stream,
            SendMessagePayload {
                message: "BLUE".to_owned(),
                images: None,
                origin: None,
                tool_response: Some(SendMessageToolResponse::AskUserQuestion {
                    tool_call_id: request.tool_call_id.clone(),
                    answer: "BLUE".to_owned(),

                    structured_answers: None,
                }),
            },
        )
        .await
        .expect("answer blocking question");
    let answered = fixture.finish_turn(&question).await;
    assert_eq!(answered.chat_events().iter().filter(|event| matches!(event,
        ChatEvent::ToolExecutionCompleted(completion) if completion.tool_call_id == request.tool_call_id
            && matches!(completion.outcome, protocol::ToolExecutionOutcome::Succeeded { .. }))).count(), 1);
    let drained = fixture.finish_turn(&question).await;
    assert!(drained.chat_events().iter().any(|event| matches!(event,
        ChatEvent::StreamEnd(end) if end.message.content == "queued question follow-up")));
    assert!(answered.saw_queue_drained() || drained.saw_queue_drained());

    // Cancel withdraws a blocking question: the card is retired as cancelled
    // and the agent settles idle rather than waiting forever.
    fixture
        .client
        .send_message(&question.stream, "ask again".to_owned())
        .await
        .expect("send prompt that asks a blocking question");
    cancel_blocking_gate.wait_until_entered().await;
    cancel_blocking_gate.release_one();
    let blocking = expect_live_question_awaiting_user(&mut fixture, &question).await;
    cancel_question_awaiting_user(&mut fixture, &question, &blocking).await;

    // An async question left open after its turn ended has no running turn to
    // cancel, yet Cancel must still withdraw it.
    fixture
        .client
        .send_message(&question.stream, "ask asynchronously".to_owned())
        .await
        .expect("send prompt that asks an async question");
    cancel_async_gate.wait_until_entered().await;
    cancel_async_gate.release_one();
    let async_question = expect_live_question_awaiting_user(&mut fixture, &question).await;
    assert!(matches!(
        async_question.tool_type,
        protocol::ToolRequestType::AskUserQuestion {
            mode: protocol::UserQuestionMode::NonBlocking,
            ..
        }
    ));
    cancel_question_awaiting_user(&mut fixture, &question, &async_question).await;

    let (mut late, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
        fixture.host_for_test(),
        "cancelled-question-phone",
    )
    .await;
    let descriptor = bootstrap
        .agents
        .iter()
        .find(|agent| agent.agent_id == question.new_agent.agent_id)
        .expect("cancelled question descriptor");
    assert_eq!(
        descriptor.activity,
        protocol::AgentActivity::Idle,
        "a withdrawn question no longer awaits the user"
    );
    let question_stream = descriptor.instance_stream.clone();
    fixture::send_load_agent_on(&mut late, &question_stream).await;
    let late_bootstrap: protocol::AgentBootstrapPayload =
        fixture::next_frame_matching_on(&mut late, "cancelled question bootstrap", |env| {
            env.kind == FrameKind::AgentBootstrap && env.stream == question_stream
        })
        .await
        .parse_payload()
        .expect("parse cancelled question AgentBootstrap");
    assert_eq!(late_bootstrap.activity, protocol::AgentActivity::Idle);
    for cancelled in [&blocking, &async_question] {
        assert_eq!(
            late_bootstrap
                .events
                .iter()
                .filter(|event| matches!(event,
                    protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolExecutionCompleted(completion))
                        if completion.tool_call_id == cancelled.tool_call_id
                            && matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. })))
                .count(),
            1,
            "history must record each withdrawn question as cancelled exactly once"
        );
    }
    drop(late);

    fixture
        .client
        .send_message(&question.stream, "ask structured questions".to_owned())
        .await
        .expect("request structured questions");
    structured_gate.wait_until_entered().await;
    structured_gate.release_one();
    let structured = expect_live_question_awaiting_user(&mut fixture, &question).await;
    assert!(
        matches!(&structured.tool_type,
        protocol::ToolRequestType::AskUserQuestion { mode: protocol::UserQuestionMode::Blocking, questions }
            if questions == &structured_questions),
        "schema-bearing questions must reach the client intact"
    );
    fixture
        .client
        .send_message_payload(
            &question.stream,
            SendMessagePayload {
                message: "structured question follow-up".to_owned(),
                images: None,
                origin: Some(MessageOrigin::Supervisor),
                tool_response: None,
            },
        )
        .await
        .expect("queue behind structured questions");
    let queued = fixture.expect_queued_messages(&question, 1).await;
    let valid = vec![
        protocol::UserQuestionAnswer {
            question_id: protocol::UserQuestionId("colors".to_owned()),
            answer: protocol::UserQuestionAnswerValue::Selected {
                labels: vec!["BLUE".to_owned(), "GREEN".to_owned()],
                note: Some("cool".to_owned()),
            },
        },
        protocol::UserQuestionAnswer {
            question_id: protocol::UserQuestionId("shape".to_owned()),
            answer: protocol::UserQuestionAnswerValue::FreeText {
                text: "round".to_owned(),
                note: None,
            },
        },
    ];
    let mut duplicate_ids = valid.clone();
    duplicate_ids[1] = duplicate_ids[0].clone();
    let mut unknown_id = valid.clone();
    unknown_id[1].question_id = protocol::UserQuestionId("unknown".to_owned());
    let mut long_text = valid.clone();
    long_text[1].answer = protocol::UserQuestionAnswerValue::FreeText {
        text: "too many characters".to_owned(),
        note: None,
    };
    let selection = |labels: &[&str], note: Option<&str>| {
        let mut answers = valid.clone();
        answers[0].answer = protocol::UserQuestionAnswerValue::Selected {
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            note: note.map(str::to_owned),
        };
        answers
    };
    for (case, answers) in [
        ("duplicate IDs", duplicate_ids),
        ("unknown ID", unknown_id),
        ("unknown label", selection(&["PURPLE"], None)),
        ("repeated label", selection(&["BLUE", "BLUE"], None)),
        ("below minimum", selection(&[], None)),
        ("above maximum", selection(&["BLUE", "GREEN", "RED"], None)),
        ("long free text", long_text),
        ("long note", selection(&["BLUE"], Some("too long"))),
    ] {
        fixture
            .client
            .send_message_payload(
                &question.stream,
                SendMessagePayload {
                    message: String::new(),
                    images: None,
                    origin: None,
                    tool_response: Some(SendMessageToolResponse::AskUserQuestion {
                        tool_call_id: structured.tool_call_id.clone(),
                        answer: "Legacy text must not bypass the schema".to_owned(),
                        structured_answers: Some(answers),
                    }),
                },
            )
            .await
            .expect("submit malformed structured answer");
        fixture
            .next_chat_event_matching(&question, "structured answer rejected", |event| {
                assert!(
                    !matches!(event, ChatEvent::TypingStatusChanged(true)),
                    "{case}: rejected answer must not resume the backend"
                );
                assert!(
                    !matches!(event, ChatEvent::ToolExecutionCompleted(completion)
                if completion.tool_call_id == structured.tool_call_id),
                    "{case}: rejected answer must not retire the question"
                );
                if let ChatEvent::MessageAdded(message) = event
                    && matches!(message.sender, protocol::MessageSender::Error)
                {
                    assert!(
                        message.content
                            == "Structured answer does not satisfy the pending questions",
                        "{case}: expected the structured-answer admission error"
                    );
                    return true;
                }
                false
            })
            .await;
        let (mut observer, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
            fixture.host_for_test(),
            "structured-question-observer",
        )
        .await;
        let descriptor = bootstrap
            .agents
            .iter()
            .find(|entry| entry.agent_id == question.new_agent.agent_id)
            .expect("structured question agent descriptor");
        assert_eq!(
            descriptor.activity,
            AgentActivity::AwaitingUser,
            "{case}: malformed answers must leave the question pending"
        );
        let stream = descriptor.instance_stream.clone();
        fixture::send_load_agent_on(&mut observer, &stream).await;
        let replay: protocol::AgentBootstrapPayload = fixture::next_frame_matching_on(
            &mut observer,
            "pending structured question replay",
            |env| env.kind == FrameKind::AgentBootstrap && env.stream == stream,
        )
        .await
        .parse_payload()
        .expect("parse pending structured question replay");
        assert_eq!(replay.activity, AgentActivity::AwaitingUser);
        assert_eq!(
            replay.pending_user_questions,
            vec![structured.clone()],
            "{case}: authoritative pending_user_questions must carry the unanswered question"
        );
        assert!(replay.events.iter().any(|event| matches!(event,
            protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolRequest(pending))
                if pending.tool_call_id == structured.tool_call_id && pending.tool_type == structured.tool_type)),
            "{case}: pending schema-bearing question must survive reconnect");
        assert!(
            !replay.events.iter().any(|event| matches!(event,
            protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolExecutionCompleted(completion))
                if completion.tool_call_id == structured.tool_call_id)),
            "{case}: replay must not claim the unanswered question completed"
        );
        assert!(replay.events.iter().any(|event| matches!(event,
            protocol::AgentBootstrapEvent::QueuedMessages(snapshot)
                if snapshot.messages.len() == 1 && snapshot.messages[0].id == queued.messages[0].id)),
            "{case}: malformed answers must retain the queued follow-up");
    }
    fixture
        .client
        .send_message_payload(
            &question.stream,
            SendMessagePayload {
                message: String::new(),
                images: None,
                origin: None,
                tool_response: Some(SendMessageToolResponse::AskUserQuestion {
                    tool_call_id: structured.tool_call_id.clone(),
                    answer: String::new(),
                    structured_answers: Some(valid.clone()),
                }),
            },
        )
        .await
        .expect("submit structured-only answer with empty legacy text");
    let admitted = fixture
        .next_frame_matching("structured-only answer admission", |env| {
            env.stream == question.stream && env.kind == FrameKind::ChatEvent
        })
        .await;
    assert!(
        !matches!(admitted.parse_payload::<ChatEvent>().expect("parse answer admission"),
        ChatEvent::MessageAdded(message) if matches!(message.sender, protocol::MessageSender::Error)),
        "a valid structured answer must not hit the legacy empty-text rejection"
    );
    fixture::push_front_pending_frame_on(&fixture.client, admitted);
    let answered = fixture.finish_turn(&question).await;
    assert_eq!(answered.chat_events().iter().filter(|event| matches!(event,
        ChatEvent::ToolExecutionCompleted(completion) if completion.tool_call_id == structured.tool_call_id
            && matches!(&completion.outcome, protocol::ToolExecutionOutcome::Succeeded {
                result: protocol::ToolExecutionResult::AskUserQuestion { answers }
            } if answers == &valid))).count(), 1,
        "structured-only answer must complete exactly once with the submitted values");
    assert!(
        answered.chat_events().iter().any(|event| matches!(event,
        ChatEvent::StreamEnd(end) if end.message.content == "structured answer accepted")),
        "valid structured-only answer must resume the pending turn"
    );
    let drained = fixture.finish_turn(&question).await;
    assert!(
        drained.chat_events().iter().any(|event| matches!(event,
        ChatEvent::StreamEnd(end) if end.message.content == "structured question follow-up")),
        "the queued follow-up must run after structured-answer completion"
    );
    assert!(answered.saw_queue_drained() || drained.saw_queue_drained());
    fixture.mock(&question).await.assert_clean().await;
}

#[tokio::test(start_paused = true)]
async fn ordinary_message_withdraws_blocking_question_before_dispatching_followup() {
    let mut fixture = Fixture::new().await;
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "superseded-blocking-question",
            MockScript::one(MockTurn::blocking_question_request(
                "superseded-blocking-question",
                &gate,
            ))
            .then(MockTurn::text("new message handled")),
        )
        .await;
    gate.wait_until_entered().await;
    gate.release_one();
    let question = expect_live_question_awaiting_user(&mut fixture, &agent).await;
    fixture
        .client
        .send_message(&agent.stream, "Tell me something else".to_owned())
        .await
        .expect("send unrelated message");
    let mut cancelled = 0;
    let mut replied = false;
    loop {
        let env = fixture
            .next_frame_matching("new message after blocking question", |env| {
                env.stream == agent.stream
            })
            .await;
        if activity_edge(&env, &agent) == Some(AgentActivity::Idle) && replied {
            break;
        }
        if env.kind != FrameKind::ChatEvent {
            continue;
        }
        match env.parse_payload::<ChatEvent>().expect("chat event") {
            ChatEvent::ToolExecutionCompleted(completion)
                if completion.tool_call_id == question.tool_call_id =>
            {
                assert!(
                    matches!(
                        completion.outcome,
                        protocol::ToolExecutionOutcome::Cancelled { .. }
                    ),
                    "ordinary text must not be treated as the answer"
                );
                cancelled += 1;
            }
            ChatEvent::StreamEnd(end) if end.message.content == "new message handled" => {
                assert_eq!(
                    cancelled, 1,
                    "the previous question must be cancelled before the new response"
                );
                replied = true;
            }
            _ => {}
        }
    }
    assert_eq!(cancelled, 1);
    fixture.mock(&agent).await.assert_clean().await;
}

#[tokio::test(start_paused = true)]
async fn ordinary_message_withdraws_async_question_in_live_and_replayed_state() {
    let mut fixture = Fixture::new().await;
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "superseded-question",
            MockScript::one(MockTurn::async_question_request(
                "superseded-question",
                &gate,
            ))
            .then(MockTurn::text("new message handled")),
        )
        .await;
    gate.wait_until_entered().await;
    gate.release_one();
    let question = expect_live_question_awaiting_user(&mut fixture, &agent).await;
    fixture
        .client
        .send_message(&agent.stream, "Tell me something else".to_owned())
        .await
        .expect("send unrelated message");
    let turn = fixture.finish_turn(&agent).await;
    turn.assert_stream_end_contains("new message handled");
    let cancelled = turn.chat_events().iter().filter(|event| matches!(event,
        ChatEvent::ToolExecutionCompleted(completion) if completion.tool_call_id == question.tool_call_id
            && matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. })
    )).count();
    assert_eq!(
        cancelled, 1,
        "new chat input must cancel the unanswered question exactly once"
    );
    let (mut late, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
        fixture.host_for_test(),
        "superseded-question-phone",
    )
    .await;
    let descriptor = bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == agent.new_agent.agent_id)
        .expect("agent descriptor");
    assert_eq!(
        descriptor.activity,
        AgentActivity::Idle,
        "the question must not keep the Needs your answer status after the new turn"
    );
    let stream = descriptor.instance_stream.clone();
    fixture::send_load_agent_on(&mut late, &stream).await;
    let replay: protocol::AgentBootstrapPayload =
        fixture::next_frame_matching_on(&mut late, "withdrawn question replay", |env| {
            env.kind == FrameKind::AgentBootstrap && env.stream == stream
        })
        .await
        .parse_payload()
        .expect("agent bootstrap");
    assert_eq!(replay.activity, AgentActivity::Idle);
    assert!(
        replay.pending_user_questions.is_empty(),
        "withdrawn question must not remain in pending_user_questions"
    );
    assert_eq!(replay.events.iter().filter(|event| matches!(event,
        protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolExecutionCompleted(completion)) if completion.tool_call_id == question.tool_call_id
            && matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. })
    )).count(), 1, "reattaching must replay one terminal cancellation, not resurrect the question");
    fixture.mock(&agent).await.assert_clean().await;
}

#[tokio::test(start_paused = true)]
async fn pending_user_question_survives_bootstrap_past_history_tail_and_retires_on_answer() {
    let mut fixture = Fixture::new().await;
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "pinned-question-past-tail",
            MockScript::one(MockTurn::async_question_with_continued_messages(
                "pinned-q-1",
                18,
                &gate,
            ))
            .then(MockTurn::text("region answer processed")),
        )
        .await;
    gate.wait_until_entered().await;
    gate.release_one();
    let question = expect_live_question_awaiting_user(&mut fixture, &agent).await;
    assert_eq!(question.tool_call_id, "pinned-q-1");

    let (mut observer, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
        fixture.host_for_test(),
        "pinned-question-observer",
    )
    .await;
    let descriptor = bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == agent.new_agent.agent_id)
        .expect("agent descriptor");
    let stream = descriptor.instance_stream.clone();
    fixture::send_load_agent_on(&mut observer, &stream).await;
    let replay: protocol::AgentBootstrapPayload =
        fixture::next_frame_matching_on(&mut observer, "pinned question replay", |env| {
            env.kind == FrameKind::AgentBootstrap && env.stream == stream
        })
        .await
        .parse_payload()
        .expect("agent bootstrap");
    assert!(
        replay.error.is_some(),
        "recoverable error must be present without retiring pending questions"
    );
    assert_eq!(replay.activity, AgentActivity::AwaitingUser);
    assert!(
        replay.events.iter().any(|event| matches!(
            event,
            protocol::AgentBootstrapEvent::HasPriorHistory { message_count, .. }
                if *message_count > 0
        )),
        "continued messages must push the question turn before the initial 15-message tail"
    );
    assert!(
        !replay.events.iter().any(|event| matches!(
            event,
            protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::ToolRequest(req))
                if req.tool_call_id == "pinned-q-1"
        )),
        "the question ToolRequest itself is outside the 15-message tail"
    );
    assert_eq!(
        replay.pending_user_questions,
        vec![question.clone()],
        "AgentBootstrap.pending_user_questions must still carry the unanswered question"
    );
    drop(observer);

    let answer_input = |id: &str, answer: &str| protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId(id.to_owned()),
        action: protocol::HumanInputAction::Send,
        input: SendMessagePayload {
            message: answer.to_owned(),
            images: None,
            origin: None,
            tool_response: Some(SendMessageToolResponse::AskUserQuestion {
                tool_call_id: question.tool_call_id.clone(),
                answer: answer.to_owned(),
                structured_answers: None,
            }),
        },
    };
    let refused = answer_input("empty-question-answer", "");
    fixture
        .client
        .human_input(&agent.stream, refused.clone())
        .await
        .unwrap();
    let status: protocol::HumanInputStatusPayload = fixture.next_frame_matching(
        "question answer refusal transfers no custody", |env| {
            assert!(
                env.kind != FrameKind::AgentError || env.stream != agent.stream,
                "a rejected question answer must return typed custody, not an uncorrelated agent error"
            );
            env.kind == FrameKind::HumanInputStatus && env.parse_payload::<protocol::HumanInputStatusPayload>()
                .is_ok_and(|p| p.id == refused.id)
        },
    ).await.parse_payload().unwrap();
    assert!(matches!(
        status.status,
        protocol::HumanInputStatus::Refused { .. }
    ));
    let accepted = answer_input("accepted-question-answer", "Region: us-west");
    fixture
        .client
        .human_input(&agent.stream, accepted.clone())
        .await
        .unwrap();
    let mut frames = Vec::new();
    let mut accepted_status = false;
    let mut active = false;
    let mut idle = false;
    while !(accepted_status && idle) {
        let frame = fixture
            .next_frame_matching("answer acceptance and completion", |_| true)
            .await;
        if frame.kind == FrameKind::HumanInputStatus {
            let status: protocol::HumanInputStatusPayload = frame.parse_payload().unwrap();
            if status.id == accepted.id {
                assert!(matches!(
                    status.status,
                    protocol::HumanInputStatus::Accepted { warning: None }
                ));
                accepted_status = true;
            }
        }
        if frame.stream == agent.stream && frame.kind == FrameKind::ChatEvent {
            match frame.parse_payload::<ChatEvent>().unwrap() {
                ChatEvent::TypingStatusChanged(true) => active = true,
                ChatEvent::TypingStatusChanged(false) if active => idle = true,
                _ => {}
            }
        }
        frames.push(frame);
    }
    let answered = fixture::Turn { frames };
    answered.assert_stream_end_contains("region answer processed");
    assert_eq!(
        answered
            .chat_events()
            .iter()
            .filter(|event| matches!(
                event,
                ChatEvent::ToolExecutionCompleted(completion)
                    if completion.tool_call_id == "pinned-q-1"
                        && matches!(completion.outcome, protocol::ToolExecutionOutcome::Succeeded { .. })
            ))
            .count(),
        1,
        "answering the pinned question must complete it once"
    );

    fixture
        .client
        .human_input(&agent.stream, accepted.clone())
        .await
        .unwrap();
    let status: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching("duplicate identity retains accepted custody", |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|p| p.id == accepted.id)
        })
        .await
        .parse_payload()
        .unwrap();
    assert!(matches!(
        status.status,
        protocol::HumanInputStatus::Accepted { .. }
    ));

    let (mut after_answer, bootstrap) = fixture::connect_mobile_client_with_bootstrap(
        fixture.host_for_test(),
        "pinned-question-after-answer",
    )
    .await;
    let descriptor = bootstrap
        .agents
        .iter()
        .find(|entry| entry.agent_id == agent.new_agent.agent_id)
        .expect("agent descriptor");
    let stream = descriptor.instance_stream.clone();
    fixture::send_load_agent_on(&mut after_answer, &stream).await;
    let settled: protocol::AgentBootstrapPayload =
        fixture::next_frame_matching_on(&mut after_answer, "settled question replay", |env| {
            env.kind == FrameKind::AgentBootstrap && env.stream == stream
        })
        .await
        .parse_payload()
        .expect("settled agent bootstrap");
    assert!(
        settled.pending_user_questions.is_empty(),
        "completed question must be retired from pending_user_questions"
    );
    fixture.mock(&agent).await.assert_clean().await;
}

#[tokio::test(start_paused = true)]
async fn stale_tool_response_while_idle_does_not_wedge_follow_up() {
    let mut fixture = Fixture::new().await;
    let agent = fixture.spawn("stale-tool-response", "initial").await;

    fixture
        .next_chat_event_matching(&agent, "initial mock response", |event| {
            matches!(
                event,
                ChatEvent::StreamEnd(end)
                    if end.message.content.contains("mock backend response to: initial")
            )
        })
        .await;
    fixture
        .next_chat_event_matching(&agent, "initial idle", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;

    for (payload, diagnostic) in [
        (serde_json::json!({}), "missing field `message`"),
        (
            serde_json::json!({"message": []}),
            "invalid type: sequence, expected a string",
        ),
        (
            serde_json::json!({"message": "answer", "unexpected": true}),
            "unknown field `unexpected`, expected one of `message`, `images`, `origin`, `tool_response`",
        ),
        (
            serde_json::json!({"message": "answer", "tool_response": {"kind": "AskUserQuestion", "tool_call_id": "missing-answer"}}),
            "missing field `answer`",
        ),
        (
            serde_json::json!({"message": "answer", "tool_response": {"kind": "AskUserQuestion", "tool_call_id": "wrong-answer", "answer": []}}),
            "invalid type: sequence, expected a string",
        ),
        (
            serde_json::json!({"message": "answer", "tool_response": {"kind": "AskUserQuestion", "tool_call_id": null, "answer": "é\nanswer"}}),
            "invalid type: null, expected a string",
        ),
    ] {
        let seq = fixture
            .client
            .outgoing_seq
            .get_mut(&agent.stream)
            .expect("agent sequence");
        let envelope = protocol::Envelope {
            stream: agent.stream.clone(),
            seq: *seq,
            kind: FrameKind::SendMessage,
            payload,
        };
        *seq += 1;
        protocol::write_envelope(&mut fixture.client.writer, &envelope)
            .await
            .expect("send malformed answer");
        let error = fixture::next_frame_matching_on(
            &mut fixture.client,
            "malformed answer rejection",
            |env| env.kind == FrameKind::CommandError,
        )
        .await;
        let error: protocol::CommandErrorPayload = error.parse_payload().expect("command error");
        assert!(
            !error.fatal,
            "malformed answer must not close the connection"
        );
        assert_eq!(error.request_kind, FrameKind::SendMessage);
        assert_eq!(error.stream, agent.stream);
        assert_eq!(error.code, protocol::CommandErrorCode::InvalidInput);
        assert_eq!(error.operation, "send_message");
        assert_eq!(
            error.message,
            format!("invalid send_message payload: {diagnostic}")
        );
    }

    fixture
        .client
        .send_message_payload(
            &agent.stream,
            SendMessagePayload {
                message: String::new(),
                images: None,
                origin: None,
                tool_response: Some(SendMessageToolResponse::ExitPlanMode {
                    tool_call_id: "stale-tool-call".to_owned(),
                    decision: protocol::ExitPlanModeDecision::Approve,
                    feedback: None,
                }),
            },
        )
        .await
        .expect("send stale ExitPlanMode response");
    fixture
        .next_chat_event_matching(&agent, "stale response backend error", |event| {
            matches!(
                event,
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, protocol::MessageSender::Error)
                        && message.content.contains("No matching pending tool request")
            )
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "after stale response".to_owned())
        .await
        .expect("send follow-up after stale tool response");
    fixture
        .next_chat_event_matching(&agent, "follow-up after stale tool response", |event| {
            matches!(
                event,
                ChatEvent::StreamEnd(end)
                    if end
                        .message
                        .content
                        .contains("mock backend response to: after stale response")
            )
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn queue_while_busy_snapshot_grows() {
    let mut fixture = Fixture::new().await;

    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-grow",
            MockScript::one(MockTurn::gated_text(
                "mock backend response to: hello",
                &gate,
            )),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "queued A".to_owned())
        .await
        .expect("send_message A failed");

    let snapshot1 = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(snapshot1.messages.len(), 1);
    assert_eq!(snapshot1.messages[0].message, "queued A");

    fixture
        .client
        .send_message(&agent.stream, "queued B".to_owned())
        .await
        .expect("send_message B failed");

    let snapshot2 = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(snapshot2.messages.len(), 2);
    assert_eq!(snapshot2.messages[0].message, "queued A");
    assert_eq!(snapshot2.messages[1].message, "queued B");
}

#[tokio::test(start_paused = true)]
async fn fifo_drain_on_typing_status_false() {
    let mut fixture = Fixture::new().await;

    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-drain",
            MockScript::one(MockTurn::gated_text(
                "mock backend response to: drain-test",
                &gate,
            ))
            .then(MockTurn::text("mock backend response to: drain A"))
            .then(MockTurn::text("mock backend response to: drain B")),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "drain A".to_owned())
        .await
        .expect("send drain A");
    fixture
        .client
        .send_message(&agent.stream, "drain B".to_owned())
        .await
        .expect("send drain B");

    let before = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(before.messages[0].message, "drain A");
    assert_eq!(before.messages[1].message, "drain B");

    gate.release_one();

    let after = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(
        after.messages.len(),
        1,
        "only B should remain after draining A"
    );
    assert_eq!(after.messages[0].message, "drain B");
}

#[tokio::test(start_paused = true)]
async fn duplicate_typing_false_drains_only_once() {
    let mut fixture = Fixture::new().await;

    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-duplicate-idle",
            MockScript::one(
                MockTurn::gated_text("duplicate-idle-test response", &gate).with_duplicate_idle(),
            )
            .then(MockTurn::text("duplicate A response"))
            .then(MockTurn::text("duplicate B response")),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;
    gate.wait_until_entered().await;

    fixture
        .client
        .send_message(&agent.stream, "duplicate A".to_owned())
        .await
        .expect("send duplicate A");
    fixture
        .client
        .send_message(&agent.stream, "duplicate B".to_owned())
        .await
        .expect("send duplicate B");

    let before = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(before.messages[0].message, "duplicate A");
    assert_eq!(before.messages[1].message, "duplicate B");
    gate.release_one();

    let after_first_idle = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(after_first_idle.messages[0].message, "duplicate B");

    assert_queue_not_emptied_before_next_typing_true(
        &mut fixture.client,
        &agent.stream,
        "next queued turn should become busy before the queue drains again",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn cancel_queued_message_removes_entry() {
    let mut fixture = Fixture::new().await;

    // Gated launch turn: the agent stays busy for the whole test, so the
    // queued entry can only disappear through the cancel under test.
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-cancel",
            MockScript::one(MockTurn::gated_text(
                "mock backend response to: cancel-test",
                &gate,
            )),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "cancel me".to_owned())
        .await
        .expect("send cancel me");

    let snapshot = fixture.expect_queued_messages(&agent, 1).await;
    let cancel_id: QueuedMessageId = snapshot.messages[0].id.clone();

    fixture
        .client
        .cancel_queued_message(&agent.stream, CancelQueuedMessagePayload { id: cancel_id })
        .await
        .expect("cancel_queued_message failed");

    let empty = fixture.expect_queued_messages(&agent, 0).await;
    assert!(
        empty.messages.is_empty(),
        "queue must be empty after cancel"
    );
}

#[tokio::test(start_paused = true)]
async fn edit_queued_message_preserves_identity_order_and_origin() {
    let mut fixture = Fixture::new().await;
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-edit",
            MockScript::one(MockTurn::gated_text("edit-test response", &gate)),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    let original_images = vec![ImageData {
        media_type: "image/png".to_owned(),
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned(),
    }];
    fixture
        .client
        .send_message_payload(
            &agent.stream,
            SendMessagePayload {
                message: "edit A".to_owned(),
                images: Some(original_images.clone()),
                origin: Some(MessageOrigin::User),
                tool_response: None,
            },
        )
        .await
        .expect("send editable message");
    fixture
        .client
        .send_message(&agent.stream, "order B".to_owned())
        .await
        .expect("send second queued message");

    let before = fixture.expect_queued_messages(&agent, 2).await;
    let edited_id = before.messages[0].id.clone();
    let second_id = before.messages[1].id.clone();
    fixture
        .client
        .edit_queued_message(
            &agent.stream,
            EditQueuedMessagePayload {
                request_id: None,
                id: edited_id.clone(),
                message: "edited A\nwith detail".to_owned(),
                images: original_images.clone(),
            },
        )
        .await
        .expect("edit queued message");

    let after = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(after.messages[0].id, edited_id);
    assert_eq!(after.messages[1].id, second_id);
    assert_eq!(after.messages[0].message, "edited A\nwith detail");
    assert_eq!(after.messages[0].images, original_images);
    assert_eq!(after.messages[0].origin, Some(MessageOrigin::User));
}

#[tokio::test(start_paused = true)]
async fn edit_queued_message_rejects_supervisor_origin_without_mutation() {
    let mut fixture = Fixture::new().await;
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-edit-supervisor",
            MockScript::one(MockTurn::gated_text("edit-test response", &gate)),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message_payload(
            &agent.stream,
            SendMessagePayload {
                message: "supervisor-owned".to_owned(),
                images: None,
                origin: Some(MessageOrigin::Supervisor),
                tool_response: None,
            },
        )
        .await
        .expect("queue supervisor message");
    fixture
        .client
        .send_message(&agent.stream, "user-owned".to_owned())
        .await
        .expect("queue user message");

    let before = fixture.expect_queued_messages(&agent, 2).await;
    let supervisor_id = before.messages[0].id.clone();
    let user_id = before.messages[1].id.clone();
    fixture
        .client
        .edit_queued_message(
            &agent.stream,
            EditQueuedMessagePayload {
                request_id: None,
                id: supervisor_id.clone(),
                message: "client tried to overwrite supervisor".to_owned(),
                images: Vec::new(),
            },
        )
        .await
        .expect("submit forbidden edit");

    let env = fixture
        .next_frame_matching("supervisor edit rejection", |env| {
            env.kind == FrameKind::AgentError && env.stream == agent.stream
        })
        .await;
    let error: AgentErrorPayload = env.parse_payload().expect("parse AgentErrorPayload");
    assert!(!error.fatal);
    assert!(error.message.contains("supervisor-origin"));

    fixture
        .client
        .send_message(&agent.stream, "snapshot trigger".to_owned())
        .await
        .expect("queue snapshot trigger");
    let after = fixture.expect_queued_messages(&agent, 3).await;
    assert_eq!(after.messages[0].id, supervisor_id);
    assert_eq!(after.messages[0].message, "supervisor-owned");
    assert_eq!(after.messages[0].origin, Some(MessageOrigin::Supervisor));
    assert_eq!(after.messages[1].id, user_id);
    assert_eq!(after.messages[1].message, "user-owned");
}

#[tokio::test(start_paused = true)]
async fn send_queued_message_now_reorders() {
    let mut fixture = Fixture::new().await;

    // Gated launch turn: the queue can only reorder, never drain, while the
    // turn is parked.
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-reorder",
            MockScript::one(MockTurn::gated_text(
                "mock backend response to: reorder-test",
                &gate,
            )),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "order A".to_owned())
        .await
        .expect("send order A");
    fixture
        .client
        .send_message(&agent.stream, "order B".to_owned())
        .await
        .expect("send order B");

    let snapshot_ab = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(snapshot_ab.messages[0].message, "order A");
    assert_eq!(snapshot_ab.messages[1].message, "order B");

    let b_id: QueuedMessageId = snapshot_ab.messages[1].id.clone();

    fixture
        .client
        .send_queued_message_now(
            &agent.stream,
            SendQueuedMessageNowPayload { id: b_id.clone() },
        )
        .await
        .expect("send_queued_message_now failed");

    let snapshot_ba = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(
        snapshot_ba.messages[0].id, b_id,
        "B must be first after SendQueuedMessageNow"
    );
    assert_eq!(snapshot_ba.messages[0].message, "order B");
    assert_eq!(snapshot_ba.messages[1].message, "order A");
}

fn steer_payload(message: &str) -> SendMessagePayload {
    SendMessagePayload {
        message: message.to_owned(),
        images: None,
        origin: None,
        tool_response: None,
    }
}

fn is_user_message(event: &ChatEvent, content: &str) -> bool {
    matches!(
        event,
        ChatEvent::MessageAdded(message)
            if matches!(message.sender, protocol::MessageSender::User) && message.content == content
    )
}

/// Explicit steering joins the running turn, but sending a queued message
/// now cancels it and starts a new turn, even when steering is supported.
/// Once idle, a steer remains an ordinary send.
#[tokio::test(start_paused = true)]
async fn steer_and_send_now_use_distinct_delivery_modes() {
    let mut fixture = Fixture::new().await;
    let agent = fixture
        .spawn_scripted(
            "queue-steer",
            MockScript::one(MockTurn::held_text("launch reply"))
                .then(MockTurn::text("send-now reply"))
                .then(MockTurn::text("idle steer reply"))
                .with_user_bubbles()
                .with_mid_turn_steering(),
        )
        .await;
    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "queued behind the turn".to_owned())
        .await
        .expect("send queued message");
    let queued = fixture.expect_queued_messages(&agent, 1).await;

    fixture
        .client
        .steer_message_payload(&agent.stream, steer_payload("steer into the turn"))
        .await
        .expect("steer_message failed");
    fixture
        .next_chat_event_matching(&agent, "steered user message", |event| {
            is_user_message(event, "steer into the turn")
        })
        .await;

    fixture
        .client
        .send_queued_message_now(
            &agent.stream,
            SendQueuedMessageNowPayload {
                id: queued.messages[0].id.clone(),
            },
        )
        .await
        .expect("send_queued_message_now failed");
    fixture.expect_queued_messages(&agent, 0).await;
    fixture
        .next_chat_event_matching(&agent, "send-now user message", |event| {
            is_user_message(event, "queued behind the turn")
        })
        .await;

    let mock = fixture.mock(&agent).await;
    let requests = mock.requests().await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                MockRequest::Launch { .. },
                MockRequest::Steer(first),
                MockRequest::Interrupt,
                MockRequest::Input(second),
            ] if first.message == "steer into the turn" && second.message == "queued behind the turn"
        ),
        "send-now must interrupt and send, while explicit steering must not interrupt"
    );

    fixture
        .next_chat_event_matching(&agent, "send-now turn idle", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;

    fixture
        .client
        .steer_message_payload(&agent.stream, steer_payload("steer while idle"))
        .await
        .expect("idle steer_message failed");
    fixture
        .next_chat_event_matching(&agent, "idle steer turn idle", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;
    let requests = mock.requests().await;
    assert!(
        matches!(
            requests.last(),
            Some(MockRequest::Input(payload)) if payload.message == "steer while idle"
        ),
        "an idle steer must be delivered as an ordinary send"
    );
    mock.assert_clean().await;
}

/// A backend that replaces a running turn in one operation answers the new
/// message before any work it had waiting, for every way a user can ask for it.
#[tokio::test]
async fn atomic_replacement_answers_before_waiting_provider_work() {
    let mut fixture = Fixture::new().await;
    let agent = fixture
        .spawn_scripted(
            "atomic-replacement",
            MockScript::one(MockTurn::held_text("launch reply"))
                .with_busy_self_turn_once()
                .then(MockTurn::text("replacement reply"))
                .then(MockTurn::text("provider wake"))
                .then(MockTurn::held_text("queued A reply"))
                .then(MockTurn::held_text("send-now reply"))
                .then(MockTurn::text("steer reply"))
                .then(MockTurn::text("queued B reply"))
                .with_user_bubbles()
                .with_atomic_replacement(),
        )
        .await;
    fixture
        .next_chat_event_matching(&agent, "launch turn running", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;
    fixture
        .client
        .send_message(&agent.stream, "queued A".to_owned())
        .await
        .unwrap();
    fixture.expect_queued_messages(&agent, 1).await;

    let replacement = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("atomic-replacement".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: steer_payload("replace the turn"),
    };
    fixture
        .client
        .human_input(&agent.stream, replacement.clone())
        .await
        .unwrap();
    let mut accepted = false;
    let mut timeline = Vec::new();
    fixture
        .next_frame_matching("replacement, provider work, then the queue", |env| {
            if env.kind == FrameKind::HumanInputStatus {
                let status: protocol::HumanInputStatusPayload = env.parse_payload().unwrap();
                assert!(status.id == replacement.id);
                assert!(matches!(
                    status.status,
                    protocol::HumanInputStatus::Accepted { warning: None }
                ));
                accepted = true;
            }
            if env.stream == agent.stream && env.kind == FrameKind::ChatEvent {
                match env.parse_payload::<ChatEvent>().unwrap() {
                    ChatEvent::OperationCancelled(_) => timeline.push("cancelled".to_owned()),
                    ChatEvent::MessageAdded(message)
                        if matches!(message.sender, protocol::MessageSender::User) =>
                    {
                        timeline.push(message.content);
                    }
                    ChatEvent::StreamEnd(end) => timeline.push(end.message.content),
                    _ => {}
                }
            }
            accepted && timeline.last().is_some_and(|entry| entry == "queued A")
        })
        .await;
    assert_eq!(
        timeline,
        [
            "cancelled",
            "replace the turn",
            "replacement reply",
            "provider wake",
            "queued A"
        ]
    );
    fixture
        .next_chat_event_matching(&agent, "queued A running", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    // The replacement settled, so its resend neither cancels nor repeats it.
    fixture
        .client
        .human_input(&agent.stream, replacement.clone())
        .await
        .unwrap();
    for message in ["queued B", "queued C"] {
        fixture
            .client
            .send_message(&agent.stream, message.to_owned())
            .await
            .unwrap();
    }
    let queued = fixture.expect_queued_messages(&agent, 2).await;
    fixture
        .client
        .send_queued_message_now(
            &agent.stream,
            SendQueuedMessageNowPayload {
                id: queued.messages[1].id.clone(),
            },
        )
        .await
        .unwrap();
    let remaining = fixture.expect_queued_messages(&agent, 1).await;
    assert_eq!(remaining.messages[0].message, "queued B");
    fixture
        .next_chat_event_matching(&agent, "send-now replaces the turn", |event| {
            assert!(!is_user_message(event, "replace the turn"));
            assert!(!is_user_message(event, "queued B"));
            is_user_message(event, "queued C")
        })
        .await;
    fixture
        .next_chat_event_matching(
            &agent,
            "send-now turn held",
            |event| matches!(event, ChatEvent::StreamEnd(end) if end.message.content == "send-now reply"),
        )
        .await;

    fixture
        .client
        .steer_message_payload(&agent.stream, steer_payload("steer by replacing"))
        .await
        .unwrap();
    let mut timeline = Vec::new();
    fixture
        .next_chat_event_matching(&agent, "steer, then the rest of the queue", |event| {
            match event {
                ChatEvent::OperationCancelled(_) => timeline.push("cancelled".to_owned()),
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, protocol::MessageSender::User) =>
                {
                    timeline.push(message.content.clone());
                }
                ChatEvent::StreamEnd(end) => timeline.push(end.message.content.clone()),
                _ => {}
            }
            timeline
                .last()
                .is_some_and(|entry| entry == "queued B reply")
        })
        .await;
    assert_eq!(
        timeline,
        [
            "cancelled",
            "steer by replacing",
            "steer reply",
            "queued B",
            "queued B reply"
        ]
    );
    fixture.mock(&agent).await.assert_clean().await;
}

#[tokio::test]
async fn pending_stop_does_not_block_the_connection() {
    let mut fixture = Fixture::new().await;
    let stop = MockGateHandle::new();
    let stopped = fixture
        .spawn_scripted(
            "held-stop",
            MockScript::one(MockTurn::held_text("to be interrupted"))
                .then(MockTurn::text("after stop"))
                .with_user_bubbles()
                .with_interrupt_gate(&stop),
        )
        .await;
    let other = fixture.spawn("other-agent", "finish this").await;

    fixture.client.interrupt(&stopped.stream).await.unwrap();
    stop.wait_until_entered().await;
    fixture
        .client
        .send_message(&stopped.stream, "follow-up".to_owned())
        .await
        .unwrap();
    fixture.client.close_agent(&other.stream).await.unwrap();
    let heartbeat = protocol::HeartbeatPayload {
        client_sent_at_ms: 42,
    };
    fixture.client.heartbeat(heartbeat).await.unwrap();

    let (mut closed, mut alive) = (false, false);
    fixture
        .next_frame_matching(
            "other agent closed and heartbeat answered while Stop is pending",
            |env| {
                match env.kind {
                    FrameKind::AgentClosed => {
                        let payload: protocol::AgentClosedPayload = env.parse_payload().unwrap();
                        closed |= payload.agent_id == other.new_agent.agent_id;
                    }
                    FrameKind::HeartbeatAck => {
                        alive |=
                            env.parse_payload::<protocol::HeartbeatPayload>().unwrap() == heartbeat;
                    }
                    FrameKind::ChatEvent if env.stream == stopped.stream => {
                        let event: ChatEvent = env.parse_payload().unwrap();
                        assert!(
                            !is_user_message(&event, "follow-up")
                                && !matches!(event, ChatEvent::OperationCancelled(_)),
                            "the stopped agent must still be waiting for its interrupt"
                        );
                    }
                    _ => {}
                }
                closed && alive
            },
        )
        .await;

    stop.release_one();
    let mut cancelled = false;
    fixture
        .next_chat_event_matching(&stopped, "follow-up after cancellation", |event| {
            cancelled |= matches!(event, ChatEvent::OperationCancelled(_));
            if is_user_message(event, "follow-up") {
                assert!(cancelled, "follow-up overtook Stop");
                return true;
            }
            false
        })
        .await;
}

#[tokio::test]
async fn busy_replacement_write_failure_allows_same_input_retry() {
    let mut fixture = Fixture::new().await;
    let agent = fixture
        .spawn_scripted(
            "busy-replacement-write",
            MockScript::one(MockTurn::held_text("initial"))
                .with_busy_self_turn_once()
                .then(MockTurn::held_text("wake"))
                .then(MockTurn::text("retried")),
        )
        .await;
    fixture
        .next_chat_event_matching(
            &agent,
            "initial held turn",
            |event| matches!(event, ChatEvent::StreamEnd(end) if end.message.content == "initial"),
        )
        .await;
    rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &fixture.session_store_path(),
    ))
    .unwrap()
    .execute_batch(
        "CREATE TRIGGER reject_rehold BEFORE UPDATE OF record ON sessions
         WHEN json_type(OLD.record, '$.replacement_inputs.retry.Dispatching') IS NOT NULL
          AND json_type(NEW.record, '$.replacement_inputs.retry.Held') IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'rehold refused'); END;",
    )
    .unwrap();
    let input = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("retry".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: steer_payload("replace"),
    };
    for (reply, retry) in [("wake", false), ("retried", true)] {
        fixture
            .client
            .human_input(&agent.stream, input.clone())
            .await
            .unwrap();
        let mut settled = false;
        let mut responded = false;
        fixture
            .next_frame_matching("replacement verdict and visible turn", |env| {
                if env.kind == FrameKind::HumanInputStatus {
                    let status: protocol::HumanInputStatusPayload = env.parse_payload().unwrap();
                    assert_eq!(status.id, input.id);
                    if retry {
                        assert!(matches!(
                            status.status,
                            protocol::HumanInputStatus::Accepted { warning: None }
                        ));
                    } else {
                        assert!(matches!(status.status,
                            protocol::HumanInputStatus::Refused { reason }
                                if reason.contains("rehold refused")));
                    }
                    settled = true;
                }
                if env.stream == agent.stream && env.kind == FrameKind::ChatEvent {
                    let event: ChatEvent = env.parse_payload().unwrap();
                    responded |=
                        matches!(event, ChatEvent::StreamEnd(end) if end.message.content == reply);
                }
                settled && responded
            })
            .await;
    }
}

#[tokio::test]
async fn human_interrupt_and_send_preserves_queue_and_stop_boundaries() {
    const REJECT_QUEUE_GROWTH: &str = "CREATE TRIGGER reject_mobile_queue_growth BEFORE UPDATE OF record ON sessions
         WHEN json_array_length(NEW.record, '$.queued_messages') > json_array_length(OLD.record, '$.queued_messages')
         BEGIN SELECT RAISE(ABORT, 'injected queued-message persistence failure'); END;";
    async fn admitted_queue(
        fixture: &mut Fixture,
        agent: &TestAgent,
        id: &protocol::HumanInputId,
        count: usize,
    ) -> QueuedMessagesPayload {
        let mut queued = None;
        let mut admitted = false;
        // Queue snapshots and custody statuses use different output lanes.
        fixture
            .next_frame_matching("human admission and queue snapshot", |env| {
                if env.kind == FrameKind::HumanInputStatus {
                    let status: protocol::HumanInputStatusPayload = env.parse_payload().unwrap();
                    if status.id == *id {
                        assert!(status.agent_id == agent.new_agent.agent_id);
                        assert!(matches!(
                            status.status,
                            protocol::HumanInputStatus::Accepted { warning: None }
                        ));
                        admitted = true;
                    }
                } else if env.kind == FrameKind::QueuedMessages && env.stream == agent.stream {
                    let snapshot: QueuedMessagesPayload = env.parse_payload().unwrap();
                    if snapshot.messages.len() == count {
                        queued = Some(snapshot);
                    }
                }
                admitted && queued.is_some()
            })
            .await;
        queued.expect("both typed admission and queue snapshot observed")
    }
    let mut fixture = Fixture::new().await;
    let stop = MockGateHandle::new();
    let startup = fixture
        .host_for_test()
        .install_agent_startup_completion_test_gate("mobile-default-send");
    let reservation = fixture
        .reserve_next_mock_launch(
            "mobile-default-send",
            MockScript::one(MockTurn::held_text("initial reply"))
                .with_busy_self_turn_once()
                .then(MockTurn::text("provider wake"))
                .then(MockTurn::held_text("replacement reply"))
                .then(MockTurn::text("after Stop reply"))
                .then(MockTurn::text("starting reply"))
                .then(MockTurn::text("queued A reply"))
                .then(MockTurn::text("queued B reply"))
                .then(MockTurn::text("idle reply"))
                .with_user_bubbles()
                .with_mid_turn_steering()
                .with_native_child_idle_gate(&stop),
        )
        .await;
    fixture
        .client
        .spawn_agent(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some("mobile-default-send".to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/test".to_owned()],
                prompt: "scripted launch".to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .unwrap();
    startup.wait_until_entered().await;
    let new_agent: protocol::NewAgentPayload = fixture
        .next_frame_matching("advertised starting agent", |env| {
            env.kind == FrameKind::NewAgent
        })
        .await
        .parse_payload()
        .unwrap();
    let agent = TestAgent {
        stream: new_agent.instance_stream.clone(),
        new_agent,
    };
    let startup_input = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("mobile-starting".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: SendMessagePayload {
            images: Some(vec![ImageData {
                media_type: "image/png".to_owned(),
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned(),
            }]),
            ..steer_payload("send while starting")
        },
    };
    // A starting agent has no turn to interrupt: Send is held for dispatch,
    // and a resend of the held identity settles without a second copy.
    for attempt in ["starting send held", "starting resend settles once"] {
        fixture
            .client
            .human_input(&agent.stream, startup_input.clone())
            .await
            .unwrap();
        let held = fixture
            .next_frame_matching(attempt, |env| {
                matches!(
                    env.kind,
                    FrameKind::HumanInputStatus | FrameKind::AgentError
                )
            })
            .await;
        assert_eq!(
            held.kind,
            FrameKind::HumanInputStatus,
            "actor custody must settle by typed operation identity, not an uncorrelated error"
        );
        let held: protocol::HumanInputStatusPayload = held.parse_payload().unwrap();
        assert_eq!(held.id, startup_input.id);
        assert_eq!(held.agent_id, agent.new_agent.agent_id);
        assert!(
            matches!(
                held.status,
                protocol::HumanInputStatus::Accepted { warning: None }
            ),
            "{attempt}: {:?}",
            held.status
        );
    }
    startup.release_one();
    let started: protocol::AgentStartPayload = fixture::next_logical_frame_matching_on(
        &mut fixture.client,
        "started mobile composer agent",
        |env| env.stream == agent.stream && env.kind == FrameKind::AgentStart,
    )
    .await
    .parse_payload()
    .unwrap();
    let session_id = started
        .session_id
        .expect("started agent has a durable session");
    fixture.next_chat_event_matching(&agent, "initial held turn", |event| {
        matches!(event, ChatEvent::StreamEnd(end) if end.message.content == "initial reply")
    }).await;
    drop(reservation);
    let mock = fixture.mock(&agent).await;
    fixture
        .client
        .send_message(&agent.stream, "queued A".to_owned())
        .await
        .unwrap();
    let original = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(original.messages[0].message, startup_input.input.message);
    assert_eq!(
        Some(&original.messages[0].images),
        startup_input.input.images.as_ref(),
        "the held starting Send keeps its image"
    );
    assert_eq!(original.messages[1].message, "queued A");
    let replacement = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("mobile-replacement".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: SendMessagePayload {
            images: startup_input.input.images.clone(),
            ..steer_payload("replace the current turn")
        },
    };
    fixture
        .client
        .human_input(&agent.stream, replacement.clone())
        .await
        .unwrap();
    stop.wait_until_entered().await;
    let competing = protocol::HumanInputPayload {
        id: protocol::HumanInputId("competing-replacement".to_owned()),
        input: steer_payload("do not overwrite the held replacement"),
        ..replacement.clone()
    };
    fixture
        .client
        .human_input(&agent.stream, competing.clone())
        .await
        .unwrap();
    let refused = fixture
        .next_frame_matching(
            "replacement cannot enter the tray or be overwritten",
            |env| {
                if env.stream == agent.stream && env.kind == FrameKind::QueuedMessages {
                    let snapshot: QueuedMessagesPayload = env.parse_payload().unwrap();
                    assert_eq!(snapshot.messages, original.messages);
                }
                if env.kind != FrameKind::HumanInputStatus {
                    return false;
                }
                let status: protocol::HumanInputStatusPayload = env.parse_payload().unwrap();
                assert_ne!(
                    status.id, replacement.id,
                    "a saved replacement has not been sent yet"
                );
                status.id == competing.id
            },
        )
        .await
        .parse_payload::<protocol::HumanInputStatusPayload>()
        .unwrap();
    assert!(matches!(
        refused.status,
        protocol::HumanInputStatus::Refused { .. }
    ));
    stop.release_one();
    let mut cancelled = false;
    let mut cancelled_idle = false;
    let mut woke = false;
    let mut wake_idle = false;
    let mut accepted = false;
    let mut visible = false;
    let mut responded = false;
    fixture
        .next_frame_matching("replacement admitted after provider wake", |env| {
            if env.kind == FrameKind::HumanInputStatus {
                let status: protocol::HumanInputStatusPayload = env.parse_payload().unwrap();
                if status.id == replacement.id {
                    assert!(matches!(
                        status.status,
                        protocol::HumanInputStatus::Accepted { warning: None }
                    ));
                    accepted = true;
                }
            }
            if env.stream == agent.stream && env.kind == FrameKind::ChatEvent {
                let event: ChatEvent = env.parse_payload().unwrap();
                match &event {
                    ChatEvent::OperationCancelled(_) => cancelled = true,
                    ChatEvent::TypingStatusChanged(false) if woke => wake_idle = true,
                    ChatEvent::TypingStatusChanged(false) if cancelled => cancelled_idle = true,
                    ChatEvent::StreamEnd(end) if end.message.content == "provider wake" => {
                        assert!(cancelled_idle);
                        woke = true;
                    }
                    ChatEvent::MessageAdded(message)
                        if matches!(message.sender, protocol::MessageSender::User) =>
                    {
                        assert!(wake_idle && !visible);
                        assert!(is_user_message(&event, &replacement.input.message));
                        visible = true;
                    }
                    ChatEvent::StreamEnd(end) if end.message.content == "replacement reply" => {
                        assert!(visible);
                        responded = true;
                    }
                    _ => {}
                }
            }
            accepted && responded
        })
        .await;
    assert!(
        mock.requests().await.iter().any(|request| matches!(
            request,
            server::backend::mock::MockRequest::Input(input)
                if input.message == replacement.input.message && input.images == replacement.input.images
        )),
        "the replacement reached the backend with its attached image"
    );
    // Replaying an already accepted human operation must not cancel its successor.
    fixture
        .client
        .human_input(&agent.stream, replacement)
        .await
        .unwrap();
    fixture
        .client
        .send_message(&agent.stream, "queued B".to_owned())
        .await
        .unwrap();
    let queued = fixture
        .next_frame_matching("duplicate input preserves the replacement turn", |env| {
            if env.stream != agent.stream {
                return false;
            }
            if env.kind == FrameKind::ChatEvent {
                let event = env.parse_payload::<ChatEvent>().unwrap();
                assert!(
                    !matches!(event, ChatEvent::OperationCancelled(_)),
                    "duplicate input must not cancel the replacement"
                );
                assert!(
                    !is_user_message(&event, "replace the current turn"),
                    "duplicate input must not be redelivered"
                );
            }
            env.kind == FrameKind::QueuedMessages
                && env
                    .parse_payload::<QueuedMessagesPayload>()
                    .is_ok_and(|queue| {
                        queue.messages.len() == 3 && queue.messages[2].message == "queued B"
                    })
        })
        .await
        .parse_payload::<QueuedMessagesPayload>()
        .unwrap();
    assert_eq!(queued.messages[..2], original.messages[..]);
    assert_eq!(queued.messages[2].message, "queued B");

    // A failed replacement write leaves the original turn alone.
    let database = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &fixture.session_store_path(),
    ))
    .unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER reject_replacement BEFORE UPDATE OF record ON sessions
        WHEN json_type(NEW.record, '$.replacement_inputs.mobile-turn-write-refusal') IS NOT NULL
        BEGIN SELECT RAISE(ABORT, 'injected replacement persistence failure'); END;",
        )
        .unwrap();
    let interrupts_before = mock.unawaited_interrupt_requests();
    let turn_write_refusal = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("mobile-turn-write-refusal".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: steer_payload("refused without cancelling the turn"),
    };
    fixture
        .client
        .human_input(&agent.stream, turn_write_refusal.clone())
        .await
        .unwrap();
    let refused: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching("mid-turn replacement persistence verdict", |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|status| status.id == turn_write_refusal.id)
        })
        .await
        .parse_payload()
        .unwrap();
    assert!(
        matches!(&refused.status, protocol::HumanInputStatus::Refused { reason }
            if reason.contains("left alone") && reason.contains("injected replacement persistence failure")),
        "{:?}",
        refused.status
    );
    assert_eq!(
        mock.unawaited_interrupt_requests(),
        interrupts_before,
        "a refused InterruptAndSend must not cancel the running turn"
    );
    database
        .execute_batch("DROP TRIGGER reject_replacement;")
        .unwrap();
    drop(database);

    let abandoned = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("replacement-abandoned-by-stop".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: steer_payload("must not send this replacement"),
    };
    fixture
        .client
        .human_input(&agent.stream, abandoned.clone())
        .await
        .unwrap();
    stop.wait_until_entered().await;
    fixture.client.interrupt(&agent.stream).await.unwrap();
    let stop_refusal: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching("Stop refuses the held replacement", |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|status| status.id == abandoned.id)
        })
        .await
        .parse_payload()
        .unwrap();
    assert!(
        matches!(stop_refusal.status, protocol::HumanInputStatus::Refused { reason } if reason.contains("pressed Stop"))
    );
    // With idle still held, another replacement must take custody before the
    // gate opens, or the ordinary queue could start legitimately.
    let after_stop = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("mobile-after-stop".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: steer_payload("new prompt after Stop"),
    };
    fixture
        .client
        .human_input(&agent.stream, after_stop.clone())
        .await
        .unwrap();
    fixture
        .client
        .human_input(&agent.stream, after_stop.clone())
        .await
        .unwrap();
    let held_again: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching(
            "same-id retry observes the in-progress replacement",
            |env| {
                env.kind == FrameKind::HumanInputStatus
                    && env
                        .parse_payload::<protocol::HumanInputStatusPayload>()
                        .is_ok_and(|status| status.id == after_stop.id)
            },
        )
        .await
        .parse_payload()
        .unwrap();
    assert!(matches!(
        held_again.status,
        protocol::HumanInputStatus::Unconfirmed { .. }
    ));
    assert_eq!(
        mock.unawaited_interrupt_requests(),
        interrupts_before + 3,
        "both replacements and the ordinary Stop reached the backend"
    );
    stop.release_one();
    let mut delivered = Vec::new();
    fixture
        .next_chat_event_matching(&agent, "queued work drains after replacement", |event| {
            match event {
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, protocol::MessageSender::User) =>
                {
                    delivered.push(message.content.clone());
                }
                ChatEvent::StreamEnd(end) if end.message.content == "queued B reply" => {
                    return true;
                }
                _ => {}
            }
            false
        })
        .await;
    assert_eq!(
        delivered,
        [
            "new prompt after Stop",
            "send while starting",
            "queued A",
            "queued B"
        ],
        "the held starting Send runs exactly once"
    );
    fixture
        .next_chat_event_matching(&agent, "queued work idle", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;
    fixture
        .client
        .human_input(
            &agent.stream,
            protocol::HumanInputPayload {
                request_status: false,
                id: protocol::HumanInputId("mobile-idle".to_owned()),
                action: protocol::HumanInputAction::InterruptAndSend,
                input: steer_payload("send while idle"),
            },
        )
        .await
        .unwrap();
    fixture
        .next_chat_event_matching(&agent, "idle send response", |event| {
            assert!(
                !matches!(event, ChatEvent::OperationCancelled(_)),
                "idle send must not cancel"
            );
            matches!(event, ChatEvent::StreamEnd(end) if end.message.content == "idle reply")
        })
        .await;
    fixture
        .next_chat_event_matching(&agent, "idle send settled", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;
    let setting = fixture
        .client
        .replace_setting("/usage_limits/enabled", true, false)
        .await
        .unwrap();
    fixture::expect_settings_write_applied(
        &mut fixture.client,
        &setting,
        "enable usage admission hold",
    )
    .await;
    fixture::record_claude_quota(&fixture, 95).await;
    fixture
        .next_frame_matching("authoritative usage pause", |env| {
            env.stream == agent.stream
                && env.kind == FrameKind::AgentActivityStats
                && env
                    .parse_payload::<protocol::AgentActivityStatsPayload>()
                    .is_ok_and(|stats| stats.stats.usage_limit_pause.is_some())
        })
        .await;
    fixture
        .client
        .send_message(&agent.stream, "keep the existing paused queue".to_owned())
        .await
        .unwrap();
    // Match by content: the held starting Send left an earlier one-entry
    // snapshot in the logical frame buffer.
    let paused_queue: QueuedMessagesPayload = fixture::next_logical_frame_matching_on(
        &mut fixture.client,
        "paused queue snapshot",
        |env| {
            env.stream == agent.stream
                && env.kind == FrameKind::QueuedMessages
                && env
                    .parse_payload::<QueuedMessagesPayload>()
                    .is_ok_and(|queue| {
                        queue.messages.len() == 1
                            && queue.messages[0].message == "keep the existing paused queue"
                    })
        },
    )
    .await
    .parse_payload()
    .unwrap();
    let database = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &fixture.session_store_path(),
    ))
    .unwrap();
    database.execute_batch(REJECT_QUEUE_GROWTH).unwrap();
    let paused_input = protocol::HumanInputPayload {
        request_status: false,
        id: protocol::HumanInputId("mobile-queue-write-refusal".to_owned()),
        action: protocol::HumanInputAction::InterruptAndSend,
        input: SendMessagePayload {
            images: startup_input.input.images.clone(),
            ..steer_payload("retain this text and image after persistence failure")
        },
    };
    let ordinary = protocol::HumanInputPayload {
        request_status: true,
        id: protocol::HumanInputId("ordinary-queue-write-refusal".to_owned()),
        action: protocol::HumanInputAction::Send,
        input: steer_payload("retain ordinary send after persistence failure"),
    };
    for input in [&paused_input, &ordinary] {
        fixture
            .client
            .human_input(&agent.stream, input.clone())
            .await
            .unwrap();
        let refused: protocol::HumanInputStatusPayload = fixture
            .next_frame_matching(
                "correlated queue persistence verdict after successful transport",
                |env| {
                    if env.stream == agent.stream && env.kind == FrameKind::QueuedMessages {
                        let snapshot: QueuedMessagesPayload = env.parse_payload().unwrap();
                        assert!(
                            snapshot.messages == paused_queue.messages,
                            "published a refused input"
                        );
                    }
                    env.kind == FrameKind::HumanInputStatus
                        && env
                            .parse_payload::<protocol::HumanInputStatusPayload>()
                            .is_ok_and(|status| status.id == input.id)
                },
            )
            .await
            .parse_payload()
            .unwrap();
        assert_eq!(refused.agent_id, agent.new_agent.agent_id);
        assert!(
            matches!(refused.status, protocol::HumanInputStatus::Refused { reason }
            if reason.contains("not queued") && reason.contains("injected queued-message persistence failure")),
            "a failed queue write must refuse custody, never emit Accepted"
        );
    }
    let (mut observer, bootstrap) = fixture.connect_with_bootstrap().await;
    let recipient = bootstrap
        .agents
        .iter()
        .find(|a| a.session_id.as_ref() == Some(&session_id))
        .expect("paused recipient");
    let recovered: protocol::AgentBootstrapPayload = fixture::next_frame_matching_on(
        &mut observer,
        "reconnect before retrying a refused queue admission",
        |env| env.stream == recipient.instance_stream && env.kind == FrameKind::AgentBootstrap,
    )
    .await
    .parse_payload()
    .unwrap();
    assert!(
        recovered.events.iter().any(|event| matches!(event,
            protocol::AgentBootstrapEvent::QueuedMessages(snapshot)
                if snapshot.messages == paused_queue.messages
        )),
        "refusal must leave the original queue visible"
    );
    drop(observer);
    database
        .execute_batch("DROP TRIGGER reject_mobile_queue_growth;")
        .unwrap();
    drop(database);
    mock.assert_clean().await;
    // A live observer sees the actor's copy. Kill the host before a retry
    // can rewrite the store, and verify the saved queue independently.
    // Gate restoration, not the mock event channel: the latter must
    // actually close when the provider stops at the end of this flow.
    let restoration = server::new_spawn_operation_test_gate();
    fixture
        .relaunch_host_after_kill_with_runtime_config(|config| {
            config.restoration_snapshot_test_gate = Some(restoration.shared());
        })
        .await;
    restoration.wait_until_entered().await;
    fixture::record_claude_quota(&fixture, 95).await;
    restoration.release_one();
    let new_agent: protocol::NewAgentPayload = fixture
        .next_frame_matching("restored paused agent", |env| {
            env.kind == FrameKind::NewAgent
                && env
                    .parse_payload::<protocol::NewAgentPayload>()
                    .is_ok_and(|agent| agent.session_id.as_ref() == Some(&session_id))
        })
        .await
        .parse_payload()
        .unwrap();
    let agent = TestAgent {
        stream: new_agent.instance_stream.clone(),
        new_agent,
    };
    let resumed: protocol::AgentBootstrapPayload = fixture
        .next_frame_matching("durable queue before retry", |env| {
            env.stream == agent.stream && env.kind == FrameKind::AgentBootstrap
        })
        .await
        .parse_payload()
        .unwrap();
    assert!(
        resumed.events.iter().any(|event| matches!(event,
            protocol::AgentBootstrapEvent::QueuedMessages(snapshot)
                if snapshot.messages == paused_queue.messages
        )),
        "the original queue must survive a refused write and host loss"
    );
    fixture
        .client
        .human_input(&agent.stream, paused_input.clone())
        .await
        .unwrap();
    let retried = admitted_queue(&mut fixture, &agent, &paused_input.id, 2).await;
    assert_eq!(retried.messages[0], paused_queue.messages[0]);
    assert_eq!(retried.messages[1].message, paused_input.input.message);
    assert_eq!(
        retried.messages[1].images,
        paused_input.input.images.clone().unwrap()
    );
    fixture
        .client
        .human_input(&agent.stream, ordinary.clone())
        .await
        .unwrap();
    let queued = admitted_queue(&mut fixture, &agent, &ordinary.id, 3).await;
    assert!(queued.messages[..2] == retried.messages);
    assert!(queued.messages[2].message == ordinary.input.message);
    let mock = fixture.mock(&agent).await;
    for reply in [
        "paused queue reply",
        "persisted retry reply",
        "ordinary retry reply",
    ] {
        mock.enqueue(MockTurn::text(reply)).await;
    }
    fixture::record_claude_quota(&fixture, 1).await;
    let mut resumed_messages = Vec::new();
    let mut saw_replacement = false;
    fixture
        .next_chat_event_matching(&agent, "persisted paused work drains in order", |event| {
            match event {
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, protocol::MessageSender::User) =>
                {
                    resumed_messages.push(message.content.clone());
                }
                ChatEvent::StreamEnd(end) if end.message.content == "persisted retry reply" => {
                    saw_replacement = true;
                }
                ChatEvent::StreamEnd(end) if end.message.content == "ordinary retry reply" => {
                    assert!(saw_replacement, "the retried replacement must answer first");
                    return true;
                }
                _ => {}
            }
            false
        })
        .await;
    assert_eq!(
        resumed_messages,
        [
            "keep the existing paused queue",
            &paused_input.input.message,
            &ordinary.input.message
        ]
    );
    fixture
        .next_chat_event_matching(&agent, "persisted retry settled", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;
    mock.assert_clean().await;
    mock.close_stream().await;
    fixture
        .next_frame_matching("backend termination", |env| {
            env.stream == agent.stream
                && env.kind == FrameKind::AgentError
                && env
                    .parse_payload::<AgentErrorPayload>()
                    .is_ok_and(|error| error.fatal)
        })
        .await;
    fixture
        .client
        .human_input(
            &agent.stream,
            protocol::HumanInputPayload {
                request_status: false,
                id: protocol::HumanInputId("mobile-terminal".to_owned()),
                action: protocol::HumanInputAction::InterruptAndSend,
                input: steer_payload("cannot deliver to a terminal actor"),
            },
        )
        .await
        .unwrap();
    let rejection: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching("terminal delivery refused with custody identity", |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|status| status.id.0 == "mobile-terminal")
        })
        .await
        .parse_payload()
        .unwrap();
    assert_eq!(rejection.agent_id, agent.new_agent.agent_id);
    assert!(
        matches!(rejection.status, protocol::HumanInputStatus::Refused { reason } if reason.contains("not running"))
    );
    // A reconnecting client resends an input the agent ran before it stopped.
    fixture
        .client
        .human_input(&agent.stream, paused_input.clone())
        .await
        .unwrap();
    let resent: protocol::HumanInputStatusPayload = fixture
        .next_frame_matching("resent executed input settles", |env| {
            env.kind == FrameKind::HumanInputStatus
                && env
                    .parse_payload::<protocol::HumanInputStatusPayload>()
                    .is_ok_and(|status| status.id == paused_input.id)
        })
        .await
        .parse_payload()
        .unwrap();
    assert!(
        matches!(
            resent.status,
            protocol::HumanInputStatus::Accepted { warning: None }
        ),
        "a stopped agent still owns the input it ran, not a refusal: {:?}",
        resent.status
    );
}

/// A backend that cannot take input mid-turn still honours a steer: the server
/// queues the message first, interrupts the turn, and sends it once idle.
#[tokio::test(start_paused = true)]
async fn steer_message_interrupts_when_backend_cannot_steer() {
    let mut fixture = Fixture::new().await;
    let agent = fixture
        .spawn_scripted(
            "queue-steer-fallback",
            MockScript::one(MockTurn::held_text("holding"))
                .then(MockTurn::text("redirected reply"))
                .then(MockTurn::text("queued reply"))
                .with_user_bubbles(),
        )
        .await;
    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "queued earlier".to_owned())
        .await
        .expect("send queued message");
    fixture.expect_queued_messages(&agent, 1).await;

    fixture
        .client
        .steer_message_payload(&agent.stream, steer_payload("redirect now"))
        .await
        .expect("steer_message failed");
    let snapshot = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(
        snapshot.messages[0].message, "redirect now",
        "a steer that falls back must jump the queue"
    );

    fixture
        .next_chat_event_matching(&agent, "OperationCancelled", |event| {
            matches!(event, ChatEvent::OperationCancelled(_))
        })
        .await;
    fixture
        .next_chat_event_matching(&agent, "redirected user message", |event| {
            is_user_message(event, "redirect now")
        })
        .await;

    let requests = fixture.mock(&agent).await.requests().await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                MockRequest::Launch { .. },
                MockRequest::Interrupt,
                MockRequest::Input(payload),
                ..
            ] if payload.message == "redirect now"
        ),
        "the fallback must interrupt, then send the steered message first: {requests:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn queue_replays_to_new_subscriber() {
    let mut fixture = Fixture::new().await;

    // Gated launch turn: both messages are still queued when the second
    // subscriber connects, deterministically.
    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-replay",
            MockScript::one(MockTurn::gated_text(
                "mock backend response to: replay-test",
                &gate,
            )),
        )
        .await;

    let agent_prefix = format!("/agent/{}/", agent.new_agent.agent_id.0);
    assert!(
        agent.stream.0.starts_with(&agent_prefix),
        "agent_id must be present in the instance stream path: {}",
        agent.stream.0
    );

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;

    fixture
        .client
        .send_message(&agent.stream, "replay A".to_owned())
        .await
        .expect("send replay A");
    fixture
        .client
        .send_message(&agent.stream, "replay B".to_owned())
        .await
        .expect("send replay B");

    let snapshot1 = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(snapshot1.messages.len(), 2);

    let mut client2 = fixture.connect().await;
    // The replay reaches a fresh subscriber on a NEW instance stream under the
    // same agent, so this must match by agent prefix, not client1's
    // `agent.stream`.
    let snapshot2 =
        fixture::expect_agent_queued_messages_on(&mut client2, &agent.new_agent.agent_id, 2).await;
    assert_eq!(
        snapshot2.messages.len(),
        2,
        "replayed queue must have 2 entries"
    );
    assert_eq!(
        snapshot2.messages[0].message, "replay A",
        "first replayed entry must be replay A"
    );
    assert_eq!(
        snapshot2.messages[1].message, "replay B",
        "second replayed entry must be replay B"
    );

    assert_eq!(snapshot2.messages[0].id, snapshot1.messages[0].id);
    assert_eq!(snapshot2.messages[1].id, snapshot1.messages[1].id);
}

#[tokio::test(start_paused = true)]
async fn queue_cleared_on_agent_termination() {
    let mut fixture = Fixture::new().await;

    let gate = MockGateHandle::new();
    let agent = fixture
        .spawn_scripted(
            "queue-terminate",
            MockScript::one(MockTurn::busy_then_close_stream(&gate)),
        )
        .await;

    fixture
        .next_chat_event_matching(&agent, "TypingStatusChanged(true)", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(true))
        })
        .await;
    gate.wait_until_entered().await;

    fixture
        .client
        .send_message(&agent.stream, "will be lost A".to_owned())
        .await
        .expect("send lost A");
    fixture
        .client
        .send_message(&agent.stream, "will be lost B".to_owned())
        .await
        .expect("send lost B");

    let populated = fixture.expect_queued_messages(&agent, 2).await;
    assert_eq!(populated.messages.len(), 2);
    gate.release_one();

    let cleared = fixture.expect_queued_messages(&agent, 0).await;
    assert!(
        cleared.messages.is_empty(),
        "queue must be empty after termination"
    );

    let env = fixture
        .next_frame_matching("fatal AgentError after termination", |env| {
            env.kind == FrameKind::AgentError && env.stream == agent.stream
        })
        .await;
    let err: AgentErrorPayload = env.parse_payload().expect("parse AgentErrorPayload");
    assert!(err.fatal, "termination must produce a fatal AgentError");
}

async fn spawn_restart_agent(
    fixture: &mut Fixture,
    name: &str,
    parent_agent_id: Option<protocol::AgentId>,
    script: Option<MockScript>,
) -> (fixture::TestAgent, protocol::SessionId) {
    let reservation = match script {
        Some(script) => Some(fixture.reserve_next_mock_launch(name, script).await),
        None => None,
    };
    let (agent, start) = fixture
        .spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some(name.to_owned()),
            custom_agent_id: None,
            parent_agent_id,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec![format!("/tmp/{}", name.replace(' ', "-"))],
                prompt: format!("{name} prompt"),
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
    (agent, start.session_id.expect("spawned agent session id"))
}

/// The status a context-compaction frame reports for `agent`, if it is one.
fn compaction_status_on(env: &protocol::Envelope, agent: &TestAgent) -> Option<String> {
    (env.stream == agent.stream && env.kind == FrameKind::ContextCompactionNotify).then(|| {
        let payload: protocol::ContextCompactionNotifyPayload =
            env.parse_payload().expect("parse ContextCompactionNotify");
        format!("{:?}", payload.status)
    })
}

/// A steer and a send-now the router handed to an agent before a restart
/// began, but that its actor only reaches after the restart has prepared it,
/// must neither redirect the provider's turn nor be lost: both stay durably
/// queued for the host that comes back.
#[tokio::test]
async fn restart_stop_holds_redirects_mailboxed_before_the_stop() {
    let mut fixture = Fixture::new().await;
    let launch_gate = MockGateHandle::new();
    let send_gate = MockGateHandle::new();
    let (agent, session) = spawn_restart_agent(
        &mut fixture,
        "restart redirect",
        None,
        Some(
            MockScript::one(MockTurn::gated_text("launch reply", &launch_gate))
                .then(MockTurn::held_text("drained turn"))
                .with_send_gate(&send_gate)
                .with_mid_turn_steering(),
        ),
    )
    .await;
    let mock = fixture.mock(&agent).await;
    launch_gate.wait_until_entered().await;
    fixture
        .client
        .send_message(&agent.stream, "queued first".to_owned())
        .await
        .expect("queue first");
    fixture.expect_queued_messages(&agent, 1).await;
    fixture
        .client
        .send_message(&agent.stream, "queued second".to_owned())
        .await
        .expect("queue second");
    let queued = fixture.expect_queued_messages(&agent, 2).await;
    let second_id = queued.messages[1].id.clone();
    let (witness, _) = spawn_restart_agent(
        &mut fixture,
        "restart redirect witness",
        None,
        Some(MockScript::one(MockTurn::held_text("witness held"))),
    )
    .await;

    // The launch turn ends and the drain hands "queued first" to the provider,
    // which holds the actor inside that send.
    launch_gate.release_one();
    send_gate.wait_until_entered().await;
    fixture
        .client
        .steer_message_payload(&agent.stream, steer_payload("steer during stop"))
        .await
        .expect("steer the held agent");
    fixture
        .client
        .send_queued_message_now(
            &agent.stream,
            SendQueuedMessageNowPayload {
                id: second_id.clone(),
            },
        )
        .await
        .expect("send the second message now");
    // The connection routes frames in order, so once the witness has queued
    // this message both redirects are in the held agent's mailbox.
    fixture
        .client
        .send_message(&witness.stream, "witness queued".to_owned())
        .await
        .expect("queue on the witness");
    fixture.expect_queued_messages(&witness, 1).await;

    let stop_gate = fixture.host_for_test().install_restart_stop_test_gate();
    let host = fixture.host_for_test();
    let stop_host = host.clone();
    let stop = tokio::spawn(async move {
        stop_host
            .shutdown_for_restart()
            .await
            .expect("restart must preserve required accounting");
    });
    stop_gate.wait_until_entered().await;
    send_gate.release_one();
    stop_gate.release_one();
    stop.await.expect("restart stop task");

    // The restart stop itself interrupts the provider once; nothing else
    // may redirect it.
    let requests = mock.requests().await;
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, MockRequest::Steer(_))),
        "a steer reached after the restart began must not reach the provider: {requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(request, MockRequest::Interrupt))
            .count(),
        1,
        "a send-now reached after the restart began must not cancel the turn: {requests:?}"
    );
    let inputs = requests
        .iter()
        .filter_map(|request| match request {
            MockRequest::Input(payload) => Some(payload.message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs, vec!["queued first"]);
    let store = server::store::session::SessionStore::load(fixture.session_store_path())
        .expect("read durable store");
    let record = store
        .list()
        .expect("list durable records")
        .into_iter()
        .find(|record| record.id == session)
        .expect("durable record for the redirected agent");
    let record = serde_json::to_value(&record).expect("inspect durable record");
    let mut kept = record["queued_messages"]
        .as_array()
        .expect("queued messages array")
        .iter()
        .map(|entry| entry["message"].as_str().expect("queued text").to_owned())
        .collect::<Vec<_>>();
    kept.sort();
    assert_eq!(
        kept,
        vec!["queued second".to_owned(), "steer during stop".to_owned()],
        "redirects refused by the restart stay durably queued"
    );
    assert_eq!(
        record["turn_recovery"],
        serde_json::json!("InterruptedByRestart")
    );
}

/// Once a restart has begun no agent may start work: not a held turn's queue,
/// not a message sent to an idle agent (it is refused), not a compaction
/// deferred behind a turn the restart ends, and not
/// the continuation of a restored turn whose replay finishes while a second
/// restart is already under way.
#[tokio::test]
async fn restart_stop_preserves_durable_turn_and_queue() {
    let mut fixture = Fixture::new().await;
    let shutdown_gate = server::backend::mock::MockGateHandle::new();
    let durable_replay = server::backend::mock::MockResumeReplay::default();
    let (agent, durable_session) = spawn_restart_agent(
        &mut fixture,
        "restart durable",
        None,
        Some(
            MockScript::one(MockTurn::held_text("held response"))
                .with_shutdown_gate(&shutdown_gate)
                .with_controlled_resume_replay(&durable_replay),
        ),
    )
    .await;
    fixture
        .client
        .send_message(&agent.stream, "queued first".to_owned())
        .await
        .expect("queue first");
    fixture.expect_queued_messages(&agent, 1).await;
    fixture
        .client
        .send_message(&agent.stream, "queued second".to_owned())
        .await
        .expect("queue second");
    fixture.expect_queued_messages(&agent, 2).await;

    // An orchestrator parked in tyde_await_agents on a live child. The restart
    // shutdown expires that await, so the orchestrator's turn can end while
    // the shutdown is still under way; nothing it has queued may start then.
    let (parent, parent_session) =
        spawn_restart_agent(&mut fixture, "restart orchestrator", None, None).await;
    fixture.finish_turn(&parent).await;
    let (child, child_session) = spawn_restart_agent(
        &mut fixture,
        "restart worker",
        Some(parent.new_agent.agent_id.clone()),
        Some(MockScript::one(MockTurn::held_text("child unfinished"))),
    )
    .await;
    fixture
        .next_chat_event_matching(&child, "child held turn streamed", |event| {
            matches!(event, ChatEvent::StreamEnd(_))
        })
        .await;
    fixture
        .mock(&parent)
        .await
        .enqueue(MockTurn::agent_control_await(vec![
            child.new_agent.agent_id.clone(),
        ]))
        .await;
    fixture
        .client
        .send_message(&parent.stream, "await the worker".to_owned())
        .await
        .expect("send parent await prompt");
    fixture
        .next_chat_event_matching(&parent, "parent parked in await", |event| {
            matches!(event, ChatEvent::ToolRequest(request) if fixture::tool_request_name(request) == "tyde_await_agents")
        })
        .await;
    fixture
        .client
        .send_message(&parent.stream, "parent queued".to_owned())
        .await
        .expect("queue on parent");
    fixture.expect_queued_messages(&parent, 1).await;
    let (bystander, bystander_session) =
        spawn_restart_agent(&mut fixture, "restart bystander", None, None).await;
    fixture.finish_turn(&bystander).await;

    // A second orchestrator, parked the same way, with a compaction deferred
    // behind its await. The restart ends that turn, which is exactly when the
    // deferred compaction would otherwise start.
    let (compactor, _) = spawn_restart_agent(&mut fixture, "restart compactor", None, None).await;
    fixture.finish_turn(&compactor).await;
    let (compactor_child, _) = spawn_restart_agent(
        &mut fixture,
        "restart compactor worker",
        Some(compactor.new_agent.agent_id.clone()),
        Some(MockScript::one(MockTurn::held_text(
            "compactor child unfinished",
        ))),
    )
    .await;
    fixture
        .next_chat_event_matching(
            &compactor_child,
            "compactor child held turn streamed",
            |event| matches!(event, ChatEvent::StreamEnd(_)),
        )
        .await;
    fixture
        .mock(&compactor)
        .await
        .enqueue(MockTurn::agent_control_await(vec![
            compactor_child.new_agent.agent_id.clone(),
        ]))
        .await;
    fixture
        .client
        .send_message(&compactor.stream, "await the compactor worker".to_owned())
        .await
        .expect("send compactor await prompt");
    fixture
        .next_chat_event_matching(&compactor, "compactor parked in await", |event| {
            matches!(event, ChatEvent::ToolRequest(request) if fixture::tool_request_name(request) == "tyde_await_agents")
        })
        .await;
    fixture
        .client
        .compact_agent(&compactor.stream, protocol::AgentCompactPayload::default())
        .await
        .expect("request compaction behind the await");
    let deferred = fixture
        .next_frame_matching("compaction deferred behind the await", |env| {
            compaction_status_on(env, &compactor).is_some()
        })
        .await;
    let deferred = compaction_status_on(&deferred, &compactor).expect("compaction status");
    assert!(
        deferred.starts_with("Deferred"),
        "a compaction requested mid-turn waits for idle: {deferred}"
    );

    let store = server::store::session::SessionStore::load(fixture.session_store_path())
        .expect("read durable store");
    let before = store.list().expect("list durable records");
    assert_eq!(before.len(), 6);
    let record_for = |records: &[server::store::session::SessionRecord],
                      session: &protocol::SessionId|
     -> serde_json::Value {
        let record = records
            .iter()
            .find(|record| &record.id == session)
            .unwrap_or_else(|| panic!("no durable record for the spawned session"));
        serde_json::to_value(record).expect("inspect durable record")
    };
    for session in [&durable_session, &parent_session, &child_session] {
        assert_eq!(
            record_for(&before, session)["turn_recovery"],
            serde_json::json!("InFlight"),
            "held live turns must be durably marked before restart"
        );
    }

    let stop_gate = fixture.host_for_test().install_restart_stop_test_gate();
    let host = fixture.host_for_test();
    let first_host = host.clone();
    let first = tokio::spawn(async move {
        first_host
            .shutdown_for_restart()
            .await
            .expect("restart must preserve required accounting");
    });
    stop_gate.wait_until_entered().await;
    // Every agent is prepared for the restart and both orchestrators' awaits
    // have been expired, ending their turns, but no agent has received its
    // stop command yet.
    let mut turn_ended = [false, false];
    while turn_ended != [true, true] {
        let env = fixture
            .next_frame_matching(
                "orchestrator turns end once the restart expires their awaits",
                |env| {
                    (env.stream == parent.stream || env.stream == compactor.stream)
                        && matches!(
                            env.kind,
                            FrameKind::ChatEvent | FrameKind::ContextCompactionNotify
                        )
                },
            )
            .await;
        if let Some(status) = compaction_status_on(&env, &compactor) {
            assert!(
                status.starts_with("Deferred"),
                "a compaction must not start once a restart has begun: {status}"
            );
            continue;
        }
        let event: ChatEvent = env.parse_payload().expect("parse ChatEvent");
        if matches!(event, ChatEvent::TypingStatusChanged(false)) {
            turn_ended[usize::from(env.stream == compactor.stream)] = true;
        }
    }
    let bystander_requests = fixture.mock(&bystander).await.requests().await.len();
    fixture
        .client
        .send_message(&bystander.stream, "sent during restart".to_owned())
        .await
        .expect("message an idle agent during the restart");
    fixture
        .next_frame_matching("message refused during the restart", |env| {
            env.stream == bystander.stream && env.kind == FrameKind::AgentError
        })
        .await;
    // The mailbox round trips order these reads after the refused message and
    // the ended turn were handled, so anything they dispatched is visible.
    let bystander_after = fixture.mock(&bystander).await.requests().await;
    assert_eq!(
        bystander_after.len(),
        bystander_requests,
        "a message sent during a restart must not reach the backend: {bystander_after:?}"
    );
    fixture.mock(&compactor).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(750);
    while let Ok(Ok(Some(env))) =
        tokio::time::timeout_at(deadline, fixture.client.next_event()).await
    {
        if let Some(status) = compaction_status_on(&env, &compactor) {
            assert!(
                status.starts_with("Deferred"),
                "a compaction must not start once a restart has begun: {status}"
            );
        }
    }
    stop_gate.release_one();
    shutdown_gate.wait_until_entered().await;
    first.abort();
    assert!(
        first
            .await
            .expect_err("first waiter cancelled")
            .is_cancelled()
    );
    shutdown_gate.release_one();
    let (first, second) = tokio::join!(host.shutdown_for_restart(), host.shutdown_for_restart());
    first.expect("shared shutdown preserves accounting after cancellation");
    second.expect("all waiters observe the committed shutdown");
    let after = store.list().expect("list stopped records");
    let queued_messages = |record: &serde_json::Value| -> Vec<(String, String)> {
        record["queued_messages"]
            .as_array()
            .expect("queued messages array")
            .iter()
            .map(|entry| {
                (
                    entry["id"].as_str().expect("queued id").to_owned(),
                    entry["message"].as_str().expect("queued text").to_owned(),
                )
            })
            .collect()
    };
    let durable_after = record_for(&after, &durable_session);
    assert_eq!(
        queued_messages(&durable_after),
        queued_messages(&record_for(&before, &durable_session)),
        "a held turn's queue survives the restart stop unchanged"
    );
    assert_eq!(queued_messages(&durable_after).len(), 2);
    assert_eq!(
        durable_after["turn_recovery"],
        serde_json::json!("InterruptedByRestart")
    );
    assert!(
        !durable_after["restore_state"].is_null(),
        "restart must preserve restore intent"
    );
    let parent_after = record_for(&after, &parent_session);
    assert_eq!(
        queued_messages(&parent_after)
            .iter()
            .map(|(_, message)| message.as_str())
            .collect::<Vec<_>>(),
        vec!["parent queued"],
        "a turn that ends because the restart expired its await must not start queued work"
    );
    assert_eq!(
        parent_after["turn_recovery"],
        serde_json::json!("InterruptedByRestart"),
        "an await cut short by the restart is an interruption, not a completed turn"
    );
    assert_eq!(
        record_for(&after, &child_session)["turn_recovery"],
        serde_json::json!("InterruptedByRestart")
    );
    let bystander_after = record_for(&after, &bystander_session);
    assert!(
        queued_messages(&bystander_after).is_empty(),
        "a refused message is not silently kept"
    );
    assert!(bystander_after["turn_recovery"].is_null());

    // A restored turn whose replay finishes after the next restart has begun
    // must not be continued, nor start its queue: it stays interrupted for
    // the host that comes back.
    let bootstrap = fixture.restart_host().await;
    durable_replay.wait_until_started().await;
    let restored_durable = match bootstrap
        .agents
        .iter()
        .find(|agent| agent.session_id.as_ref() == Some(&durable_session))
    {
        Some(agent) => agent.clone(),
        None => fixture
            .next_frame_matching("restored durable agent", |env| {
                env.kind == FrameKind::NewAgent
                    && env
                        .parse_payload::<protocol::NewAgentPayload>()
                        .is_ok_and(|agent| agent.session_id.as_ref() == Some(&durable_session))
            })
            .await
            .parse_payload()
            .expect("parse restored NewAgent"),
    };
    let second_stop_gate = fixture.host_for_test().install_restart_stop_test_gate();
    let second_host = fixture.host_for_test();
    let second = tokio::spawn(async move {
        second_host
            .shutdown_for_restart()
            .await
            .expect("restart must preserve required accounting");
    });
    second_stop_gate.wait_until_entered().await;
    durable_replay.complete();
    let restored_bootstrap: protocol::AgentBootstrapPayload = fixture
        .next_frame_matching("restored durable bootstrap", |env| {
            env.stream == restored_durable.instance_stream && env.kind == FrameKind::AgentBootstrap
        })
        .await
        .parse_payload()
        .expect("parse restored bootstrap");
    let phases = restored_bootstrap
        .events
        .iter()
        .filter_map(|event| match event {
            protocol::AgentBootstrapEvent::ChatEvent(ChatEvent::RestartRecovery { phase }) => {
                Some(phase.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        phases,
        vec![protocol::RestartRecoveryPhase::Interrupted {
            cause: protocol::RestartInterruptionCause::HostRestart
        }],
        "a restart under way must not continue a replayed turn"
    );
    let restored_requests = fixture
        .mock_by_id(&restored_durable.agent_id)
        .await
        .requests()
        .await;
    assert!(
        !restored_requests
            .iter()
            .any(|request| matches!(request, MockRequest::Input(_))),
        "neither the continuation nor the queue may reach the backend: {restored_requests:?}"
    );
    second_stop_gate.release_one();
    second.await.expect("second restart stop");
    let stopped_again = store.list().expect("list records after the second stop");
    let durable_again = record_for(&stopped_again, &durable_session);
    assert_eq!(
        durable_again["turn_recovery"],
        serde_json::json!("InterruptedByRestart"),
        "the uncontinued turn stays interrupted"
    );
    assert_eq!(
        queued_messages(&durable_again),
        queued_messages(&durable_after),
        "the uncontinued turn's queue is untouched"
    );
}
