//! People on this host, the devices that joined them, and the view each person
//! carries between devices. Chat ownership is saved with the chat instead.

use std::path::{Path, PathBuf};

use protocol::{
    ChatRef, ClientDeviceId, MobileDeviceId, PeopleFilter, Profile, ProfileColor, ProfileId,
    ProfileView, ProfileViewUpdate, ProjectId, SidebarFolder,
};
use serde::{Deserialize, Serialize};

use super::permissions::atomic_write_owner_only;

const PROFILES_VERSION: u32 = 1;
const MAX_NAME_CHARS: usize = 40;

/// The installation on the other end of a connection. A phone is identified by
/// its authenticated pairing, never by an ID it sends.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum DeviceKey {
    Client { id: ClientDeviceId },
    Paired { id: MobileDeviceId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredProfile {
    id: ProfileId,
    name: String,
    color: ProfileColor,
    /// `None` until the first device joins and supplies its own settings.
    view: Option<ProfileView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DeviceBinding {
    device: DeviceKey,
    name: String,
    profile_id: ProfileId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProjectCreator {
    project_id: ProjectId,
    profile_id: ProfileId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profiles {
    version: u32,
    profiles: Vec<StoredProfile>,
    devices: Vec<DeviceBinding>,
    project_creators: Vec<ProjectCreator>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self {
            version: PROFILES_VERSION,
            profiles: Vec::new(),
            devices: Vec::new(),
            project_creators: Vec::new(),
        }
    }
}

fn set_member<T: PartialEq>(items: &mut Vec<T>, item: T, present: bool) {
    let position = items.iter().position(|existing| existing == &item);
    match (position, present) {
        (None, true) => items.push(item),
        (Some(index), false) => {
            items.remove(index);
        }
        (None, false) | (Some(_), true) => {}
    }
}

impl Profiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub(crate) fn contains(&self, id: &ProfileId) -> bool {
        self.profiles.iter().any(|profile| &profile.id == id)
    }

    pub(crate) fn profile_of(&self, device: &DeviceKey) -> Option<&ProfileId> {
        self.devices
            .iter()
            .find(|binding| &binding.device == device)
            .map(|binding| &binding.profile_id)
    }

    pub(crate) fn membership(&self, device: &DeviceKey) -> Option<protocol::ProfileMembership> {
        let profile_id = self.profile_of(device)?;
        let profile = self
            .profiles
            .iter()
            .find(|profile| &profile.id == profile_id)?;
        Some(protocol::ProfileMembership {
            profile_id: profile.id.clone(),
            view: profile.view.clone().unwrap_or_default(),
        })
    }

    pub(crate) fn people(&self) -> Vec<Profile> {
        self.profiles
            .iter()
            .map(|profile| Profile {
                id: profile.id.clone(),
                name: profile.name.clone(),
                color: profile.color,
                devices: self
                    .devices
                    .iter()
                    .filter(|binding| binding.profile_id == profile.id)
                    .map(|binding| binding.name.clone())
                    .collect(),
            })
            .collect()
    }

    pub(crate) fn project_creators(&self) -> impl Iterator<Item = (&ProjectId, &ProfileId)> {
        self.project_creators
            .iter()
            .map(|creator| (&creator.project_id, &creator.profile_id))
    }

    /// Phones that belong to someone other than `owner`. Phones without a
    /// profile are never listed, so they keep every alert.
    pub(crate) fn phones_of_others(&self, owner: &ProfileId) -> Vec<MobileDeviceId> {
        self.devices
            .iter()
            .filter(|binding| &binding.profile_id != owner)
            .filter_map(|binding| match &binding.device {
                DeviceKey::Paired { id } => Some(id.clone()),
                DeviceKey::Client { .. } => None,
            })
            .collect()
    }

    fn validated_name(&self, name: &str, renaming: Option<&ProfileId>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter a name".to_owned());
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(format!("Use a name of at most {MAX_NAME_CHARS} characters"));
        }
        if self.profiles.iter().any(|profile| {
            Some(&profile.id) != renaming && profile.name.to_lowercase() == name.to_lowercase()
        }) {
            return Err(format!("{name} is already on this host"));
        }
        Ok(name.to_owned())
    }

    fn profile_mut(&mut self, id: &ProfileId) -> Result<&mut StoredProfile, String> {
        self.profiles
            .iter_mut()
            .find(|profile| &profile.id == id)
            .ok_or_else(|| "That person is no longer on this host".to_owned())
    }

    fn create(&mut self, name: &str) -> Result<(), String> {
        let name = self.validated_name(name, None)?;
        let color = ProfileColor::ALL
            .into_iter()
            .min_by_key(|color| {
                self.profiles
                    .iter()
                    .filter(|profile| profile.color == *color)
                    .count()
            })
            .expect("profile colors are never empty");
        self.profiles.push(StoredProfile {
            id: ProfileId(uuid::Uuid::new_v4().to_string()),
            name,
            color,
            view: None,
        });
        Ok(())
    }

    fn update(&mut self, id: &ProfileId, name: &str, color: ProfileColor) -> Result<(), String> {
        let name = self.validated_name(name, Some(id))?;
        let profile = self.profile_mut(id)?;
        profile.name = name;
        profile.color = color;
        Ok(())
    }

    fn delete(&mut self, id: &ProfileId) -> Result<(), String> {
        self.profile_mut(id)?;
        self.profiles.retain(|profile| &profile.id != id);
        self.devices.retain(|binding| &binding.profile_id != id);
        self.project_creators
            .retain(|creator| &creator.profile_id != id);
        for view in self
            .profiles
            .iter_mut()
            .filter_map(|profile| profile.view.as_mut())
        {
            if matches!(&view.people, PeopleFilter::Person { profile_id } if profile_id == id) {
                view.people = PeopleFilter::Everyone;
            }
        }
        Ok(())
    }

    fn join(
        &mut self,
        device: DeviceKey,
        name: String,
        profile_id: ProfileId,
        device_view: ProfileView,
    ) -> Result<(), String> {
        let profile = self.profile_mut(&profile_id)?;
        if profile.view.is_none() {
            profile.view = Some(device_view);
        }
        self.devices.retain(|binding| binding.device != device);
        self.devices.push(DeviceBinding {
            device,
            name,
            profile_id,
        });
        Ok(())
    }

    fn set_view(&mut self, id: &ProfileId, update: ProfileViewUpdate) -> Result<(), String> {
        if let ProfileViewUpdate::SetPeople {
            people: PeopleFilter::Person { profile_id },
        } = &update
        {
            self.profile_mut(profile_id)?;
        }
        let view = self.profile_mut(id)?.view.get_or_insert_default();
        match update {
            ProfileViewUpdate::SetPeople { people } => view.people = people,
            ProfileViewUpdate::SetProjectHidden { project_id, hidden } => {
                set_member(&mut view.hidden_projects, project_id, hidden);
            }
            ProfileViewUpdate::SetLaneHidden { lane, hidden } => {
                set_member(&mut view.hidden_lanes, lane, hidden);
            }
            ProfileViewUpdate::SetProjectOrder { project_ids } => view.project_order = project_ids,
            ProfileViewUpdate::SetPinned { chat, pinned } => match chat {
                ChatRef::Session { session_id } => set_member(&mut view.pins, session_id, pinned),
                ChatRef::Agent { .. } => {
                    return Err("Wait until the chat has started before pinning it".to_owned());
                }
            },
            ProfileViewUpdate::SetFolderCollapsed { folder, collapsed } => {
                set_member(&mut view.collapsed_folders, folder, collapsed);
            }
            ProfileViewUpdate::SetSidebar { sidebar } => view.sidebar = sidebar,
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProfilesSnapshot {
    pub(crate) people: std::sync::Arc<Profiles>,
    pub(crate) load_error: Option<String>,
}

struct ProfilesStore {
    path: PathBuf,
    current: ProfilesSnapshot,
}

impl ProfilesStore {
    fn load(path: PathBuf) -> Self {
        let current = match read_profiles(&path) {
            Ok(people) => ProfilesSnapshot {
                people: people.into(),
                load_error: None,
            },
            Err(error) => {
                tracing::error!(%error, "saved profiles are unreadable");
                ProfilesSnapshot {
                    people: Default::default(),
                    load_error: Some(error),
                }
            }
        };
        Self { path, current }
    }

    fn change(
        &mut self,
        apply: impl FnOnce(&mut Profiles) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(error) = &self.current.load_error {
            return Err(error.clone());
        }
        let mut next = Profiles::clone(&self.current.people);
        apply(&mut next)?;
        if next == *self.current.people {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&next)
            .map_err(|error| format!("Cannot encode profiles: {error}"))?;
        atomic_write_owner_only(&self.path, &bytes)?;
        self.current.people = next.into();
        Ok(())
    }
}

fn read_profiles(path: &Path) -> Result<Profiles, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Profiles::default());
        }
        Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
    };
    let profiles: Profiles = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    if profiles.version != PROFILES_VERSION {
        return Err(format!(
            "{} has unsupported version {}",
            path.display(),
            profiles.version
        ));
    }
    Ok(profiles)
}

