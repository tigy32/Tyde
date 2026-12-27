use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use protocol::{
    AgentOrigin, AgentWorkflowMetadata, BackendKind, CompactionMethod, CompactionMetrics,
    CompactionMutation, CompactionOperationId, CompactionTrigger, CustomAgentId, KIRO_BACKEND,
    KIRO_LAUNCH_PROFILE_ID, LEGACY_ACP_BACKEND, LaunchProfileId, ProjectId, SessionId,
    SessionListScope, SessionSettingsValues, SessionSummary, TaskList,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::BackendSession;

fn default_resumable() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BackendSessionBinding {
    pub generation: u64,
    pub backend_kind: BackendKind,
    pub provider_session_id: SessionId,
    pub created_at_ms: u64,
    #[serde(default)]
    pub created_by_compaction: Option<CompactionOperationId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StoredCompactionState {
    Deferred,
    FallbackPreparing,
    NativeDispatchPossible,
    NativeAccepted,
    FallbackCommitPending,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompactionOperationRecord {
    pub operation_id: CompactionOperationId,
    pub logical_session_id: SessionId,
    pub trigger: CompactionTrigger,
    pub state: StoredCompactionState,
    #[serde(default)]
    pub method: Option<CompactionMethod>,
    #[serde(default)]
    pub accepted: bool,
    pub mutation: CompactionMutation,
    pub binding_generation_before: u64,
    #[serde(default)]
    pub binding_generation_after: Option<u64>,
    pub transcript_high_water: u64,
    #[serde(default)]
    pub metrics: CompactionMetrics,
    #[serde(default)]
    pub message: Option<String>,
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
}

impl CompactionOperationRecord {
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            StoredCompactionState::Completed | StoredCompactionState::Failed
        )
    }
}

pub(crate) struct FinishCompactionOperation {
    pub operation_id: CompactionOperationId,
    pub state: StoredCompactionState,
    pub accepted: bool,
    pub mutation: CompactionMutation,
    pub method: Option<CompactionMethod>,
    pub metrics: CompactionMetrics,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionRestoreState {
    #[serde(default)]
    pub agent_id: Option<protocol::AgentId>,
    pub origin: AgentOrigin,
    #[serde(default)]
    pub workflow: Option<AgentWorkflowMetadata>,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct AgentRecoveryState {
    pub(crate) turn_recovery: Option<TurnRecovery>,
    pub(crate) queued_messages: Vec<protocol::QueuedMessageEntry>,
    #[serde(default)]
    restoration: Option<SessionRestoreState>,
    parent: AgentRestorationParent,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) enum AgentRestorationParent {
    #[default]
    Root,
    Agent(protocol::AgentId),
    UnrestoredSession(SessionId),
}

pub(crate) struct AgentRestorationSnapshot {
    pub(crate) records: Vec<SessionRecord>,
    pub(crate) parents: HashMap<protocol::AgentId, AgentRestorationParent>,
    pub(crate) work_owners: HashSet<protocol::AgentId>,
}

/// A new or forked agent whose provider session does not exist yet. It is
/// durable before the agent's first prompt is admitted and carries that
/// prompt, so a host that dies during startup re-issues it on the same agent
/// at the next launch. Startup replaces it with the session record in one
/// transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StartupReservation {
    #[serde(default)]
    pub owner: Option<protocol::ProfileId>,
    #[serde(default)]
    pub input_origin: Option<protocol::MessageOrigin>,
    #[serde(default)]
    pub swarm_membership: Option<protocol::SwarmMembership>,
    pub agent_id: protocol::AgentId,
    pub spawn: protocol::SpawnAgentPayload,
    pub origin: AgentOrigin,
    #[serde(default)]
    pub workflow: Option<AgentWorkflowMetadata>,
    pub restorable: bool,
    #[serde(default)]
    pub turn_recovery: Option<TurnRecovery>,
    #[serde(default)]
    pub queued_messages: Vec<protocol::QueuedMessageEntry>,
}

pub(crate) struct CommitCompactedBinding {
    pub operation_id: CompactionOperationId,
    pub expected_generation: u64,
    pub backend_kind: BackendKind,
    pub provider_session_id: SessionId,
    pub metrics: CompactionMetrics,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnRecovery {
    InFlight,
    InterruptedByRestart,
}

impl TurnRecovery {
    pub fn cause(self) -> protocol::RestartInterruptionCause {
        match self {
            Self::InFlight => protocol::RestartInterruptionCause::UnexpectedStop,
            Self::InterruptedByRestart => protocol::RestartInterruptionCause::HostRestart,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TaskAccountingSource {
    CanonicalMessages,
    NativeAbsolute,
}

pub(crate) struct SessionCheckpoint {
    pub timing: protocol::AgentTimingTrace,
    pub record: SessionRecord,
    pub accounting: Option<protocol::TaskUsageAccounting>,
    pub native_usage: Option<protocol::ModelRequestTokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum StoredReplacement {
    Held(protocol::SendMessagePayload),
    Dispatching(protocol::SendMessagePayload),
    Sent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) board_card_id: Option<protocol::BoardCardId>,
    #[serde(default)]
    pub task_usage_generation_floor: u64,
    #[serde(default)]
    pub(crate) task_accounting_source: Option<TaskAccountingSource>,
    #[serde(default)]
    pub accounting_history_incomplete: bool,
    #[serde(default)]
    pub accounting_session_shared: bool,
    #[serde(default)]
    pub tyde_permissions: protocol::AgentTydePermissions,
    // merge_record preserves omitted keys. Persist null to unassign the chat.
    #[serde(default)]
    pub owner: Option<protocol::ProfileId>,
    #[serde(default)]
    pub origin: Option<protocol::AgentOrigin>,
    #[serde(default)]
    pub swarm_membership: Option<protocol::SwarmMembership>,
    #[serde(default)]
    pub turn_recovery: Option<TurnRecovery>,
    pub id: SessionId,
    pub backend_kind: BackendKind,
    #[serde(default)]
    pub launch_profile_id: Option<LaunchProfileId>,
    pub workspace_roots: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_saved_access_mode")]
    pub access_mode: protocol::BackendAccessMode,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub custom_agent_id: Option<CustomAgentId>,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub user_alias: Option<String>,
    #[serde(default)]
    pub parent_id: Option<SessionId>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Persisted assistant responses (one per `StreamEnd`, including partial
    /// responses followed by cancellation or failure); `message_count` is
    /// retained for store compatibility.
    #[serde(default)]
    pub message_count: u32,
    #[serde(default)]
    pub token_count: Option<u64>,
    #[serde(default)]
    pub session_settings: Option<SessionSettingsValues>,
    #[serde(default)]
    pub queued_messages: Vec<protocol::QueuedMessageEntry>,
    // merge_record preserves omitted keys. Persist the empty map to clear the last input.
    #[serde(default)]
    pub(crate) replacement_inputs: HashMap<protocol::HumanInputId, StoredReplacement>,
    #[serde(default = "default_resumable")]
    pub resumable: bool,
    #[serde(default)]
    pub compacted_from_session_id: Option<SessionId>,
    #[serde(default)]
    pub compacted_to_session_id: Option<SessionId>,
    #[serde(default)]
    pub compacted_at_ms: Option<u64>,
    #[serde(default)]
    pub compaction_summary_preview: Option<String>,
    #[serde(default)]
    pub(crate) backend_bindings: Vec<BackendSessionBinding>,
    #[serde(default)]
    pub active_backend_binding_generation: u64,
    #[serde(default)]
    pub compaction_epoch: u64,
    #[serde(default)]
    pub(crate) compaction_operations: Vec<CompactionOperationRecord>,
    /// Present while this saved session owns an open agent card. The actor and
    /// provider process are intentionally not durable; this descriptor lets a
    /// replacement host reconstruct them through the ordinary resume path.
    #[serde(default)]
    pub(crate) restore_state: Option<SessionRestoreState>,
}

fn deserialize_saved_access_mode<'de, D>(
    deserializer: D,
) -> Result<protocol::BackendAccessMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    match name.as_str() {
        "enforced_read_only" => Ok(protocol::BackendAccessMode::ReadOnly),
        _ => protocol::BackendAccessMode::deserialize(serde::de::value::StringDeserializer::new(
            name,
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedChatOwner {
    pub(crate) id: SessionId,
    pub(crate) parent_id: Option<SessionId>,
    pub(crate) project_id: Option<ProjectId>,
    pub(crate) owner: Option<protocol::ProfileId>,
}

#[derive(Debug)]
pub struct SessionStore {
    path: PathBuf,
    pub(super) writer: Mutex<Connection>,
}

#[derive(Debug)]
enum SessionWrite {
    Ownership,
    Timing,
    Accounting,
    UsageArchive,
}

impl SessionStore {
    pub fn load(path: PathBuf) -> Result<Self, String> {
        Self::load_with_migration(path).map(|(store, _)| store)
    }

    pub fn database_path(legacy_path: &Path) -> PathBuf {
        legacy_path.with_extension("sqlite3")
    }

    pub fn load_with_migration(legacy_path: PathBuf) -> Result<(Self, HashSet<SessionId>), String> {
        let path = Self::database_path(&legacy_path);
        let parent = path.parent().ok_or("session database has no parent")?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create session directory: {error}"))?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("create session database: {error}")),
        }
        let mut connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(sql_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(sql_error)?;
        let mode: String = connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(sql_error)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err("session database requires WAL mode".to_owned());
        }
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(sql_error)?;
        connection
            .pragma_update(None, "foreign_keys", true)
            .map_err(sql_error)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let version: u32 = transaction
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(sql_error)?;
        match version {
            0 => {
                transaction.execute_batch(
                    "CREATE TABLE sessions (id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);
                     CREATE TABLE session_tasks (id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);
                     CREATE TABLE archived_sessions (id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);"
                ).map_err(sql_error)?;
                import_json(&transaction, &legacy_path)?;
                transaction
                    .pragma_update(None, "user_version", 1)
                    .map_err(sql_error)?;
            }
            1..=3 => {}
            _ => return Err("session database schema is newer than this server".to_owned()),
        }
        transaction
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS startup_reservations (id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS agent_close_intents (agent_id TEXT PRIMARY KEY NOT NULL);
                 CREATE TABLE IF NOT EXISTS agent_recovery_states (agent_id TEXT PRIMARY KEY NOT NULL, session_id TEXT NOT NULL, record TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS task_usage_resets (id INTEGER PRIMARY KEY, record TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS task_usage_archive (agent_id TEXT PRIMARY KEY NOT NULL, session_id TEXT UNIQUE, record TEXT NOT NULL);",
            )
            .map_err(sql_error)?;
        if version < 3 {
            migrate_session_checkpoints(&transaction)?;
            if version < 2 {
                migrate_agent_recovery_ownership(&transaction)?;
            }
            transaction
                .pragma_update(None, "user_version", 3)
                .map_err(sql_error)?;
        }
        let purged = {
            let mut statement = transaction
                .prepare("SELECT id FROM archived_sessions")
                .map_err(sql_error)?;
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sql_error)?
                .map(|row| row.map(SessionId).map_err(sql_error))
                .collect::<Result<HashSet<_>, _>>()?
        };
        transaction.commit().map_err(sql_error)?;
        let store = Self {
            path,
            writer: Mutex::new(connection),
        };
        store.reconcile_incomplete_compactions()?;
        Ok((store, purged))
    }

    pub fn default_path() -> Result<PathBuf, String> {
        if let Ok(path) = std::env::var("TYDE_SESSION_STORE_PATH") {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed));
            }
        }

        Ok(crate::paths::home_dir()?
            .join(".tyde")
            .join("sessions.json"))
    }

    pub fn list(&self) -> Result<Vec<SessionRecord>, String> {
        let records = read_records(&self.reader()?, &[])?;
        let mut out: Vec<_> = records.into_values().collect();
        out.sort_by_key(|record| Reverse(record.updated_at_ms));
        Ok(out)
    }

    pub(crate) fn get_result(&self, id: &SessionId) -> Result<Option<SessionRecord>, String> {
        Ok(read_records(&self.reader()?, &[id])?.remove(&id.0))
    }

    pub fn get(&self, id: &SessionId) -> Option<SessionRecord> {
        self.get_result(id).ok().flatten()
    }

    fn checkpoint(&self, id: &SessionId) -> Result<Option<Box<SessionCheckpoint>>, String> {
        let row = self
            .reader()?
            .query_row(
                "SELECT s.record, a.id IS NOT NULL, a.accounting, a.native_usage, t.record
             FROM sessions s LEFT JOIN session_accounting a USING(id)
             LEFT JOIN session_timing t USING(id) WHERE s.id=?1",
                [&id.0],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_error)?;
        let Some((json, has_accounting, accounting, native, timing)) = row else {
            return Ok(None);
        };
        let record: SessionRecord = decode_document(&json, "session metadata")?;
        if record.id != *id {
            return Err("session record ID differs from its key".to_owned());
        }
        if !has_accounting {
            return Err("Session accounting checkpoint is missing".to_owned());
        }
        Ok(Some(Box::new(SessionCheckpoint {
            record,
            timing: decode_document(
                &timing.ok_or("Session timing checkpoint is missing")?,
                "timing checkpoint",
            )?,
            accounting: decode_optional_checkpoint(accounting)?,
            native_usage: decode_optional_checkpoint(native)?,
        })))
    }

    pub(crate) fn save_task_timing(
        &self,
        id: &SessionId,
        trace: &protocol::AgentTimingTrace,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Timing, |transaction| {
            write_timing(transaction, id, trace)?;
            Ok(((), true))
        })
    }

    pub(crate) fn save_model_request_checkpoint(
        &self,
        id: &SessionId,
        usage: &protocol::ModelRequestTokenUsage,
        accounting: &protocol::TaskUsageAccounting,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Accounting, |transaction| {
            write_accounting(transaction, id, accounting, Some(usage))?;
            Ok(((), true))
        })
    }

    pub fn get_task_list(&self, id: &SessionId) -> Option<TaskList> {
        let connection = self.reader().ok()?;
        let json: String = connection
            .query_row(
                "SELECT record FROM session_tasks WHERE id=?1",
                [&id.0],
                |row| row.get(0),
            )
            .ok()?;
        serde_json::from_str(&json).ok()
    }

    pub fn set_task_list(&self, id: &SessionId, task_list: TaskList) -> Result<(), String> {
        let json = serde_json::to_string(&task_list)
            .map_err(|error| format!("encode task list: {error}"))?;
        let connection = self.writer.lock().map_err(|_| "session writer poisoned")?;
        connection.execute("INSERT INTO session_tasks (id, record) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record", params![id.0, json]).map_err(sql_error)?;
        Ok(())
    }

    pub fn upsert_backend_session(
        &self,
        session: &BackendSession,
        parent_id: Option<SessionId>,
        project_id: Option<ProjectId>,
        custom_agent_id: Option<CustomAgentId>,
        launch_profile_id: Option<LaunchProfileId>,
    ) -> Result<SessionRecord, String> {
        self.upsert_owned_backend_session(
            session,
            parent_id,
            project_id,
            custom_agent_id,
            launch_profile_id,
            None,
        )
    }

    pub(crate) fn upsert_owned_backend_session(
        &self,
        session: &BackendSession,
        parent_id: Option<SessionId>,
        project_id: Option<ProjectId>,
        custom_agent_id: Option<CustomAgentId>,
        launch_profile_id: Option<LaunchProfileId>,
        swarm_membership: Option<protocol::SwarmMembership>,
    ) -> Result<SessionRecord, String> {
        let now = now_ms();
        self.read_modify_write(&[&session.id], |records| {
            let entry = records
                .entry(session.id.0.clone())
                .or_insert_with(|| SessionRecord {
                    board_card_id: None,
                    task_usage_generation_floor: 0,
                    task_accounting_source: None,
                    accounting_history_incomplete: false,
                    accounting_session_shared: false,
                    tyde_permissions: Default::default(),
                    owner: None,
                    origin: None,
                    swarm_membership: swarm_membership.clone(),
                    turn_recovery: None,
                    id: session.id.clone(),
                    backend_kind: session.backend_kind,
                    launch_profile_id: launch_profile_id.clone(),
                    workspace_roots: session.workspace_roots.clone(),
                    access_mode: protocol::BackendAccessMode::Unrestricted,
                    project_id: project_id.clone(),
                    custom_agent_id: custom_agent_id.clone(),
                    alias: session.title.clone(),
                    user_alias: None,
                    parent_id: parent_id.clone(),
                    created_at_ms: session.created_at_ms.unwrap_or(now),
                    updated_at_ms: session.updated_at_ms.unwrap_or(now),
                    message_count: 0,
                    token_count: session.token_count,
                    session_settings: None,
                    queued_messages: Vec::new(),
                    replacement_inputs: HashMap::new(),
                    resumable: session.resumable,
                    compacted_from_session_id: None,
                    compacted_to_session_id: None,
                    compacted_at_ms: None,
                    compaction_summary_preview: None,
                    backend_bindings: vec![BackendSessionBinding {
                        generation: 0,
                        backend_kind: session.backend_kind,
                        provider_session_id: session.id.clone(),
                        created_at_ms: session.created_at_ms.unwrap_or(now),
                        created_by_compaction: None,
                    }],
                    active_backend_binding_generation: 0,
                    compaction_epoch: 0,
                    compaction_operations: Vec::new(),
                    restore_state: None,
                });

            if let Some(membership) = &swarm_membership {
                if entry
                    .swarm_membership
                    .as_ref()
                    .is_some_and(|owner| owner != membership)
                {
                    return Err("Session already belongs to a different swarm member".into());
                }
                entry.swarm_membership = Some(membership.clone());
                entry.restore_state = None;
            }
            entry.backend_kind = session.backend_kind;
            if launch_profile_id.is_some() {
                entry.launch_profile_id = launch_profile_id.clone();
            }
            tracing::info!(
                target: "tyde_session_roots",
                existing_root_count = entry.workspace_roots.len(),
                incoming_root_count = session.workspace_roots.len(),
                roots_changed = entry.workspace_roots != session.workspace_roots,
                project_changed = entry.project_id != project_id,
                "Session startup upsert workspace roots"
            );
            entry.workspace_roots = session.workspace_roots.clone();
            entry.project_id = project_id.clone();
            entry.custom_agent_id = custom_agent_id.clone();
            if entry.alias.is_none() {
                entry.alias = session.title.clone();
            }
            if entry.parent_id.is_none() {
                entry.parent_id = parent_id.clone();
            }
            if let Some(created) = session.created_at_ms {
                entry.created_at_ms = created;
            }
            entry.updated_at_ms = session.updated_at_ms.unwrap_or(now);
            entry.token_count = session.token_count.or(entry.token_count);
            entry.resumable = session.resumable;
            if entry.backend_bindings.is_empty() {
                entry.backend_bindings.push(BackendSessionBinding {
                    generation: 0,
                    backend_kind: session.backend_kind,
                    provider_session_id: session.id.clone(),
                    created_at_ms: entry.created_at_ms,
                    created_by_compaction: None,
                });
                entry.active_backend_binding_generation = 0;
            }

            Ok(entry.clone())
        })
    }

    pub fn set_access_mode(
        &self,
        session_id: &SessionId,
        access_mode: protocol::BackendAccessMode,
    ) -> Result<(), String> {
        self.cas(&[session_id], |records| {
            let Some(record) = records.get_mut(&session_id.0) else {
                return Err(format!("Session not found: {}", session_id.0));
            };
            record.access_mode = access_mode;
            Ok(((), true))
        })
    }

    pub fn update<F>(&self, session_id: &SessionId, update: F) -> Result<(), String>
    where
        F: FnOnce(&mut SessionRecord),
    {
        self.cas(&[session_id], |records| {
            let Some(record) = records.get_mut(&session_id.0) else {
                return Ok(((), false));
            };
            update(record);
            Ok(((), true))
        })
    }

    /// Every saved chat's place in its tree, project and owner.
    pub(crate) fn chat_owners(&self) -> Result<Vec<SavedChatOwner>, String> {
        let connection = self.reader()?;
        let mut query = connection
            .prepare(
                "SELECT id, json_extract(record,'$.parent_id'), \
                 json_extract(record,'$.project_id'), json_extract(record,'$.owner') FROM sessions",
            )
            .map_err(sql_error)?;
        query
            .query_map([], |row| {
                Ok(SavedChatOwner {
                    id: SessionId(row.get(0)?),
                    parent_id: row.get::<_, Option<String>>(1)?.map(SessionId),
                    project_id: row.get::<_, Option<String>>(2)?.map(ProjectId),
                    owner: row.get::<_, Option<String>>(3)?.map(protocol::ProfileId),
                })
            })
            .map_err(sql_error)?
            .collect::<Result<_, _>>()
            .map_err(sql_error)
    }

    pub(crate) fn set_owner(
        &self,
        sessions: &[SessionId],
        owner: Option<protocol::ProfileId>,
    ) -> Result<(), String> {
        // An empty ID list means every session to `cas`.
        if sessions.is_empty() {
            return Ok(());
        }
        self.cas(&sessions.iter().collect::<Vec<_>>(), |records| {
            for record in records.values_mut() {
                record.owner = owner.clone();
            }
            Ok(((), true))
        })
    }

    pub(crate) fn update_replacement<T>(
        &self,
        session: &SessionId,
        update: impl FnOnce(
            &mut HashMap<protocol::HumanInputId, StoredReplacement>,
        ) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        self.cas(&[session], |records| {
            let record = records
                .get_mut(&session.0)
                .ok_or("Replacement session is missing")?;
            update(&mut record.replacement_inputs)
        })
    }

    pub fn set_alias(&self, session_id: &SessionId, alias: String) -> Result<(), String> {
        self.update(session_id, |record| {
            record.alias = Some(alias);
            record.updated_at_ms = now_ms();
        })
    }

    pub fn set_alias_if_missing(
        &self,
        session_id: &SessionId,
        alias: String,
    ) -> Result<(), String> {
        self.update(session_id, |record| {
            if record.alias.is_none() {
                record.alias = Some(alias);
                record.updated_at_ms = now_ms();
            }
        })
    }

    pub fn set_user_alias(&self, session_id: &SessionId, user_alias: String) -> Result<(), String> {
        self.update(session_id, |record| {
            record.user_alias = Some(user_alias);
            record.updated_at_ms = now_ms();
        })
    }

    pub fn set_generated_alias_if_no_user_alias(
        &self,
        session_id: &SessionId,
        alias: String,
    ) -> Result<bool, String> {
        self.cas(&[session_id], |records| {
            let Some(record) = records.get_mut(&session_id.0) else {
                return Ok((false, false));
            };
            if record.user_alias.is_some() {
                return Ok((false, false));
            }

            let changed = if record.alias.as_deref() != Some(alias.as_str()) {
                record.alias = Some(alias.clone());
                record.updated_at_ms = now_ms();
                true
            } else {
                false
            };
            Ok((true, changed))
        })
    }

    pub fn set_session_settings(
        &self,
        session_id: &SessionId,
        settings: SessionSettingsValues,
    ) -> Result<(), String> {
        self.update(session_id, |record| {
            record.session_settings = Some(settings);
            record.updated_at_ms = now_ms();
        })
    }

    pub fn move_to_project(
        &self,
        session_id: &SessionId,
        project_id: Option<ProjectId>,
        roots: Vec<String>,
    ) -> Result<(), String> {
        self.update(session_id, |record| {
            tracing::info!(
                target: "tyde_session_roots",
                existing_root_count = record.workspace_roots.len(),
                incoming_root_count = roots.len(),
                roots_changed = record.workspace_roots != roots,
                project_changed = record.project_id != project_id,
                "Session move persists workspace roots"
            );
            record.project_id = project_id;
            record.workspace_roots = roots;
            record.updated_at_ms = now_ms();
        })
    }

    pub(crate) fn bind_agent_recovery(
        &self,
        session: &SessionId,
        agent: &protocol::AgentId,
        restoration: Option<SessionRestoreState>,
        parent_agent_id: Option<protocol::AgentId>,
    ) -> Result<AgentRecoveryState, String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            if agent_close_recorded(transaction, agent)? {
                return Err("Agent recovery binding was closed".to_owned());
            }
            let mut records = read_records(transaction, &[session])?;
            let record = records
                .remove(&session.0)
                .ok_or("Recovery binding session is missing")?;
            #[cfg(feature = "test-support")]
            commit_hooks::recovery_binding(&self.path, session)?;
            let mut state = match read_agent_recovery(transaction, agent, session)? {
                Some(state) => state,
                None if record
                    .restore_state
                    .as_ref()
                    .and_then(|owner| owner.agent_id.as_ref())
                    == Some(agent) =>
                {
                    return Err("Selected agent recovery custody is missing".to_owned());
                }
                None => AgentRecoveryState::default(),
            };
            state.restoration = restoration;
            state.parent = match parent_agent_id {
                Some(id) => AgentRestorationParent::Agent(id),
                None => AgentRestorationParent::Root,
            };
            write_agent_recovery(transaction, agent, session, &state)?;
            Ok((state, true))
        })
    }

    pub(crate) fn set_parent(
        &self,
        session: &SessionId,
        agent: &protocol::AgentId,
        parent_agent: protocol::AgentId,
        parent_session: SessionId,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            let original = read_raw_records(transaction, &[session])?;
            let mut records = decode_records(&original)?;
            records
                .get_mut(&session.0)
                .ok_or("Child session is missing")?
                .parent_id = Some(parent_session);
            if let Some(mut state) = read_agent_recovery(transaction, agent, session)? {
                state.parent = AgentRestorationParent::Agent(parent_agent);
                write_agent_recovery(transaction, agent, session, &state)?;
            }
            write_records(transaction, &original, records)?;
            Ok(((), true))
        })
    }

    pub(crate) fn restoration_snapshot(&self) -> Result<AgentRestorationSnapshot, String> {
        let mut reader = self.reader()?;
        let connection = reader.transaction().map_err(sql_error)?;
        let sessions = read_records(&connection, &[])?;
        let mut snapshot = AgentRestorationSnapshot {
            records: Vec::new(),
            parents: HashMap::new(),
            work_owners: HashSet::new(),
        };
        let mut candidates = HashMap::new();
        let mut included = HashSet::new();
        let mut required = Vec::new();
        let mut query = connection
            .prepare("SELECT agent_id, session_id, record FROM agent_recovery_states")
            .map_err(sql_error)?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql_error)?;
        for row in rows {
            let (agent, session, json) = row.map_err(sql_error)?;
            let agent = protocol::AgentId(agent);
            let state: AgentRecoveryState = serde_json::from_str(&json)
                .map_err(|error| format!("Cannot decode agent recovery: {error}"))?;
            let Some(restoration) = state.restoration else {
                continue;
            };
            if agent_close_recorded(&connection, &agent)? {
                return Err("Closed agent retained restoration custody".to_owned());
            }
            let record = sessions
                .get(&session)
                .ok_or("Restoration custody session is missing")?;
            let selected = record
                .restore_state
                .as_ref()
                .and_then(|owner| owner.agent_id.as_ref())
                == Some(&agent);
            let owns_work = state.turn_recovery.is_some() || !state.queued_messages.is_empty();
            if owns_work {
                snapshot.work_owners.insert(agent.clone());
            }
            if selected || owns_work {
                required.push(agent.clone());
                included.insert(agent.clone());
            }
            let mut owned = record.clone();
            owned.restore_state = Some(restoration);
            owned.turn_recovery = state.turn_recovery;
            owned.queued_messages = state.queued_messages;
            snapshot.parents.insert(agent.clone(), state.parent);
            candidates.insert(agent, owned);
        }
        for record in sessions
            .values()
            .filter(|record| record.restore_state.is_some())
        {
            let agent = record
                .restore_state
                .as_ref()
                .and_then(|owner| owner.agent_id.as_ref())
                .ok_or("Selected restoration identity is missing")?;
            if !candidates.contains_key(agent) {
                return Err("Selected restoration custody is missing".to_owned());
            }
        }
        while let Some(agent) = required.pop() {
            if let Some(AgentRestorationParent::Agent(parent)) = snapshot.parents.get(&agent)
                && candidates.contains_key(parent)
            {
                included.insert(parent.clone());
                if snapshot.work_owners.insert(parent.clone()) {
                    required.push(parent.clone());
                }
            }
        }
        for agent in included {
            snapshot.records.push(
                candidates
                    .remove(&agent)
                    .ok_or("Included restoration custody is missing")?,
            );
        }
        Ok(snapshot)
    }

    pub(crate) fn agent_restoration_wanted(
        &self,
        session: &SessionId,
        agent: Option<&protocol::AgentId>,
    ) -> Result<bool, String> {
        let connection = self.reader()?;
        let Some(record) = read_records(&connection, &[session])?.remove(&session.0) else {
            return Ok(false);
        };
        match agent {
            Some(agent) => {
                if agent_close_recorded(&connection, agent)? {
                    return Ok(false);
                }
                if record
                    .restore_state
                    .as_ref()
                    .and_then(|owner| owner.agent_id.as_ref())
                    == Some(agent)
                {
                    return Ok(true);
                }
                Ok(read_agent_recovery(&connection, agent, session)?
                    .is_some_and(|state| state.restoration.is_some()))
            }
            None => Ok(record.restore_state.is_some()),
        }
    }

    pub(crate) fn set_restore_state(
        &self,
        session_id: &SessionId,
        restore_state: SessionRestoreState,
        parent_agent_id: Option<protocol::AgentId>,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            let original = read_raw_records(transaction, &[session_id])?;
            let mut records = decode_records(&original)?;
            let record = records
                .get_mut(&session_id.0)
                .ok_or("Restoration session is missing")?;
            let agent = restore_state
                .agent_id
                .as_ref()
                .ok_or("Restoration owner is missing its agent")?;
            if agent_close_recorded(transaction, agent)? {
                return Ok(((), false));
            }
            let mut state = read_agent_recovery(transaction, agent, session_id)?
                .ok_or("Agent recovery custody is missing before promotion")?;
            state.restoration = Some(restore_state.clone());
            state.parent = match parent_agent_id {
                Some(id) => AgentRestorationParent::Agent(id),
                None => AgentRestorationParent::Root,
            };
            write_agent_recovery(transaction, agent, session_id, &state)?;
            record.turn_recovery = state.turn_recovery;
            record.queued_messages = state.queued_messages;
            record.origin = Some(restore_state.origin);
            record.restore_state = Some(restore_state);
            write_records(transaction, &original, records)?;
            Ok(((), true))
        })
    }

    pub(crate) fn record_agent_close(
        &self,
        agents: &[protocol::AgentId],
        sessions: &HashSet<SessionId>,
        survivors: &HashMap<SessionId, Vec<SessionRestoreState>>,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            for agent in agents {
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO agent_close_intents VALUES (?1)",
                        [&agent.0],
                    )
                    .map_err(sql_error)?;
                transaction
                    .execute("DELETE FROM startup_reservations WHERE id=?1", [&agent.0])
                    .map_err(sql_error)?;
                transaction
                    .execute(
                        "DELETE FROM agent_recovery_states WHERE agent_id=?1",
                        [&agent.0],
                    )
                    .map_err(sql_error)?;
            }
            let ids = sessions.iter().collect::<Vec<_>>();
            if !ids.is_empty() {
                let original = read_raw_records(transaction, &ids)?;
                let mut records = decode_records(&original)?;
                for record in records.values_mut() {
                    if record.restore_state.as_ref().is_some_and(|restore| {
                        restore
                            .agent_id
                            .as_ref()
                            .is_some_and(|owner| agents.contains(owner))
                    }) {
                        record.restore_state = None;
                        if let Some(owners) = survivors.get(&record.id) {
                            for owner in owners {
                                let agent = owner
                                    .agent_id
                                    .as_ref()
                                    .ok_or("Surviving restoration owner is missing its agent")?;
                                if !agent_close_recorded(transaction, agent)? {
                                    record.restore_state = Some(owner.clone());
                                    break;
                                }
                            }
                        }
                        if let Some(owner) = &record.restore_state {
                            record.origin = Some(owner.origin);
                        }
                        match record
                            .restore_state
                            .as_ref()
                            .and_then(|owner| owner.agent_id.as_ref())
                        {
                            Some(agent) => {
                                let state = read_agent_recovery(transaction, agent, &record.id)?
                                    .ok_or("Surviving agent recovery state is missing")?;
                                record.turn_recovery = state.turn_recovery;
                                record.queued_messages = state.queued_messages;
                            }
                            None => {
                                record.turn_recovery = None;
                                record.queued_messages.clear();
                            }
                        }
                    }
                }
                write_records(transaction, &original, records)?;
                #[cfg(feature = "test-support")]
                commit_hooks::run(&self.path, &sessions.iter().cloned().collect::<Vec<_>>())?;
            }
            #[cfg(feature = "test-support")]
            commit_hooks::agent_close_intent(&self.path, agents)?;
            Ok(((), true))
        })
    }

    pub(crate) fn update_agent_recovery<F>(
        &self,
        session: &SessionId,
        agent: &protocol::AgentId,
        update: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut SessionRecord),
    {
        self.agent_recovery_transaction(session, agent, false, update)
    }

    pub(crate) fn withdraw_agent_recovery(
        &self,
        session: &SessionId,
        agent: &protocol::AgentId,
    ) -> Result<(), String> {
        self.agent_recovery_transaction(session, agent, true, |record| record.turn_recovery = None)
    }

    fn agent_recovery_transaction<F>(
        &self,
        session: &SessionId,
        agent: &protocol::AgentId,
        withdraw: bool,
        update: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut SessionRecord),
    {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            if agent_close_recorded(transaction, agent)? {
                return Ok(((), false));
            }
            let original = read_raw_records(transaction, &[session])?;
            let mut records = decode_records(&original)?;
            let record = records
                .get_mut(&session.0)
                .ok_or("Agent recovery session is missing")?;
            let mut state = read_agent_recovery(transaction, agent, session)?
                .ok_or("Agent recovery state is missing")?;
            let selected_marker = record.turn_recovery;
            let selected_queue = std::mem::replace(
                &mut record.queued_messages,
                std::mem::take(&mut state.queued_messages),
            );
            record.turn_recovery = state.turn_recovery;
            update(record);
            if withdraw {
                state.restoration = None;
                if record
                    .restore_state
                    .as_ref()
                    .and_then(|owner| owner.agent_id.as_ref())
                    == Some(agent)
                {
                    record.restore_state = None;
                }
            }
            state.turn_recovery = record.turn_recovery;
            state.queued_messages = record.queued_messages.clone();
            write_agent_recovery(transaction, agent, session, &state)?;
            if record
                .restore_state
                .as_ref()
                .and_then(|owner| owner.agent_id.as_ref())
                .is_some_and(|owner| owner != agent)
            {
                record.turn_recovery = selected_marker;
                record.queued_messages = selected_queue;
            }
            write_records(transaction, &original, records)?;
            Ok(((), true))
        })
    }

    pub(crate) fn clear_restore_states(
        &self,
        session_ids: &HashSet<SessionId>,
    ) -> Result<(), String> {
        if session_ids.is_empty() {
            return Ok(());
        }
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            let original = read_raw_records(transaction, &session_ids.iter().collect::<Vec<_>>())?;
            let mut records = decode_records(&original)?;
            let mut changed = false;
            for record in records.values_mut() {
                changed |= record.restore_state.take().is_some();
            }
            for session in session_ids {
                let mut query = transaction
                    .prepare(
                        "SELECT agent_id, record FROM agent_recovery_states WHERE session_id=?1",
                    )
                    .map_err(sql_error)?;
                let rows = query
                    .query_map([&session.0], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(sql_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_error)?;
                drop(query);
                for (agent, json) in rows {
                    let mut state: AgentRecoveryState =
                        serde_json::from_str(&json).map_err(|error| {
                            format!("Cannot decode restoration withdrawal custody: {error}")
                        })?;
                    if state.restoration.take().is_some() {
                        write_agent_recovery(
                            transaction,
                            &protocol::AgentId(agent),
                            session,
                            &state,
                        )?;
                        changed = true;
                    }
                }
            }
            if changed {
                write_records(transaction, &original, records)?;
            }
            Ok(((), changed))
        })
    }

    pub fn detach_project(&self, project_id: &ProjectId) -> Result<Vec<SessionId>, String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            let original = read_raw_records(transaction, &[])?;
            let mut records = decode_records(&original)?;
            let mut detached = Vec::new();
            for record in records.values_mut() {
                if record.project_id.as_ref() == Some(project_id) {
                    record.project_id = None;
                    detached.push(record.id.clone());
                }
            }
            let reservations = {
                let mut statement = transaction
                    .prepare("SELECT record FROM startup_reservations")
                    .map_err(sql_error)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(sql_error)?;
                rows.map(|row| {
                    serde_json::from_str::<StartupReservation>(&row.map_err(sql_error)?)
                        .map_err(|error| format!("decode startup reservation: {error}"))
                })
                .collect::<Result<Vec<_>, _>>()?
            };
            let mut wrote = !detached.is_empty();
            for mut reservation in reservations {
                if reservation.spawn.project_id.as_ref() == Some(project_id) {
                    reservation.spawn.project_id = None;
                    write_reservation(transaction, &reservation)?;
                    wrote = true;
                }
            }
            if !detached.is_empty() {
                write_records(transaction, &original, records)?;
            }
            detached.sort_by(|left, right| left.0.cmp(&right.0));
            Ok((detached, wrote))
        })
    }

    pub fn delete_for_project(&self, project_id: &ProjectId) -> Result<Vec<SessionId>, String> {
        self.cas(&[], |records| {
            let mut deleted = records
                .values()
                .filter(|record| record.project_id.as_ref() == Some(project_id))
                .map(|record| record.id.clone())
                .collect::<Vec<_>>();
            if deleted.is_empty() {
                return Ok((deleted, false));
            }
            for id in &deleted {
                records.remove(&id.0);
            }
            deleted.sort_by(|left, right| left.0.cmp(&right.0));
            Ok((deleted, true))
        })
    }

    pub(crate) fn task_usage_resets(&self) -> Result<Vec<protocol::TaskUsageReset>, String> {
        let connection = self.reader()?;
        let mut query = connection
            .prepare("SELECT id, record FROM task_usage_resets ORDER BY id")
            .map_err(sql_error)?;
        query
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql_error)?
            .map(|row| {
                let (revision, json) = row.map_err(sql_error)?;
                let mut reset: protocol::TaskUsageReset = serde_json::from_str(&json)
                    .map_err(|error| format!("Cannot decode usage reset: {error}"))?;
                reset.revision = revision
                    .try_into()
                    .map_err(|_| "Usage reset revision is invalid".to_owned())?;
                Ok(reset)
            })
            .collect()
    }

    pub(crate) fn save_task_usage_reset(
        &self,
        mut reset: protocol::TaskUsageReset,
    ) -> Result<protocol::TaskUsageReset, String> {
        self.write_transaction(SessionWrite::Ownership, move |transaction| {
            // Actor snapshots can arrive out of order; committed exclusions never move backwards.
            let mut query = transaction
                .prepare("SELECT record FROM task_usage_resets ORDER BY id DESC")
                .map_err(sql_error)?;
            let records = query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sql_error)?;
            for record in records {
                let previous: protocol::TaskUsageReset =
                    serde_json::from_str(&record.map_err(sql_error)?)
                        .map_err(|error| format!("Cannot decode usage reset: {error}"))?;
                if previous.root_session_id != reset.root_session_id {
                    continue;
                }
                for prior in previous.cutoffs {
                    if let Some(cutoff) = reset.cutoffs.iter_mut().find(|cutoff| {
                        cutoff.agent_id == prior.agent_id
                            || cutoff
                                .session_id
                                .as_ref()
                                .is_some_and(|session| prior.session_id.as_ref() == Some(session))
                    }) {
                        cutoff.generation = cutoff.generation.max(prior.generation);
                        if cutoff.session_id.is_none() {
                            cutoff.session_id = prior.session_id;
                        }
                    } else {
                        reset.cutoffs.push(prior);
                    }
                }
                for batch in previous.helper_batches {
                    if !reset.helper_batches.contains(&batch) {
                        reset.helper_batches.push(batch);
                    }
                }
                break;
            }
            for cutoff in &mut reset.cutoffs {
                if cutoff.session_id.is_none() {
                    let archived = transaction
                        .query_row(
                            "SELECT record FROM task_usage_archive WHERE agent_id=?1",
                            [&cutoff.agent_id.0],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(sql_error)?;
                    if let Some(json) = archived {
                        let snapshot: protocol::TaskAgentUsageSnapshot =
                            serde_json::from_str(&json).map_err(|error| {
                                format!("Cannot decode task accounting archive: {error}")
                            })?;
                        cutoff.session_id = snapshot.start.session_id;
                    }
                }
                if let Some(session) = &cutoff.session_id {
                    let original = read_raw_records(transaction, &[session])?;
                    let mut records = decode_records(&original)?;
                    if let Some(record) = records.get_mut(&session.0) {
                        record.task_usage_generation_floor =
                            record.task_usage_generation_floor.max(cutoff.generation);
                    }
                    write_records(transaction, &original, records)?;
                }
            }
            let json = serde_json::to_string(&reset)
                .map_err(|error| format!("Cannot encode usage reset: {error}"))?;
            transaction
                .execute("INSERT INTO task_usage_resets(record) VALUES (?1)", [json])
                .map_err(sql_error)?;
            reset.revision = transaction
                .last_insert_rowid()
                .try_into()
                .map_err(|_| "Usage reset revision is invalid".to_owned())?;
            let json = serde_json::to_string(&reset)
                .map_err(|error| format!("Cannot encode usage reset: {error}"))?;
            transaction
                .execute(
                    "UPDATE task_usage_resets SET record=?1 WHERE id=?2",
                    params![json, transaction.last_insert_rowid()],
                )
                .map_err(sql_error)?;
            Ok((reset, true))
        })
    }

    pub(crate) fn task_usage_snapshots(
        &self,
    ) -> Result<Vec<protocol::TaskAgentUsageSnapshot>, String> {
        let connection = self.reader()?;
        let mut query = connection.prepare("SELECT a.record, s.record FROM task_usage_archive a LEFT JOIN sessions s ON a.session_id=s.id").map_err(sql_error)?;
        query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(sql_error)?
            .map(|row| {
                let (json, context) = row.map_err(sql_error)?;
                let shared = context
                    .as_ref()
                    .map(|record| {
                        serde_json::from_str::<SessionRecord>(record)
                            .map(|record| record.accounting_session_shared)
                    })
                    .transpose()
                    .map_err(|error| {
                        format!("Cannot decode session accounting ownership: {error}")
                    })?
                    .unwrap_or(false);
                let mut snapshot: protocol::TaskAgentUsageSnapshot = serde_json::from_str(&json)
                    .map_err(|error| format!("Cannot decode task accounting archive: {error}"))?;
                if snapshot.observation == protocol::TaskUsageObservation::Live {
                    snapshot.observation = protocol::TaskUsageObservation::Interrupted;
                    snapshot.usage = snapshot.usage.with_incomplete_reason(
                        protocol::TaskTokenUsageUnavailableReason::ObservationInterrupted,
                    );
                    for span in &mut snapshot.timing.spans {
                        if span.state == protocol::TaskTimingState::Open {
                            span.state = protocol::TaskTimingState::Interrupted;
                        }
                    }
                    if let Some(last) = snapshot
                        .timing
                        .account
                        .as_mut()
                        .and_then(|account| account.phases.last_mut())
                        && last.end == protocol::TaskTimePhaseEnd::Open
                    {
                        last.end = protocol::TaskTimePhaseEnd::Interrupted;
                    }
                }
                if shared {
                    snapshot.usage = protocol::TaskTokenUsageScope::Unavailable {
                        reason: protocol::TaskTokenUsageUnavailableReason::SharedSessionAccounting,
                    };
                    snapshot.timing = Default::default();
                }
                if context.is_none() {
                    snapshot.navigation = protocol::TaskUsageNavigation::Unavailable;
                }
                Ok(snapshot)
            })
            .collect()
    }

    pub(crate) fn save_task_usage_snapshot(
        &self,
        mut snapshot: protocol::TaskAgentUsageSnapshot,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::UsageArchive, move |transaction| {
            #[cfg(feature = "test-support")]
            commit_hooks::archive(&self.path)?;

            if let Some(session) = snapshot.start.session_id.as_ref() {
                let mut query = transaction.prepare("SELECT id, record FROM task_usage_resets ORDER BY id").map_err(sql_error)?;
                let resets = query.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).map_err(sql_error)?.collect::<Result<Vec<_>, _>>().map_err(sql_error)?;
                let mut generation_floor = 0;
                for (id, json) in resets {
                    let mut reset: protocol::TaskUsageReset = serde_json::from_str(&json).map_err(|error| format!("Cannot decode usage reset: {error}"))?;
                    let mut changed = false;
                    for cutoff in &mut reset.cutoffs {
                        if cutoff.agent_id == snapshot.start.agent_id && cutoff.session_id.is_none() {
                            cutoff.session_id = Some(session.clone());
                            generation_floor = generation_floor.max(cutoff.generation);
                            changed = true;
                        }
                    }
                    if changed {
                        let json = serde_json::to_string(&reset).map_err(|error| format!("Cannot encode usage reset: {error}"))?;
                        transaction.execute("UPDATE task_usage_resets SET record=?1 WHERE id=?2", params![json, id]).map_err(sql_error)?;
                    }
                }
                let original = read_raw_records(transaction, &[session])?;
                let mut records = decode_records(&original)?;
                if let Some(record) = records.get_mut(&session.0) {
                    record.accounting_session_shared |= matches!(snapshot.usage, protocol::TaskTokenUsageScope::Unavailable { reason: protocol::TaskTokenUsageUnavailableReason::SharedSessionAccounting });
                    if record.accounting_session_shared {
                        snapshot.usage = protocol::TaskTokenUsageScope::Unavailable { reason: protocol::TaskTokenUsageUnavailableReason::SharedSessionAccounting };
                        snapshot.timing = Default::default();
                    }
                    record.task_usage_generation_floor = record.task_usage_generation_floor.max(generation_floor);
                    write_accounting(transaction, session, &snapshot.accounting, snapshot.native_usage.as_ref())?;
                    write_timing(transaction, session, &snapshot.timing)?;
                    record.accounting_history_incomplete |= match &snapshot.usage {
                        protocol::TaskTokenUsageScope::Partial { reasons, .. } => reasons.contains(&protocol::TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete),
                        protocol::TaskTokenUsageScope::Unavailable { reason } => *reason == protocol::TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete,
                        protocol::TaskTokenUsageScope::Known { .. } => false,
                    };
                }
                write_records(transaction, &original, records)?;
                transaction.execute("DELETE FROM task_usage_archive WHERE session_id=?1", [&session.0]).map_err(sql_error)?;
            }
            let json = serde_json::to_string(&snapshot).map_err(|error| format!("Cannot encode task accounting archive: {error}"))?;
            transaction.execute("INSERT INTO task_usage_archive(agent_id, session_id, record) VALUES (?1, ?2, ?3) ON CONFLICT(agent_id) DO UPDATE SET session_id=excluded.session_id, record=excluded.record", params![snapshot.start.agent_id.0, snapshot.start.session_id.map(|id| id.0), json]).map_err(sql_error)?;
            Ok(((), true))
        })
    }

    pub fn delete(&self, session_id: &SessionId) -> Result<(), String> {
        self.cas(&[session_id], |records| {
            let changed = records.remove(&session_id.0).is_some();
            Ok(((), changed))
        })
    }

    pub(crate) fn compaction_operation(
        &self,
        session_id: &SessionId,
        operation_id: &CompactionOperationId,
    ) -> Option<CompactionOperationRecord> {
        self.get(session_id).and_then(|record| {
            record
                .compaction_operations
                .into_iter()
                .find(|operation| operation.operation_id == *operation_id)
        })
    }

    pub(crate) fn put_compaction_operation(
        &self,
        session_id: &SessionId,
        operation: CompactionOperationRecord,
    ) -> Result<(), String> {
        self.read_modify_write(&[session_id], |records| {
            let record = records
                .get_mut(&session_id.0)
                .ok_or_else(|| format!("missing session {session_id}"))?;
            if let Some(existing) = record
                .compaction_operations
                .iter_mut()
                .find(|existing| existing.operation_id == operation.operation_id)
            {
                if existing.is_terminal() {
                    return Err(format!(
                        "compaction operation {} is already terminal",
                        operation.operation_id.0
                    ));
                }
                *existing = operation.clone();
            } else {
                record.compaction_operations.push(operation.clone());
            }
            record.updated_at_ms = now_ms();
            Ok(())
        })
    }

    pub(crate) fn finish_compaction_operation(
        &self,
        session_id: &SessionId,
        update: FinishCompactionOperation,
    ) -> Result<CompactionOperationRecord, String> {
        let FinishCompactionOperation {
            operation_id,
            state,
            accepted,
            mutation,
            method,
            metrics,
            message,
        } = update;
        if !matches!(
            state,
            StoredCompactionState::Completed | StoredCompactionState::Failed
        ) {
            return Err("terminal compaction state required".to_owned());
        }
        self.read_modify_write(&[session_id], |records| {
            let record = records
                .get_mut(&session_id.0)
                .ok_or_else(|| format!("missing session {session_id}"))?;
            let operation = record
                .compaction_operations
                .iter_mut()
                .find(|operation| operation.operation_id == operation_id)
                .ok_or_else(|| format!("missing compaction operation {}", operation_id.0))?;
            if operation.is_terminal() {
                return Ok(operation.clone());
            }
            operation.state = state;
            operation.accepted = accepted;
            operation.mutation = mutation;
            operation.method = method;
            operation.metrics = metrics.clone();
            operation.message = message.clone();
            operation.finished_at_ms = Some(now_ms());
            record.compaction_epoch = record.compaction_epoch.saturating_add(1);
            record.updated_at_ms = now_ms();
            Ok(operation.clone())
        })
    }

    pub(crate) fn commit_compacted_binding(
        &self,
        session_id: &SessionId,
        commit: CommitCompactedBinding,
    ) -> Result<(BackendSessionBinding, CompactionOperationRecord), String> {
        let CommitCompactedBinding {
            operation_id,
            expected_generation,
            backend_kind,
            provider_session_id,
            metrics,
            message,
        } = commit;
        self.read_modify_write(&[session_id], |records| {
            let record = records
                .get_mut(&session_id.0)
                .ok_or_else(|| format!("missing session {session_id}"))?;
            ensure_backend_binding(record);
            if record.active_backend_binding_generation != expected_generation {
                return Err(format!(
                    "binding generation changed from {expected_generation} to {}",
                    record.active_backend_binding_generation
                ));
            }
            let operation_index = record
                .compaction_operations
                .iter()
                .position(|operation| operation.operation_id == operation_id)
                .ok_or_else(|| format!("missing compaction operation {}", operation_id.0))?;
            if record.compaction_operations[operation_index].is_terminal() {
                return Err(format!(
                    "compaction operation {} is already terminal",
                    operation_id.0
                ));
            }
            let generation = expected_generation.saturating_add(1);
            let binding = BackendSessionBinding {
                generation,
                backend_kind,
                provider_session_id: provider_session_id.clone(),
                created_at_ms: now_ms(),
                created_by_compaction: Some(operation_id.clone()),
            };
            record.backend_bindings.push(binding.clone());
            record.active_backend_binding_generation = generation;
            record.backend_kind = backend_kind;
            record.compaction_epoch = record.compaction_epoch.saturating_add(1);
            record.updated_at_ms = now_ms();

            let operation = &mut record.compaction_operations[operation_index];
            operation.state = StoredCompactionState::Completed;
            operation.accepted = false;
            operation.mutation = CompactionMutation::Completed;
            operation.method = Some(CompactionMethod::InlineFallback);
            operation.binding_generation_after = Some(generation);
            operation.metrics = metrics.clone();
            operation.message = message.clone();
            operation.finished_at_ms = Some(now_ms());
            Ok((binding, operation.clone()))
        })
    }

    pub(crate) fn reconcile_incomplete_compactions(
        &self,
    ) -> Result<Vec<CompactionOperationRecord>, String> {
        self.cas(&[], |records| {
            let mut reconciled = Vec::new();
            let mut changed = false;
            for record in records.values_mut() {
                let binding_count = record.backend_bindings.len();
                ensure_backend_binding(record);
                if record.backend_bindings.len() != binding_count {
                    changed = true;
                }
                let mut record_reconciled = false;
                for operation in &mut record.compaction_operations {
                    if operation.is_terminal() {
                        continue;
                    }
                    let (accepted, mutation, message) = match operation.state {
                        StoredCompactionState::NativeDispatchPossible
                        | StoredCompactionState::NativeAccepted => (
                            true,
                            CompactionMutation::MayHaveMutated,
                            "server restarted while native compaction may have been running",
                        ),
                        _ => (
                            false,
                            CompactionMutation::NotObserved,
                            "server restarted before compaction committed",
                        ),
                    };
                    operation.state = StoredCompactionState::Failed;
                    operation.accepted = accepted;
                    operation.mutation = mutation;
                    operation.message = Some(message.to_owned());
                    operation.finished_at_ms = Some(now_ms());
                    reconciled.push(operation.clone());
                    record_reconciled = true;
                }
                if record_reconciled {
                    record.compaction_epoch = record.compaction_epoch.saturating_add(1);
                    record.updated_at_ms = now_ms();
                    changed = true;
                }
            }
            Ok((reconciled, changed))
        })
    }

    pub fn compacted_successor_chain(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<SessionId>, String> {
        let records = read_records(&self.reader()?, &[])?;
        let mut out = Vec::new();
        let mut current = session_id.clone();
        let mut seen = std::collections::HashSet::new();
        seen.insert(current.clone());
        for _ in 0..16 {
            let Some(record) = records.get(&current.0) else {
                break;
            };
            let Some(next) = record.compacted_to_session_id.clone() else {
                break;
            };
            if !seen.insert(next.clone()) {
                return Err(format!("compacted session lineage loop includes {next}"));
            }
            out.push(next.clone());
            current = next;
        }
        Ok(out)
    }

    pub fn compacted_ancestor_chain(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<SessionId>, String> {
        let records = read_records(&self.reader()?, &[])?;
        let mut out = Vec::new();
        let mut current = session_id.clone();
        let mut seen = std::collections::HashSet::new();
        seen.insert(current.clone());
        for _ in 0..16 {
            let Some(previous) = records
                .values()
                .find(|record| record.compacted_to_session_id.as_ref() == Some(&current))
                .map(|record| record.id.clone())
            else {
                break;
            };
            if !seen.insert(previous.clone()) {
                return Err(format!(
                    "compacted session lineage loop includes {previous}"
                ));
            }
            out.push(previous.clone());
            current = previous;
        }
        Ok(out)
    }

    pub fn effective_name(&self, session_id: &SessionId) -> Option<String> {
        self.get(session_id)
            .and_then(|record| record.user_alias.or(record.alias))
    }

    pub fn summaries(&self) -> Result<Vec<SessionSummary>, String> {
        self.summaries_for_scope(SessionListScope::AllSessions)
    }

    pub fn summaries_for_scope(
        &self,
        scope: SessionListScope,
    ) -> Result<Vec<SessionSummary>, String> {
        let backend_storage = crate::backend::BackendStorage::new(HashMap::new())?;
        self.summaries_for_scope_with_backend_storage(scope, &backend_storage)
    }

    pub(crate) fn summaries_for_scope_with_backend_storage(
        &self,
        scope: SessionListScope,
        backend_storage: &crate::backend::BackendStorage,
    ) -> Result<Vec<SessionSummary>, String> {
        let mut summaries = Vec::new();
        {
            let connection = self.reader()?;
            let mut query = connection
                .prepare("SELECT id, record FROM sessions")
                .map_err(sql_error)?;
            let mut rows = query.query([]).map_err(sql_error)?;
            while let Some(row) = rows.next().map_err(sql_error)? {
                let json: String = row.get(1).map_err(sql_error)?;
                let record: SessionRecord = decode_document(&json, "session metadata")?;
                if record.id.0 != row.get::<_, String>(0).map_err(sql_error)? {
                    return Err("session record ID differs from its key".to_owned());
                }
                let summary = SessionSummary {
                    owner: record.owner,
                    id: record.id,
                    backend_kind: record.backend_kind,
                    launch_profile_id: record.launch_profile_id,
                    workspace_roots: record.workspace_roots,
                    project_id: record.project_id,
                    alias: record.alias,
                    user_alias: record.user_alias,
                    parent_id: record.parent_id,
                    created_at_ms: record.created_at_ms,
                    updated_at_ms: record.updated_at_ms,
                    message_count: record.message_count,
                    token_count: record.token_count,
                    resumable: record.resumable,
                    compacted_from_session_id: record.compacted_from_session_id,
                    compacted_to_session_id: record.compacted_to_session_id,
                    compacted_at_ms: record.compacted_at_ms,
                    compaction_summary_preview: record.compaction_summary_preview,
                };
                if session_summary_matches_scope(&summary, scope) {
                    summaries.push(summary);
                }
            }
        }
        // Backend storage can touch the filesystem; release the WAL snapshot first.
        for summary in &mut summaries {
            summary.resumable = crate::backend::stored_session_is_resumable(
                summary.backend_kind,
                &summary.id,
                summary.resumable,
                summary.parent_id.is_some(),
                summary.compacted_to_session_id.is_some(),
                backend_storage,
            );
        }
        summaries.sort_by_key(|summary| Reverse(summary.updated_at_ms));
        Ok(summaries)
    }

    /// Records `reservation`, keeping the messages already queued on an
    /// earlier reservation of the same agent, and returns them.
    pub(crate) fn reserve_startup(
        &self,
        mut reservation: StartupReservation,
    ) -> Result<Vec<protocol::QueuedMessageEntry>, String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            if agent_close_recorded(transaction, &reservation.agent_id)? {
                return Err("Agent startup was closed".to_owned());
            }
            if let Some(existing) = read_reservation(transaction, &reservation.agent_id)? {
                reservation.queued_messages = existing.queued_messages;
            }
            write_reservation(transaction, &reservation)?;
            Ok((reservation.queued_messages, true))
        })
    }

    pub(crate) fn update_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
        update: impl FnOnce(&mut StartupReservation),
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            if agent_close_recorded(transaction, agent_id)? {
                return Ok(((), false));
            }
            let mut reservation = read_reservation(transaction, agent_id)?
                .ok_or("the agent's startup reservation is missing")?;
            update(&mut reservation);
            write_reservation(transaction, &reservation)?;
            Ok(((), true))
        })
    }

    pub(crate) fn remove_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            let removed = transaction
                .execute(
                    "DELETE FROM startup_reservations WHERE id=?1",
                    [&agent_id.0],
                )
                .map_err(sql_error)?;
            Ok(((), removed > 0))
        })
    }

    pub(crate) fn startup_reservations(&self) -> Result<Vec<StartupReservation>, String> {
        let connection = self.reader()?;
        let mut statement = connection
            .prepare("SELECT record FROM startup_reservations")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql_error)?;
        rows.map(|row| {
            serde_json::from_str(&row.map_err(sql_error)?)
                .map_err(|error| format!("decode startup reservation: {error}"))
        })
        .collect()
    }

    /// Replaces the agent's startup reservation with its now-existing session:
    /// the reservation's recovery marker, queue and restoration intent move to
    /// the session in the same transaction that removes the reservation, so a
    /// restart finds exactly one of them.
    pub(crate) fn promote_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
        session_id: &SessionId,
        restore_state: Option<SessionRestoreState>,
        parent_agent_id: Option<protocol::AgentId>,
    ) -> Result<(), String> {
        self.write_transaction(SessionWrite::Ownership, |transaction| {
            if agent_close_recorded(transaction, agent_id)? {
                return Ok(((), false));
            }
            let reservation = read_reservation(transaction, agent_id)?
                .ok_or("the agent's startup reservation is missing")?;
            let original = read_raw_records(transaction, &[session_id])?;
            let mut records = decode_records(&original)?;
            let record = records
                .get_mut(&session_id.0)
                .ok_or("the agent's session record is missing")?;
            write_agent_recovery(
                transaction,
                agent_id,
                session_id,
                &AgentRecoveryState {
                    turn_recovery: reservation.turn_recovery,
                    queued_messages: reservation.queued_messages.clone(),
                    restoration: restore_state.clone(),
                    parent: match parent_agent_id {
                        Some(id) => AgentRestorationParent::Agent(id),
                        None => AgentRestorationParent::Root,
                    },
                },
            )?;
            record.turn_recovery = reservation.turn_recovery;
            record.queued_messages = reservation.queued_messages;
            if let Some(restore_state) = restore_state {
                record.origin = Some(restore_state.origin);
                record.restore_state = Some(restore_state);
            }
            write_records(transaction, &original, records)?;
            transaction
                .execute(
                    "DELETE FROM startup_reservations WHERE id=?1",
                    [&agent_id.0],
                )
                .map_err(sql_error)?;
            Ok(((), true))
        })
    }

    fn write_transaction<T>(
        &self,
        kind: SessionWrite,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let queued_at = Instant::now();
        let mut connection = self.writer.lock().map_err(|_| "session writer poisoned")?;
        let locked_at = Instant::now();
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let entered_at = Instant::now();
        let (result, wrote) = body(&transaction)?;
        #[cfg(feature = "test-support")]
        if wrote {
            commit_hooks::run(&self.path, &[])?;
        }
        let committing = Instant::now();
        transaction.commit().map_err(sql_error)?;
        let committed = Instant::now();
        drop(connection);
        tracing::info!(target: "server::session_transaction",
            ?kind, wrote,
            mutex_wait_ms = locked_at.duration_since(queued_at).as_millis(),
            begin_wait_ms = entered_at.duration_since(locked_at).as_millis(),
            commit_ms = committed.duration_since(committing).as_millis(),
            transaction_ms = committed.duration_since(entered_at).as_millis(),
            "committed session write"
        );
        Ok(result)
    }

    pub(crate) fn with_writer<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut connection = self.writer.lock().map_err(|_| "session writer poisoned")?;
        operation(&mut connection)
    }

    pub(crate) fn reader(&self) -> Result<Connection, String> {
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sql_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(sql_error)?;
        Ok(connection)
    }

    fn read_modify_write<T>(
        &self,
        ids: &[&SessionId],
        modify: impl FnOnce(&mut HashMap<String, SessionRecord>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.cas(ids, |records| Ok((modify(records)?, true)))
    }

    fn cas<T>(
        &self,
        ids: &[&SessionId],
        body: impl FnOnce(&mut HashMap<String, SessionRecord>) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let started = Instant::now();
        let mut connection = self.writer.lock().map_err(|_| "session writer poisoned")?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let acquired = Instant::now();
        let original = read_raw_records(&transaction, ids)?;
        let read = Instant::now();
        let mut records = decode_records(&original)?;
        let decoded = Instant::now();
        let (result, changed) = body(&mut records)?;
        #[cfg(feature = "test-support")]
        let withdrawn = records
            .values()
            .filter(|record| {
                record.restore_state.is_none()
                    && original
                        .get(&record.id.0)
                        .and_then(|value| value.get("restore_state"))
                        .is_some_and(|value| !value.is_null())
            })
            .map(|record| record.id.clone())
            .collect::<Vec<_>>();
        let writes = if changed {
            write_records(&transaction, &original, records)?
        } else {
            0
        };
        #[cfg(feature = "test-support")]
        if writes > 0 {
            commit_hooks::run(&self.path, &withdrawn)?;
        }
        let committing = Instant::now();
        transaction.commit().map_err(sql_error)?;
        let committed = Instant::now();
        drop(connection);
        tracing::info!(target: "server::session_transaction",
            commit_ms = committed.duration_since(committing).as_millis(),
            read_ms = read.duration_since(acquired).as_millis(),
            decode_ms = decoded.duration_since(read).as_millis(),
            wait_ms = acquired.duration_since(started).as_millis(),
            transaction_ms = committed.duration_since(acquired).as_millis(),
            records_written = writes,
            "committed session transaction"
        );
        Ok(result)
    }
}

