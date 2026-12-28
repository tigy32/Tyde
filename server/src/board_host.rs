use super::*;
use crate::board::BoardCaller;
use protocol::{
    BoardCommandPayload, BoardErrorCode, BoardErrorPayload, BoardReadPayload, BoardStatePayload,
};

pub(super) struct BoardRequest {
    command: BoardCommandPayload,
    caller: BoardCaller,
    reply: BoardReply,
}

enum BoardReply {
    Client(Stream),
    Caller(oneshot::Sender<Result<BoardStatePayload, BoardErrorPayload>>),
}

fn board_stopped(project_id: ProjectId) -> BoardErrorPayload {
    BoardErrorPayload {
        project_id,
        code: BoardErrorCode::Storage,
        message: "Board publication stopped".into(),
    }
}

impl HostHandle {
    pub(crate) async fn subscribe_board_membership_changes(&self) -> watch::Receiver<()> {
        self.state
            .with(|state| state.board_membership_changes.subscribe())
            .await
    }

    pub(crate) async fn board_membership_snapshot(
        &self,
        caller: &AgentId,
        project: &ProjectId,
        input: &protocol::AwaitBoardInput,
    ) -> Result<protocol::AwaitBoardResult, String> {
        if self.board_caller_project(caller).await?.as_ref() != Some(project) {
            return Err("board await caller changed project or is no longer active".into());
        }
        let board = self
            .board_command(
                BoardCommandPayload::Read(BoardReadPayload {
                    project_id: project.clone(),
                }),
                BoardCaller::Agent(caller.clone()),
            )
            .await
            .map_err(|error| error.message)?;
        if !board.customized {
            return Err("board tools are not enabled until lanes are edited".into());
        }
        if let protocol::BoardMembershipScope::Lane { lane_id } = &input.scope
            && !board.lanes.iter().any(|lane| &lane.id == lane_id)
        {
            return Err("watched board lane no longer exists".into());
        }
        let mut members = Vec::new();
        for card in &board.cards {
            let included = match &input.scope {
                protocol::BoardMembershipScope::Board => true,
                protocol::BoardMembershipScope::Lane { lane_id } => {
                    let location = match &card.location {
                        protocol::BoardLocation::Parent { card_id } => {
                            &board
                                .cards
                                .iter()
                                .find(|parent| &parent.id == card_id)
                                .ok_or("nested board card has no parent")?
                                .location
                        }
                        location => location,
                    };
                    match location {
                        protocol::BoardLocation::Lane {
                            project_id,
                            lane_id: current,
                        } => project_id == project && current == lane_id,
                        protocol::BoardLocation::Parent { .. } => {
                            return Err("board nesting exceeds one level".into());
                        }
                    }
                }
            };
            if included {
                members.push(card.id.clone());
            }
        }
        members.sort_by(|a, b| a.0.cmp(&b.0));
        let previous: HashSet<_> = input.members.iter().collect();
        let current: HashSet<_> = members.iter().collect();
        let added = members
            .iter()
            .filter(|id| !previous.contains(id))
            .cloned()
            .collect();
        let mut removed: Vec<_> = input
            .members
            .iter()
            .filter(|id| !current.contains(id))
            .cloned()
            .collect();
        removed.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(protocol::AwaitBoardResult {
            project_id: project.clone(),
            scope: input.scope.clone(),
            members,
            added,
            removed,
        })
    }
    pub(crate) async fn project_guidance(
        &self,
    ) -> Result<crate::agent::customization::ProjectGuidance, String> {
        let board = self.state.with(|state| state.board.clone()).await;
        let board_sections = board.sections().await?;
        let workbench_parents = self
            .project_catalog
            .list()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|project| {
                let parent = project.parent_project_id()?.clone();
                Some((project.id, parent))
            })
            .collect();
        Ok(crate::agent::customization::ProjectGuidance {
            board_sections,
            workbench_parents,
        })
    }
    pub(crate) async fn board_caller_project(
        &self,
        caller: &AgentId,
    ) -> Result<Option<ProjectId>, String> {
        let start = self
            .agent_handle(caller)
            .await
            .ok_or("board caller is not active")?
            .snapshot();
        if start.parent_agent_id.is_some() {
            return Ok(None);
        }
        let Some(id) = start.project_id else {
            return Ok(None);
        };
        let project = self
            .project_catalog
            .get(&id)
            .ok_or("board project not found")?;
        Ok(Some(
            project.parent_project_id().cloned().unwrap_or(project.id),
        ))
    }
    pub(crate) async fn board_tool_allowed(
        &self,
        caller: &AgentId,
        tool: &str,
    ) -> Result<bool, String> {
        let Some(id) = self.board_caller_project(caller).await? else {
            return Ok(false);
        };
        match tool {
            "tyde_board_lanes" => Ok(self.tyde_permissions_for_caller(Some(caller)).await?
                != protocol::AgentTydePermissions::Agent),
            "tyde_board_read" | "tyde_board_move" | "tyde_await_board" => {
                let board = self.state.with(|state| state.board.clone()).await;
                board.customized(id).await
            }
            _ => Ok(true),
        }
    }

    pub(crate) async fn board_command(
        &self,
        command: BoardCommandPayload,
        caller: BoardCaller,
    ) -> Result<BoardStatePayload, BoardErrorPayload> {
        let project_id = crate::board::command_project(&command).clone();
        let (reply, result) = oneshot::channel();
        let queue = self.state.with(|state| state.board_requests.clone()).await;
        queue
            .send(BoardRequest {
                command,
                caller,
                reply: BoardReply::Caller(reply),
            })
            .await
            .map_err(|_| board_stopped(project_id.clone()))?;
        result.await.map_err(|_| board_stopped(project_id))?
    }

    pub(crate) async fn admit_client_board_command(
        &self,
        command: BoardCommandPayload,
        output: Stream,
    ) -> Result<(), BoardErrorPayload> {
        self.state
            .with(move |state| {
                let request = BoardRequest {
                    command,
                    caller: BoardCaller::Client,
                    reply: BoardReply::Client(output),
                };
                match state.board_requests.try_send(request) {
                    Ok(()) => Ok(()),
                    Err(mpsc::error::TrySendError::Closed(request)) => Err(board_stopped(
                        crate::board::command_project(&request.command).clone(),
                    )),
                    Err(mpsc::error::TrySendError::Full(request)) => Err(BoardErrorPayload {
                        project_id: crate::board::command_project(&request.command).clone(),
                        code: BoardErrorCode::Storage,
                        message: "Board command queue is full".into(),
                    }),
                }
            })
            .await
    }

    async fn handle_board_request(&self, request: BoardRequest) {
        let subscriber = match &request.reply {
            BoardReply::Client(output) => Some(output.path().clone()),
            BoardReply::Caller(reply) if reply.is_closed() => return,
            BoardReply::Caller(_) => None,
        };
        let mutation = !matches!(request.command, BoardCommandPayload::Read(_));
        let result = self
            .apply_board_command(request.command, request.caller, subscriber)
            .await;
        if mutation && result.is_ok() {
            self.publish_agent_lanes().await;
        }
        match request.reply {
            BoardReply::Caller(reply) => {
                let _ = reply.send(result);
            }
            BoardReply::Client(output) => {
                if let Err(error) = result {
                    match serde_json::to_value(error) {
                        Ok(payload) => {
                            let _ = output.send_value(FrameKind::BoardError, payload);
                        }
                        Err(error) => {
                            tracing::error!(%error, "Cannot encode board command failure")
                        }
                    }
                }
            }
        }
    }

    async fn publish_agent_lanes(&self) {
        let board = self.state.with(|state| state.board.clone()).await;
        let next = match board.agent_lanes().await {
            Ok(next) => next,
            Err(error) => {
                tracing::error!(%error, "Cannot read agent lanes");
                protocol::AgentLanes {
                    error: Some(error),
                    ..Default::default()
                }
            }
        };
        let payload = match serde_json::to_value(&next) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::error!(%error, "Cannot encode agent lanes");
                return;
            }
        };
        self.state
            .with(move |state| {
                if state.agent_lanes == next {
                    return;
                }
                state.agent_lanes = next;
                state.host_streams.retain(|_, subscriber| {
                    emit_or_queue_host_frame(subscriber, FrameKind::AgentLanes, payload.clone())
                        .is_ok()
                });
            })
            .await;
    }

    async fn apply_board_command(
        &self,
        mut command: BoardCommandPayload,
        caller: BoardCaller,
        subscriber: Option<StreamPath>,
    ) -> Result<BoardStatePayload, BoardErrorPayload> {
        let requested = crate::board::command_project(&command).clone();
        let error_project = requested.clone();
        let fail = move |code, message: String| BoardErrorPayload {
            project_id: error_project.clone(),
            code,
            message,
        };
        let project = self
            .project_catalog
            .get(&requested)
            .ok_or_else(|| fail(BoardErrorCode::NotFound, "project not found".into()))?;
        let mutation = !matches!(command, BoardCommandPayload::Read(_));
        // An internal refresh can be part of the delete operation itself
        // (settling a closing agent). Explicit commands must exclude removal.
        let _binding = if !matches!(caller, BoardCaller::Refresh) {
            Some(
                self.project_catalog
                    .reserve_lifetime(requested)
                    .await
                    .map_err(|message| fail(BoardErrorCode::InvalidInput, message))?,
            )
        } else {
            None
        };
        let canonical = project.parent_project_id().cloned().unwrap_or(project.id);
        match &mut command {
            BoardCommandPayload::Read(p) => p.project_id = canonical.clone(),
            BoardCommandPayload::Move(p) => p.project_id = canonical.clone(),
            BoardCommandPayload::Lanes(p) => p.project_id = canonical.clone(),
            BoardCommandPayload::Remove { project_id, .. } => *project_id = canonical.clone(),
        }
        let board = self
            .state
            .with(move |state| {
                if let Some(stream) = subscriber
                    && state.host_streams.contains_key(&stream)
                {
                    // Re-arm even an unchanged response in command order.
                    state
                        .board_subscriptions
                        .entry(stream)
                        .or_default()
                        .insert(canonical, None);
                }
                state.board.clone()
            })
            .await;
        let result = board.apply(command, caller).await?;
        let payload = serde_json::to_value(&result)
            .map_err(|error| fail(BoardErrorCode::Storage, error.to_string()))?;
        let catalog = self.project_catalog.clone();
        self.state
            .with(move |state| {
                if catalog.get(&result.project_id).is_none() {
                    return Err(fail(BoardErrorCode::NotFound, "project removed".into()));
                }
                let keep_working = keep_working_agents(&result);
                state.lane_keep_working.send_if_modified(|projects| {
                    if projects
                        .get(&result.project_id)
                        .map_or(keep_working.is_empty(), |agents| agents == &keep_working)
                    {
                        return false;
                    }
                    if keep_working.is_empty() {
                        projects.remove(&result.project_id);
                    } else {
                        projects.insert(result.project_id.clone(), keep_working);
                    }
                    true
                });
                if mutation {
                    state.board_membership_changes.send_replace(());
                }
                state.host_streams.retain(|path, subscriber| {
                    let Some(published) = state
                        .board_subscriptions
                        .get_mut(path)
                        .and_then(|projects| projects.get_mut(&result.project_id))
                    else {
                        return true;
                    };
                    if published.as_ref() == Some(&payload) {
                        return true;
                    }
                    *published = Some(payload.clone());
                    emit_or_queue_host_frame(subscriber, FrameKind::BoardState, payload.clone())
                        .is_ok()
                });
                Ok(result)
            })
            .await
    }
}

