//! People on the paired hosts, as this phone sees them. The host's snapshot is
//! the only source: a phone that joined nobody gets neutral answers, so its own
//! settings keep applying.

use std::collections::HashMap;

use leptos::prelude::*;
use protocol::{
    AgentOrigin, AgentsSidebarPreferences, FrameKind, HiddenLane, OwnerMark, ProfileCommandPayload,
    ProfileId, ProfileView, ProfileViewUpdate, ProfilesState,
};
use wasm_bindgen_futures::spawn_local;

use crate::state::{AgentInfo, AppState, LocalHostId, ProjectInfo, sort_project_infos};

impl AppState {
    pub fn with_profiles<T>(
        &self,
        host: &LocalHostId,
        read: impl FnOnce(&ProfilesState) -> T,
    ) -> T {
        self.profiles_by_host.with(|hosts| match hosts.get(host) {
            Some(profiles) => read(profiles),
            None => read(&ProfilesState::default()),
        })
    }

    pub fn joined_host(&self, host: &LocalHostId) -> bool {
        self.with_profiles(host, |profiles| profiles.membership.is_some())
    }

    pub fn sort_projects(&self, projects: &mut [ProjectInfo]) {
        self.profiles_by_host
            .with_untracked(|profiles| sort_project_infos(projects, profiles));
    }

    pub fn apply_profiles(&self, host: &LocalHostId, next: ProfilesState) {
        let order = |profiles: Option<&ProfilesState>| {
            profiles
                .and_then(ProfilesState::view)
                .map(|view| view.project_order.clone())
                .unwrap_or_default()
        };
        let reordered = self
            .profiles_by_host
            .with_untracked(|hosts| order(hosts.get(host)) != order(Some(&next)));
        self.profiles_by_host.update(|hosts| {
            hosts.insert(host.clone(), next);
        });
        if reordered {
            self.projects
                .update(|projects| self.sort_projects(projects));
        }
    }

    pub fn apply_agent_owner(
        &self,
        host: &LocalHostId,
        agent_id: &protocol::AgentId,
        owner: Option<ProfileId>,
    ) {
        self.agents.update(|agents| {
            if let Some(agent) = agents
                .iter_mut()
                .find(|agent| agent.local_host_id == *host && agent.agent_id == *agent_id)
            {
                agent.owner = owner;
            }
        });
    }

    pub fn apply_agent_parent(
        &self,
        host: &LocalHostId,
        agent_id: &protocol::AgentId,
        parent: protocol::AgentId,
    ) {
        self.agents.update(|agents| {
            if let Some(agent) = agents
                .iter_mut()
                .find(|agent| agent.local_host_id == *host && agent.agent_id == *agent_id)
            {
                agent.parent_agent_id = Some(parent);
            }
        });
    }

    /// The person the active host's lists are filtered to.
    pub fn shown_person_name(&self) -> Option<String> {
        let host = self.active_local_host_id.get()?;
        self.with_profiles(&host, |profiles| {
            let person = profiles.profile(profiles.shown_person()?)?;
            Some(person.name.clone())
        })
    }

    /// `true` for chats the person filter and hidden projects leave visible.
    pub fn shows_agent(&self, agent: &AgentInfo) -> bool {
        self.with_profiles(&agent.local_host_id, |profiles| {
            profiles.shows_chat_of(agent.owner.as_ref())
        }) && !agent
            .project_id
            .as_ref()
            .is_some_and(|project_id| self.hides_project_id(&agent.local_host_id, project_id))
    }

    pub fn hides_project_id(&self, host: &LocalHostId, project_id: &protocol::ProjectId) -> bool {
        self.projects.with(|projects| {
            projects
                .iter()
                .find(|info| info.local_host_id == *host && info.project.id == *project_id)
                .is_some_and(|info| {
                    self.with_profiles(host, |profiles| profiles.hides_project(&info.project))
                })
        })
    }

    /// The settings a new person starts from when this phone joins them.
    pub fn device_view(
        &self,
        host: &LocalHostId,
        sidebar: AgentsSidebarPreferences,
    ) -> ProfileView {
        let hidden_lanes = self.hidden_board_lanes.with_untracked(|projects| {
            projects
                .iter()
                .filter(|(project, _)| project.local_host_id == *host)
                .flat_map(|(project, lanes)| {
                    lanes.iter().map(|lane_id| HiddenLane {
                        project_id: project.project_id.clone(),
                        lane_id: lane_id.clone(),
                    })
                })
                .collect()
        });
        ProfileView {
            hidden_lanes,
            sidebar,
            ..Default::default()
        }
    }

    pub fn change_view(&self, host: &LocalHostId, update: ProfileViewUpdate) {
        self.profile_command(host, ProfileCommandPayload::SetView { update });
    }

    pub fn profile_command(&self, host: &LocalHostId, command: ProfileCommandPayload) {
        let state = self.clone();
        let host = host.clone();
        spawn_local(async move {
            let sent = match state.host_stream_untracked(&host) {
                Some(stream) => {
                    crate::send::send_frame(&host, stream, FrameKind::ProfileCommand, &command)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                }
                None => Err("Host is not connected".to_owned()),
            };
            if let Err(message) = sent {
                log::error!("failed to send ProfileCommand: {message}");
                state.set_command_error(&host, message);
            }
        });
    }
}

pub type ProfilesByHost = HashMap<LocalHostId, ProfilesState>;

/// Swarm members and the Tychat agent work for the host, not for one person.
pub fn can_be_assigned(agent: &AgentInfo) -> bool {
    !matches!(agent.origin, AgentOrigin::SwarmMember | AgentOrigin::Tychat)
}

/// A chat waiting for its owner is not waiting for you.
pub fn awaiting_label(state: &AppState, host: &LocalHostId, owner: Option<&ProfileId>) -> String {
    state.with_profiles(host, |profiles| match profiles.owner_mark(owner) {
        Some(OwnerMark::Person(person)) => format!("Waiting for {}", person.name),
        Some(OwnerMark::Unassigned) | None => "Needs your answer".to_owned(),
    })
}
