//! Profile commands, chat ownership and the per-device profile snapshot.

use super::*;
use crate::agent::registry::{LiveChat, OwnerChange};
use crate::store::profiles::ProfilesSnapshot;
use crate::store::session::SavedChatOwner;
use protocol::{
    ChatRef, MobileDeviceId, ProfileCommandPayload, ProfileId, ProfileViewUpdate, ProfilesState,
    ProjectPeople,
};
use std::collections::{BTreeMap, BTreeSet};

const OPERATION: &str = "profile_command";
const STOPPED: &str = "Chat ownership stopped";

/// Who is on the other end of a connection. `None` on a subscriber means the
/// client sent no identity, so it can never join a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectedDevice {
    Client(protocol::ClientDevice),
    Paired(MobileDeviceId),
}

impl ConnectedDevice {
    pub(crate) fn key(&self) -> DeviceKey {
        match self {
            Self::Client(device) => DeviceKey::Client {
                id: device.id.clone(),
            },
            Self::Paired(id) => DeviceKey::Paired { id: id.clone() },
        }
    }
}

pub(super) enum ProfileWork {
    Assign {
        chat: ChatRef,
        owner: Option<ProfileId>,
    },
    /// The person messaged this chat; they own it if nobody does.
    Claim {
        agent_id: AgentId,
        owner: ProfileId,
    },
    AssignUnassigned {
        project_id: ProjectId,
        owner: ProfileId,
    },
    ReleaseDeletedOwners,
    /// The agent closed before saving; its saved chat still changes hands.
    SaveClosed(Box<OwnerChange>),
    ForgetProject(ProjectId),
    RefreshProjectPeople,
}

type WorkResult = Result<(), String>;

pub(super) struct ProfileWorkRequest {
    work: ProfileWork,
    reply: Option<oneshot::Sender<WorkResult>>,
}

impl ProfileWorkRequest {
    fn answer(reply: Option<oneshot::Sender<WorkResult>>, result: WorkResult) {
        match (reply, result) {
            (Some(reply), result) => {
                let _ = reply.send(result);
            }
            (None, Err(error)) => tracing::error!(%error, "Cannot update who owns the chats"),
            (None, Ok(())) => {}
        }
    }
}

/// Live and saved chats as one forest. A live chat is keyed by its agent, so a
/// saved record and the agent running it are one node.
struct ChatForest {
    live: HashMap<AgentId, LiveChat>,
    live_by_session: HashMap<SessionId, AgentId>,
    saved: Arc<HashMap<SessionId, SavedChatOwner>>,
}

impl ChatForest {
    fn new(live: Vec<LiveChat>, saved: Arc<HashMap<SessionId, SavedChatOwner>>) -> Self {
        Self {
            live_by_session: live
                .iter()
                .filter_map(|chat| Some((chat.start.session_id.clone()?, chat.agent_id.clone())))
                .collect(),
            live: live
                .into_iter()
                .map(|chat| (chat.agent_id.clone(), chat))
                .collect(),
            saved,
        }
    }

    fn node(&self, session_id: &SessionId) -> ChatRef {
        match self.live_by_session.get(session_id) {
            Some(agent_id) => ChatRef::Agent {
                agent_id: agent_id.clone(),
            },
            None => ChatRef::Session {
                session_id: session_id.clone(),
            },
        }
    }

    fn saved_parent(&self, session_id: &SessionId) -> Option<ChatRef> {
        let parent = self.saved.get(session_id)?.parent_id.as_ref()?;
        self.saved.contains_key(parent).then(|| self.node(parent))
    }

    fn parent(&self, chat: &ChatRef) -> Option<ChatRef> {
        match chat {
            ChatRef::Session { session_id } => self.saved_parent(session_id),
            ChatRef::Agent { agent_id } => {
                let start = &self.live.get(agent_id)?.start;
                match &start.parent_agent_id {
                    Some(parent) if self.live.contains_key(parent) => Some(ChatRef::Agent {
                        agent_id: parent.clone(),
                    }),
                    _ => self.saved_parent(start.session_id.as_ref()?),
                }
            }
        }
    }

