//! People who share a host: opt-in per device, a view that follows a person
//! between devices, and chats that belong to someone. Every device is a real
//! connection to the real server.

mod fixture;

use std::collections::{HashMap, HashSet};

use fixture::{Fixture, send_host_payload};
use protocol::*;
use server::backend::mock::{MockGateHandle, MockResumeLaunch, MockScript, MockTurn};
use settings_model::HostBootstrapPayload;

/// One connected device and what its screen would be built from.
struct Device {
    client: client::Connection,
    profiles: ProfilesState,
    agents: HashMap<AgentId, NewAgentPayload>,
    started: HashSet<AgentId>,
    closed: HashSet<AgentId>,
    history: HashMap<SessionId, SessionSummary>,
    projects: HashMap<ProjectId, Project>,
    board: Option<BoardStatePayload>,
    refusals: Vec<String>,
    delivered: HashSet<HumanInputId>,
}

impl Device {
    async fn connect(fixture: &Fixture, id: &str, name: &str) -> Self {
        let (client, bootstrap) = fixture.connect_as_device(id, name).await;
        Self::new(client, bootstrap)
    }

    /// A client that never says which device it is, like an older one.
    async fn connect_unidentified(fixture: &Fixture) -> Self {
        let (client, bootstrap) = fixture.connect_with_bootstrap().await;
        Self::new(client, bootstrap)
    }

    fn new(client: client::Connection, bootstrap: HostBootstrapPayload) -> Self {
        Self {
            client,
            profiles: bootstrap.profiles,
            agents: bootstrap
                .agents
                .into_iter()
                .map(|agent| (agent.agent_id.clone(), agent))
                .collect(),
            started: HashSet::new(),
            closed: HashSet::new(),
            history: bootstrap
                .sessions
                .into_iter()
                .map(|session| (session.id.clone(), session))
                .collect(),
            projects: bootstrap
                .projects
                .into_iter()
                .map(|project| (project.id.clone(), project))
                .collect(),
            board: None,
            refusals: Vec::new(),
            delivered: HashSet::new(),
        }
    }

    fn own(&mut self, agent_id: &AgentId, owner: Option<ProfileId>) {
        self.agents
            .get_mut(agent_id)
            .expect("an owner belongs to an announced chat")
            .owner = owner;
    }

    fn apply(&mut self, frame: &Envelope) {
        match frame.kind {
            FrameKind::ProfilesState => {
                self.profiles = frame.parse_payload().expect("profiles state");
            }
            FrameKind::NewAgent => {
                let agent: NewAgentPayload = frame.parse_payload().expect("new agent");
                self.agents.insert(agent.agent_id.clone(), agent);
            }
            FrameKind::AgentBootstrap => {
                let bootstrap: AgentBootstrapPayload =
                    frame.parse_payload().expect("agent bootstrap");
                for event in bootstrap.events {
                    if let AgentBootstrapEvent::AgentStart(start) = event {
                        self.started.insert(start.agent_id.clone());
                        self.own(&start.agent_id, start.owner);
                    }
                }
            }
            FrameKind::AgentStart => {
                let start: AgentStartPayload = frame.parse_payload().expect("agent start");
                self.started.insert(start.agent_id.clone());
                self.own(&start.agent_id, start.owner);
            }
            FrameKind::AgentOwnerChanged => {
                let change: AgentOwnerChangedPayload = frame.parse_payload().expect("owner change");
                self.own(&change.agent_id, change.owner);
            }
            FrameKind::AgentClosed => {
                let closed: AgentClosedPayload = frame.parse_payload().expect("agent closed");
                self.closed.insert(closed.agent_id);
            }
            FrameKind::SessionList => {
                let page: SessionListPayload = frame.parse_payload().expect("history page");
                for session in page.sessions {
                    self.history.insert(session.id.clone(), session);
                }
            }
            FrameKind::ProjectNotify => {
                if let ProjectNotifyPayload::Upsert { project } =
                    frame.parse_payload().expect("project notify")
                {
                    self.projects.insert(project.id.clone(), project);
                }
            }
            FrameKind::BoardState => {
                self.board = Some(frame.parse_payload().expect("board state"));
            }
            FrameKind::HumanInputStatus => {
                let status: HumanInputStatusPayload = frame.parse_payload().expect("input status");
                assert!(
                    matches!(status.status, HumanInputStatus::Accepted { warning: None }),
                    "unexpected delivery status: {status:?}"
                );
                self.delivered.insert(status.id);
            }
            FrameKind::CommandError => {
                let error: CommandErrorPayload = frame.parse_payload().expect("command error");
                assert!(
                    matches!(
                        error.request_kind,
                        FrameKind::ProfileCommand | FrameKind::ProjectCreate
                    ),
                    "unexpected failure: {error:?}"
                );
                self.refusals.push(error.message);
            }
            _ => {}
        }
    }

