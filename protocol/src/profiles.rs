//! People who share a Tyde host. Entirely opt-in: a host starts without
//! profiles, and a device without a membership sees none of this.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::types::{AgentId, AgentsSidebarPreferences, BoardLaneId, Project, ProjectId, SessionId};

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct ProfileId(pub String);

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Permanent identity a client installation generates for itself. It groups a
/// device's connections; it is not a credential.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientDeviceId(pub String);

/// Sent in `Hello` by clients that have no paired identity. A paired phone is
/// identified by its pairing instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDevice {
    pub id: ClientDeviceId,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileColor {
    Teal,
    Purple,
    Amber,
    Blue,
    Rose,
    Green,
    Orange,
    Slate,
}

impl ProfileColor {
    pub const ALL: [Self; 8] = [
        Self::Teal,
        Self::Purple,
        Self::Amber,
        Self::Blue,
        Self::Rose,
        Self::Green,
        Self::Orange,
        Self::Slate,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Teal => "Teal",
            Self::Purple => "Purple",
            Self::Amber => "Amber",
            Self::Blue => "Blue",
            Self::Rose => "Rose",
            Self::Green => "Green",
            Self::Orange => "Orange",
            Self::Slate => "Slate",
        }
    }

    /// Background that keeps white initials readable in every theme.
    pub const fn hex(self) -> &'static str {
        match self {
            Self::Teal => "#287a6d",
            Self::Purple => "#884d99",
            Self::Amber => "#8a6414",
            Self::Blue => "#2f69b3",
            Self::Rose => "#b0406a",
            Self::Green => "#3f7a35",
            Self::Orange => "#ad5220",
            Self::Slate => "#5b6675",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    pub color: ProfileColor,
    /// Names of the devices that joined this profile.
    pub devices: Vec<String>,
}

impl Profile {
    pub fn initial(&self) -> String {
        self.name
            .chars()
            .next()
            .map(|first| first.to_uppercase().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeopleFilter {
    #[default]
    Everyone,
    Person {
        profile_id: ProfileId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SidebarFolder {
    Project { project_id: ProjectId },
    NoProject,
    Workbench { project_id: ProjectId },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HiddenLane {
    pub project_id: ProjectId,
    pub lane_id: BoardLaneId,
}

/// View settings that follow a person between their devices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileView {
    #[serde(default)]
    pub people: PeopleFilter,
    #[serde(default)]
    pub hidden_projects: Vec<ProjectId>,
    #[serde(default)]
    pub hidden_lanes: Vec<HiddenLane>,
    /// Top-level projects this person has arranged. Projects missing here
    /// follow in the host's own order.
    #[serde(default)]
    pub project_order: Vec<ProjectId>,
    #[serde(default)]
    pub pins: Vec<SessionId>,
    #[serde(default)]
    pub collapsed_folders: Vec<SidebarFolder>,
    #[serde(default)]
    pub sidebar: AgentsSidebarPreferences,
}

/// One setting per variant, so two devices sharing a profile cannot overwrite
/// each other's unrelated changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileViewUpdate {
    SetPeople {
        people: PeopleFilter,
    },
    SetProjectHidden {
        project_id: ProjectId,
        hidden: bool,
    },
    SetLaneHidden {
        lane: HiddenLane,
        hidden: bool,
    },
    SetProjectOrder {
        project_ids: Vec<ProjectId>,
    },
    SetPinned {
        chat: ChatRef,
        pinned: bool,
    },
    SetFolderCollapsed {
        folder: SidebarFolder,
        collapsed: bool,
    },
    SetSidebar {
        sidebar: AgentsSidebarPreferences,
    },
}

/// A chat, live or saved.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatRef {
    Agent { agent_id: AgentId },
    Session { session_id: SessionId },
}

/// The profile this connection's device joined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMembership {
    pub profile_id: ProfileId,
    pub view: ProfileView,
}

/// Everyone who created a project or owns a chat in it or its workbenches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPeople {
    pub project_id: ProjectId,
    pub people: Vec<ProfileId>,
}

/// Full snapshot for one connection; it differs only in `membership`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesState {
    pub profiles: Vec<Profile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership: Option<ProfileMembership>,
    #[serde(default)]
    pub project_people: Vec<ProjectPeople>,
    /// Saved profiles could not be read. They are left untouched, and changes
    /// are refused until the file is repaired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

/// Whose chat this is, when a device should show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerMark<'a> {
    Person(&'a Profile),
    Unassigned,
}

/// What a joined device shows. Without a membership every rule is neutral.
impl ProfilesState {
    pub fn profile(&self, id: &ProfileId) -> Option<&Profile> {
        self.profiles.iter().find(|profile| &profile.id == id)
    }