    fn root(&self, chat: ChatRef) -> ChatRef {
        let mut visited = HashSet::new();
        let mut current = chat;
        while visited.insert(current.clone()) {
            let Some(parent) = self.parent(&current) else {
                break;
            };
            current = parent;
        }
        current
    }

    fn resolve(&self, chat: &ChatRef) -> Result<ChatRef, String> {
        let known = match chat {
            ChatRef::Agent { agent_id } => self.live.contains_key(agent_id).then(|| chat.clone()),
            ChatRef::Session { session_id } => (self.saved.contains_key(session_id)
                || self.live_by_session.contains_key(session_id))
            .then(|| self.node(session_id)),
        };
        known
            .map(|chat| self.root(chat))
            .ok_or_else(|| "That chat no longer exists".to_owned())
    }

    fn owner(&self, chat: &ChatRef) -> Option<&ProfileId> {
        match chat {
            ChatRef::Agent { agent_id } => self.live.get(agent_id)?.owner.as_ref(),
            ChatRef::Session { session_id } => self.saved.get(session_id)?.owner.as_ref(),
        }
    }

    fn project(&self, chat: &ChatRef) -> Option<&ProjectId> {
        match chat {
            ChatRef::Agent { agent_id } => self.live.get(agent_id)?.start.project_id.as_ref(),
            ChatRef::Session { session_id } => self.saved.get(session_id)?.project_id.as_ref(),
        }
    }

    /// Swarms and the Tychat agent work for the host, not for one person.
    fn can_be_owned(&self, chat: &ChatRef) -> bool {
        match chat {
            ChatRef::Agent { agent_id } => self
                .live
                .get(agent_id)
                .is_some_and(|chat| agent_can_be_owned(&chat.start)),
            ChatRef::Session { .. } => true,
        }
    }

    fn nodes(&self) -> impl Iterator<Item = ChatRef> + '_ {
        let live = self.live.keys().map(|agent_id| ChatRef::Agent {
            agent_id: agent_id.clone(),
        });
        let saved = self
            .saved
            .keys()
            .filter(|session| !self.live_by_session.contains_key(session))
            .map(|session_id| ChatRef::Session {
                session_id: session_id.clone(),
            });
        live.chain(saved)
    }
}

fn unsaved(error: String) -> String {
    format!("Who owns this chat could not be saved: {error}")
}

fn agent_can_be_owned(start: &AgentStartPayload) -> bool {
    start.swarm_membership.is_none()
        && !matches!(start.origin, AgentOrigin::SwarmMember | AgentOrigin::Tychat)
}

struct OwnershipChange {
    chats: HashSet<ChatRef>,
    owner: Option<ProfileId>,
}