type ProfilesCall = Box<dyn FnOnce(&mut Profiles) -> Result<(), String> + Send>;

enum ProfilesCommand {
    Change(
        ProfilesCall,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
    Stop(tokio::sync::oneshot::Sender<()>),
}

/// Owns `profiles.json` on its own thread. Readers use the last saved snapshot.
pub(crate) struct ProfilesHandle {
    calls: tokio::sync::mpsc::UnboundedSender<ProfilesCommand>,
    snapshot: tokio::sync::watch::Receiver<ProfilesSnapshot>,
}

impl ProfilesHandle {
    pub(crate) fn spawn(path: PathBuf) -> Result<Self, String> {
        let mut store = ProfilesStore::load(path);
        let (calls, mut inbox) = tokio::sync::mpsc::unbounded_channel();
        let (publish, snapshot) = tokio::sync::watch::channel(store.current.clone());
        std::thread::Builder::new()
            .name("tyde-profiles".into())
            .spawn(move || {
                while let Some(command) = inbox.blocking_recv() {
                    match command {
                        ProfilesCommand::Change(apply, reply) => {
                            let result = store.change(apply);
                            publish.send_replace(store.current.clone());
                            let _ = reply.send(result);
                        }
                        ProfilesCommand::Stop(reply) => {
                            let _ = reply.send(());
                            return;
                        }
                    }
                }
            })
            .map_err(|error| format!("start profiles owner: {error}"))?;
        Ok(Self { calls, snapshot })
    }

