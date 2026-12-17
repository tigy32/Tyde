mod fixture;

use fixture::{Fixture, next_frame_matching_on};
use protocol::{FrameKind, ProjectCreatePayload, ProjectNotifyPayload, ProjectRootPath};
use server::recovery::{Registry, Session};
use std::sync::Arc;
use std::time::Duration;

struct Wire {
    relay: tokio::task::JoinHandle<()>,
    downlink: tokio::sync::watch::Sender<bool>,
    attachment: tokio::task::JoinHandle<std::io::Result<()>>,
}

#[tokio::test]
async fn fresh_reconnect_pages_large_agent_history_without_losing_messages() {
    use protocol::{AgentBootstrapEvent, AgentBootstrapPayload, ChatEvent, HostBootstrapPayload};
    use server::backend::mock::{MockScript, MockTurn};

    let mut fixture = Fixture::new().await;
    let responses = (0..8)
        .map(|index| format!("large-response-{index}:{}", "x".repeat(1280 * 1024)))
        .collect::<Vec<_>>();
    let agent = fixture
        .spawn_scripted(
            "large-history",
            MockScript::one(MockTurn::text(responses[0].clone())),
        )
        .await;
    fixture.finish_turn(&agent).await;
    for response in &responses[1..] {
        fixture
            .mock(&agent)
            .await
            .enqueue(MockTurn::text(response.clone()))
            .await;
        fixture
            .client
            .send_message(&agent.stream, "next".into())
            .await
            .unwrap();
        fixture.finish_turn(&agent).await;
    }

    let registry = Registry::default();
    let (session, logical) = Session::new();
    let (id, wire) = attach(&fixture, &registry, &session, None).await;
    let mut client = client::connect(&client::ClientConfig::current(), logical)
        .await
        .unwrap();
    let host: HostBootstrapPayload = next_frame_matching_on(&mut client, "reconnected host", |e| {
        e.kind == FrameKind::HostBootstrap
    })
    .await
    .parse_payload()
    .unwrap();
    let descriptor = host
        .agents
        .iter()
        .find(|item| item.agent_id == agent.new_agent.agent_id)
        .unwrap();
    let stream = descriptor.instance_stream.clone();
    let bootstrap: AgentBootstrapPayload =
        next_frame_matching_on(&mut client, "large agent bootstrap", |e| {
            e.kind == FrameKind::AgentBootstrap && e.stream == stream
        })
        .await
        .parse_payload()
        .unwrap();
    let mut seen = Vec::new();
    let mut before = None;
    for event in bootstrap.events {
        match event {
            AgentBootstrapEvent::ChatEvent(ChatEvent::StreamEnd(end)) => {
                seen.push(end.message.content)
            }
            AgentBootstrapEvent::HasPriorHistory { before_seq, .. } => before = Some(before_seq),
            _ => {}
        }
    }
    assert!(
        before.is_some(),
        "large histories must advertise earlier pages"
    );
    wire.drop_transport().await;
    let (resumed_id, wire) = attach(&fixture, &registry, &session, Some(id)).await;
    assert_eq!(resumed_id, id);
    for _ in 0..12 {
        client
            .fetch_session_history(
                &stream,
                protocol::FetchSessionHistoryPayload {
                    agent_id: agent.new_agent.agent_id.clone(),
                    request_id: protocol::HistoryPageRequestId(uuid::Uuid::new_v4().to_string()),
                    before_seq: before,
                    limit: 100,
                },
            )
            .await
            .unwrap();
        let page: protocol::SessionHistoryPayload =
            next_frame_matching_on(&mut client, "large history page", |e| {
                e.kind == FrameKind::SessionHistory && e.stream == stream
            })
            .await
            .parse_payload()
            .unwrap();
        for event in page.events {
            if let ChatEvent::StreamEnd(end) = event {
                seen.push(end.message.content);
            }
        }
        if !page.has_more_before {
            break;
        }
        let oldest = page.oldest_seq.expect("earlier history cursor");
        assert!(
            before.is_none_or(|previous| oldest < previous),
            "paging must advance"
        );
        before = Some(oldest);
    }
    seen.sort();
    assert!(
        seen == responses,
        "reconnect and paging must preserve every large response exactly once"
    );
    wire.drop_transport().await;
    session.close();
}