fn select_change(
    forest: &ChatForest,
    work: &ProfileWork,
    people: &ProfilesSnapshot,
    parents: &HashMap<ProjectId, ProjectId>,
) -> Result<OwnershipChange, String> {
    let tree_of = |roots: HashSet<ChatRef>| {
        forest
            .nodes()
            .filter(|chat| roots.contains(&forest.root(chat.clone())))
            .collect::<HashSet<_>>()
    };
    let known = |owner: &ProfileId| {
        people
            .people
            .contains(owner)
            .then_some(())
            .ok_or_else(|| "That person is no longer on this host".to_owned())
    };
    match work {
        ProfileWork::Assign { chat, owner } => {
            if let Some(owner) = owner {
                known(owner)?;
            }
            let root = forest.resolve(chat)?;
            if !forest.can_be_owned(&root) {
                return Err("This chat belongs to the host and cannot be assigned".to_owned());
            }
            Ok(OwnershipChange {
                chats: tree_of(HashSet::from([root])),
                owner: owner.clone(),
            })
        }
        ProfileWork::Claim { agent_id, owner } => {
            let root = forest.resolve(&ChatRef::Agent {
                agent_id: agent_id.clone(),
            })?;
            let claimable = people.people.contains(owner)
                && forest.owner(&root).is_none()
                && forest.can_be_owned(&root);
            Ok(OwnershipChange {
                chats: if claimable {
                    tree_of(HashSet::from([root]))
                } else {
                    HashSet::new()
                },
                owner: Some(owner.clone()),
            })
        }
        ProfileWork::AssignUnassigned { project_id, owner } => {
            known(owner)?;
            let roots = forest
                .nodes()
                .filter(|chat| {
                    forest.owner(chat).is_none()
                        && forest.project(chat).is_some_and(|project| {
                            project == project_id || parents.get(project) == Some(project_id)
                        })
                        && forest.can_be_owned(chat)
                        && forest.parent(chat).is_none()
                })
                .collect();
            Ok(OwnershipChange {
                chats: tree_of(roots),
                owner: Some(owner.clone()),
            })
        }
        ProfileWork::ReleaseDeletedOwners => Ok(OwnershipChange {
            chats: forest
                .nodes()
                .filter(|chat| {
                    forest
                        .owner(chat)
                        .is_some_and(|owner| !people.people.contains(owner))
                })
                .collect(),
            owner: None,
        }),
        ProfileWork::SaveClosed(change) => Ok(OwnershipChange {
            chats: change
                .handle
                .snapshot()
                .session_id
                .filter(|session| forest.saved.contains_key(session))
                .map(|session_id| match forest.live_by_session.get(&session_id) {
                    // Resumed since, so the new agent saves it.
                    Some(agent_id) if agent_id != &change.agent_id => ChatRef::Agent {
                        agent_id: agent_id.clone(),
                    },
                    _ => ChatRef::Session { session_id },
                })
                .into_iter()
                .collect(),
            owner: change
                .owner
                .clone()
                .filter(|owner| people.people.contains(owner)),
        }),
        ProfileWork::ForgetProject(_) | ProfileWork::RefreshProjectPeople => {
            unreachable!("not an ownership change")
        }
    }
}

impl HostHandle {
    pub(crate) async fn profile_command(
        &self,
        device: Option<ConnectedDevice>,
        payload: ProfileCommandPayload,
        request_stream: StreamPath,
        output: &Stream,
    ) -> AppResult<()> {
        let refused = |error| AppError::invalid(OPERATION, error);
        let Some(work) = self
            .apply_profile_command(device, payload)
            .await
            .map_err(refused)?
        else {
            return Ok(());
        };
        let saved = self.queue_profile_work(work).await.map_err(refused)?;
        // A starting agent saves its owner only once its session exists. The
        // connection must not wait for that.
        let output = output.clone();
        tokio::spawn(async move {
            if let Err(error) = saved.await.unwrap_or_else(|_| Err(STOPPED.to_owned())) {
                crate::connection::emit_command_error(
                    &output,
                    request_stream,
                    FrameKind::ProfileCommand,
                    None,
                    None,
                    &refused(error),
                );
            }
        });
        Ok(())
    }

    /// Returns the ownership change the command still needs, if any.
    async fn apply_profile_command(
        &self,
        device: Option<ConnectedDevice>,
        payload: ProfileCommandPayload,
    ) -> Result<Option<ProfileWork>, String> {
        match payload {
            ProfileCommandPayload::Create { name } => self.profiles.create(name).await?,
            ProfileCommandPayload::Update {
                profile_id,
                name,
                color,
            } => self.profiles.update(profile_id, name, color).await?,
            ProfileCommandPayload::Delete { profile_id } => {
                self.profiles.delete(profile_id).await?;
                self.publish_profiles().await;
                return Ok(Some(ProfileWork::ReleaseDeletedOwners));
            }
            ProfileCommandPayload::Join {
                profile_id,
                device_view,
            } => {
                let device = device.ok_or("This client did not identify its device")?;
                let name = match &device {
                    ConnectedDevice::Client(device) => device.name.clone(),
                    ConnectedDevice::Paired(id) => {
                        let mobile_access =
                            self.state.with(|state| state.mobile_access.clone()).await;
                        mobile_access
                            .device_label(id.clone())
                            .await
                            .ok_or("This phone is no longer paired")?
                    }
                };
                self.profiles
                    .join(device.key(), name, profile_id, device_view)
                    .await?;
            }
            ProfileCommandPayload::Leave => {
                let device = device.ok_or("This client did not identify its device")?;
                self.profiles.forget_device(device.key()).await?;
            }
            ProfileCommandPayload::SetView { update } => {
                let profile_id = self
                    .profiles
                    .profile_of(device.map(|device| device.key()).as_ref())
                    .ok_or("This device has not joined a person")?;
                let update = self.resolve_view_update(update).await;
                self.profiles.set_view(profile_id, update).await?;
            }
            ProfileCommandPayload::AssignChat { chat, owner } => {
                return Ok(Some(ProfileWork::Assign { chat, owner }));
            }
            ProfileCommandPayload::AssignUnassignedChats { project_id, owner } => {
                return Ok(Some(ProfileWork::AssignUnassigned { project_id, owner }));
            }
        }
        self.publish_profiles().await;
        Ok(None)
    }

