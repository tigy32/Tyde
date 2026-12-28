use protocol::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::agent_control_mcp::AgentControlDiscoveryCatalog;
use crate::host::ProjectCatalogHandle;
use crate::store::session::{SessionStore, SessionStoreHandle};

pub(crate) enum BoardCaller {
    Refresh,
    Client,
    Agent(AgentId),
    Editor(AgentId),
}

#[derive(Clone)]
pub(crate) struct BoardHandle {
    store: Arc<SessionStoreHandle>,
    projects: Arc<ProjectCatalogHandle>,
    agents: tokio::sync::watch::Receiver<AgentControlDiscoveryCatalog>,
}

fn storage(error: impl std::fmt::Display) -> String {
    format!("board storage: {error}")
}
fn failure(
    project_id: &ProjectId,
    code: BoardErrorCode,
    message: impl Into<String>,
) -> BoardErrorPayload {
    BoardErrorPayload {
        project_id: project_id.clone(),
        code,
        message: message.into(),
    }
}

pub(crate) fn command_project(command: &BoardCommandPayload) -> &ProjectId {
    match command {
        BoardCommandPayload::Read(p) => &p.project_id,
        BoardCommandPayload::Move(p) => &p.project_id,
        BoardCommandPayload::Lanes(p) => &p.project_id,
        BoardCommandPayload::Remove { project_id, .. } => project_id,
    }
}