    async fn until(&mut self, context: &str, ready: impl Fn(&Self) -> bool) {
        eprintln!("waiting for {context}");
        while !ready(self) {
            let frame = self
                .client
                .next_event()
                .await
                .unwrap_or_else(|error| panic!("reading for {context} failed: {error:?}"))
                .unwrap_or_else(|| panic!("connection closed waiting for {context}"));
            self.apply(&frame);
        }
    }

    async fn command(&mut self, command: ProfileCommandPayload) {
        send_host_payload(&mut self.client, FrameKind::ProfileCommand, &command).await;
    }

    async fn refused(&mut self, command: ProfileCommandPayload) -> String {
        self.command(command).await;
        self.until("a refusal", |device| !device.refusals.is_empty())
            .await;
        self.refusals.remove(0)
    }

    async fn change_view(&mut self, update: ProfileViewUpdate) {
        self.command(ProfileCommandPayload::SetView { update })
            .await;
    }

    async fn join(&mut self, profile_id: &ProfileId, device_view: ProfileView) {
        self.command(ProfileCommandPayload::Join {
            profile_id: profile_id.clone(),
            device_view,
        })
        .await;
        self.until("joining", |device| device.member() == Some(profile_id))
            .await;
    }

    fn member(&self) -> Option<&ProfileId> {
        self.profiles
            .membership
            .as_ref()
            .map(|membership| &membership.profile_id)
    }

    fn view(&self) -> &ProfileView {
        &self
            .profiles
            .membership
            .as_ref()
            .expect("this device joined someone")
            .view
    }

    fn person(&self, name: &str) -> Option<&Profile> {
        self.profiles
            .profiles
            .iter()
            .find(|profile| profile.name == name)
    }

    fn agent(&self, name: &str) -> Option<&NewAgentPayload> {
        self.agents
            .values()
            .find(|agent| agent.name == name && !self.closed.contains(&agent.agent_id))
    }

    fn owner(&self, name: &str) -> Option<&ProfileId> {
        self.agent(name)
            .unwrap_or_else(|| panic!("{name} is on this device"))
            .owner
            .as_ref()
    }

    fn people_in(&self, project_id: &ProjectId) -> HashSet<ProfileId> {
        self.profiles
            .project_people
            .iter()
            .filter(|entry| &entry.project_id == project_id)
            .flat_map(|entry| entry.people.iter().cloned())
            .collect()
    }

    async fn spawn(&mut self, name: &str, project_id: Option<&ProjectId>, parent: Option<&str>) {
        let parent_agent_id =
            parent.map(|parent| self.agent(parent).expect("live parent").agent_id.clone());
        self.client
            .spawn_agent(SpawnAgentPayload {
                launch_context: AgentLaunchContext::Standard,
                name: Some(name.to_owned()),
                custom_agent_id: None,
                parent_agent_id,
                project_id: project_id.cloned(),
                params: SpawnAgentParams::New {
                    workspace_roots: vec!["/tmp/test".to_owned()],
                    prompt: format!("Start {name}"),
                    images: None,
                    backend_kind: BackendKind::Claude,
                    launch_profile_id: None,
                    cost_hint: None,
                    access_mode: Default::default(),
                    session_settings: None,
                },
            })
            .await
            .expect("spawn a chat");
        self.until("a started chat", |device| {
            device
                .agent(name)
                .is_some_and(|agent| device.started.contains(&agent.agent_id))
        })
        .await;
    }

    async fn resume(&mut self, session_id: &SessionId) {
        self.client
            .spawn_agent(SpawnAgentPayload {
                launch_context: AgentLaunchContext::Standard,
                name: None,
                custom_agent_id: None,
                parent_agent_id: None,
                project_id: None,
                params: SpawnAgentParams::Resume {
                    session_id: session_id.clone(),
                    prompt: None,
                },
            })
            .await
            .expect("resume a chat");
    }