#[derive(Clone, Copy)]
enum SessionIoKind {
    Read,
    Write,
    BoardApply,
}

impl SessionIoKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::BoardApply => "board_apply",
        }
    }
}

#[derive(Debug)]
pub struct SessionStoreHandle {
    store: Arc<SessionStore>,
    readers: Arc<tokio::sync::Semaphore>,
    writers: Arc<tokio::sync::Semaphore>,
    #[cfg(feature = "test-support")]
    queued_board_apply_for_test: tokio::sync::watch::Sender<()>,
}

impl SessionStoreHandle {
    pub fn new(store: SessionStore) -> Self {
        Self {
            store: Arc::new(store),
            readers: Arc::new(tokio::sync::Semaphore::new(4)),
            writers: Arc::new(tokio::sync::Semaphore::new(1)),
            #[cfg(feature = "test-support")]
            queued_board_apply_for_test: tokio::sync::watch::Sender::new(()),
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn subscribe_queued_board_apply_for_test(&self) -> tokio::sync::watch::Receiver<()> {
        self.queued_board_apply_for_test.subscribe()
    }

    pub(crate) async fn call<T, F>(&self, operation: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&SessionStore) -> Result<T, String> + Send + 'static,
    {
        self.run(Arc::clone(&self.writers), SessionIoKind::Write, operation)
            .await
    }

    pub(crate) async fn apply_board<T, F>(&self, operation: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, String> + Send + 'static,
    {
        self.run(
            Arc::clone(&self.writers),
            SessionIoKind::BoardApply,
            move |store| store.with_writer(operation),
        )
        .await
    }

    pub(crate) async fn read<T, F>(&self, operation: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&SessionStore) -> Result<T, String> + Send + 'static,
    {
        self.run(Arc::clone(&self.readers), SessionIoKind::Read, operation)
            .await
    }

    async fn run<T, F>(
        &self,
        admission: Arc<tokio::sync::Semaphore>,
        kind: SessionIoKind,
        operation: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&SessionStore) -> Result<T, String> + Send + 'static,
    {
        crate::host::awaited_leaf(crate::host::HostStateLeaf::SessionStore, kind.as_str(), async {
            let admitted_at = Instant::now();
            let acquire = admission.acquire_owned();
            #[cfg(feature = "test-support")]
            let acquire = async {
                use std::future::Future;

                let mut acquire = std::pin::pin!(acquire);
                std::future::poll_fn(|cx| {
                    let result = acquire.as_mut().poll(cx);
                    if matches!(kind, SessionIoKind::BoardApply) && result.is_pending() {
                        self.queued_board_apply_for_test.send_replace(());
                    }
                    result
                })
                .await
            };
            let permit = acquire.await.map_err(|_| "session storage closed")?;
            let admission_ms = admitted_at.elapsed().as_millis();
            let queued_at = Instant::now();
            let store = Arc::clone(&self.store);
            tokio::task::spawn_blocking(move || {
                let worker_ms = queued_at.elapsed().as_millis();
                let operation_at = Instant::now();
                let result = operation(&store);
                let operation_ms = operation_at.elapsed().as_millis();
                drop(permit);
                tracing::info!(target: "server::session_transaction", kind = kind.as_str(), admission_ms, worker_ms, operation_ms, success = result.is_ok(), "session storage operation settled");
                result
            })
            .await
            .map_err(|error| format!("session storage task failed: {error}"))?
        })
        .await
    }

    pub async fn update<F>(&self, session_id: &SessionId, update: F) -> Result<(), String>
    where
        F: FnOnce(&mut SessionRecord) + Send + 'static,
    {
        let session_id = session_id.clone();
        self.call(move |store| store.update(&session_id, update))
            .await
    }

    pub(crate) async fn checkpoint(
        &self,
        id: &SessionId,
    ) -> Result<Option<Box<SessionCheckpoint>>, String> {
        let id = id.clone();
        self.read(move |store| store.checkpoint(&id)).await
    }

    pub(crate) async fn initial_timing(
        &self,
        id: &SessionId,
    ) -> Result<protocol::AgentTimingTrace, String> {
        Ok(self
            .checkpoint(id)
            .await?
            .ok_or("Missing session for timing")?
            .timing)
    }

    pub async fn list(&self) -> Result<Vec<SessionRecord>, String> {
        self.read(move |store| store.list()).await
    }

    pub async fn get(&self, id: &SessionId) -> Option<SessionRecord> {
        let id = id.clone();
        self.read(move |store| Ok(store.get(&id)))
            .await
            .ok()
            .flatten()
    }

    pub async fn get_task_list(&self, id: &SessionId) -> Option<TaskList> {
        let id = id.clone();
        self.read(move |store| Ok(store.get_task_list(&id)))
            .await
            .ok()
            .flatten()
    }

    pub async fn set_task_list(&self, id: &SessionId, task_list: TaskList) -> Result<(), String> {
        let id = id.clone();
        self.call(move |store| store.set_task_list(&id, task_list))
            .await
    }

    pub async fn upsert_backend_session(
        &self,
        session: &BackendSession,
        parent_id: Option<SessionId>,
        project_id: Option<ProjectId>,
        custom_agent_id: Option<CustomAgentId>,
        launch_profile_id: Option<LaunchProfileId>,
    ) -> Result<SessionRecord, String> {
        let session = session.clone();
        self.call(move |store| {
            store.upsert_backend_session(
                &session,
                parent_id,
                project_id,
                custom_agent_id,
                launch_profile_id,
            )
        })
        .await
    }

    pub(crate) async fn upsert_owned_backend_session(
        &self,
        session: &BackendSession,
        parent_id: Option<SessionId>,
        project_id: Option<ProjectId>,
        custom_agent_id: Option<CustomAgentId>,
        launch_profile_id: Option<LaunchProfileId>,
        swarm_membership: Option<protocol::SwarmMembership>,
    ) -> Result<SessionRecord, String> {
        let session = session.clone();
        self.call(move |store| {
            store.upsert_owned_backend_session(
                &session,
                parent_id,
                project_id,
                custom_agent_id,
                launch_profile_id,
                swarm_membership,
            )
        })
        .await
    }

    pub async fn set_access_mode(
        &self,
        session_id: &SessionId,
        access_mode: protocol::BackendAccessMode,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_access_mode(&session_id, access_mode))
            .await
    }

    pub async fn set_alias(&self, session_id: &SessionId, alias: String) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_alias(&session_id, alias))
            .await
    }