pub(crate) fn initialize(store: &SessionStore) -> Result<(), String> {
    store.with_writer(|connection| {
        connection.execute_batch("CREATE TABLE IF NOT EXISTS board_versions (project_id TEXT PRIMARY KEY, version INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS board_lanes (project_id TEXT NOT NULL, id TEXT NOT NULL, record TEXT NOT NULL, PRIMARY KEY(project_id,id));
            CREATE TABLE IF NOT EXISTS board_cards (project_id TEXT NOT NULL, id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, session_id TEXT, record TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS board_cards_project ON board_cards(project_id);
            CREATE UNIQUE INDEX IF NOT EXISTS board_cards_agent ON board_cards(agent_id);
            CREATE UNIQUE INDEX IF NOT EXISTS board_cards_session ON board_cards(session_id);
            CREATE TABLE IF NOT EXISTS board_moves (card_id TEXT NOT NULL, seq INTEGER NOT NULL, record TEXT NOT NULL, PRIMARY KEY(card_id,seq));").map_err(storage)
    })
}

impl BoardHandle {
    pub(crate) fn new(
        store: Arc<SessionStoreHandle>,
        projects: Arc<ProjectCatalogHandle>,
        agents: tokio::sync::watch::Receiver<AgentControlDiscoveryCatalog>,
    ) -> Self {
        Self {
            store,
            projects,
            agents,
        }
    }

    pub(crate) async fn customized(&self, id: ProjectId) -> Result<bool, String> {
        self.store
            .read(move |store| Ok(version(&store.reader()?, &id)? > 0))
            .await
    }

    fn live_cards(&self) -> Result<Vec<(ProjectId, AgentStartPayload)>, String> {
        let mut cards = Vec::new();
        for entry in self.agents.borrow().values() {
            let start = entry.start.borrow().clone();
            if start.parent_agent_id.is_some() || start.origin == AgentOrigin::SwarmMember {
                continue;
            }
            let Some(id) = start.project_id.as_ref() else {
                continue;
            };
            let project = self
                .projects
                .get(id)
                .ok_or("live board card references a missing project")?;
            cards.push((
                project.parent_project_id().cloned().unwrap_or(project.id),
                start,
            ));
        }
        Ok(cards)
    }

    pub(crate) async fn apply(
        &self,
        command: BoardCommandPayload,
        caller: BoardCaller,
    ) -> Result<BoardStatePayload, BoardErrorPayload> {
        let id = command_project(&command).clone();
        let board = self.clone();
        self.store
            .apply_board(move |db| {
                // A flush may have held the writer while agents moved or closed.
                let live = board.live_cards()?;
                apply(db, command, live, caller)
            })
            .await
            .map_err(|error| failure(&id, BoardErrorCode::Storage, error))?
    }

    pub(crate) async fn agent_lanes(&self) -> Result<AgentLanes, String> {
        let board = self.clone();
        self.store
            .apply_board(move |db| {
                let parents = board
                    .agents
                    .borrow()
                    .values()
                    .filter_map(|entry| {
                        let start = entry.start.borrow();
                        Some((start.agent_id.clone(), start.parent_agent_id.clone()?))
                    })
                    .collect();
                agent_lanes(db, board.live_cards()?, &parents)
            })
            .await
    }

    pub(crate) async fn settle_card(
        &self,
        start: AgentStartPayload,
        owner: Option<ProjectId>,
    ) -> Result<(), String> {
        self.store
            .call(move |store| store.with_writer(|db| settle_card(db, start, owner)))
            .await
    }

    pub(crate) async fn keep_working_projects(&self) -> Result<HashSet<ProjectId>, String> {
        self.store
            .read(|store| keep_working_projects(&store.reader()?))
            .await
    }

    pub(crate) async fn sections(&self) -> Result<HashMap<ProjectId, String>, String> {
        self.store.read(|store| sections(&store.reader()?)).await
    }

    pub(crate) async fn rotate(
        &self,
        old: AgentId,
        new: AgentId,
        old_session: SessionId,
        session: SessionId,
        summary: String,
    ) -> Result<(), String> {
        self.store
            .call(move |store| {
                store.with_writer(|db| rotate(db, old, new, old_session, session, summary))
            })
            .await
    }
}

fn settle_card(
    db: &mut Connection,
    start: AgentStartPayload,
    owner: Option<ProjectId>,
) -> Result<(), String> {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    if let Some(owner) = owner {
        reconcile(&tx, &[(owner, start.clone())])?;
    }
    let mut statement = tx
        .prepare("SELECT project_id,record FROM board_cards WHERE agent_id=? OR session_id=?")
        .map_err(storage)?;
    let rows = statement
        .query_map(
            params![start.agent_id.0, start.session_id.as_ref().map(|id| &id.0)],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)?;
    drop(statement);
    for (project, record) in rows {
        let mut card: BoardCard = serde_json::from_str(&record).map_err(storage)?;
        if card.agent_id != start.agent_id
            && !start
                .session_id
                .as_ref()
                .is_some_and(|session| card.session_id.as_ref() == Some(session))
        {
            return Err("board card identity index disagrees with its record".into());
        }
        card.agent_id = start.agent_id.clone();
        card.title = start.name.clone();
        card.session_id = start.session_id.clone();
        persist_card(&tx, &ProjectId(project), &card)?;
    }
    tx.commit().map_err(storage)
}

fn default_lanes() -> Vec<BoardLane> {
    ["Active", "Done"]
        .into_iter()
        .enumerate()
        .map(|(position, name)| BoardLane {
            id: BoardLaneId(format!("default-{}", name.to_lowercase())),
            name: name.into(),
            position: position as u64,
            instructions: None,
            keep_working: false,
        })
        .collect()
}
fn records<T: serde::de::DeserializeOwned>(
    db: &Connection,
    sql: &str,
    id: &str,
) -> Result<Vec<T>, String> {
    let mut statement = db.prepare(sql).map_err(storage)?;
    statement
        .query_map([id], |row| row.get::<_, String>(0))
        .map_err(storage)?
        .map(|row| serde_json::from_str(&row.map_err(storage)?).map_err(storage))
        .collect()
}
fn version(db: &Connection, id: &ProjectId) -> Result<u64, String> {
    let version = db
        .query_row(
            "SELECT version FROM board_versions WHERE project_id=?",
            [&id.0],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(storage)?
        .unwrap_or(0);
    u64::try_from(version).map_err(storage)
}
fn read(
    db: &Connection,
    id: &ProjectId,
    live: Vec<AgentStartPayload>,
) -> Result<BoardStatePayload, String> {
    let version = version(db, id)?;
    let mut lanes: Vec<BoardLane> = records(
        db,
        "SELECT record FROM board_lanes WHERE project_id=?",
        &id.0,
    )?;
    let customized = version > 0;
    if lanes.is_empty() {
        lanes = default_lanes();
    }
    lanes.sort_by_key(|lane| lane.position);
    let mut cards: Vec<BoardCard> = records(
        db,
        "SELECT record FROM board_cards WHERE project_id=?",
        &id.0,
    )?;
    for card in &mut cards {
        if let Some(start) = live.iter().find(|start| start.agent_id == card.agent_id) {
            card.history = records(
                db,
                "SELECT record FROM board_moves WHERE card_id=? ORDER BY seq",
                &card.id.0,
            )?;
            card.title = start.name.clone();
            card.session_id = start.session_id.clone();
        }
    }
    for start in &live {
        if cards.iter().any(|card| card.agent_id == start.agent_id) {
            continue;
        }
        let card_id = identity(db, start)?;
        if !cards.iter().any(|card| card.id == card_id) {
            cards.push(BoardCard {
                retained: false,
                id: card_id,
                agent_id: start.agent_id.clone(),
                session_id: start.session_id.clone(),
                title: start.name.clone(),
                location: BoardLocation::Lane {
                    project_id: id.clone(),
                    lane_id: lanes[0].id.clone(),
                },
                position: 0,
                version: 0,
                history: vec![],
            });
        }
    }
    cards.sort_by(|a, b| a.position.cmp(&b.position).then(a.id.0.cmp(&b.id.0)));
    Ok(BoardStatePayload {
        navigation: Vec::new(),
        live_agents: live,
        project_id: id.clone(),
        version,
        customized,
        lanes,
        cards,
    })
}
fn lane_of(card: &BoardCard, cards: &[BoardCard]) -> Result<BoardLaneId, String> {
    match &card.location {
        BoardLocation::Lane { lane_id, .. } => Ok(lane_id.clone()),
        BoardLocation::Parent { card_id } => match cards
            .iter()
            .find(|parent| &parent.id == card_id)
            .map(|parent| &parent.location)
        {
            Some(BoardLocation::Lane { lane_id, .. }) => Ok(lane_id.clone()),
            _ => Err("board parent must be an ordinary card".into()),
        },
    }
}
fn agent_lanes(
    db: &mut Connection,
    live: Vec<(ProjectId, AgentStartPayload)>,
    parents: &HashMap<AgentId, AgentId>,
) -> Result<AgentLanes, String> {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    reconcile(&tx, &live)?;
    let mut projects: HashMap<ProjectId, Vec<AgentStartPayload>> = HashMap::new();
    for (project, start) in live {
        projects.entry(project).or_default().push(start);
    }
    let mut boards = projects
        .into_iter()
        .map(|(project, live)| Ok(visible(read(&tx, &project, live)?)))
        .collect::<Result<Vec<_>, String>>()?;
    tx.commit().map_err(storage)?;
    // The most detailed board sets the order that the others fit into.
    boards.sort_by(|a, b| {
        (b.lanes.len().cmp(&a.lanes.len())).then_with(|| a.project_id.0.cmp(&b.project_id.0))
    });
    let mut result = AgentLanes::default();
    for board in &boards {
        result.merge_lanes(board.lanes.iter().map(|lane| &lane.name));
        for card in &board.cards {
            let lane_id = lane_of(card, &board.cards)?;
            let lane = board
                .lanes
                .iter()
                .find(|lane| lane.id == lane_id)
                .ok_or("board card is in a missing lane")?;
            result
                .agents
                .insert(card.agent_id.clone(), lane.name.clone());
        }
    }
    for agent in parents.keys() {
        let mut root = agent;
        for _ in 0..parents.len() {
            match parents.get(root) {
                Some(parent) => root = parent,
                None => break,
            }
        }
        if let Some(lane) = result.agents.get(root).cloned() {
            result.agents.insert(agent.clone(), lane);
        }
    }
    Ok(result)
}

fn persist_card(db: &Connection, project: &ProjectId, card: &BoardCard) -> Result<(), String> {
    let mut row = card.clone();
    row.retained = true;
    row.history.clear();
    db.execute("INSERT INTO board_cards(project_id,id,agent_id,session_id,record) VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id,agent_id=excluded.agent_id,session_id=excluded.session_id,record=excluded.record", params![project.0,card.id.0,card.agent_id.0,card.session_id.as_ref().map(|id| &id.0),serde_json::to_string(&row).map_err(storage)?]).map_err(storage)?;
    for movement in &card.history {
        let existing: Option<String> = db
            .query_row(
                "SELECT record FROM board_moves WHERE card_id=? AND seq=?",
                params![card.id.0, i64::try_from(movement.seq).map_err(storage)?],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        if let Some(existing) = existing {
            let existing: BoardMove = serde_json::from_str(&existing).map_err(storage)?;
            if existing != *movement {
                return Err("board move history conflict".into());
            }
            continue;
        }
        db.execute(
            "INSERT INTO board_moves(card_id,seq,record) VALUES(?,?,?)",
            params![
                card.id.0,
                i64::try_from(movement.seq).map_err(storage)?,
                serde_json::to_string(movement).map_err(storage)?
            ],
        )
        .map_err(storage)?;
    }
    Ok(())
}
fn record_move(
    card: &mut BoardCard,
    to: BoardLocation,
    actor: &BoardActor,
    note: Option<String>,
) -> Result<(), String> {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(storage)?
        .as_millis() as u64;
    card.history.push(BoardMove {
        seq: card.version + 1,
        from: card.location.clone(),
        to: to.clone(),
        actor: actor.clone(),
        note,
        at,
    });
    card.retained = true;
    card.version += 1;
    card.location = to;
    Ok(())
}
fn apply(
    db: &mut Connection,
    command: BoardCommandPayload,
    live: Vec<(ProjectId, AgentStartPayload)>,
    caller: BoardCaller,
) -> Result<Result<BoardStatePayload, BoardErrorPayload>, String> {
    let id = command_project(&command).clone();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    reconcile(&tx, &live)?;
    let live = live
        .into_iter()
        .filter_map(|(project, start)| (project == id).then_some(start))
        .collect();
    let mut board = read(&tx, &id, live)?;
    let editor = matches!(caller, BoardCaller::Editor(_));
    let actor = match caller {
        BoardCaller::Client | BoardCaller::Refresh => BoardActor::User,
        BoardCaller::Agent(agent_id) | BoardCaller::Editor(agent_id) => {
            let forbidden =
                |message: &str| Ok(Err(failure(&id, BoardErrorCode::Forbidden, message)));
            let Some(caller) = board
                .live_agents
                .iter()
                .find(|agent| agent.agent_id == agent_id)
            else {
                return forbidden("caller has no top-level card on this board");
            };
            if caller.tyde_permissions == AgentTydePermissions::Agent {
                let own_card = match &command {
                    BoardCommandPayload::Read(_) => true,
                    BoardCommandPayload::Move(p) => board
                        .cards
                        .iter()
                        .any(|card| card.id == p.card_id && card.agent_id == agent_id),
                    _ => false,
                };
                if editor || !own_card {
                    return forbidden("only Orchestrator and Root may edit lanes or other cards");
                }
            }
            let lane_management = editor
                && matches!(
                    command,
                    BoardCommandPayload::Read(_) | BoardCommandPayload::Lanes(_)
                );
            if !board.customized && !lane_management {
                return forbidden("board tools are not enabled until lanes are edited");
            }
            BoardActor::Agent { agent_id }
        }
    };
    let invalid = |message: &str| Ok(Err(failure(&id, BoardErrorCode::InvalidInput, message)));
    match command {
        BoardCommandPayload::Read(_) => {
            tx.commit().map_err(storage)?;
            return Ok(Ok(visible(board)));
        }
        BoardCommandPayload::Lanes(p) => {
            if p.expected_version != board.version {
                return Ok(Err(failure(
                    &id,
                    BoardErrorCode::StaleVersion,
                    "Lanes changed elsewhere. Reopen to edit.",
                )));
            }
            if p.lanes.is_empty() {
                return invalid("A project needs at least one lane");
            }
            let mut names = std::collections::HashSet::new();
            let mut ids = std::collections::HashSet::new();
            let mut positions = std::collections::HashSet::new();
            for lane in &p.lanes {
                if lane.name.trim().is_empty() {
                    return invalid("Lane names can't be blank");
                }
                if !names.insert(lane.name.trim().to_lowercase()) {
                    return invalid("Lane names must be unique");
                }
                if lane.id.0.is_empty()
                    || !ids.insert(lane.id.clone())
                    || !positions.insert(lane.position)
                {
                    return invalid("lane ids and positions must be non-empty and unique");
                }
            }
            let mut lanes = p.lanes;
            for lane in &mut lanes {
                lane.name = lane.name.trim().to_owned();
                if lane
                    .instructions
                    .as_ref()
                    .is_some_and(|text| text.trim().is_empty())
                {
                    lane.instructions = None;
                }
            }
            lanes.sort_by_key(|lane| lane.position);
            if lanes == board.lanes {
                return Ok(Ok(visible(board)));
            }
            for card in &mut board.cards {
                if !card.retained {
                    card.location = BoardLocation::Lane {
                        project_id: id.clone(),
                        lane_id: lanes[0].id.clone(),
                    };
                    continue;
                }
                if let BoardLocation::Lane { lane_id, .. } = &card.location
                    && !ids.contains(lane_id)
                {
                    record_move(
                        card,
                        BoardLocation::Lane {
                            project_id: id.clone(),
                            lane_id: lanes[0].id.clone(),
                        },
                        &actor,
                        None,
                    )?;
                    persist_card(&tx, &id, card)?;
                }
            }
            tx.execute("DELETE FROM board_lanes WHERE project_id=?", [&id.0])
                .map_err(storage)?;
            for lane in &lanes {
                tx.execute(
                    "INSERT INTO board_lanes(project_id,id,record) VALUES(?,?,?)",
                    params![
                        id.0,
                        lane.id.0,
                        serde_json::to_string(lane).map_err(storage)?
                    ],
                )
                .map_err(storage)?;
            }
            board.lanes = lanes;
            board.version += 1;
            board.customized = true;
            tx.execute("INSERT INTO board_versions VALUES(?,?) ON CONFLICT(project_id) DO UPDATE SET version=excluded.version", params![id.0,i64::try_from(board.version).map_err(storage)?]).map_err(storage)?;
        }
        BoardCommandPayload::Move(p) => {
            let Some(index) = board
                .cards
                .iter()
                .position(|card| card.id == p.card_id && is_live(&board, card))
            else {
                return Ok(Err(failure(
                    &id,
                    BoardErrorCode::NotFound,
                    "card not found",
                )));
            };
            if board.cards[index].version != p.expected_version {
                return Ok(Err(failure(
                    &id,
                    BoardErrorCode::StaleVersion,
                    "This card changed elsewhere. Try again.",
                )));
            }
            let location = match p.destination {
                BoardDestination::Lane { name } => {
                    let name = name.trim().to_lowercase();
                    let lane = board
                        .lanes
                        .iter()
                        .find(|lane| lane.name.trim().to_lowercase() == name);
                    let Some(lane) = lane else {
                        return Ok(Err(failure(
                            &id,
                            BoardErrorCode::NotFound,
                            format!(
                                "unknown lane; lanes: {}",
                                board
                                    .lanes
                                    .iter()
                                    .map(|lane| lane.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        )));
                    };
                    BoardLocation::Lane {
                        project_id: id.clone(),
                        lane_id: lane.id.clone(),
                    }
                }
                BoardDestination::Parent { card_id } => {
                    let parent = board.cards.iter().find(|card| card.id == card_id);
                    if !parent.is_some_and(|card| is_live(&board, card)) {
                        return invalid("parent card not found");
                    }
                    // Hidden nesting must not constrain what the board shows: a parent
                    // stored under a closed card and closed children of the moved card
                    // move to the lane they are shown in.
                    let hidden: std::collections::HashSet<BoardCardId> = board
                        .cards
                        .iter()
                        .filter(|card| !is_live(&board, card))
                        .map(|card| card.id.clone())
                        .collect();
                    for nested in 0..board.cards.len() {
                        let card = &board.cards[nested];
                        let BoardLocation::Parent { card_id: under } = &card.location else {
                            continue;
                        };
                        let closed_child = *under == p.card_id && hidden.contains(&card.id);
                        let parent_under_closed = card.id == card_id && hidden.contains(under);
                        if !closed_child && !parent_under_closed {
                            continue;
                        }
                        let lane = BoardLocation::Lane {
                            project_id: id.clone(),
                            lane_id: lane_of(card, &board.cards)?,
                        };
                        let card = &mut board.cards[nested];
                        record_move(card, lane, &actor, None)?;
                        persist_card(&tx, &id, card)?;
                    }
                    let parent = board
                        .cards
                        .iter()
                        .find(|card| card.id == card_id)
                        .ok_or("parent disappeared")?;
                    if card_id == p.card_id
                        || matches!(parent.location, BoardLocation::Parent { .. })
                        || board.cards.iter().any(|card| {
                            card.location
                                == (BoardLocation::Parent {
                                    card_id: p.card_id.clone(),
                                })
                        })
                    {
                        return invalid("nesting is limited to one level");
                    }
                    // A previously untouched parent becomes durable when first used for nesting.
                    let parent_id = parent.id.clone();
                    let parent = board
                        .cards
                        .iter_mut()
                        .find(|card| card.id == parent_id)
                        .ok_or("parent disappeared")?;
                    parent.retained = true;
                    persist_card(&tx, &id, parent)?;
                    BoardLocation::Parent { card_id }
                }
            };
            let card = &mut board.cards[index];
            record_move(card, location, &actor, p.note)?;
            if let Some(position) = p.position {
                card.position = position;
            }
            persist_card(&tx, &id, card)?;
        }
        BoardCommandPayload::Remove {
            card_id,
            expected_version,
            ..
        } => {
            let Some(index) = board.cards.iter().position(|card| card.id == card_id) else {
                return invalid("card not found");
            };
            if board.cards[index].version != expected_version {
                return Ok(Err(failure(
                    &id,
                    BoardErrorCode::StaleVersion,
                    "This card changed elsewhere. Try again.",
                )));
            }
            if board
                .live_agents
                .iter()
                .any(|agent| agent.agent_id == board.cards[index].agent_id)
            {
                return invalid("close an agent before removing its retained card");
            }
            let lane_id = lane_of(&board.cards[index], &board.cards)?;
            for card in &mut board.cards {
                if card.location
                    == (BoardLocation::Parent {
                        card_id: card_id.clone(),
                    })
                {
                    record_move(
                        card,
                        BoardLocation::Lane {
                            project_id: id.clone(),
                            lane_id: lane_id.clone(),
                        },
                        &actor,
                        None,
                    )?;
                    persist_card(&tx, &id, card)?;
                }
            }
            board.cards.remove(index);
            tx.execute("DELETE FROM board_cards WHERE id=?", [&card_id.0])
                .map_err(storage)?;
            tx.execute("DELETE FROM board_moves WHERE card_id=?", [&card_id.0])
                .map_err(storage)?;
        }
    }
    tx.commit().map_err(storage)?;
    Ok(Ok(visible(board)))
}
fn is_live(board: &BoardStatePayload, card: &BoardCard) -> bool {
    board
        .live_agents
        .iter()
        .any(|agent| agent.agent_id == card.agent_id)
}
/// Closed agents' cards stay persisted so a resumed session returns to its
/// lane, but boards only show live agents. A live child of a closed parent is
/// shown in its parent's lane.
fn visible(mut board: BoardStatePayload) -> BoardStatePayload {
    let hidden: HashMap<BoardCardId, BoardLocation> = board
        .cards
        .iter()
        .filter(|card| !is_live(&board, card))
        .map(|card| (card.id.clone(), card.location.clone()))
        .collect();
    board.cards.retain(|card| !hidden.contains_key(&card.id));
    for card in &mut board.cards {
        if let BoardLocation::Parent { card_id } = &card.location
            && let Some(location) = hidden.get(card_id)
        {
            card.location = location.clone();
        }
    }
    board.navigation = board
        .cards
        .iter()
        .map(|card| BoardCardNavigation {
            card_id: card.id.clone(),
            target: BoardNavigationTarget::Live {
                agent_id: card.agent_id.clone(),
            },
        })
        .collect();
    board
}
fn keep_working_projects(db: &Connection) -> Result<HashSet<ProjectId>, String> {
    let mut statement = db
        .prepare("SELECT project_id,record FROM board_lanes")
        .map_err(storage)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage)?;
    let mut projects = HashSet::new();
    for row in rows {
        let (id, record) = row.map_err(storage)?;
        if serde_json::from_str::<BoardLane>(&record)
            .map_err(storage)?
            .keep_working
        {
            projects.insert(ProjectId(id));
        }
    }
    Ok(projects)
}
fn sections(db: &Connection) -> Result<HashMap<ProjectId, String>, String> {
    let mut statement = db
        .prepare("SELECT project_id,record FROM board_lanes")
        .map_err(storage)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage)?;
    let mut projects: HashMap<ProjectId, Vec<BoardLane>> = HashMap::new();
    for row in rows {
        let (id, record) = row.map_err(storage)?;
        projects
            .entry(ProjectId(id))
            .or_default()
            .push(serde_json::from_str(&record).map_err(storage)?);
    }
    Ok(projects
        .into_iter()
        .filter_map(|(id, mut lanes)| {
            lanes.sort_by_key(|lane| lane.position);
            let entries = lanes
                .into_iter()
                .filter_map(|lane| {
                    lane.instructions
                        .filter(|text| !text.trim().is_empty())
                        .map(|text| format!("{}: {}", lane.name, text))
                })
                .collect::<Vec<_>>();
            (!entries.is_empty()).then(|| {
                (
                    id,
                    format!(
                        "Lanes. Call tyde_board_read to see which one you're in.\n\n{}",
                        entries.join("\n")
                    ),
                )
            })
        })
        .collect())
}
fn rotate(
    db: &mut Connection,
    old: AgentId,
    new: AgentId,
    old_session: SessionId,
    session: SessionId,
    summary: String,
) -> Result<(), String> {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    let mut card_id =
        session_identity(&tx, &old_session)?.unwrap_or_else(|| BoardCardId(old.0.clone()));
    let mut statement = tx
        .prepare("SELECT project_id,record FROM board_cards WHERE agent_id=? OR session_id=?")
        .map_err(storage)?;
    let rows = statement
        .query_map(params![old.0, old_session.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)?;
    drop(statement);
    for (project, record) in rows {
        let mut card: BoardCard = serde_json::from_str(&record).map_err(storage)?;
        if card.agent_id != old && card.session_id.as_ref() != Some(&old_session) {
            return Err("board card identity index disagrees with its record".into());
        }
        card_id = card.id.clone();
        card.agent_id = new.clone();
        card.session_id = Some(session.clone());
        persist_card(&tx, &ProjectId(project), &card)?;
    }
    crate::store::session::mark_compacted_in_transaction(
        &tx,
        &old_session,
        &session,
        summary,
        card_id,
    )?;
    tx.commit().map_err(storage)
}

fn session_identity(db: &Connection, session: &SessionId) -> Result<Option<BoardCardId>, String> {
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM sessions WHERE id=?",
            [&session.0],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    record
        .map(|record| {
            serde_json::from_str::<crate::store::session::SessionRecord>(&record)
                .map(|record| record.board_card_id)
                .map_err(storage)
        })
        .transpose()
        .map(Option::flatten)
}
fn identity(db: &Connection, start: &AgentStartPayload) -> Result<BoardCardId, String> {
    let identity = match &start.session_id {
        Some(session) => session_identity(db, session)?,
        None => None,
    };
    Ok(identity.unwrap_or_else(|| BoardCardId(start.agent_id.0.clone())))
}

fn reconcile(db: &Connection, live: &[(ProjectId, AgentStartPayload)]) -> Result<(), String> {
    for (project, start) in live {
        let mut statement = db
            .prepare("SELECT project_id,record FROM board_cards WHERE agent_id=? OR session_id=?")
            .map_err(storage)?;
        let rows = statement
            .query_map(
                params![start.agent_id.0, start.session_id.as_ref().map(|id| &id.0)],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(statement);
        for (owner, record) in rows {
            let saved: BoardCard = serde_json::from_str(&record).map_err(storage)?;
            let same_session = start
                .session_id
                .as_ref()
                .is_some_and(|session| saved.session_id.as_ref() == Some(session));
            if saved.agent_id != start.agent_id && !same_session {
                continue;
            }
            if saved.agent_id == start.agent_id && owner == project.0 {
                continue;
            }
            let old_board = read(db, &ProjectId(owner), vec![])?;
            let mut card = old_board
                .cards
                .iter()
                .find(|card| card.id == saved.id)
                .cloned()
                .ok_or("retained card missing during reassignment")?;
            card.agent_id = start.agent_id.clone();
            card.session_id = start.session_id.clone();
            card.title = start.name.clone();
            if old_board.project_id != *project {
                let old_lane = lane_of(&card, &old_board.cards)?;
                for mut child in old_board.cards.into_iter().filter(|child| {
                    child.location
                        == (BoardLocation::Parent {
                            card_id: card.id.clone(),
                        })
                }) {
                    record_move(
                        &mut child,
                        BoardLocation::Lane {
                            project_id: old_board.project_id.clone(),
                            lane_id: old_lane.clone(),
                        },
                        &BoardActor::ProjectChange,
                        None,
                    )?;
                    persist_card(db, &old_board.project_id, &child)?;
                }
                let destination = read(db, project, vec![])?;
                record_move(
                    &mut card,
                    BoardLocation::Lane {
                        project_id: project.clone(),
                        lane_id: destination.lanes[0].id.clone(),
                    },
                    &BoardActor::ProjectChange,
                    None,
                )?;
            }
            persist_card(db, project, &card)?;
        }
    }
    Ok(())
}