struct HandshakeGate<W> {
    writer: W,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    released: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for HandshakeGate<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.writer).poll_write(cx, bytes)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(released) = &mut self.released {
            match std::future::Future::poll(std::pin::Pin::new(released), cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(Err(_)) => {
                    return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
                }
                std::task::Poll::Ready(Ok(())) => self.released = None,
            }
        }
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

impl Wire {
    async fn drop_transport(self) {
        self.relay.abort();
        let _ = self.relay.await;
        self.attachment
            .await
            .expect("attachment task")
            .expect_err("wire must fail");
    }
}

async fn attach(
    fixture: &Fixture,
    registry: &Registry,
    session: &Arc<Session>,
    id: Option<uuid::Uuid>,
) -> (uuid::Uuid, Wire) {
    let (wire, relay, downlink) = fixture.recovery_wire_controlled(registry.clone());
    let (mut reader, mut writer) = tokio::io::split(wire);
    let (id, transport, _) = server::recovery::connect(&mut reader, &mut writer, id, session)
        .await
        .expect("attach recovery wire");
    let attachment = tokio::spawn(transport.run(reader, writer));
    (
        id,
        Wire {
            relay,
            attachment,
            downlink,
        },
    )
}

#[tokio::test]
async fn connection_resumes_projects_and_commands_without_new_bootstrap() {
    let fixture = Fixture::new().await;
    let registry = Registry::default();
    let (session, logical) = Session::new();
    let (id, wire) = attach(&fixture, &registry, &session, None).await;
    let mut client = client::connect(&client::ClientConfig::current(), logical)
        .await
        .expect("real client handshake");
    let bootstrap = next_frame_matching_on(&mut client, "initial bootstrap", |e| {
        e.kind == FrameKind::HostBootstrap
    })
    .await;
    let host_stream = bootstrap.stream;
    let (mut observer, _) = fixture.connect_with_bootstrap().await;
    wire.downlink.send(false).unwrap();

    // A command already accepted by the local transport must survive a lost
    // socket. The remote host must execute it once, even across another resume.
    let root = tempfile::tempdir().unwrap();
    client
        .project_create(ProjectCreatePayload {
            name: "Created across disconnect".into(),
            roots: vec![ProjectRootPath(root.path().to_string_lossy().into_owned())],
        })
        .await
        .expect("queue in-flight command");
    next_frame_matching_on(&mut observer, "server executed command before ACK loss", |e| {
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Created across disconnect")
    }).await;
    wire.drop_transport().await;
    let (resumed_id, wire) = attach(&fixture, &registry, &session, Some(id)).await;
    assert_eq!(resumed_id, id);
    let event = next_frame_matching_on(&mut client, "replayed command result", |e| {
        assert_ne!(
            e.kind,
            FrameKind::Welcome,
            "resume must not handshake again"
        );
        assert_ne!(
            e.kind,
            FrameKind::HostBootstrap,
            "resume must not reinitialize projects"
        );
        e.kind == FrameKind::ProjectNotify
    })
    .await;
    assert_eq!(
        event.stream, host_stream,
        "preserve the logical stream identity"
    );
    assert!(event.seq > 1, "continue the same sequence");
    let ProjectNotifyPayload::Upsert { project } = event.parse_payload().unwrap() else {
        panic!("created project")
    };
    assert_eq!(project.name, "Created across disconnect");
    wire.drop_transport().await;

    // Another real client changes the host while this client is detached.
    let mut other = fixture.connect().await;
    other
        .project_rename(protocol::ProjectRenamePayload {
            id: project.id.clone(),
            name: "Changed while offline".into(),
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut other, "rename on observer", |e| {
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Changed while offline")
    }).await;
    let (_, wire) = attach(&fixture, &registry, &session, Some(id)).await;
    next_frame_matching_on(&mut client, "offline notification replay", |e| {
        assert_ne!(e.kind, FrameKind::HostBootstrap);
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Changed while offline")
    }).await;
    // Replace a still-open socket, as happens when only one side has detected
    // an outage. Cleanup of the old attachment must leave its replacement live.
    let old_wire = wire;
    eprintln!("Recovery protocol milestone: phase=old-wire-output-held");
    old_wire.downlink.send(false).expect("hold old downlink");
    client
        .project_rename(protocol::ProjectRenamePayload {
            id: project.id.clone(),
            name: "In flight before handshake".into(),
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut other, "in-flight command executed before handover", |e| {
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "In flight before handshake")
    }).await;

    eprintln!("Recovery protocol milestone: phase=in-flight-command-observed");
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (wire, relay, downlink) =
        fixture.recovery_wire_with_writer(registry.clone(), |writer| HandshakeGate {
            writer,
            entered: Some(entered),
            released: Some(released),
        });
    let (mut reader, mut writer) = tokio::io::split(wire);
    let (_, transport, _) = server::recovery::connect(&mut reader, &mut writer, Some(id), &session)
        .await
        .expect("replacement handshake");
    observed.await.expect("handshake reached flush barrier");
    eprintln!("Recovery protocol milestone: phase=replacement-handshake-held");
    old_wire.downlink.send_replace(true);
    let mut old_attachment = old_wire.attachment;
    // An in-flight result may finish on the old wire or replay on the new one.
    // If it finishes on the old wire, a following command proves its ACK was
    // delivered before releasing the replacement handshake's flush barrier.
    let old_result = tokio::select! {
        result = &mut old_attachment => Some(result.expect("old attachment task")),
        _ = next_frame_matching_on(&mut client, "in-flight result on old wire", |e| {
            assert_ne!(e.kind, FrameKind::HostBootstrap);
            e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "In flight before handshake")
        }) => None,
    };
    client
        .project_rename(protocol::ProjectRenamePayload {
            id: project.id.clone(),
            name: "Queued during handshake".into(),
        })
        .await
        .unwrap();
    if old_result.is_none() {
        tokio::select! {
            result = &mut old_attachment => panic!("old wire ended before acknowledgement barrier: {:?}", result.expect("old attachment task").err().map(|error| error.kind())),
            _ = next_frame_matching_on(&mut other, "old-wire acknowledgement barrier", |e| {
                e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Queued during handshake")
            }) => {},
        }
    }
    eprintln!(
        "Recovery protocol milestone: phase=old-wire-result-settled replay_needed={}",
        old_result.is_some()
    );
    release.send(()).expect("release peer handshake");
    let mut attachment = tokio::spawn(transport.run(reader, writer));
    let replay = async {
        if old_result.is_some() {
            next_frame_matching_on(&mut client, "in-flight result replayed on replacement", |e| {
                assert_ne!(e.kind, FrameKind::HostBootstrap);
                e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "In flight before handshake")
            }).await;
        }
        next_frame_matching_on(&mut client, "command queued during handshake", |e| {
            assert_ne!(e.kind, FrameKind::HostBootstrap);
            e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Queued during handshake")
        }).await;
    };
    tokio::select! {
        result = &mut attachment => panic!("replacement ended before replay: {:?}", result.expect("attachment task").err().map(|error| error.kind())),
        _ = replay => {},
    }
    eprintln!("Recovery protocol milestone: phase=replacement-replay-observed");
    let wire = Wire {
        relay,
        downlink,
        attachment,
    };
    let old_result = match old_result {
        Some(result) => result,
        None => old_attachment.await.expect("old attachment task"),
    };
    assert!(old_result.is_ok() || !session.is_closed());
    // Observe the replacement's real round trip before removing the old relay.
    client
        .project_rename(protocol::ProjectRenamePayload {
            id: project.id.clone(),
            name: "Replacement wire ready".into(),
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut client, "replacement wire round trip", |e| {
        assert_ne!(e.kind, FrameKind::HostBootstrap);
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Replacement wire ready")
    }).await;
    old_wire.relay.abort();
    let _ = old_wire.relay.await;
    client
        .project_rename(protocol::ProjectRenamePayload {
            id: project.id.clone(),
            name: "Live after socket replacement".into(),
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut client, "command after socket replacement", |e| {
        assert_ne!(e.kind, FrameKind::HostBootstrap);
        e.kind == FrameKind::ProjectNotify && matches!(e.parse_payload::<ProjectNotifyPayload>(), Ok(ProjectNotifyPayload::Upsert { project }) if project.name == "Live after socket replacement")
    }).await;
    let (_, bootstrap) = fixture.connect_with_bootstrap().await;
    assert_eq!(
        bootstrap
            .projects
            .iter()
            .filter(|p| p.id == project.id)
            .count(),
        1
    );
    assert_eq!(
        bootstrap
            .projects
            .iter()
            .filter(|p| p.name == "Live after socket replacement")
            .count(),
        1
    );
    session.close();
    wire.relay.abort();
}

#[tokio::test]
async fn expired_and_overflowed_sessions_require_a_fresh_bootstrap() {
    let fixture = Fixture::new().await;
    for (limit, window, overflow) in [
        (128 * 1024 * 1024, Duration::from_millis(500), false),
        (1, Duration::from_secs(300), true),
    ] {
        let registry = Registry::with_limits(limit, window);
        let (session, logical) = Session::new();
        let (id, wire) = attach(&fixture, &registry, &session, None).await;
        if overflow {
            // Even the real Welcome exceeds this deliberately tiny test budget.
            let handshake = tokio::spawn(async move {
                client::connect(&client::ClientConfig::current(), logical).await
            });
            wire.attachment
                .await
                .expect("overflow attachment task")
                .expect_err("overflow is not resumable");
            wire.relay.abort();
            handshake.abort();
        } else {
            let mut client = client::connect(&client::ClientConfig::current(), logical)
                .await
                .unwrap();
            next_frame_matching_on(&mut client, "bootstrap before expiry", |e| {
                e.kind == FrameKind::HostBootstrap
            })
            .await;
            wire.drop_transport().await;
            registry
                .wait_for_session_closed(id)
                .await
                .expect("remote session expiry");
        }
        let (new_wire, relay) = fixture.recovery_wire(registry);
        let (mut reader, mut writer) = tokio::io::split(new_wire);
        let (resume_probe, probe_logical) = Session::new();
        let error = server::recovery::connect(&mut reader, &mut writer, Some(id), &resume_probe)
            .await
            .expect_err("lost replay cannot resume");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        relay.abort();
        let _ = relay.await;
        resume_probe.close();
        drop(probe_logical);
        session.close();
    }
    let (_, bootstrap) = fixture.connect_with_bootstrap().await;
    assert!(
        bootstrap.projects.is_empty(),
        "fresh bootstrap remains available after replay loss"
    );
}

#[tokio::test]
async fn initial_history_burst_survives_a_blocked_writer_losslessly() {
    use protocol::{AgentBootstrapEvent, AgentBootstrapPayload, ChatEvent};
    use server::backend::mock::{MockScript, MockTurn};

    let mut fixture = Fixture::new().await;
    // The one-line activity preview no longer duplicates a whole reply.
    // Keep the eight surviving streams above the same 64 MiB lane bound.
    let response = "r".repeat(3 * 1024 * 1024);
    let mut agents = Vec::new();
    for index in 0..9 {
        let agent = fixture
            .spawn_scripted(
                &format!("burst-{index}"),
                MockScript::one(MockTurn::text(response.clone())),
            )
            .await;
        fixture.finish_turn(&agent).await;
        agents.push(agent);
    }
    let (mut client, release, admission) =
        fixture.connect_with_paused_output_observing_replay().await;
    admission.requested(agents.len() as u64).await;
    // Each mailbox barrier follows either its enqueued attachment or its
    // observed capacity wait. No delay or transport-speed assumption is needed.
    for agent in &agents {
        fixture.mock(agent).await;
    }
    let cancelled_stream = admission
        .waiting_streams()
        .into_iter()
        .next()
        .expect("a capacity-waiting interest");
    // These advertised streams are known only to the server probe while
    // HostBootstrap is held. Send typed wire frames without mutating the
    // client's not-yet-initialized stream registry.
    let close = protocol::Envelope::from_payload(
        cancelled_stream.clone(),
        FrameKind::CloseAgent,
        0,
        &protocol::CloseAgentPayload::default(),
    )
    .unwrap();
    protocol::write_envelope(&mut client.writer, &close)
        .await
        .unwrap();
    let closed = next_frame_matching_on(
        &mut fixture.client,
        "close command remains responsive while output held",
        |frame| frame.kind == FrameKind::AgentClosed,
    )
    .await
    .parse_payload::<protocol::AgentClosedPayload>()
    .unwrap();
    let expected_live = agents.len() - 1;
    let working_stream = admission
        .waiting_streams()
        .into_iter()
        .find(|stream| stream != &cancelled_stream)
        .expect("another pending interest");
    let working = agents
        .iter()
        .find(|agent| {
            working_stream
                .0
                .starts_with(&format!("/agent/{}/", agent.new_agent.agent_id))
        })
        .expect("pending agent belongs to the fixture");
    fixture
        .mock(working)
        .await
        .enqueue(MockTurn::held_text("live work during replay"))
        .await;
    let work = protocol::Envelope::from_payload(
        working_stream.clone(),
        FrameKind::SendMessage,
        0,
        &protocol::SendMessagePayload {
            message: "work".into(),
            images: None,
            origin: None,
            tool_response: None,
        },
    )
    .unwrap();
    protocol::write_envelope(&mut client.writer, &work)
        .await
        .unwrap();
    fixture.next_chat_event_matching(working, "held-output command reaches live agent", |event| {
        matches!(event, ChatEvent::StreamDelta(delta) if delta.text.contains("live work during replay"))
    }).await;
    let interrupt = protocol::Envelope::from_payload(
        working_stream,
        FrameKind::Interrupt,
        1,
        &protocol::InterruptPayload::default(),
    )
    .unwrap();
    protocol::write_envelope(&mut client.writer, &interrupt)
        .await
        .unwrap();
    fixture
        .next_chat_event_matching(working, "held-output interrupt reaches idle", |event| {
            matches!(event, ChatEvent::TypingStatusChanged(false))
        })
        .await;
    let root = tempfile::tempdir().unwrap();
    client
        .project_create(ProjectCreatePayload {
            name: "Command admitted during history pressure".into(),
            roots: vec![ProjectRootPath(root.path().to_string_lossy().into_owned())],
        })
        .await
        .unwrap();
    next_frame_matching_on(&mut fixture.client, "other subscriber observes command while writer held", |frame| {
        frame.kind == FrameKind::ProjectNotify && frame.parse_payload::<ProjectNotifyPayload>()
            .is_ok_and(|payload| matches!(payload, ProjectNotifyPayload::Upsert { project } if project.name == "Command admitted during history pressure"))
    }).await;
    release.send(()).expect("release blocked server writer");
    let host: protocol::HostBootstrapPayload = next_frame_matching_on(
        &mut client,
        "host registration after held output",
        |frame| frame.kind == FrameKind::HostBootstrap,
    )
    .await
    .parse_payload()
    .unwrap();
    let mut seen = std::collections::HashSet::new();
    let mut bootstrap_bytes = 0;
    let mut cancelled = false;
    while seen.len() < expected_live || !cancelled {
        let envelope = next_frame_matching_on(&mut client, "complete initial history", |frame| {
            matches!(
                frame.kind,
                FrameKind::AgentBootstrap | FrameKind::AgentClosed
            )
        })
        .await;
        if envelope.kind == FrameKind::AgentClosed {
            let retirement: protocol::AgentClosedPayload = envelope.parse_payload().unwrap();
            assert!(
                retirement.agent_id == closed.agent_id,
                "the requested agent closes"
            );
            assert!(
                retirement.cancelled_bootstraps == vec![cancelled_stream.clone()],
                "closure explicitly cancels the unmaterialized interest"
            );
            cancelled = true;
            continue;
        }
        assert!(
            envelope.stream != cancelled_stream,
            "a cancelled interest must not emit a late snapshot"
        );
        bootstrap_bytes += serde_json::to_vec(&envelope).unwrap().len();
        assert!(
            seen.insert(envelope.stream.clone()),
            "bootstrap delivered twice"
        );
        let payload: AgentBootstrapPayload = envelope.parse_payload().unwrap();
        let responses = payload
            .events
            .iter()
            .filter_map(|event| match event {
                AgentBootstrapEvent::ChatEvent(ChatEvent::StreamEnd(end)) => {
                    Some(&end.message.content)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            responses
                .iter()
                .filter(|content| content.as_str() == response)
                .count(),
            1,
            "each history retains its complete large response exactly once"
        );
    }
    assert!(
        bootstrap_bytes > 64 * 1024 * 1024,
        "exercise aggregate bulk pressure"
    );
    assert!(
        host.agents
            .iter()
            .all(|agent| seen.contains(&agent.instance_stream)
                || agent.instance_stream == cancelled_stream)
    );
    client
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .unwrap();
    next_frame_matching_on(
        &mut client,
        "commands remain usable after replay",
        |frame| frame.kind == FrameKind::SessionList,
    )
    .await;

    // Retention is intentionally smaller than the aggregate history, but
    // larger than every individual record. Full retention must pace output.
    let registry = Registry::with_limits(16 * 1024 * 1024, Duration::from_secs(300));
    let (session, logical) = Session::new();
    let (id, wire) = attach(&fixture, &registry, &session, None).await;
    let mut resumed = client::connect(&client::ClientConfig::current(), logical)
        .await
        .unwrap();
    next_frame_matching_on(&mut resumed, "resumable host registration", |frame| {
        frame.kind == FrameKind::HostBootstrap
    })
    .await;
    wire.downlink.send(false).unwrap();
    registry
        .wait_for_output_capacity_pressure(id)
        .await
        .expect("bounded recovery output parks instead of closing");
    wire.downlink.send(true).unwrap();
    let mut replayed = std::collections::HashSet::new();
    while replayed.len() < expected_live {
        let frame =
            next_frame_matching_on(&mut resumed, "lossless recovery pressure drain", |frame| {
                frame.kind == FrameKind::AgentBootstrap
            })
            .await;
        assert!(
            replayed.insert(frame.stream.clone()),
            "recovery duplicates no bootstrap"
        );
        let bootstrap: AgentBootstrapPayload = frame.parse_payload().unwrap();
        let complete = bootstrap.events.iter().filter(|event| matches!(event,
            AgentBootstrapEvent::ChatEvent(ChatEvent::StreamEnd(end)) if end.message.content == response)).count();
        assert_eq!(complete, 1, "bounded recovery retains the complete message");
    }
    wire.drop_transport().await;
    let (same_id, wire) = attach(&fixture, &registry, &session, Some(id)).await;
    assert!(same_id == id, "resume retains the recovery session");
    resumed
        .list_sessions(protocol::ListSessionsPayload::default())
        .await
        .unwrap();
    let event = next_frame_matching_on(
        &mut resumed,
        "commands after capacity-pressure resume",
        |frame| {
            assert_ne!(
                frame.kind,
                FrameKind::HostBootstrap,
                "resume must not restart history"
            );
            frame.kind == FrameKind::SessionList
        },
    )
    .await;
    assert_eq!(event.kind, FrameKind::SessionList);
    eprintln!(
        "REPLAY PRESSURE: live_histories={expected_live} bootstrap_bytes={bootstrap_bytes} cancelled_interests=1 held_commands_and_interrupt_observed=true ack_capacity_and_resume_lossless=true"
    );
    wire.drop_transport().await;
    session.close();
}