    pub async fn set_alias_if_missing(
        &self,
        session_id: &SessionId,
        alias: String,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_alias_if_missing(&session_id, alias))
            .await
    }

    pub async fn set_user_alias(
        &self,
        session_id: &SessionId,
        user_alias: String,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_user_alias(&session_id, user_alias))
            .await
    }

    pub async fn set_generated_alias_if_no_user_alias(
        &self,
        session_id: &SessionId,
        alias: String,
    ) -> Result<bool, String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_generated_alias_if_no_user_alias(&session_id, alias))
            .await
    }

    pub async fn set_session_settings(
        &self,
        session_id: &SessionId,
        settings: SessionSettingsValues,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_session_settings(&session_id, settings))
            .await
    }

    pub async fn move_to_project(
        &self,
        session_id: &SessionId,
        project_id: Option<ProjectId>,
        roots: Vec<String>,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.move_to_project(&session_id, project_id, roots))
            .await
    }

    pub(crate) async fn set_restore_state(
        &self,
        session_id: &SessionId,
        restore_state: SessionRestoreState,
        parent_agent_id: Option<protocol::AgentId>,
    ) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.set_restore_state(&session_id, restore_state, parent_agent_id))
            .await
    }

    pub(crate) async fn reserve_startup(
        &self,
        reservation: StartupReservation,
    ) -> Result<Vec<protocol::QueuedMessageEntry>, String> {
        self.call(move |store| store.reserve_startup(reservation))
            .await
    }

    pub(crate) async fn update_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
        update: impl FnOnce(&mut StartupReservation) + Send + 'static,
    ) -> Result<(), String> {
        let agent_id = agent_id.clone();
        self.call(move |store| store.update_startup_reservation(&agent_id, update))
            .await
    }

    pub(crate) async fn remove_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
    ) -> Result<(), String> {
        let agent_id = agent_id.clone();
        self.call(move |store| store.remove_startup_reservation(&agent_id))
            .await
    }

    pub(crate) async fn startup_reservations(&self) -> Result<Vec<StartupReservation>, String> {
        self.read(|store| store.startup_reservations()).await
    }

    pub(crate) async fn promote_startup_reservation(
        &self,
        agent_id: &protocol::AgentId,
        session_id: &SessionId,
        restore_state: Option<SessionRestoreState>,
        parent_agent_id: Option<protocol::AgentId>,
    ) -> Result<(), String> {
        let agent_id = agent_id.clone();
        let session_id = session_id.clone();
        self.call(move |store| {
            store.promote_startup_reservation(
                &agent_id,
                &session_id,
                restore_state,
                parent_agent_id,
            )
        })
        .await
    }

    pub(crate) async fn clear_restore_states(
        &self,
        session_ids: &HashSet<SessionId>,
    ) -> Result<(), String> {
        let session_ids = session_ids.clone();
        self.call(move |store| store.clear_restore_states(&session_ids))
            .await
    }

    pub async fn detach_project(&self, project_id: &ProjectId) -> Result<Vec<SessionId>, String> {
        let project_id = project_id.clone();
        self.call(move |store| store.detach_project(&project_id))
            .await
    }

    pub async fn delete_for_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<SessionId>, String> {
        let project_id = project_id.clone();
        self.call(move |store| store.delete_for_project(&project_id))
            .await
    }

    pub(crate) async fn save_task_usage_snapshot(
        &self,
        snapshot: protocol::TaskAgentUsageSnapshot,
    ) -> Result<(), String> {
        self.call(move |store| store.save_task_usage_snapshot(snapshot))
            .await
    }

    pub async fn delete(&self, session_id: &SessionId) -> Result<(), String> {
        let session_id = session_id.clone();
        self.call(move |store| store.delete(&session_id)).await
    }

    pub async fn compacted_successor_chain(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<SessionId>, String> {
        let session_id = session_id.clone();
        self.read(move |store| store.compacted_successor_chain(&session_id))
            .await
    }

    pub async fn compacted_ancestor_chain(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<SessionId>, String> {
        let session_id = session_id.clone();
        self.read(move |store| store.compacted_ancestor_chain(&session_id))
            .await
    }

    pub async fn effective_name(&self, session_id: &SessionId) -> Option<String> {
        let session_id = session_id.clone();
        self.read(move |store| Ok(store.effective_name(&session_id)))
            .await
            .ok()
            .flatten()
    }

    pub async fn summaries(&self) -> Result<Vec<SessionSummary>, String> {
        self.read(move |store| store.summaries()).await
    }

    pub async fn summaries_for_scope(
        &self,
        scope: SessionListScope,
    ) -> Result<Vec<SessionSummary>, String> {
        self.read(move |store| store.summaries_for_scope(scope))
            .await
    }

    pub(crate) async fn summaries_for_scope_with_backend_storage(
        &self,
        scope: SessionListScope,
        backend_storage: &crate::backend::BackendStorage,
    ) -> Result<Vec<SessionSummary>, String> {
        let backend_storage = backend_storage.clone();
        self.read(move |store| {
            store.summaries_for_scope_with_backend_storage(scope, &backend_storage)
        })
        .await
    }
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("session database: {error}")
}

fn read_raw_records(
    connection: &Connection,
    ids: &[&SessionId],
) -> Result<HashMap<String, Value>, String> {
    let mut records = HashMap::new();
    if ids.is_empty() {
        let mut statement = connection
            .prepare("SELECT id, record FROM sessions")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql_error)?;
        for row in rows {
            let (id, json) = row.map_err(sql_error)?;
            records.insert(
                id,
                serde_json::from_str(&json)
                    .map_err(|error| format!("decode session JSON: {error}"))?,
            );
        }
    } else {
        let mut statement = connection
            .prepare("SELECT record FROM sessions WHERE id=?1")
            .map_err(sql_error)?;
        for id in ids {
            let json: Option<String> = statement
                .query_row([&id.0], |row| row.get(0))
                .optional()
                .map_err(sql_error)?;
            if let Some(json) = json {
                records.insert(
                    id.0.clone(),
                    serde_json::from_str(&json)
                        .map_err(|error| format!("decode session JSON: {error}"))?,
                );
            }
        }
    }
    Ok(records)
}