    async fn message(&mut self, name: &str) {
        self.until("the chat", |device| device.agent(name).is_some())
            .await;
        let stream = self.agent(name).expect("chat").instance_stream.clone();
        self.client
            .send_message(&stream, "Keep going".to_owned())
            .await
            .expect("send a message");
    }

    async fn assign(&mut self, name: &str, owner: Option<&ProfileId>) {
        let agent_id = self.agent(name).expect("chat to assign").agent_id.clone();
        self.command(ProfileCommandPayload::AssignChat {
            chat: ChatRef::Agent { agent_id },
            owner: owner.cloned(),
        })
        .await;
    }
}

fn hiding_inactive() -> ProfileView {
    ProfileView {
        sidebar: AgentsSidebarPreferences {
            hide_inactive: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn board_seen_by_agent(fixture: &Fixture, agent_id: &AgentId) -> BoardToolReadResult {
    let caller = fixture.agent_control_caller(agent_id).await;
    let body = reqwest::Client::new()
        .post(&caller.url)
        .header("Authorization", &caller.authorization)
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "tyde_board_read", "arguments": {}},
        }))
        .send()
        .await
        .expect("read the board over MCP")
        .text()
        .await
        .expect("board response");
    let response: serde_json::Value = serde_json::from_str(
        body.lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("board event"),
    )
    .expect("board JSON");
    serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("board text"),
    )
    .expect("typed board")
}

#[tokio::test]
async fn people_are_opt_in_and_keep_their_view_on_every_device() {
    let mut fixture = Fixture::new().await;
    assert_eq!(
        fixture.bootstrap.profiles,
        ProfilesState::default(),
        "a host starts without people"
    );

    let mut mac = Device::connect(&fixture, "mac", "MacBook").await;
    let mut guest = Device::connect(&fixture, "guest", "Guest laptop").await;
    for name in ["Ana", "Ben"] {
        mac.command(ProfileCommandPayload::Create {
            name: name.to_owned(),
        })
        .await;
    }
    for device in [&mut mac, &mut guest] {
        device
            .until("both people", |device| device.person("Ben").is_some())
            .await;
        assert_eq!(
            device.member(),
            None,
            "adding people must not sign any device in"
        );
    }
    let ana = mac.person("Ana").expect("Ana").id.clone();
    let ben = mac.person("Ben").expect("Ben").id.clone();
    assert_ne!(
        mac.person("Ana").expect("Ana").color,
        mac.person("Ben").expect("Ben").color
    );
    mac.refused(ProfileCommandPayload::Create {
        name: " ana ".to_owned(),
    })
    .await;
    mac.refused(ProfileCommandPayload::SetView {
        update: ProfileViewUpdate::SetPeople {
            people: PeopleFilter::Everyone,
        },
    })
    .await;
    let mut unidentified = Device::connect_unidentified(&fixture).await;
    unidentified
        .refused(ProfileCommandPayload::Join {
            profile_id: ana.clone(),
            device_view: ProfileView::default(),
        })
        .await;

    // The first device brings its own settings; the next one adopts them.
    mac.join(&ana, hiding_inactive()).await;
    assert_eq!(mac.view(), &hiding_inactive());
    let mut studio = Device::connect(&fixture, "studio", "Mac Studio").await;
    studio.join(&ana, ProfileView::default()).await;
    assert_eq!(studio.view(), &hiding_inactive());
    let mut pc = Device::connect(&fixture, "pc", "PC").await;
    pc.join(&ben, ProfileView::default()).await;

    studio
        .change_view(ProfileViewUpdate::SetPeople {
            people: PeopleFilter::Person {
                profile_id: ben.clone(),
            },
        })
        .await;
    studio
        .change_view(ProfileViewUpdate::SetFolderCollapsed {
            folder: SidebarFolder::NoProject,
            collapsed: true,
        })
        .await;
    mac.until("the change from Ana's other device", |device| {
        device.view().collapsed_folders == [SidebarFolder::NoProject]
    })
    .await;
    assert_eq!(
        mac.view().people,
        PeopleFilter::Person {
            profile_id: ben.clone()
        }
    );
    assert!(mac.view().sidebar.hide_inactive, "unrelated settings stay");
    guest
        .until("the joined devices", |device| {
            device
                .person("Ana")
                .is_some_and(|ana| ana.devices == ["MacBook", "Mac Studio"])
                && device
                    .person("Ben")
                    .is_some_and(|ben| ben.devices == ["PC"])
        })
        .await;
    assert_eq!(guest.member(), None, "a device that did not join stays out");
    mac.until("Ben's device", |device| {
        device
            .person("Ben")
            .is_some_and(|ben| ben.devices == ["PC"])
    })
    .await;
    pc.change_view(ProfileViewUpdate::SetPeople {
        people: PeopleFilter::Everyone,
    })
    .await;
    assert_eq!(pc.view(), &ProfileView::default(), "views are personal");

    // Everything survives a restart, including who uses which device.
    fixture.restart_host().await;
    let mut mac = Device::connect(&fixture, "mac", "MacBook").await;
    assert_eq!(mac.member(), Some(&ana));
    assert_eq!(mac.view().collapsed_folders, [SidebarFolder::NoProject]);
    let mut pc = Device::connect(&fixture, "pc", "PC").await;
    assert_eq!(pc.member(), Some(&ben));

    mac.command(ProfileCommandPayload::Update {
        profile_id: ana.clone(),
        name: "Anabel".to_owned(),
        color: ProfileColor::Rose,
    })
    .await;
    pc.until("the new name", |device| {
        device
            .person("Anabel")
            .is_some_and(|person| person.color == ProfileColor::Rose)
    })
    .await;

    mac.command(ProfileCommandPayload::Delete {
        profile_id: ben.clone(),
    })
    .await;
    pc.until("Ben leaving", |device| device.person("Ben").is_none())
        .await;
    assert_eq!(pc.member(), None);
    mac.until("Ben leaving", |device| device.person("Ben").is_none())
        .await;
    assert_eq!(
        mac.view().people,
        PeopleFilter::Everyone,
        "a filter must not point at someone who left"
    );
    mac.command(ProfileCommandPayload::Leave).await;
    mac.until("signing out", |device| device.member().is_none())
        .await;
    assert_eq!(
        mac.person("Anabel").expect("Anabel").devices,
        ["Mac Studio"]
    );

    // A damaged file is reported and never replaced.
    let path = fixture.session_store_path().with_file_name("profiles.json");
    std::fs::write(&path, "{ damaged").expect("damage the saved people");
    fixture.restart_host().await;
    let mut mac = Device::connect(&fixture, "mac", "MacBook").await;
    assert!(mac.profiles.load_error.is_some());
    mac.refused(ProfileCommandPayload::Create {
        name: "Cleo".to_owned(),
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&path).expect("saved people"),
        "{ damaged"
    );
}