    /// Pins are saved by session, so a pin made on a live chat names its session.
    async fn resolve_view_update(&self, update: ProfileViewUpdate) -> ProfileViewUpdate {
        let ProfileViewUpdate::SetPinned {
            chat: ChatRef::Agent { agent_id },
            pinned,
        } = &update
        else {
            return update;
        };
        let session = self
            .agent_handle(agent_id)
            .await
            .and_then(|handle| handle.snapshot().session_id);
        match session {
            Some(session_id) => ProfileViewUpdate::SetPinned {
                chat: ChatRef::Session { session_id },
                pinned: *pinned,
            },
            None => update,
        }
    }

    async fn queue_profile_work(
        &self,
        work: ProfileWork,
    ) -> Result<oneshot::Receiver<WorkResult>, String> {
        let (reply, result) = oneshot::channel();
        self.state
            .with(move |state| {
                state.profile_work.send(ProfileWorkRequest {
                    work,
                    reply: Some(reply),
                })
            })
            .await
            .map_err(|_| STOPPED.to_owned())?;
        Ok(result)
    }

    async fn profile_work(&self, work: ProfileWork) -> WorkResult {
        self.queue_profile_work(work)
            .await?
            .await
            .map_err(|_| STOPPED.to_owned())?
    }

    /// An unassigned chat belongs to the next person who messages it.
    pub(crate) async fn claim_messaged_chat(
        &self,
        device: Option<&ConnectedDevice>,
        agent_id: &AgentId,
    ) -> Result<(), String> {
        let Some(owner) = self
            .profiles
            .profile_of(device.map(ConnectedDevice::key).as_ref())
        else {
            return Ok(());
        };
        let Some(handle) = self.agent_handle(agent_id).await else {
            return Ok(());
        };
        let start = handle.snapshot();
        if start.owner.is_some() || !agent_can_be_owned(&start) {
            return Ok(());
        }
        self.profile_work(ProfileWork::Claim {
            agent_id: agent_id.clone(),
            owner,
        })
        .await
    }

    pub(super) async fn connection_profile(&self, host_stream: &StreamPath) -> Option<ProfileId> {
        let path = host_stream.clone();
        let device = self
            .state
            .with(move |state| state.host_streams.get(&path)?.device.clone())
            .await?;
        self.profiles.profile_of(Some(&device.key()))
    }

    pub(crate) async fn create_client_project(
        &self,
        payload: ProjectCreatePayload,
        device: Option<&ConnectedDevice>,
        request_stream: StreamPath,
        output: Stream,
    ) -> AppResult<()> {
        let completion = self
            .project_catalog
            .admit(
                protocol::ProjectMutation::Create(payload),
                None,
                Some(output.clone()),
                None,
            )
            .await?;
        let Some(creator) = self
            .profiles
            .profile_of(device.map(ConnectedDevice::key).as_ref())
        else {
            return Ok(());
        };
        let host = self.clone();
        tokio::spawn(async move {
            // The catalog reports its own failures to the requesting client.
            let Ok(Ok(project_catalog::CatalogResult::Project(project))) = completion.await else {
                return;
            };
            let recorded = async {
                host.profiles
                    .record_project_creator(project.id, creator)
                    .await?;
                host.profile_work(ProfileWork::RefreshProjectPeople).await
            };
            if let Err(error) = recorded.await {
                crate::connection::emit_command_error(
                    &output,
                    request_stream,
                    FrameKind::ProjectCreate,
                    None,
                    None,
                    &AppError::conflict(
                        "project_create",
                        format!("The project was created, but not saved as yours: {error}"),
                    ),
                );
            }
        });
        Ok(())
    }