fn decode_records(raw: &HashMap<String, Value>) -> Result<HashMap<String, SessionRecord>, String> {
    raw.iter()
        .map(|(id, value)| {
            let mut record = SessionRecord::deserialize(value)
                .map_err(|error| format!("decode session record: {error}"))?;
            if record.id.0 != *id {
                return Err("session record ID differs from its key".to_owned());
            }
            ensure_backend_binding(&mut record);
            Ok((id.clone(), record))
        })
        .collect()
}

fn read_records(
    connection: &Connection,
    ids: &[&SessionId],
) -> Result<HashMap<String, SessionRecord>, String> {
    decode_records(&read_raw_records(connection, ids)?)
}

fn write_records(
    transaction: &rusqlite::Transaction<'_>,
    original: &HashMap<String, Value>,
    records: HashMap<String, SessionRecord>,
) -> Result<usize, String> {
    let mut writes = 0;
    for id in original.keys().filter(|id| !records.contains_key(*id)) {
        transaction
            .execute("DELETE FROM sessions WHERE id=?1", [id])
            .map_err(sql_error)?;
        transaction
            .execute("DELETE FROM session_tasks WHERE id=?1", [id])
            .map_err(sql_error)?;
        transaction
            .execute(
                "DELETE FROM agent_recovery_states WHERE session_id=?1",
                [id],
            )
            .map_err(sql_error)?;
        writes += 1;
    }
    for (id, mut record) in records {
        if let Some(agent) = record
            .restore_state
            .as_ref()
            .and_then(|restore| restore.agent_id.as_ref())
            && agent_close_recorded(transaction, agent)?
        {
            record.restore_state = None;
            record.turn_recovery = None;
            record.queued_messages.clear();
        }
        let mut value = original
            .get(&id)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        merge_record(&mut value, &record)?;
        if original.get(&id) == Some(&value) {
            continue;
        }
        transaction.execute("INSERT INTO sessions (id, record) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record", params![id, value.to_string()]).map_err(sql_error)?;
        if !original.contains_key(&id) {
            transaction
                .execute("INSERT INTO session_accounting(id) VALUES (?1)", [&id])
                .map_err(sql_error)?;
            transaction
                .execute(
                    "INSERT INTO session_timing(id,record) VALUES (?1,?2)",
                    params![id, initial_timing()?],
                )
                .map_err(sql_error)?;
        }
        writes += 1;
    }
    Ok(writes)
}