#[tokio::test]
async fn chats_belong_to_the_person_who_started_or_claimed_them() {
    let mut fixture = Fixture::new().await;
    let mut ana = Device::connect(&fixture, "mac", "MacBook").await;
    let mut ben = Device::connect(&fixture, "pc", "PC").await;
    let mut guest = Device::connect(&fixture, "guest", "Guest laptop").await;
    for name in ["Ana", "Ben"] {
        ana.command(ProfileCommandPayload::Create {
            name: name.to_owned(),
        })
        .await;
    }
    ana.until("both people", |device| device.person("Ben").is_some())
        .await;
    let ana_id = ana.person("Ana").expect("Ana").id.clone();
    let ben_id = ana.person("Ben").expect("Ben").id.clone();
    ana.join(&ana_id, ProfileView::default()).await;
    ben.join(&ben_id, ProfileView::default()).await;

    // Whoever starts a chat owns it with its sub-agents, whoever adds them.
    let reservation = fixture
        .reserve_next_mock_launch(
            "Ana chat",
            MockScript::one(
                MockTurn::text("Started").with_native_child("Native helper", "Help out"),
            )
            .with_unbounded_echo(),
        )
        .await;
    ana.spawn("Ana chat", None, None).await;
    drop(reservation);
    assert_eq!(ana.owner("Ana chat"), Some(&ana_id));
    ben.until("Ana's chat", |device| device.agent("Ana chat").is_some())
        .await;
    ben.spawn("Helper", None, Some("Ana chat")).await;
    assert_eq!(ben.owner("Helper"), Some(&ana_id));
    let native = |device: &Device| {
        device
            .agents
            .values()
            .find(|agent| agent.origin == AgentOrigin::BackendNative)
            .cloned()
    };
    ana.until("the native helper", |device| {
        native(device).is_some_and(|helper| device.started.contains(&helper.agent_id))
    })
    .await;
    let native_helper = native(&ana).expect("native helper");
    assert_eq!(native_helper.owner, Some(ana_id.clone()));

    // A device without a person starts unassigned chats, and messaging from it
    // claims nothing. The first person to message one takes it.
    guest.spawn("Open chat", None, None).await;
    assert_eq!(guest.owner("Open chat"), None);
    guest.message("Open chat").await;
    guest.spawn("Later chat", None, None).await;
    assert_eq!(guest.owner("Open chat"), None);
    ben.message("Open chat").await;
    for device in [&mut ana, &mut ben, &mut guest] {
        device
            .until("Ben's claim", |device| {
                device.agent("Open chat").is_some() && device.owner("Open chat") == Some(&ben_id)
            })
            .await;
    }
    ana.message("Open chat").await;

    // Pinning a live chat saves its session, so it survives the chat's agent.
    let open_chat = ana.agent("Open chat").expect("open chat").agent_id.clone();
    ana.change_view(ProfileViewUpdate::SetPinned {
        chat: ChatRef::Agent {
            agent_id: open_chat,
        },
        pinned: true,
    })
    .await;
    ana.until("the pin", |device| device.view().pins.len() == 1)
        .await;

    // Reassigning a sub-agent moves the whole chat, sub-agents included.
    ben.assign("Helper", Some(&ben_id)).await;
    for device in [&mut ana, &mut ben, &mut guest] {
        device
            .until("the whole chat moving", |device| {
                ["Ana chat", "Helper"]
                    .into_iter()
                    .all(|name| device.agent(name).is_some() && device.owner(name) == Some(&ben_id))
                    && native(device).is_some_and(|helper| helper.owner == Some(ben_id.clone()))
            })
            .await;
    }
    assert_eq!(
        ana.owner("Open chat"),
        Some(&ben_id),
        "messaging someone else's chat must not take it"
    );
    ana.assign("Ana chat", Some(&ProfileId("nobody".to_owned())))
        .await;
    ana.until("a refusal", |device| device.refusals.len() == 1)
        .await;

    // An owner that cannot be saved is reported and changes nothing, so the
    // chat's next sub-agent still belongs to Ben.
    let database = rusqlite::Connection::open(server::store::session::SessionStore::database_path(
        &fixture.session_store_path(),
    ))
    .expect("open the saved chats");
    database
        .execute_batch(
            "CREATE TRIGGER reject_owner BEFORE UPDATE OF record ON sessions
             WHEN json_extract(NEW.record, '$.owner') IS NOT json_extract(OLD.record, '$.owner')
             BEGIN SELECT RAISE(ABORT, 'injected owner failure'); END;",
        )
        .expect("refuse new owners");
    let open_chat = ben.agent("Open chat").expect("open chat").agent_id.clone();
    let refusal = ben
        .refused(ProfileCommandPayload::AssignChat {
            chat: ChatRef::Agent {
                agent_id: open_chat,
            },
            owner: Some(ana_id.clone()),
        })
        .await;
    assert!(refusal.contains("injected owner failure"), "{refusal}");
    database
        .execute_batch("DROP TRIGGER reject_owner;")
        .expect("accept new owners");
    assert_eq!(ben.owner("Open chat"), Some(&ben_id));
    guest.spawn("Late helper", None, Some("Open chat")).await;
    assert_eq!(guest.owner("Late helper"), Some(&ben_id));

    // A project shows who created it and who works in it.
    let root = tempfile::tempdir().expect("project root");
    ana.client
        .project_create(ProjectCreatePayload {
            name: "Atlas".to_owned(),
            roots: vec![ProjectRootPath(root.path().to_string_lossy().into_owned())],
        })
        .await
        .expect("create project");
    guest
        .until("the project", |device| !device.projects.is_empty())
        .await;
    let project = guest.projects.keys().next().expect("project").clone();
    ana.until("its creator", |device| {
        device.people_in(&project) == HashSet::from([ana_id.clone()])
    })
    .await;

    // The project itself exists even when its creator cannot be saved, so the
    // person who made it is told.
    let people_file = fixture.session_store_path().with_file_name("profiles.json");
    let saved_people = std::fs::read(&people_file).expect("saved people");
    std::fs::remove_file(&people_file).expect("remove the saved people");
    std::fs::create_dir(&people_file).expect("block saving people");
    ana.refusals.clear();
    let second_root = tempfile::tempdir().expect("second project root");
    ana.client
        .project_create(ProjectCreatePayload {
            name: "Borealis".to_owned(),
            roots: vec![ProjectRootPath(
                second_root.path().to_string_lossy().into_owned(),
            )],
        })
        .await
        .expect("create a second project");
    ana.until("the unsaved creator", |device| {
        device.projects.len() == 2 && !device.refusals.is_empty()
    })
    .await;
    assert!(
        ana.refusals[0].starts_with("The project was created, but not saved as yours"),
        "{:?}",
        ana.refusals
    );
    std::fs::remove_dir(&people_file).expect("unblock saving people");
    std::fs::write(&people_file, saved_people).expect("restore the saved people");

    let hung = MockGateHandle::new();
    let reservation = fixture
        .reserve_next_mock_launch(
            "Project chat",
            MockScript::one(MockTurn::text("Started"))
                .with_unbounded_echo()
                .with_resume_launch(MockResumeLaunch::hang(&hung)),
        )
        .await;
    guest.spawn("Project chat", Some(&project), None).await;
    drop(reservation);
    ben.command(ProfileCommandPayload::AssignUnassignedChats {
        project_id: project.clone(),
        owner: ben_id.clone(),
    })
    .await;
    ben.until("the project's chat", |device| {
        device.agent("Project chat").is_some()
            && device.owner("Project chat") == Some(&ben_id)
            && device.people_in(&project) == HashSet::from([ana_id.clone(), ben_id.clone()])
    })
    .await;
    ana.until("the later chat", |device| {
        device.agent("Later chat").is_some()
    })
    .await;
    assert_eq!(
        ana.owner("Later chat"),
        None,
        "chats outside the project stay unassigned"
    );
    let project_chat = ben.agent("Project chat").expect("project chat").clone();
    // Agents can read a board once somebody customized its lanes.
    ben.client
        .board_command(BoardCommandPayload::Read(BoardReadPayload {
            project_id: project.clone(),
        }))
        .await
        .expect("read the board");
    ben.until("the board", |device| device.board.is_some())
        .await;
    let board = ben.board.clone().expect("board");
    let mut lanes = board.lanes;
    lanes[0].instructions = Some("Keep work scoped.".to_owned());
    ben.client
        .board_command(BoardCommandPayload::Lanes(BoardLanesPayload {
            project_id: project.clone(),
            lanes,
            expected_version: board.version,
        }))
        .await
        .expect("customize the lanes");
    ben.until("the customized lanes", |device| {
        device.board.as_ref().is_some_and(|board| board.customized)
    })
    .await;
    let seen = board_seen_by_agent(&fixture, &project_chat.agent_id).await;
    assert_eq!(
        seen.people
            .iter()
            .map(|person| person.name.as_str())
            .collect::<Vec<_>>(),
        ["Ana", "Ben"]
    );
    assert!(
        seen.board
            .live_agents
            .iter()
            .any(|agent| agent.agent_id == project_chat.agent_id
                && agent.owner == Some(ben_id.clone())),
        "agents see whose card is whose"
    );

    // A closed chat keeps its owner, can still be reassigned, and resumes as
    // that person's.
    let closed = ben.agent("Project chat").expect("project chat").clone();
    let session = fixture
        .read_persisted_sessions()
        .into_iter()
        .find(|record| record.project_id.as_ref() == Some(&project))
        .expect("saved project chat");
    assert_eq!(session.owner, Some(ben_id.clone()));
    ben.client
        .close_agent(&closed.instance_stream)
        .await
        .expect("close the chat");
    ana.until("the closed chat", |device| {
        device.closed.contains(&closed.agent_id)
    })
    .await;
    let owned_by = |device: &Device, owner: Option<&ProfileId>| {
        device
            .history
            .get(&session.id)
            .is_some_and(|saved| saved.owner.as_ref() == owner)
    };
    let assign_saved = |owner: Option<&ProfileId>| ProfileCommandPayload::AssignChat {
        chat: ChatRef::Session {
            session_id: session.id.clone(),
        },
        owner: owner.cloned(),
    };
    ana.command(assign_saved(Some(&ana_id))).await;
    ana.until("Ana's saved chat", |device| owned_by(device, Some(&ana_id)))
        .await;
    ana.command(assign_saved(None)).await;
    ana.until("the unassigned saved chat", |device| owned_by(device, None))
        .await;

    // A chat that is still starting cannot save an owner yet. Messages to it
    // are confirmed and other commands answered meanwhile, and the new owner is
    // saved even if it closes before it finished starting.
    guest.resume(&session.id).await;
    hung.wait_until_entered().await;
    let starting = |device: &Device| {
        device
            .agents
            .values()
            .find(|agent| {
                agent.project_id.as_ref() == Some(&project)
                    && agent.agent_id != closed.agent_id
                    && !device.closed.contains(&agent.agent_id)
            })
            .cloned()
    };
    for device in [&mut ana, &mut guest] {
        device
            .until("the starting chat", |device| starting(device).is_some())
            .await;
    }
    let resumed = starting(&guest).expect("starting chat");
    assert_eq!(resumed.owner, None);
    let message = HumanInputId("while-starting".to_owned());
    let stream = starting(&ana).expect("starting chat").instance_stream;
    ana.client
        .human_input(
            &stream,
            HumanInputPayload {
                request_status: true,
                id: message.clone(),
                action: HumanInputAction::Send,
                input: SendMessagePayload {
                    message: "Keep going".to_owned(),
                    images: None,
                    origin: None,
                    tool_response: None,
                },
            },
        )
        .await
        .expect("message the starting chat");
    ana.until("the confirmed message", |device| {
        device.delivered.contains(&message)
    })
    .await;
    guest
        .command(ProfileCommandPayload::AssignChat {
            chat: ChatRef::Agent {
                agent_id: resumed.agent_id.clone(),
            },
            owner: Some(ben_id.clone()),
        })
        .await;
    guest
        .until("Ben working in the project", |device| {
            device.people_in(&project).contains(&ben_id)
        })
        .await;
    guest
        .client
        .close_agent(&resumed.instance_stream)
        .await
        .expect("close the starting chat");
    ana.until("Ben's saved chat", |device| owned_by(device, Some(&ben_id)))
        .await;
    ana.command(assign_saved(Some(&ana_id))).await;
    ana.until("Ana's saved chat", |device| owned_by(device, Some(&ana_id)))
        .await;
    guest.resume(&session.id).await;
    guest
        .until("the resumed chat", |device| {
            starting(device).is_some_and(|agent| {
                device.started.contains(&agent.agent_id) && agent.owner == Some(ana_id.clone())
            })
        })
        .await;

    let saved_owners = |fixture: &Fixture| {
        fixture
            .read_persisted_sessions()
            .into_iter()
            .filter_map(|record| record.owner)
            .fold(HashMap::new(), |mut counts, owner| {
                *counts.entry(owner).or_insert(0) += 1;
                counts
            })
    };
    // Ben: Ana's old chat, its two helpers, the claimed chat and its helper.
    // Ana: one.
    assert_eq!(
        saved_owners(&fixture),
        HashMap::from([(ben_id.clone(), 5), (ana_id.clone(), 1)])
    );

    fixture.restart_host().await;
    let mut ana = Device::connect(&fixture, "mac", "MacBook").await;
    ana.until("restored chats", |device| {
        ["Ana chat", "Helper", "Open chat", "Later chat"]
            .into_iter()
            .all(|name| device.agent(name).is_some())
    })
    .await;
    assert_eq!(ana.owner("Ana chat"), Some(&ben_id));
    assert_eq!(ana.owner("Helper"), Some(&ben_id));
    assert_eq!(ana.owner("Open chat"), Some(&ben_id));
    assert_eq!(ana.owner("Later chat"), None);
    ana.until("project people after a restart", |device| {
        device.people_in(&project) == HashSet::from([ana_id.clone()])
    })
    .await;

    // Removing a person keeps their chats, unassigned.
    ana.command(ProfileCommandPayload::Delete { profile_id: ben_id })
        .await;
    ana.until("released chats", |device| {
        ["Ana chat", "Helper", "Open chat"]
            .into_iter()
            .all(|name| device.owner(name).is_none())
    })
    .await;
}