    pub fn view(&self) -> Option<&ProfileView> {
        self.membership.as_ref().map(|membership| &membership.view)
    }

    /// Everyone this device tells apart: nobody unless it joined a person and
    /// someone else uses the host too.
    pub fn people(&self) -> &[Profile] {
        if self.membership.is_some() && self.profiles.len() > 1 {
            &self.profiles
        } else {
            &[]
        }
    }

    pub fn shown_person(&self) -> Option<&ProfileId> {
        match (self.people(), &self.view()?.people) {
            ([], _) | (_, PeopleFilter::Everyone) => None,
            (_, PeopleFilter::Person { profile_id }) => Some(profile_id),
        }
    }

    pub fn shows_chat_of(&self, owner: Option<&ProfileId>) -> bool {
        self.shown_person()
            .is_none_or(|person| owner == Some(person))
    }

    pub fn hides_project(&self, project: &Project) -> bool {
        let top = project.parent_project_id().unwrap_or(&project.id);
        self.view()
            .is_some_and(|view| view.hidden_projects.contains(top))
    }

    /// A project belongs to everyone who created it or has a chat in it.
    pub fn shows_project(&self, project: &Project) -> bool {
        !self.hides_project(project)
            && self.shown_person().is_none_or(|person| {
                self.project_people
                    .iter()
                    .any(|entry| entry.project_id == project.id && entry.people.contains(person))
            })
    }

    /// Your own chats carry no mark.
    pub fn owner_mark(&self, owner: Option<&ProfileId>) -> Option<OwnerMark<'_>> {
        if self.people().is_empty() {
            return None;
        }
        let Some(owner) = owner.and_then(|owner| self.profile(owner)) else {
            return Some(OwnerMark::Unassigned);
        };
        (Some(&owner.id) != self.membership.as_ref().map(|own| &own.profile_id))
            .then_some(OwnerMark::Person(owner))
    }

    /// Sort key for a personal project order; the rest keep the host's order.
    pub fn project_rank(&self, project_id: &ProjectId) -> usize {
        self.view()
            .and_then(|view| view.project_order.iter().position(|id| id == project_id))
            .unwrap_or(usize::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileCommandPayload {
    Create {
        name: String,
    },
    Update {
        profile_id: ProfileId,
        name: String,
        color: ProfileColor,
    },
    Delete {
        profile_id: ProfileId,
    },
    /// Join this device to a profile. `device_view` becomes the profile's view
    /// only when nobody has used the profile yet.
    Join {
        profile_id: ProfileId,
        device_view: ProfileView,
    },
    Leave,
    SetView {
        update: ProfileViewUpdate,
    },
    /// Give a chat and its sub-agents to a person, or leave it unassigned.
    AssignChat {
        chat: ChatRef,
        owner: Option<ProfileId>,
    },
    /// Give every unassigned chat in a project and its workbenches to a person.
    AssignUnassignedChats {
        project_id: ProjectId,
        owner: ProfileId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOwnerChangedPayload {
    pub agent_id: AgentId,
    pub owner: Option<ProfileId>,
}

/// A person as agents see them on the board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRef {
    pub id: ProfileId,
    pub name: String,
}