fn decode_document<T: serde::de::DeserializeOwned>(json: &str, kind: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|error| {
        format!(
            "Cannot decode {kind}: {:?} at {}:{}",
            error.classify(),
            error.line(),
            error.column()
        )
    })
}

fn decode_optional_checkpoint<T: serde::de::DeserializeOwned>(
    json: Option<String>,
) -> Result<Option<T>, String> {
    json.as_deref()
        .map(|value| decode_document(value, "accounting checkpoint"))
        .transpose()
}

fn initial_timing() -> Result<String, String> {
    serde_json::to_string(&protocol::AgentTimingTrace::default())
        .map_err(|error| format!("encode initial session timing: {error}"))
}

fn migrate_session_checkpoints(transaction: &rusqlite::Transaction<'_>) -> Result<(), String> {
    transaction
        .execute_batch(
            "CREATE TABLE session_accounting (
             id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
             accounting TEXT, native_usage TEXT
         );
         CREATE TABLE session_timing (
             id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
             record TEXT NOT NULL
         );
         INSERT INTO session_accounting
             SELECT id, NULLIF(record -> '$.task_usage_accounting','null'),
                    NULLIF(record -> '$.model_request_usage','null') FROM sessions;",
        )
        .map_err(sql_error)?;
    transaction.execute(
        "INSERT INTO session_timing SELECT id, COALESCE(record -> '$.task_timing', ?1) FROM sessions",
        [initial_timing()?],
    ).map_err(sql_error)?;
    // Validate the extracted documents before retiring the inline fields.
    let mut query = transaction.prepare(
        "SELECT a.accounting, a.native_usage, t.record FROM session_accounting a JOIN session_timing t USING(id)"
    ).map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        decode_optional_checkpoint::<protocol::TaskUsageAccounting>(
            row.get(0).map_err(sql_error)?,
        )?;
        decode_optional_checkpoint::<protocol::ModelRequestTokenUsage>(
            row.get(1).map_err(sql_error)?,
        )?;
        decode_document::<protocol::AgentTimingTrace>(
            &row.get::<_, String>(2).map_err(sql_error)?,
            "timing checkpoint",
        )?;
    }
    transaction.execute(
        "UPDATE sessions SET record=json_remove(record,'$.task_usage_accounting','$.model_request_usage','$.task_timing')",
        [],
    ).map_err(sql_error)?;
    Ok(())
}