pub(super) fn start_live_updates(
    host: WeakHostHandle,
    mut requests: mpsc::Receiver<BoardRequest>,
    mut agents: watch::Receiver<crate::agent_control_mcp::AgentControlDiscoveryCatalog>,
) -> Result<(), String> {
    use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
    fn changed(
        mut start: watch::Receiver<AgentStartPayload>,
    ) -> futures_util::future::BoxFuture<'static, Option<watch::Receiver<AgentStartPayload>>> {
        async move {
            start.changed().await.ok()?;
            start.borrow_and_update();
            Some(start)
        }
        .boxed()
    }
    let worker = async move {
        let mut starts = FuturesUnordered::new();
        loop {
            // Only this worker orders board commits and publication. Waiting on
            // session storage must not suspend the host-state owner.
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { break };
                    let Some(host) = host.upgrade() else { break };
                    host.handle_board_request(request).await;
                    continue;
                }
                result = agents.changed() => {
                    if result.is_err() { break; }
                    starts = FuturesUnordered::new();
                    for entry in agents.borrow_and_update().values() {
                        let mut start = entry.start.clone();
                        start.borrow_and_update();
                        starts.push(changed(start));
                    }
                }
                result = starts.next(), if !starts.is_empty() => {
                    if let Some(Some(start)) = result { starts.push(changed(start)); }
                }
            }
            let Some(host) = host.upgrade() else {
                break;
            };
            // When agents start, stop or change project, boards with a
            // keep-working lane are read so lane placement reaches agents
            // nobody is watching. Status-only changes cannot move a card.
            let board = host.state.with(|state| state.board.clone()).await;
            let keep_working_projects = board.keep_working_projects().await;

            let projects = host
                .state
                .with(move |state| {
                    state.board_membership_changes.send_replace(());
                    super::profiles_host::request_project_people(state);
                    let mut projects = state
                        .board_subscriptions
                        .values()
                        .flat_map(|projects| projects.keys())
                        .cloned()
                        .collect::<HashSet<_>>();
                    match keep_working_projects {
                        Ok(ids) => projects.extend(ids),
                        Err(error) => tracing::error!(%error, "Cannot list keep-working boards"),
                    }
                    projects.extend(state.lane_keep_working.borrow().keys().cloned());
                    projects
                })
                .await;
            for project_id in projects {
                if let Err(error) = host
                    .apply_board_command(
                        BoardCommandPayload::Read(BoardReadPayload { project_id }),
                        BoardCaller::Refresh,
                        None,
                    )
                    .await
                {
                    tracing::error!(code = ?error.code, "Cannot publish board state");
                    let failed_project = error.project_id.clone();
                    match serde_json::to_value(error) {
                        Ok(payload) => {
                            host.state
                                .with(move |state| {
                                    state.host_streams.retain(|path, subscriber| {
                                        if state.board_subscriptions.get_mut(path).is_some_and(
                                            |projects| projects.remove(&failed_project).is_some(),
                                        ) {
                                            emit_or_queue_host_frame(
                                                subscriber,
                                                FrameKind::BoardError,
                                                payload.clone(),
                                            )
                                            .is_ok()
                                        } else {
                                            true
                                        }
                                    });
                                })
                                .await
                        }
                        Err(error) => {
                            tracing::error!(%error,"Cannot encode board subscription failure")
                        }
                    }
                }
            }
            host.publish_agent_lanes().await;
        }
    };
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(worker);
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot create board publication runtime: {error}"))?;
    std::thread::Builder::new()
        .name("tyde-board-publication".into())
        .spawn(move || runtime.block_on(worker))
        .map_err(|error| format!("cannot start board publication actor: {error}"))?;
    Ok(())
}

fn keep_working_agents(board: &BoardStatePayload) -> HashMap<AgentId, String> {
    board
        .cards
        .iter()
        .filter_map(|card| {
            let location = match &card.location {
                protocol::BoardLocation::Parent { card_id } => {
                    &board
                        .cards
                        .iter()
                        .find(|parent| &parent.id == card_id)?
                        .location
                }
                location => location,
            };
            let protocol::BoardLocation::Lane { lane_id, .. } = location else {
                return None;
            };
            let lane = board
                .lanes
                .iter()
                .find(|lane| &lane.id == lane_id && lane.keep_working)?;
            Some((card.agent_id.clone(), lane.name.clone()))
        })
        .collect()
}