    pub(crate) async fn forget_paired_device(&self, id: MobileDeviceId) -> Result<(), String> {
        self.profiles
            .forget_device(DeviceKey::Paired { id })
            .await?;
        self.publish_profiles().await;
        Ok(())
    }

    pub(crate) async fn rename_paired_device(
        &self,
        id: MobileDeviceId,
        name: String,
    ) -> Result<(), String> {
        self.profiles
            .rename_device(DeviceKey::Paired { id }, name)
            .await?;
        self.publish_profiles().await;
        Ok(())
    }

    pub(crate) fn profile_refs(&self) -> Vec<protocol::ProfileRef> {
        self.profiles
            .snapshot()
            .people
            .people()
            .into_iter()
            .map(|profile| protocol::ProfileRef {
                id: profile.id,
                name: profile.name,
            })
            .collect()
    }

    async fn publish_profiles(&self) {
        self.state.with(fan_out_profiles).await;
    }

    async fn saved_chats(&self) -> Result<Vec<SavedChatOwner>, String> {
        let store = self
            .state
            .with(|state| Arc::clone(&state.session_store))
            .await;
        store.read(|store| store.chat_owners()).await
    }

    /// Live agents save their own owner. Their changes are returned even when
    /// another part of the work failed, and must be settled.
    async fn run_profile_work(&self, work: ProfileWork) -> (Vec<OwnerChange>, WorkResult) {
        let (changes, result) = match work {
            ProfileWork::RefreshProjectPeople => (Vec::new(), Ok(())),
            ProfileWork::ForgetProject(project_id) => {
                let forgotten = self.profiles.forget_project(project_id).await;
                self.publish_profiles().await;
                (Vec::new(), forgotten)
            }
            work => match self.change_owner(work).await {
                Ok((changes, sessions, owner)) => {
                    (changes, self.save_session_owners(sessions, owner).await)
                }
                Err(error) => (Vec::new(), Err(error)),
            },
        };
        let refreshed = self.refresh_project_people().await;
        (changes, result.and(refreshed))
    }

    async fn change_owner(
        &self,
        work: ProfileWork,
    ) -> Result<(Vec<OwnerChange>, HashSet<SessionId>, Option<ProfileId>), String> {
        let saved: Arc<HashMap<_, _>> = Arc::new(
            self.saved_chats()
                .await?
                .into_iter()
                .map(|chat| (chat.id.clone(), chat))
                .collect(),
        );
        let people = self.profiles.snapshot();
        let parents = self.workbench_parents()?;
        // Selecting the chats and updating the registry share one state turn, so
        // a sub-agent spawned meanwhile inherits the old or the new owner whole.
        self.state
            .with(move |state| {
                if let ProfileWork::SaveClosed(change) = &work
                    && !state.registry.settle_owner_change(change)
                {
                    return Ok((Vec::new(), HashSet::new(), None));
                }
                let forest = ChatForest::new(state.registry.live_chats(), saved);
                let OwnershipChange { chats, owner } =
                    select_change(&forest, &work, &people, &parents)?;
                let mut changes = Vec::new();
                let mut sessions = HashSet::new();
                for chat in chats {
                    match chat {
                        ChatRef::Agent { agent_id } => {
                            changes.extend(state.registry.change_owner(&agent_id, owner.clone()));
                        }
                        ChatRef::Session { session_id } => {
                            sessions.insert(session_id);
                        }
                    }
                }
                state.registry.supersede_owner_changes(&sessions);
                Ok((changes, sessions, owner))
            })
            .await
    }