fn write_timing(
    transaction: &rusqlite::Transaction<'_>,
    id: &SessionId,
    timing: &protocol::AgentTimingTrace,
) -> Result<(), String> {
    let json =
        serde_json::to_string(timing).map_err(|error| format!("encode task timing: {error}"))?;
    let rows = transaction
        .execute(
            "UPDATE session_timing SET record=?2 WHERE id=?1",
            params![id.0, json],
        )
        .map_err(sql_error)?;
    if rows != 1 {
        return Err("Session timing checkpoint is missing".into());
    }
    Ok(())
}

fn write_accounting(
    transaction: &rusqlite::Transaction<'_>,
    id: &SessionId,
    accounting: &protocol::TaskUsageAccounting,
    native_usage: Option<&protocol::ModelRequestTokenUsage>,
) -> Result<(), String> {
    let accounting = serde_json::to_string(accounting)
        .map_err(|error| format!("encode task accounting: {error}"))?;
    let native = native_usage
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| format!("encode native usage: {error}"))?;
    let rows = transaction.execute(
        "UPDATE session_accounting SET accounting=?2, native_usage=COALESCE(?3,native_usage) WHERE id=?1",
        params![id.0, accounting, native],
    ).map_err(sql_error)?;
    if rows != 1 {
        return Err("Session accounting checkpoint is missing".into());
    }
    Ok(())
}