    pub(crate) fn snapshot(&self) -> ProfilesSnapshot {
        self.snapshot.borrow().clone()
    }

    pub(crate) fn profile_of(&self, device: Option<&DeviceKey>) -> Option<ProfileId> {
        self.snapshot.borrow().people.profile_of(device?).cloned()
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let (reply, response) = tokio::sync::oneshot::channel();
        self.calls
            .send(ProfilesCommand::Stop(reply))
            .map_err(|_| "profiles owner already stopped".to_owned())?;
        response
            .await
            .map_err(|_| "profiles owner stopped before acknowledgement".to_owned())
    }

    async fn change(
        &self,
        apply: impl FnOnce(&mut Profiles) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let (reply, response) = tokio::sync::oneshot::channel();
        self.calls
            .send(ProfilesCommand::Change(Box::new(apply), reply))
            .map_err(|_| "profiles owner stopped".to_owned())?;
        response
            .await
            .map_err(|_| "profiles owner stopped".to_owned())?
    }

    pub(crate) async fn create(&self, name: String) -> Result<(), String> {
        self.change(move |people| people.create(&name)).await
    }

    pub(crate) async fn update(
        &self,
        id: ProfileId,
        name: String,
        color: ProfileColor,
    ) -> Result<(), String> {
        self.change(move |people| people.update(&id, &name, color))
            .await
    }

    pub(crate) async fn delete(&self, id: ProfileId) -> Result<(), String> {
        self.change(move |people| people.delete(&id)).await
    }

    pub(crate) async fn join(
        &self,
        device: DeviceKey,
        name: String,
        profile_id: ProfileId,
        device_view: ProfileView,
    ) -> Result<(), String> {
        self.change(move |people| people.join(device, name, profile_id, device_view))
            .await
    }

    pub(crate) async fn forget_device(&self, device: DeviceKey) -> Result<(), String> {
        self.change(move |people| {
            people.devices.retain(|binding| binding.device != device);
            Ok(())
        })
        .await
    }

    pub(crate) async fn rename_device(
        &self,
        device: DeviceKey,
        name: String,
    ) -> Result<(), String> {
        self.change(move |people| {
            if let Some(binding) = people
                .devices
                .iter_mut()
                .find(|binding| binding.device == device)
            {
                binding.name = name;
            }
            Ok(())
        })
        .await
    }

    /// `update` names chats by saved session; the host resolves live agents.
    pub(crate) async fn set_view(
        &self,
        id: ProfileId,
        update: ProfileViewUpdate,
    ) -> Result<(), String> {
        self.change(move |people| people.set_view(&id, update))
            .await
    }

    pub(crate) async fn record_project_creator(
        &self,
        project_id: ProjectId,
        profile_id: ProfileId,
    ) -> Result<(), String> {
        self.change(move |people| {
            people.profile_mut(&profile_id)?;
            people.project_creators.push(ProjectCreator {
                project_id,
                profile_id,
            });
            Ok(())
        })
        .await
    }

    pub(crate) async fn forget_project(&self, project_id: ProjectId) -> Result<(), String> {
        self.change(move |people| {
            people
                .project_creators
                .retain(|creator| creator.project_id != project_id);
            for view in people
                .profiles
                .iter_mut()
                .filter_map(|profile| profile.view.as_mut())
            {
                view.hidden_projects.retain(|id| id != &project_id);
                view.project_order.retain(|id| id != &project_id);
                view.hidden_lanes
                    .retain(|lane| lane.project_id != project_id);
                view.collapsed_folders.retain(|folder| match folder {
                    SidebarFolder::Project { project_id: id }
                    | SidebarFolder::Workbench { project_id: id } => id != &project_id,
                    SidebarFolder::NoProject => true,
                });
            }
            Ok(())
        })
        .await
    }
}