    async fn save_session_owners(
        &self,
        sessions: HashSet<SessionId>,
        owner: Option<ProfileId>,
    ) -> WorkResult {
        if sessions.is_empty() {
            return Ok(());
        }
        let store = self
            .state
            .with(|state| Arc::clone(&state.session_store))
            .await;
        let sessions = sessions.into_iter().collect::<Vec<_>>();
        store
            .call(move |store| store.set_owner(&sessions, owner))
            .await
            .map_err(unsaved)?;
        self.fan_out_session_lists()
            .await
            .map_err(|error| error.message)
    }

    /// Runs detached: a starting agent answers only once its session exists.
    async fn settle_owner_changes(self, changes: Vec<OwnerChange>) -> WorkResult {
        let settled = futures_util::future::join_all(
            changes
                .into_iter()
                .map(|change| self.settle_owner_change(change)),
        )
        .await;
        // History lists live chats too.
        let listed = self
            .fan_out_session_lists()
            .await
            .map_err(|error| error.message);
        settled.into_iter().collect::<WorkResult>().and(listed)
    }

    async fn settle_owner_change(&self, mut change: OwnerChange) -> WorkResult {
        let Ok(saved) = (&mut change.saved).await else {
            return self
                .profile_work(ProfileWork::SaveClosed(Box::new(change)))
                .await;
        };
        self.state
            .with(move |state| {
                state.registry.settle_owner_change(&change);
                if let Err(error) = saved {
                    // The agent keeps its old owner, so its project may lose
                    // the person again.
                    request_project_people(state);
                    return Err(unsaved(error));
                }
                fan_out_unattached_agent_frame(
                    state,
                    &change.agent_id,
                    FrameKind::AgentOwnerChanged,
                    &protocol::AgentOwnerChangedPayload {
                        agent_id: change.agent_id.clone(),
                        owner: change.handle.snapshot().owner,
                    },
                )
            })
            .await
    }

    fn workbench_parents(&self) -> Result<HashMap<ProjectId, ProjectId>, String> {
        Ok(self
            .project_catalog
            .list()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|project| Some((project.id.clone(), project.parent_project_id()?.clone())))
            .collect())
    }

    async fn refresh_project_people(&self) -> Result<(), String> {
        let people = self.profiles.snapshot().people;
        let mut projects: BTreeMap<ProjectId, BTreeSet<ProfileId>> = BTreeMap::new();
        if !people.is_empty() {
            let saved = self.saved_chats().await?;
            let live = self
                .state
                .with(|state| {
                    state
                        .registry
                        .live_chats()
                        .into_iter()
                        .filter_map(|chat| Some((chat.start.project_id?, chat.owner?)))
                        .collect::<Vec<_>>()
                })
                .await;
            let creators = people
                .project_creators()
                .map(|(project, creator)| (project.clone(), creator.clone()));
            let involved = saved
                .into_iter()
                .filter_map(|chat| Some((chat.project_id?, chat.owner?)))
                .chain(live)
                .chain(creators)
                .filter(|(_, person)| people.contains(person));
            let parents = self.workbench_parents()?;
            for (project, person) in involved {
                if self.project_catalog.get(&project).is_none() {
                    continue;
                }
                if let Some(parent) = parents.get(&project) {
                    projects
                        .entry(parent.clone())
                        .or_default()
                        .insert(person.clone());
                }
                projects.entry(project).or_default().insert(person);
            }
        }
        let project_people = projects
            .into_iter()
            .map(|(project_id, people)| ProjectPeople {
                project_id,
                people: people.into_iter().collect(),
            })
            .collect();
        self.state
            .with(move |state| {
                state.project_people = project_people;
                fan_out_profiles(state);
            })
            .await;
        Ok(())
    }
}

pub(super) fn profiles_state(state: &HostState, device: Option<&ConnectedDevice>) -> ProfilesState {
    let ProfilesSnapshot { people, load_error } = state.profiles.snapshot();
    ProfilesState {
        profiles: people.people(),
        membership: device.and_then(|device| people.membership(&device.key())),
        project_people: state.project_people.clone(),
        load_error,
    }
}