fn read_agent_recovery(
    connection: &Connection,
    agent: &protocol::AgentId,
    session: &SessionId,
) -> Result<Option<AgentRecoveryState>, String> {
    let row = connection
        .query_row(
            "SELECT session_id, record FROM agent_recovery_states WHERE agent_id=?1",
            [&agent.0],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|(saved_session, json)| {
        if saved_session != session.0 {
            return Err("Agent recovery session binding changed".to_owned());
        }
        serde_json::from_str(&json)
            .map_err(|error| format!("Cannot decode agent recovery: {error}"))
    })
    .transpose()
}

fn write_agent_recovery(
    connection: &Connection,
    agent: &protocol::AgentId,
    session: &SessionId,
    state: &AgentRecoveryState,
) -> Result<(), String> {
    let json = serde_json::to_string(state)
        .map_err(|error| format!("Cannot encode agent recovery: {error}"))?;
    connection.execute("INSERT INTO agent_recovery_states(agent_id, session_id, record) VALUES (?1, ?2, ?3) ON CONFLICT(agent_id) DO UPDATE SET session_id=excluded.session_id, record=excluded.record", params![agent.0, session.0, json]).map_err(sql_error)?;
    Ok(())
}

fn migrate_agent_recovery_ownership(transaction: &rusqlite::Transaction<'_>) -> Result<(), String> {
    #[derive(Deserialize)]
    struct LegacyRecovery {
        turn_recovery: Option<TurnRecovery>,
        queued_messages: Vec<protocol::QueuedMessageEntry>,
        #[serde(default)]
        restoration: Option<SessionRestoreState>,
        #[serde(default)]
        parent_agent_id: Option<protocol::AgentId>,
    }
    let original = read_raw_records(transaction, &[])?;
    let mut sessions = decode_records(&original)?;
    for record in sessions.values_mut() {
        if let Some(owner) = &mut record.restore_state
            && owner.agent_id.is_none()
        {
            owner.agent_id = Some(protocol::AgentId(uuid::Uuid::new_v4().to_string()));
        }
    }
    let owners = sessions
        .values()
        .filter_map(|record| {
            record
                .restore_state
                .as_ref()
                .and_then(|owner| owner.agent_id.clone())
                .map(|agent| (record.id.clone(), agent))
        })
        .collect::<HashMap<_, _>>();
    let parent_for = |record: &SessionRecord| match &record.parent_id {
        None => AgentRestorationParent::Root,
        Some(session) => match owners.get(session) {
            Some(agent) => AgentRestorationParent::Agent(agent.clone()),
            None => AgentRestorationParent::UnrestoredSession(session.clone()),
        },
    };
    let mut query = transaction
        .prepare("SELECT agent_id, session_id, record FROM agent_recovery_states")
        .map_err(sql_error)?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    drop(query);
    let mut migrated = HashSet::new();
    for (agent, session, json) in rows {
        let value: Value = serde_json::from_str(&json)
            .map_err(|error| format!("Cannot decode legacy recovery: {error}"))?;
        let selected = owners
            .get(&SessionId(session.clone()))
            .is_some_and(|id| id.0 == agent);
        let legacy: LegacyRecovery = serde_json::from_value(value.clone())
            .map_err(|error| format!("Cannot decode legacy custody: {error}"))?;
        let record = sessions
            .get(&session)
            .ok_or("Legacy recovery session is missing")?;
        let parent = if value.get("parent_agent_id").is_some() {
            match legacy.parent_agent_id {
                Some(id) => AgentRestorationParent::Agent(id),
                None => AgentRestorationParent::Root,
            }
        } else if selected {
            parent_for(record)
        } else {
            return Err("Legacy recovery parent identity cannot be established".to_owned());
        };
        let state = AgentRecoveryState {
            turn_recovery: legacy.turn_recovery,
            queued_messages: legacy.queued_messages,
            restoration: if selected {
                record.restore_state.clone()
            } else {
                legacy.restoration
            },
            parent,
        };
        let agent = protocol::AgentId(agent);
        write_agent_recovery(transaction, &agent, &record.id, &state)?;
        migrated.insert(agent);
    }
    for record in sessions.values() {
        if let Some(owner) = &record.restore_state {
            let agent = owner
                .agent_id
                .as_ref()
                .ok_or("Migrated restoration identity is missing")?;
            if !migrated.contains(agent) {
                write_agent_recovery(
                    transaction,
                    agent,
                    &record.id,
                    &AgentRecoveryState {
                        turn_recovery: record.turn_recovery,
                        queued_messages: record.queued_messages.clone(),
                        restoration: Some(owner.clone()),
                        parent: parent_for(record),
                    },
                )?;
            }
        }
    }
    write_records(transaction, &original, sessions)?;
    Ok(())
}

