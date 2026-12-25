//! People on each host, as this device sees them. The host's snapshot is the
//! only source: a device that joined nobody gets neutral answers, so its own
//! settings keep applying.

use leptos::prelude::*;
use protocol::{
    AgentAnnotationTarget, AgentPinsSnapshot, AgentPinsUpdate, AgentsSidebarPreferences, ChatRef,
    FrameKind, HostFilterId, ProfileCommandPayload, ProfileView, ProfileViewUpdate, ProfilesState,
    SidebarFolder,
};
use wasm_bindgen_futures::spawn_local;

use crate::components::agent_monitor_view::agent_annotation_target;
use crate::state::{AgentInfo, AppState, ProjectInfo, sort_project_infos};

fn target_host(target: &AgentAnnotationTarget) -> &str {
    match target {
        AgentAnnotationTarget::Session { host_id, .. }
        | AgentAnnotationTarget::TransientAgent { host_id, .. } => &host_id.0,
    }
}

impl AppState {
    pub fn with_profiles<T>(&self, host_id: &str, read: impl FnOnce(&ProfilesState) -> T) -> T {
        self.profiles_by_host
            .with(|hosts| match hosts.get(host_id) {
                Some(profiles) => read(profiles),
                None => read(&ProfilesState::default()),
            })
    }

    pub fn joined_host(&self, host_id: &str) -> bool {
        self.with_profiles(host_id, |profiles| profiles.membership.is_some())
    }

    /// One set of sidebar switches serves the whole window, so the first joined
    /// host provides it.
    pub fn sidebar_profile_host(&self) -> Option<String> {
        self.configured_hosts.with(|hosts| {
            hosts
                .iter()
                .find(|host| self.joined_host(&host.id))
                .map(|host| host.id.clone())
        })
    }

    pub fn shown_person_name(&self, host_id: &str) -> Memo<Option<String>> {
        let (state, host_id) = (self.clone(), host_id.to_owned());
        Memo::new(move |_| {
            state.with_profiles(&host_id, |profiles| {
                let person = profiles.profile(profiles.shown_person()?)?;
                Some(person.name.clone())
            })
        })
    }

    pub fn sort_projects(&self, projects: &mut [ProjectInfo]) {
        self.profiles_by_host
            .with_untracked(|profiles| sort_project_infos(projects, profiles));
    }

    pub fn apply_profiles(&self, host_id: &str, next: ProfilesState) {
        let order = |profiles: Option<&ProfilesState>| {
            profiles
                .and_then(ProfilesState::view)
                .map(|view| view.project_order.clone())
                .unwrap_or_default()
        };
        let reordered = self
            .profiles_by_host
            .with_untracked(|hosts| order(hosts.get(host_id)) != order(Some(&next)));
        self.profiles_by_host.update(|hosts| {
            hosts.insert(host_id.to_owned(), next);
        });
        if reordered {
            self.projects
                .update(|projects| self.sort_projects(projects));
        }
        if self.sidebar_profile_host().as_deref() == Some(host_id) {
            self.pending_agents_view_overlay
                .update(|overlay| overlay.sidebar = None);
        }
    }

    /// This device's own pins, with a joined host's replaced by the person's.
    pub fn effective_pins(&self) -> AgentPinsSnapshot {
        self.profiles_by_host.with(|hosts| {
            let view = |host_id: &str| hosts.get(host_id).and_then(ProfilesState::view);
            let own = self.agents_view_preferences.with(|snapshot| {
                snapshot
                    .pins
                    .pinned
                    .iter()
                    .filter(|target| view(target_host(target)).is_none())
                    .cloned()
                    .collect::<Vec<_>>()
            });
            let personal = hosts.keys().flat_map(|host_id| {
                view(host_id)
                    .into_iter()
                    .flat_map(|view| &view.pins)
                    .map(|session_id| AgentAnnotationTarget::Session {
                        host_id: HostFilterId(host_id.clone()),
                        session_id: session_id.clone(),
                    })
            });
            AgentPinsSnapshot {
                pinned: own.into_iter().chain(personal).collect(),
            }
        })
    }

    pub fn is_pinned(&self, agent: &AgentInfo) -> bool {
        self.with_profiles(&agent.host_id, |profiles| {
            profiles.view().map(|view| {
                agent
                    .session_id
                    .as_ref()
                    .is_some_and(|session_id| view.pins.contains(session_id))
            })
        })
        .unwrap_or_else(|| {
            let target = agent_annotation_target(agent);
            self.agents_view_preferences
                .with(|snapshot| snapshot.pins.pinned.contains(&target))
        })
    }

    /// Hands a pin change to the person's saved view. Returns it unchanged when
    /// this device did not join that host.
    pub fn save_personal_pin(&self, update: AgentPinsUpdate) -> Option<AgentPinsUpdate> {
        let (target, pinned) = match &update {
            AgentPinsUpdate::Pin { target } => (target, true),
            AgentPinsUpdate::Unpin { target } => (target, false),
        };
        let host_id = target_host(target).to_owned();
        if !untrack(|| self.joined_host(&host_id)) {
            return Some(update);
        }
        let chat = match target {
            AgentAnnotationTarget::Session { session_id, .. } => ChatRef::Session {
                session_id: session_id.clone(),
            },
            AgentAnnotationTarget::TransientAgent { agent_id, .. } => ChatRef::Agent {
                agent_id: agent_id.clone(),
            },
        };
        self.change_view(&host_id, ProfileViewUpdate::SetPinned { chat, pinned });
        None
    }

    /// The settings a new person starts from when this device joins them.
    pub fn device_view(&self, host_id: &str, collapsed_folders: Vec<SidebarFolder>) -> ProfileView {
        let sidebar: AgentsSidebarPreferences =
            untrack(|| self.effective_agents_sidebar_preferences());
        let pins = self.agents_view_preferences.with_untracked(|snapshot| {
            snapshot
                .pins
                .pinned
                .iter()
                .filter_map(|target| match target {
                    AgentAnnotationTarget::Session {
                        host_id: host,
                        session_id,
                    } if host.0 == host_id => Some(session_id.clone()),
                    _ => None,
                })
                .collect()
        });
        ProfileView {
            pins,
            collapsed_folders,
            sidebar,
            ..Default::default()
        }
    }

    pub fn change_view(&self, host_id: &str, update: ProfileViewUpdate) {
        self.profile_command(host_id, ProfileCommandPayload::SetView { update });
    }

    pub fn profile_command(&self, host_id: &str, command: ProfileCommandPayload) {
        let Some(stream) = self.host_stream_untracked(host_id) else {
            crate::components::header::report_user_error(
                "This host is not connected. Reconnect and try again.".to_owned(),
            );
            return;
        };
        let host_id = host_id.to_owned();
        spawn_local(async move {
            // `send_frame` reports its own failure to the user.
            if let Err(error) =
                crate::send::send_frame(&host_id, stream, FrameKind::ProfileCommand, &command).await
            {
                log::error!("failed to send ProfileCommand: {error}");
            }
        });
    }
}

/// Swarm members and the Tychat agent work for the host, not for one person.
pub fn can_be_assigned(agent: &AgentInfo) -> bool {
    !matches!(
        agent.origin,
        protocol::AgentOrigin::SwarmMember | protocol::AgentOrigin::Tychat
    )
}