fn fan_out_profiles(state: &mut HostState) {
    let updates = state
        .host_streams
        .iter()
        .filter_map(|(path, subscriber)| {
            let next = profiles_state(state, subscriber.device.as_ref());
            (next != subscriber.last_profiles).then(|| (path.clone(), next))
        })
        .collect::<Vec<_>>();
    for (path, next) in updates {
        let Some(subscriber) = state.host_streams.get_mut(&path) else {
            continue;
        };
        let payload = serde_json::to_value(&next)
            .expect("failed to serialize ProfilesState payload for host stream fanout");
        subscriber.last_profiles = next;
        if emit_or_queue_host_frame(subscriber, FrameKind::ProfilesState, payload).is_err() {
            state.host_streams.remove(&path);
            state.agent_visibility.remove_host_stream(&path);
        }
    }
}

/// Sends a live agent's change to the clients that know the agent but have not
/// attached its stream. Attached clients receive it there, in order.
pub(super) fn fan_out_unattached_agent_frame<T: serde::Serialize>(
    state: &mut HostState,
    agent_id: &AgentId,
    kind: FrameKind,
    payload: &T,
) -> Result<(), String> {
    let payload = serde_json::to_value(payload).map_err(|error| error.to_string())?;
    let prefix = format!("/agent/{agent_id}/");
    let mut dead_paths = Vec::new();
    for (path, subscriber) in state.host_streams.iter_mut() {
        let Some(stream) = subscriber
            .known_agent_streams
            .iter()
            .find(|stream| stream.0.starts_with(&prefix))
        else {
            continue;
        };
        if subscriber.attached_agent_streams.contains(stream) {
            continue;
        }
        if emit_or_queue_host_frame(subscriber, kind, payload.clone()).is_err() {
            dead_paths.push(path.clone());
        }
    }
    for path in dead_paths {
        state.host_streams.remove(&path);
        state.agent_visibility.remove_host_stream(&path);
    }
    Ok(())
}

/// Queues project people for recomputation after live chats or projects change.
pub(super) fn request_project_people(state: &HostState) {
    if state.profiles.snapshot().people.is_empty() {
        return;
    }
    let _ = state.profile_work.send(ProfileWorkRequest {
        work: ProfileWork::RefreshProjectPeople,
        reply: None,
    });
}

pub(super) fn forget_project(state: &HostState, project_id: ProjectId) {
    if state.profiles.snapshot().people.is_empty() {
        return;
    }
    let _ = state.profile_work.send(ProfileWorkRequest {
        work: ProfileWork::ForgetProject(project_id),
        reply: None,
    });
}

async fn handle_profile_work(
    host: HostHandle,
    ProfileWorkRequest { work, reply }: ProfileWorkRequest,
) {
    let (changes, result) = host.run_profile_work(work).await;
    if changes.is_empty() {
        ProfileWorkRequest::answer(reply, result);
        return;
    }
    tokio::spawn(async move {
        let settled = host.settle_owner_changes(changes).await;
        ProfileWorkRequest::answer(reply, result.and(settled));
    });
}

/// One owner orders every ownership change, so the last request wins on both
/// the live agent and its saved record.
pub(super) fn start_profile_work(
    host: WeakHostHandle,
    mut requests: mpsc::UnboundedReceiver<ProfileWorkRequest>,
) -> Result<(), String> {
    let worker = async move {
        // A crash between deleting a person and releasing their chats leaves
        // chats owned by nobody on this host. An unreadable profile file is not
        // that: its owners must survive the repair.
        let startup = host.upgrade().map(|host| {
            let profiles = host.profiles.snapshot();
            let work = if profiles.load_error.is_none() {
                ProfileWork::ReleaseDeletedOwners
            } else {
                ProfileWork::RefreshProjectPeople
            };
            (host, work)
        });
        if let Some((host, work)) = startup {
            handle_profile_work(host, ProfileWorkRequest { work, reply: None }).await;
        }
        while let Some(request) = requests.recv().await {
            let Some(host) = host.upgrade() else { break };
            handle_profile_work(host, request).await;
        }
    };
    crate::project_stream::spawn_project_task(worker).map(|_| ())
}