fn agent_close_recorded(
    connection: &Connection,
    agent: &protocol::AgentId,
) -> Result<bool, String> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_close_intents WHERE agent_id=?1)",
            [&agent.0],
            |row| row.get(0),
        )
        .map_err(sql_error)
}

fn read_reservation(
    connection: &Connection,
    agent_id: &protocol::AgentId,
) -> Result<Option<StartupReservation>, String> {
    connection
        .query_row(
            "SELECT record FROM startup_reservations WHERE id=?1",
            [&agent_id.0],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?
        .map(|json| {
            serde_json::from_str(&json)
                .map_err(|error| format!("decode startup reservation: {error}"))
        })
        .transpose()
}

fn write_reservation(
    connection: &Connection,
    reservation: &StartupReservation,
) -> Result<(), String> {
    let json = serde_json::to_string(reservation)
        .map_err(|error| format!("encode startup reservation: {error}"))?;
    connection
        .execute(
            "INSERT INTO startup_reservations (id, record) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record",
            params![reservation.agent_id.0, json],
        )
        .map_err(sql_error)?;
    Ok(())
}

fn merge_record(value: &mut Value, record: &SessionRecord) -> Result<(), String> {
    let Value::Object(encoded) =
        serde_json::to_value(record).map_err(|error| format!("encode session: {error}"))?
    else {
        return Err("encoded session must be an object".to_owned());
    };
    let object = value
        .as_object_mut()
        .ok_or("session record must be an object")?;
    object.extend(encoded);
    Ok(())
}

fn legacy_records(path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(format!("read legacy session data: {error}")),
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse legacy session data: {error}"))?;
    value
        .get("records")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| "legacy session records must be an object".to_owned())
}

fn import_json(connection: &Connection, path: &Path) -> Result<(), String> {
    let records = legacy_records(path)?;
    let tasks = legacy_records(&path.with_extension("task-lists.json"))?;
    let mut imported = 0;
    let mut archived = 0;
    for (id, mut value) in records {
        let object = value
            .as_object_mut()
            .ok_or("legacy session record must be an object")?;
        if object.get("backend_kind").and_then(Value::as_str) == Some("gemini") {
            connection
                .execute(
                    "INSERT INTO archived_sessions VALUES (?1, ?2)",
                    params![id, value.to_string()],
                )
                .map_err(sql_error)?;
            archived += 1;
            continue;
        }
        match object.get("backend_kind").and_then(Value::as_str) {
            Some(LEGACY_ACP_BACKEND) => {
                object.insert(
                    "backend_kind".to_owned(),
                    Value::String(KIRO_BACKEND.to_owned()),
                );
            }
            Some(KIRO_BACKEND) if !matches!(object.get("launch_profile_id"), Some(Value::String(profile)) if !profile.trim().is_empty()) =>
            {
                object.insert(
                    "launch_profile_id".to_owned(),
                    Value::String(KIRO_LAUNCH_PROFILE_ID.to_owned()),
                );
            }
            _ => {}
        }
        let mut record: SessionRecord = serde_json::from_value(value.clone())
            .map_err(|error| format!("import session record: {error}"))?;
        if record.id.0 != id {
            return Err("legacy session record ID differs from its key".to_owned());
        }
        if !crate::backend::native_session_id_is_valid(record.backend_kind, &record.id) {
            record.resumable = false;
        }
        ensure_backend_binding(&mut record);
        merge_record(&mut value, &record)?;
        connection
            .execute(
                "INSERT INTO sessions VALUES (?1, ?2)",
                params![id, value.to_string()],
            )
            .map_err(sql_error)?;
        imported += 1;
    }
    let task_count = tasks.len();
    for (id, value) in tasks {
        serde_json::from_value::<TaskList>(value.clone())
            .map_err(|error| format!("import task list: {error}"))?;
        connection
            .execute(
                "INSERT INTO session_tasks VALUES (?1, ?2)",
                params![id, value.to_string()],
            )
            .map_err(sql_error)?;
    }
    tracing::info!(
        sessions = imported,
        archived_sessions = archived,
        task_lists = task_count,
        "staged legacy session import; original JSON retained"
    );
    Ok(())
}

fn ensure_backend_binding(record: &mut SessionRecord) {
    if record.backend_bindings.is_empty() {
        record.backend_bindings.push(BackendSessionBinding {
            generation: 0,
            backend_kind: record.backend_kind,
            provider_session_id: record.id.clone(),
            created_at_ms: record.created_at_ms,
            created_by_compaction: None,
        });
        record.active_backend_binding_generation = 0;
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_millis() as u64
}

pub(crate) fn session_record_is_resumable(
    record: &SessionRecord,
    backend_storage: &crate::backend::BackendStorage,
) -> bool {
    crate::backend::stored_session_is_resumable(
        record.backend_kind,
        &record.id,
        record.resumable,
        record.parent_id.is_some(),
        record.compacted_to_session_id.is_some(),
        backend_storage,
    )
}

pub(crate) fn session_summary_matches_scope(
    summary: &SessionSummary,
    scope: SessionListScope,
) -> bool {
    match scope {
        SessionListScope::RootSessions => summary.parent_id.is_none(),
        SessionListScope::AllSessions => true,
    }
}

#[cfg(feature = "test-support")]
pub mod commit_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    use protocol::SessionId;

    type Hook = Box<dyn FnOnce() -> Result<(), String> + Send>;
    enum Target {
        AnyCommit,
        RestorationWithdrawal(SessionId),
        TaskUsageArchive,
        RecoveryBinding(SessionId),
        AgentCloseIntent(protocol::AgentId),
    }
    struct PendingHook {
        target: Target,
        callback: Hook,
    }
    static HOOKS: OnceLock<Mutex<HashMap<PathBuf, PendingHook>>> = OnceLock::new();

    pub struct InstalledHook(PathBuf);

    impl InstalledHook {
        pub fn install(path: PathBuf, hook: Hook) -> Self {
            Self::install_target(path, Target::AnyCommit, hook)
        }

        pub fn install_task_usage_archive(path: PathBuf, hook: Hook) -> Self {
            Self::install_target(path, Target::TaskUsageArchive, hook)
        }

        pub fn install_agent_close_intent(
            path: PathBuf,
            agent: protocol::AgentId,
            hook: Hook,
        ) -> Self {
            Self::install_target(path, Target::AgentCloseIntent(agent), hook)
        }

        pub fn install_recovery_binding(path: PathBuf, session: SessionId, hook: Hook) -> Self {
            Self::install_target(path, Target::RecoveryBinding(session), hook)
        }

        pub fn install_restoration_withdrawal(
            path: PathBuf,
            session: SessionId,
            hook: Hook,
        ) -> Self {
            Self::install_target(path, Target::RestorationWithdrawal(session), hook)
        }

        fn install_target(path: PathBuf, target: Target, hook: Hook) -> Self {
            let previous = HOOKS.get_or_init(Mutex::default).lock().unwrap().insert(
                path.clone(),
                PendingHook {
                    target,
                    callback: hook,
                },
            );
            assert!(previous.is_none(), "session commit hook already installed");
            Self(path)
        }
    }

    impl Drop for InstalledHook {
        fn drop(&mut self) {
            HOOKS
                .get_or_init(Mutex::default)
                .lock()
                .unwrap()
                .remove(&self.0);
        }
    }

    pub(super) fn run(path: &Path, withdrawn: &[SessionId]) -> Result<(), String> {
        run_at(path, withdrawn, false, None, &[])
    }

    pub(super) fn archive(path: &Path) -> Result<(), String> {
        run_at(path, &[], true, None, &[])
    }

    pub(super) fn recovery_binding(path: &Path, session: &SessionId) -> Result<(), String> {
        run_at(path, &[], false, Some(session), &[])
    }

    pub(super) fn agent_close_intent(
        path: &Path,
        agents: &[protocol::AgentId],
    ) -> Result<(), String> {
        run_at(path, &[], false, None, agents)
    }

    fn run_at(
        path: &Path,
        withdrawn: &[SessionId],
        archive: bool,
        binding: Option<&SessionId>,
        closing: &[protocol::AgentId],
    ) -> Result<(), String> {
        let hook = {
            let mut hooks = HOOKS.get_or_init(Mutex::default).lock().unwrap();
            let matches = hooks.get(path).is_some_and(|hook| match &hook.target {
                Target::AnyCommit => true,
                Target::RestorationWithdrawal(session) => withdrawn.contains(session),
                Target::TaskUsageArchive => archive,
                Target::RecoveryBinding(session) => binding == Some(session),
                Target::AgentCloseIntent(agent) => closing.contains(agent),
            });
            if matches { hooks.remove(path) } else { None }
        };
        hook.map_or(Ok(()), |hook| {
            let boundary = match hook.target {
                Target::AnyCommit => "any-commit",
                Target::RestorationWithdrawal(_) => "restoration-withdrawal",
                Target::TaskUsageArchive => "task-usage-archive",
                Target::RecoveryBinding(_) => "agent-recovery-binding",
                Target::AgentCloseIntent(_) => "agent-close-intent",
            };
            eprintln!("Session commit injection diagnostic: boundary={boundary}");
            (hook.callback)()
        })
    }
}

pub(crate) fn mark_compacted_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    old: &SessionId,
    new: &SessionId,
    summary: String,
    card_id: protocol::BoardCardId,
) -> Result<(), String> {
    if old == new {
        return Err("cannot compact a session into itself".into());
    }
    let original = read_raw_records(transaction, &[old, new])?;
    let mut records = decode_records(&original)?;
    let now = now_ms();
    let old_record = records
        .get_mut(&old.0)
        .ok_or("cannot compact missing old session")?;
    old_record.resumable = false;
    old_record.compacted_to_session_id = Some(new.clone());
    old_record.compacted_at_ms = Some(now);
    old_record.compaction_summary_preview = Some(summary.clone());
    old_record.updated_at_ms = now;
    let new_record = records
        .get_mut(&new.0)
        .ok_or("cannot compact into missing new session")?;
    new_record.board_card_id = Some(card_id);
    new_record.compacted_from_session_id = Some(old.clone());
    new_record.compacted_at_ms = Some(now);
    new_record.compaction_summary_preview = Some(summary);
    new_record.updated_at_ms = now;
    write_records(transaction, &original, records)?;
    Ok(())
}
