use std::collections::{HashMap, HashSet, VecDeque};

use leptos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::bridge::{LocalSubmissionId, SubmissionTransportOutcome};
pub use mobile_shell_types::{
    LocalHostId, MobileShellError, PairedHostConnectionStatus, PairedHostSummary,
};
pub use protocol::MobileServiceAuthState;
use protocol::types::AgentCompactNotifyPayload;
use protocol::{
    AgentId, AgentOrigin, BackendKind, BackendSetupInfo, ChatMessage, ChatMessageId,
    CompactionObservationId, CompactionOperationId, ContextCompactionCapabilityPayload,
    ContextCompactionNotifyPayload, ContextCompactionTimelineEvent, CustomAgent, CustomAgentId,
    DiffContextMode, HostAbsPath, HostBrowseEntriesPayload, HostBrowseErrorPayload,
    HostBrowseOpenedPayload, McpServerConfig, McpServerId, MessageMetadataUpdateData,
    MobileAccessErrorCode, Project, ProjectDiffScope, ProjectFileContentsPayload,
    ProjectGitDiffFile, ProjectId, ProjectPath, ProjectRootGitStatus, ProjectRootPath,
    QueuedMessageEntry, Review, ReviewErrorPayload, ReviewId, ReviewSummary, SessionId,
    SessionListCursor, SessionListPageInfo, SessionListPageStatus, SessionSchemaEntry,
    SessionSettingsSchema, SessionSettingsValues, SessionSummary, Skill, SkillId, Steering,
    SteeringId, StreamPath, TaskList, Team, TeamCompactNotifyPayload, TeamDraft, TeamDraftId,
    TeamMember, TeamMemberBindingPayload, TeamMemberId, TeamMemberShuffleSuggestion,
    TeamPresetCatalog, ToolExecutionCompletedData, ToolRequest, TydeReleaseVersion,
};
use settings_model::HostSettings;

#[derive(Clone)]
pub struct SettingsWrite {
    pub id: protocol::SettingsWriteId,
    pub request_kind: protocol::FrameKind,
    pub outcome: Option<Result<(), String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SwarmComposerDraft {
    pub publication: Option<protocol::SwarmHumanPost>,
    pub host: LocalHostId,
    pub swarm_id: protocol::SwarmId,
    pub board: protocol::SwarmBoard,
    pub thread_id: Option<protocol::SwarmThreadId>,
    pub text: String,
    pub mentions: Vec<protocol::SwarmMemberId>,
    pub publication_id: Option<protocol::SwarmPublicationId>,
    pub pending: bool,
    pub error: Option<String>,
}

// ── Tool output viewing mode ───────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOutputMode {
    Summary,
    Compact,
    Full,
}

// ── Connection status ──────────────────────────────────────────────────

/// How a pending heartbeat stopped being pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeartbeatOutcome {
    Acknowledged,
    ReplacementRequested,
    SendFailed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Bootstrapping,
    Connected,
    /// The last attempt failed and another follows automatically.
    Retrying(String),
    Error(String),
    /// The MQTT transport connected, but the Tyde application handshake was
    /// rejected because the host speaks a protocol version this build cannot.
    /// This is a higher-order truth than transport connectivity: it stays true
    /// across transport reconnects, so it is **sticky** — automatic reconnect
    /// statuses (`Connecting`/`Connected`/`Disconnected`/`Failed`) must not
    /// overwrite it (see `app::apply_connection_status`). Only a successful
    /// `Welcome` (a genuinely compatible reconnect) or forgetting the host
    /// clears it. Carries the typed protocol numbers so the UI can render an
    /// actionable "update required" message instead of an indefinite spinner.
    /// `release_version` is the host's exact published build from the reject
    /// (`RejectPayload::release_version`) when the host sent one, so the message
    /// can name the host build rather than only bare protocol integers.
    UpdateRequired {
        host_protocol: u32,
        app_protocol: u32,
        release_version: Option<TydeReleaseVersion>,
    },
    /// A managed pairing stopped with a terminal, user-actionable failure: it
    /// needs the user to sign in with Tyggs again (`ServiceAuthRequired` /
    /// `PassRequired`) or re-pair (`RepairRequired`). The connection actor has
    /// stopped retrying, so the picker renders an explicit action (sign-in /
    /// re-pair / forget) instead of a spinner or a dismissible generic error
    /// (findings #3/#7). Carries the typed code so the UI picks the right action.
    NeedsAction {
        code: MobileAccessErrorCode,
        message: String,
    },
}

/// Whether `code` is a terminal, user-actionable managed-access failure that the
/// UI should surface with a sign-in / re-pair affordance rather than a generic
/// error or an endless spinner.
pub fn is_actionable_managed_failure(code: MobileAccessErrorCode) -> bool {
    matches!(
        code,
        MobileAccessErrorCode::ServiceAuthRequired
            | MobileAccessErrorCode::PassRequired
            | MobileAccessErrorCode::RepairRequired
    )
}

/// Whether the actionable failure is specifically a "sign in with Tyggs again"
/// case (vs. a "re-pair" case). Drives which button the UI shows.
pub fn needs_tyggs_sign_in(code: MobileAccessErrorCode) -> bool {
    matches!(
        code,
        MobileAccessErrorCode::ServiceAuthRequired | MobileAccessErrorCode::PassRequired
    )
}

/// Actionable, user-facing message for an incompatible-protocol reject. Shared
/// by every surface that renders [`ConnectionStatus::UpdateRequired`] so the
/// wording stays consistent. Names the host build when the reject carried a
/// `release_version`; otherwise falls back to the protocol integers alone.
pub fn update_required_message(
    host_protocol: u32,
    app_protocol: u32,
    release_version: Option<&TydeReleaseVersion>,
) -> String {
    match release_version {
        Some(version) => format!(
            "Update required — host build {version} (protocol {host_protocol}, app protocol {app_protocol})"
        ),
        None => {
            format!("Update required — host protocol {host_protocol}, app protocol {app_protocol}")
        }
    }
}

impl From<PairedHostConnectionStatus> for ConnectionStatus {
    fn from(status: PairedHostConnectionStatus) -> Self {
        match status {
            PairedHostConnectionStatus::Connecting => ConnectionStatus::Connecting,
            PairedHostConnectionStatus::Connected => ConnectionStatus::Bootstrapping,
            PairedHostConnectionStatus::Disconnected { .. } => ConnectionStatus::Disconnected,
            PairedHostConnectionStatus::Retrying { message } => ConnectionStatus::Retrying(message),
            PairedHostConnectionStatus::Failed { code, message } => {
                connection_failed_status(code, message)
            }
        }
    }
}

/// Maps a terminal `Failed { code, message }` onto the connection status the UI
/// renders: an actionable [`ConnectionStatus::NeedsAction`] for sign-in / re-pair
/// cases, otherwise a plain error.
pub fn connection_failed_status(code: MobileAccessErrorCode, message: String) -> ConnectionStatus {
    if is_actionable_managed_failure(code) {
        ConnectionStatus::NeedsAction { code, message }
    } else {
        ConnectionStatus::Error(message)
    }
}

// ── Outbound submission recovery ───────────────────────────────────────
//
// The typed transport vocabulary — `LocalSubmissionId`, `Accepted`,
// `SendRejected`, and the four transport facts in `SubmissionTransportOutcome`
// — is owned and minted by the connection layer (`crate::bridge`). It is
// consumed here, never re-declared: a parallel copy of those types in `state`
// would be two sources of truth for one wire fact.
//
// What `state` owns is the *recovery model* built on top of them: what the
// client is holding for the user, for which target, and what it is allowed to
// claim about it.
//
// The client makes **no** claim about server receipt or application, and never
// attributes a server event to a submission. There is no event correlation and
// no inference available under the current protocol: a record is retired only
// on a client-local *transport* fact, never on a server event.

/// Stable, client-local identity for one **logical** submission — the thing the
/// user made, as distinct from one transport attempt at sending it.
///
/// A [`LocalSubmissionId`] names a single attempt: a deliberate resend mints a
/// brand-new one, and the old record is retired. The UI that *originated* the
/// submission — a tool card sitting in the transcript — has to keep describing it
/// across those attempts, so it holds this instead and the replacement record
/// inherits it.
///
/// This is **not** correlation with any server event. It never goes on the wire.
/// It is a UI identity, and it says nothing about what the host did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SubmissionOriginId(pub u64);

/// Why a submission's record left the pending store *without* the transport
/// finishing with it.
///
/// A record disappearing is ambiguous on its own: it can mean the broker
/// acknowledged the publish, or it can mean the user took the message back.
/// "Queued locally" is the last true statement about the first and an outright
/// lie about the second, so the client records the fact it actually knows rather
/// than guessing from the absence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionWithdrawal {
    /// The user discarded it. It will never be sent.
    Discarded,
    /// The user pulled the text back into the composer. It is theirs again.
    ReturnedToComposer,
}

/// What became of a logical submission, from the point of view of the UI that
/// created it.
///
/// Every variant is a fact the client actually holds. None of them claims the
/// host received or applied anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionLifecycle {
    /// Admitted and still on its way out (or already retired by a transport ack —
    /// which is a transport fact only, and leaves "queued locally" as the last
    /// true thing that can be said).
    QueuedLocally,
    /// Definitely never transmitted.
    NotSent,
    /// May or may not have reached the host.
    DeliveryUnknown,
    /// The user took it back.
    Withdrawn(SubmissionWithdrawal),
}

/// A terminal fact about a logical submission the user took back.
///
/// Carries the host so the fact can be dropped at the one point where every UI
/// that could consult it is provably gone — see [`AppState::clear_host_runtime`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawnSubmission {
    pub local_host_id: LocalHostId,
    pub withdrawal: SubmissionWithdrawal,
}

/// A withdrawal count that is implausible for a human tapping Discard, and so
/// almost certainly means something is minting withdrawals in a loop.
///
/// **This does not evict.** Dropping a withdrawal is dropping the truth about a
/// message the user destroyed, and there is no count at which that becomes
/// acceptable. It logs, loudly, so a real leak is visible instead of silently
/// eating the facts that make the UI honest.
const IMPLAUSIBLE_WITHDRAWAL_COUNT: usize = 4096;

/// Where a submission was headed.
///
/// A new-chat submission has **no agent**: the agent does not exist yet, and
/// guessing which `NewAgent` is "ours" is exactly the inference this model
/// bans. New-chat recovery is therefore host-scoped, never agent-scoped.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubmissionTarget {
    /// Spawns a new agent. No agent ownership is known or guessed.
    NewChat,
    /// Sent to an agent that already exists — ownership is known, because that
    /// is the agent we sent to.
    Agent(AgentRef),
}

/// Resting state of a recovery record.
///
/// Neither a socket acknowledgement nor a pending record claims actor admission.
/// Atomic human input retains custody until its typed server outcome arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingSubmissionState {
    /// Admitted to this connection's bounded outbound queue. Held **silently** —
    /// no banner, no artifact, no announcement. The happy path is
    /// indistinguishable from having no recovery model at all.
    QueuedLocally,
    /// Transport did not transmit it, or the actor explicitly refused it.
    /// The prompt was not admitted and can safely be offered again.
    NotSent,
    /// May or may not have reached the host. Persists until the user explicitly
    /// resolves it.
    DeliveryUnknown,
}

impl PendingSubmissionState {
    /// Whether this record is shown to the user at all. Pending work is
    /// surfaced **only** on failure, so a healthy send is never an artifact the
    /// user has to dismiss.
    pub fn is_surfaced(&self) -> bool {
        !matches!(self, PendingSubmissionState::QueuedLocally)
    }
}

/// One outbound user submission the client is holding on the user's behalf.
///
/// Text and images move here **atomically on admission** — the composer is
/// cleared in the same synchronous step that creates the record, so there is no
/// window in which the user's input has no holder. That window was the defect:
/// the composer used to be cleared *before* the send was awaited, so a send
/// that never settled destroyed the text with no error and no holder.
///
/// Local user-input custody, never server state. The recovery journal commits
/// it before transmission; a new document surfaces unresolved custody without
/// replaying it or treating the old connection instance as live.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingSubmission {
    pub human_input_id: protocol::HumanInputId,
    pub failure_reason: Option<String>,
    pub action: protocol::HumanInputAction,
    pub local_submission_id: LocalSubmissionId,
    /// The logical submission this attempt belongs to. A deliberate resend mints
    /// a new `local_submission_id` and **inherits** this, so the UI that created
    /// the submission keeps tracking it across attempts.
    pub origin: SubmissionOriginId,
    pub local_host_id: LocalHostId,
    /// The connection instance that admitted the frame. A transport outcome
    /// reported by a *different* instance can never mutate this record, and a
    /// uncertain resend requires a new connection; explicit actor refusal does not.
    #[serde(skip)]
    pub connection_instance_id: Option<u64>,
    pub spawn_payload: Option<protocol::SpawnAgentPayload>,
    pub target: SubmissionTarget,
    pub text: String,
    pub images: Vec<protocol::ImageData>,
    /// A typed tool response riding the same `SendMessage` frame — a question
    /// answer, a plan approval, or a rejection with feedback.
    ///
    /// It has to be held with the record, not reconstructed: for a plan decision
    /// the payload **is** the decision and `text` is empty, so a resend that
    /// dropped this would put an empty chat message on the wire and leave the
    /// agent still waiting for an answer it never gets. A question answer has
    /// text, but losing the response is just as fatal — the agent queues it
    /// behind the turn the question is holding open.
    pub tool_response: Option<protocol::SendMessageToolResponse>,
    pub state: PendingSubmissionState,
}

impl PendingSubmission {
    pub fn requires_actor_admission(&self) -> bool {
        matches!(self.target, SubmissionTarget::Agent(_)) && self.tool_response.is_none()
    }

    /// The held images, shaped for the wire **exactly as a first-time send would
    /// shape them**.
    ///
    /// `SendMessagePayload::images` is `Option<Vec<_>>` and is
    /// `skip_serializing_if = "Option::is_none"`, so `None` and `Some(vec![])` are
    /// *different bytes on the wire*. A resend that got that mapping wrong would
    /// not be a resend of the same message — and the agent-targeted path was
    /// hardcoding `images: None`, silently dropping every attachment the record
    /// was holding. One helper, used by every send, so the two cannot drift.
    pub fn wire_images(&self) -> Option<Vec<protocol::ImageData>> {
        wire_images(&self.images)
    }

    /// Whether the composer could actually hold this submission if the user asked
    /// for it back.
    ///
    /// A tool response cannot be expressed as chat text. A plan decision has no
    /// text to hand back at all; a question answer has text, but re-sending it
    /// from the composer would strip the response and park it in the queue. Both
    /// recover through **Send again** or **Discard**.
    pub fn is_editable_in_composer(&self) -> bool {
        self.tool_response.is_none()
            && matches!(
                (&self.target, &self.spawn_payload),
                (SubmissionTarget::Agent(_), _)
                    | (
                        SubmissionTarget::NewChat,
                        Some(protocol::SpawnAgentPayload {
                            params: protocol::SpawnAgentParams::New { .. },
                            ..
                        })
                    )
            )
    }

    /// What to show the user for this record.
    ///
    /// A plan decision carries no message text — the payload *is* the decision —
    /// so rendering `text` verbatim would show an empty box and tell the user
    /// nothing about what they are being asked to recover.
    pub fn display_text(&self) -> String {
        if !self.text.trim().is_empty() {
            return self.text.clone();
        }
        if let Some(payload) = &self.spawn_payload {
            return match payload.params {
                protocol::SpawnAgentParams::Resume { .. } => "Resume conversation".into(),
                protocol::SpawnAgentParams::Fork { .. } => "Fork conversation".into(),
                protocol::SpawnAgentParams::New { .. } => "Start conversation".into(),
            };
        }
        match &self.tool_response {
            Some(protocol::SendMessageToolResponse::AskUserQuestion { answer, .. }) => {
                format!("Answered — {answer}")
            }
            Some(protocol::SendMessageToolResponse::ExitPlanMode {
                decision, feedback, ..
            }) => {
                let decision = match decision {
                    protocol::ExitPlanModeDecision::Approve => "Plan approved",
                    protocol::ExitPlanModeDecision::Reject => "Plan rejected",
                };
                match feedback {
                    Some(feedback) if !feedback.trim().is_empty() => {
                        format!("{decision} — {feedback}")
                    }
                    _ => decision.to_owned(),
                }
            }
            None => String::new(),
        }
    }
    /// Unknown transport needs a new connection; explicit actor refusal can be
    /// retried on the same connection. Nothing is replayed automatically.
    pub fn can_resend_on(&self, current_connection_instance_id: Option<u64>) -> bool {
        match current_connection_instance_id {
            Some(current) => {
                self.connection_instance_id != Some(current)
                    || (self.state == PendingSubmissionState::NotSent
                        && self.failure_reason.is_some())
            }
            None => false,
        }
    }

    /// One-line label for the record's transport state. Deliberately never says
    /// "delivered" or "sent": the client cannot know either.
    pub fn state_label(&self) -> &'static str {
        match self.state {
            PendingSubmissionState::QueuedLocally => "Waiting to send",
            PendingSubmissionState::NotSent => "Not sent",
            PendingSubmissionState::DeliveryUnknown => "May not have been received",
        }
    }

    /// What the client actually knows, in the user's terms.
    pub fn state_detail(&self) -> &str {
        if let Some(reason) = &self.failure_reason {
            return reason;
        }
        match self.state {
            PendingSubmissionState::QueuedLocally => "This message is still queued to go out.",
            PendingSubmissionState::NotSent => {
                "The connection dropped before this message went out, so it definitely never \
                 reached the host. Sending it again is safe."
            }
            PendingSubmissionState::DeliveryUnknown => {
                "The connection dropped while this message was going out. It may or may not have \
                 reached the host — Tyde cannot tell which."
            }
        }
    }
}

/// Shape held images for `SendMessagePayload::images`.
///
/// The single definition of that mapping. `None` and `Some(vec![])` serialize
/// differently, so a resend and a first send must both go through this or they
/// are not sending the same message.
pub fn wire_images(images: &[protocol::ImageData]) -> Option<Vec<protocol::ImageData>> {
    (!images.is_empty()).then(|| images.to_vec())
}

/// Cap on recovery records held for one host.
///
/// It is a **hard gate, checked before the frame reaches the transport**
/// ([`AppState::can_hold_submission_untracked`]). At the cap the *new* send is
/// refused while its text is still safely in the composer — because once a frame
/// is admitted it cannot be un-sent, so a cap enforced afterwards could only make
/// room by destroying a record.
///
/// **No record is ever evicted**, including a `QueuedLocally` one: an in-flight
/// submission is *unresolved*, not safe — it can still come back `NotSent` or
/// `DeliveryUnknown`, and its record is the only holder of the text the user would
/// then need back. A record leaves the store by exactly three routes:
/// Transport/server admission retires it, the user withdraws it, or the host is
/// forgotten. Going transiently one over the cap (a resend holds its replacement
/// before retiring the attempt it supersedes) is strictly better than losing a
/// message, so [`AppState::hold_submission`] inserts unconditionally.
///
/// Reaching the cap therefore means this many submissions are unresolved at once,
/// which is already a broken-connection scenario.
pub const MAX_PENDING_SUBMISSIONS_PER_HOST: usize = 64;

// ── App mode + pairing screens ─────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum PairingScreen {
    Scanner,
    ManualPaste,
    /// A managed (`tyde-pair://v2`) offer: authenticate with `tycode.dev`
    /// (Tyggs OAuth → pass proof → mobile session) and, once authenticated,
    /// redeem the offer and connect to the managed relay. `auth` is the typed
    /// server-owned auth state driving which card renders (spinner / paywall /
    /// retry / redeeming).
    ServiceAuth {
        qr_uri: String,
        host_label: String,
        auth: MobileServiceAuthState,
    },
    /// A self-hosted (`tyde-pair://v3`) offer: confirm, then redeem against the
    /// origin this bundle was served from. No `tycode.dev` step exists on this
    /// path, so there is no auth state to carry.
    SelfHostedConfirm {
        qr_uri: String,
        host_label: String,
    },
    /// Redeeming a self-hosted offer and opening its connection.
    SelfHostedPairing {
        host_label: String,
    },
    /// A boot OAuth callback completed after Safari lost the pending QR. The
    /// typed auth result remains renderable (paywall/retry/sign-in) without
    /// inventing pairing data or attempting redemption.
    ServiceAuthStatus {
        auth: MobileServiceAuthState,
    },
    /// A legacy public-broker QR or stored record that fails closed: the user
    /// must re-pair from the host's current QR. Never a spinner, never a silent
    /// public-broker connect.
    RepairRequired {
        message: String,
    },
    Failed {
        message: String,
    },
}

/// Classification of a scanned/pasted pairing URI, produced by
/// [`crate::bridge::classify_pairing_offer`] via
/// `mobile_pairing::parse_mobile_pairing_qr_offer`. The pairing flow renders a
/// different screen per variant, so the UI branches on typed offer data rather
/// than on which bridge backend is active.
#[derive(Clone, Debug, PartialEq)]
pub enum PairingOffer {
    /// A `tycode.dev` managed-service offer (`tyde-pair://v2`). Requires the
    /// pre-transport Tyggs auth + redeem sequence before connecting.
    ManagedService { host_label: String },
    /// A legacy public-broker QR (`tyde-pair://v1`). Cannot connect; the user
    /// must re-pair from the host's updated QR.
    RepairRequired { message: String },
    /// Native-shell direct pairing: the existing preview → confirm →
    /// `start_pairing` path. The native shell owns its own managed handshake, so
    /// the web bundle never produces this variant.
    /// A host serving this bundle itself (`tyde-pair://v3`). Confirming
    /// redeems the offer against the origin the page came from; there is no
    /// broker and no `tycode.dev` step.
    SelfHosted { host_label: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppMode {
    /// User has zero paired hosts.
    Onboarding,
    /// User has at least one paired host but is not currently in the pairing
    /// flow. The picker / per-host workspace renders here.
    Workspace,
    /// Native host chooser; preserve the selected record until Open or Back.
    HostPicker,
    /// Pairing flow is on-screen.
    Pairing(PairingScreen),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackDestination {
    Root(MobileTab),
    Chat(Option<ActiveAgentRef>),
}

// ── Refs ───────────────────────────────────────────────────────────────

/// Composite key for per-agent state (chat, tasks, streaming, etc).
/// Combines `LocalHostId` with `AgentId` so two paired hosts that happen to
/// generate colliding agent identifiers stay isolated.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentRef {
    pub local_host_id: LocalHostId,
    pub agent_id: AgentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActiveProjectRef {
    pub local_host_id: LocalHostId,
    pub project_id: ProjectId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectFileRef {
    pub local_host_id: LocalHostId,
    pub project_id: ProjectId,
    pub path: ProjectPath,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectFileState {
    pub path: ProjectPath,
    pub contents: Option<String>,
    pub is_binary: bool,
}

impl From<ProjectFileContentsPayload> for ProjectFileState {
    fn from(payload: ProjectFileContentsPayload) -> Self {
        Self {
            path: payload.path,
            contents: payload.contents,
            is_binary: payload.is_binary,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectDiffRef {
    pub local_host_id: LocalHostId,
    pub project_id: ProjectId,
    pub root: ProjectRootPath,
    pub scope: ProjectDiffScope,
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectDiffState {
    pub root: ProjectRootPath,
    pub scope: ProjectDiffScope,
    pub path: Option<String>,
    pub context_mode: DiffContextMode,
    pub pending: bool,
    pub files: Vec<ProjectGitDiffFile>,
}

impl ProjectDiffState {
    pub fn for_request(
        previous: Option<&ProjectDiffState>,
        root: ProjectRootPath,
        scope: ProjectDiffScope,
        path: Option<String>,
        context_mode: DiffContextMode,
    ) -> Self {
        let files = previous
            .filter(|existing| existing.context_mode == context_mode)
            .map(|existing| existing.files.clone())
            .unwrap_or_default();
        Self {
            root,
            scope,
            path,
            context_mode,
            pending: true,
            files,
        }
    }
}

pub fn reduce_project_diff_response(
    current: Option<&ProjectDiffState>,
    payload: protocol::ProjectGitDiffPayload,
) -> Option<ProjectDiffState> {
    if current.is_some_and(|state| state.pending && state.context_mode != payload.context_mode) {
        return None;
    }
    Some(ProjectDiffState {
        root: payload.root,
        scope: payload.scope,
        path: payload.path,
        context_mode: payload.context_mode,
        pending: false,
        files: payload.files,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewRef {
    pub local_host_id: LocalHostId,
    pub review_id: ReviewId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAgentRef {
    pub local_host_id: LocalHostId,
    pub agent_id: AgentId,
}

impl ActiveAgentRef {
    pub fn as_agent_ref(&self) -> AgentRef {
        AgentRef {
            local_host_id: self.local_host_id.clone(),
            agent_id: self.agent_id.clone(),
        }
    }
}

// ── Agent info ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub local_host_id: LocalHostId,
    pub agent_id: AgentId,
    pub name: String,
    pub origin: AgentOrigin,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub project_id: Option<ProjectId>,
    pub parent_agent_id: Option<AgentId>,
    pub session_id: Option<SessionId>,
    pub custom_agent_id: Option<CustomAgentId>,
    pub created_at_ms: u64,
    pub instance_stream: StreamPath,
    pub started: bool,
    pub fatal_error: Option<String>,
    /// Server-owned eligibility to receive submitted review feedback.
    pub review_recipient: bool,
    /// Person this chat belongs to; `None` is unassigned.
    pub owner: Option<protocol::ProfileId>,
}

impl AgentInfo {
    pub fn agent_ref(&self) -> AgentRef {
        AgentRef {
            local_host_id: self.local_host_id.clone(),
            agent_id: self.agent_id.clone(),
        }
    }
}

// ── Chat types ─────────────────────────────────────────────────────────

/// Identity of one transcript row for as long as it is on screen. A reply takes
/// its id when it starts streaming and keeps it once complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChatRowId(u64);

impl ChatRowId {
    pub fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

#[derive(Clone, Debug)]
pub struct ChatMessageEntry {
    pub row_id: ChatRowId,
    pub message: ChatMessage,
    pub tool_requests: ArcRwSignal<Vec<ToolRequestEntry>>,
}

impl ChatMessageEntry {
    pub fn new(message: ChatMessage) -> Self {
        Self {
            row_id: ChatRowId::next(),
            message,
            tool_requests: ArcRwSignal::new(Vec::new()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PositionedAgentHandoff {
    pub message_index: usize,
    pub handoff: protocol::AgentHandoff,
}

#[derive(Clone, Debug)]
pub struct PositionedRestartNotice {
    pub message_index: usize,
    pub phase: protocol::RestartRecoveryPhase,
}

#[derive(Clone, Debug)]
pub struct PositionedCompactionMarker {
    pub message_index: usize,
    pub event: ContextCompactionTimelineEvent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSessionHistoryRequest {
    pub request_id: protocol::HistoryPageRequestId,
    pub before_seq: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHistoryState {
    pub message_count: u32,
    pub oldest_seq: Option<u64>,
    pub has_more_before: bool,
    pub pending_request: Option<PendingSessionHistoryRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolRequestEntry {
    pub tool_name: String,
    pub request: ToolRequest,
    pub result: Option<ToolExecutionCompletedData>,
}

#[derive(Clone, Debug)]
pub struct StreamingState {
    pub row_id: ChatRowId,
    pub agent_name: String,
    pub model: Option<String>,
    pub text: ArcRwSignal<String>,
    pub reasoning: ArcRwSignal<String>,
    pub tool_requests: ArcRwSignal<Vec<ToolRequestEntry>>,
}

#[derive(Clone, Debug)]
pub enum TransientEvent {
    GoalCompleted(protocol::NativeGoal),
    OperationCancelled {
        message: String,
    },
    RetryAttempt {
        attempt: u64,
        max_retries: u64,
        error: String,
        backoff_ms: u64,
    },
}

// ── Project/session info ───────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectInfo {
    pub local_host_id: LocalHostId,
    pub project: Project,
}

/// Orders the project list the way the server's `ordered_projects` emits
/// it: hosts first, then each host's top-level projects by `sort_order`,
/// with every parent's git-workbench children listed directly beneath it
/// (children ordered by their own per-parent `sort_order`). Workbench
/// children carry an independent `sort_order` sequence starting at 0, so
/// a flat sort by raw `sort_order` would interleave them among top-level
/// projects. Updates arrive as single-project upserts
/// (`ProjectNotify::Upsert`, project bootstraps) as well as full
/// snapshots, so the grouped order is re-derived locally instead of
/// trusting arrival order. A workbench whose parent hasn't arrived yet
/// sorts after every known top-level project (grouped with any orphan
/// siblings of the same parent) until the parent's upsert lands and the
/// next re-sort slots it into place.
///
/// A person's own project order comes first where this phone joined one.
pub fn sort_project_infos(
    projects: &mut [ProjectInfo],
    profiles: &HashMap<LocalHostId, protocol::ProfilesState>,
) {
    let rank = |host: &LocalHostId, top: &ProjectId| {
        profiles
            .get(host)
            .map_or(usize::MAX, |profiles| profiles.project_rank(top))
    };
    // (top-level sort_order, top-level name, top-level id) for parent
    // lookup, keyed per host so colliding ids across hosts stay isolated.
    let top_level: HashMap<(LocalHostId, ProjectId), (u64, String)> = projects
        .iter()
        .filter(|info| !info.project.is_workbench())
        .map(|info| {
            (
                (info.local_host_id.clone(), info.project.id.clone()),
                (info.project.sort_order, info.project.name.clone()),
            )
        })
        .collect();

    projects.sort_by_cached_key(|info| {
        let host = info.local_host_id.0.clone();
        let own = (
            info.project.sort_order,
            info.project.name.clone(),
            info.project.id.0.clone(),
        );
        match info.project.parent_project_id() {
            None => {
                let (order, name, id) = own;
                // Top-level rows sort by their own key and come before
                // their children (`is_child = 0`).
                (
                    host,
                    rank(&info.local_host_id, &info.project.id),
                    order,
                    name,
                    id,
                    0u8,
                    0u64,
                    String::new(),
                    String::new(),
                )
            }
            Some(parent_id) => {
                let key = (info.local_host_id.clone(), parent_id.clone());
                let (parent_order, parent_name) = top_level
                    .get(&key)
                    .cloned()
                    // Orphan workbench: parent not (yet) in the list.
                    // Push it after all known top-level groups.
                    .unwrap_or((u64::MAX, String::new()));
                let (order, name, id) = own;
                (
                    host,
                    rank(&info.local_host_id, parent_id),
                    parent_order,
                    parent_name,
                    parent_id.0.clone(),
                    1u8,
                    order,
                    name,
                    id,
                )
            }
        }
    });
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub local_host_id: LocalHostId,
    pub summary: SessionSummary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionListLoadState {
    pub page: SessionListPageInfo,
    pub loaded_count: u32,
    pub loading_more: bool,
}

impl SessionListLoadState {
    /// Build a load state from a freshly-applied server page. `loading_more`
    /// tracks an **explicit** in-flight "load more" request, so it starts
    /// `false` — the mobile client no longer auto-drains remaining pages, it
    /// waits for the user to ask (see [`crate::dispatch::load_next_session_page`]).
    pub fn from_page(page: SessionListPageInfo, loaded_count: usize) -> Self {
        let loaded_count = u32::try_from(loaded_count).unwrap_or(u32::MAX);
        Self {
            page,
            loaded_count,
            loading_more: false,
        }
    }

    pub fn next_cursor(&self) -> Option<SessionListCursor> {
        self.page.next_cursor()
    }

    /// Whether the server reports additional pages beyond what's loaded.
    pub fn has_more(&self) -> bool {
        matches!(self.page.status, SessionListPageStatus::More { .. })
    }
}

#[derive(Clone, Debug)]
pub struct HostBrowseSession {
    pub local_host_id: LocalHostId,
    pub stream: StreamPath,
    pub opened: Option<HostBrowseOpenedPayload>,
    pub entries_by_path: HashMap<HostAbsPath, HostBrowseEntriesPayload>,
    pub latest_error: Option<HostBrowseErrorPayload>,
}

// ── Navigation ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Copy, Serialize, Deserialize)]
pub enum MobileTab {
    Home,
    Agents,
    Sessions,
    Settings,
}

#[derive(Clone, Debug)]
pub struct MobileUserQuestionItemDraft {
    pub selected: ArcRwSignal<Vec<usize>>,
    pub custom: ArcRwSignal<String>,
    pub note: ArcRwSignal<String>,
}

#[derive(Clone, Debug)]
pub struct MobileUserQuestionDraftState {
    pub items: std::sync::Arc<Vec<MobileUserQuestionItemDraft>>,
    pub submitted: ArcRwSignal<Option<SubmissionOriginId>>,
    pub sending: ArcRwSignal<bool>,
    pub send_error: ArcRwSignal<Option<String>>,
}

impl MobileUserQuestionDraftState {
    pub fn from_questions(
        questions: &[protocol::AskUserQuestion],
        answers: &[protocol::UserQuestionAnswer],
    ) -> Self {
        let items = questions
            .iter()
            .map(|question| {
                let answer = answers
                    .iter()
                    .find(|answer| question.id.as_ref() == Some(&answer.question_id));
                let (selected, custom, note) = match answer.map(|answer| &answer.answer) {
                    Some(protocol::UserQuestionAnswerValue::Selected { labels, note }) => (
                        question
                            .options
                            .iter()
                            .enumerate()
                            .filter_map(|(index, option)| {
                                labels.contains(&option.label).then_some(index)
                            })
                            .collect(),
                        String::new(),
                        note.clone().unwrap_or_default(),
                    ),
                    Some(protocol::UserQuestionAnswerValue::FreeText { text, note }) => {
                        (Vec::new(), text.clone(), note.clone().unwrap_or_default())
                    }
                    None => (Vec::new(), String::new(), String::new()),
                };
                MobileUserQuestionItemDraft {
                    selected: ArcRwSignal::new(selected),
                    custom: ArcRwSignal::new(custom),
                    note: ArcRwSignal::new(note),
                }
            })
            .collect();
        Self {
            items: std::sync::Arc::new(items),
            submitted: ArcRwSignal::new(None),
            sending: ArcRwSignal::new(false),
            send_error: ArcRwSignal::new(None),
        }
    }
}

// ── App state ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct NativeAuthRecovery {
    pub local_host_id: LocalHostId,
    pub auth: MobileServiceAuthState,
}

impl NativeAuthRecovery {
    pub fn busy(&self) -> bool {
        matches!(self.auth, MobileServiceAuthState::Authenticating)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct NativeChatDestination {
    pub local_host_id: LocalHostId,
    pub stream: StreamPath,
    pub tab: MobileTab,
    pub root_tab: MobileTab,
    pub draft_id: uuid::Uuid,
    pub source_agent: Option<ActiveAgentRef>,
    pub created_agent: Option<AgentId>,
    pub resumed_session: Option<SessionId>,
    pub source_draft: Option<String>,
    pub source_edit_id: uuid::Uuid,
    pub clears_draft_options: bool,
}

pub(crate) type NativeDetailBack = (Signal<String>, Callback<()>);

#[derive(Clone)]
pub struct AppState {
    pub host_releases: RwSignal<HashMap<LocalHostId, crate::bundle::HostRelease>>,
    pub bundle_status: RwSignal<crate::bundle::BundleStatus>,
    pub boot_handoff_complete: RwSignal<bool>,
    // Top-level routing
    pub app_mode: RwSignal<AppMode>,
    pub active_local_host_id: RwSignal<Option<LocalHostId>>,

    // Multi-host
    pub paired_hosts: RwSignal<Vec<PairedHostSummary>>,
    /// Set once the stored hosts are loaded and their connections attached.
    /// Until then an empty `paired_hosts` means "not known yet".
    pub hosts_attached: RwSignal<bool>,
    pub connection_statuses: RwSignal<HashMap<LocalHostId, ConnectionStatus>>,
    /// Tracks the `connection_instance_id` of the MQTT connection for which
    /// the frontend last sent Hello.  Used to detect same-connection status
    /// replays (no re-Hello needed) vs. genuinely new connections.
    pub active_connection_instance_ids: RwSignal<HashMap<LocalHostId, u64>>,
    pub host_streams: RwSignal<HashMap<LocalHostId, StreamPath>>,
    /// Host stream whose `HostBootstrap` has actually been applied. This is
    /// distinct from cached host settings so a fresh stream cannot be marked
    /// ready by stale state from an older connection.
    pub bootstrapped_host_streams: RwSignal<HashMap<LocalHostId, StreamPath>>,
    pub heartbeat_pending_since_by_host: RwSignal<HashMap<LocalHostId, u64>>,
    /// Send time and outcome of the newest settled heartbeat.
    pub heartbeat_settled_by_host: RwSignal<HashMap<LocalHostId, (u64, HeartbeatOutcome)>>,
    pub heartbeat_round_trip_ms_by_host: RwSignal<HashMap<LocalHostId, u64>>,
    pub host_settings_by_host: RwSignal<HashMap<LocalHostId, HostSettings>>,
    pub settings_writes: RwSignal<HashMap<LocalHostId, SettingsWrite>>,
    pub command_errors_by_host: RwSignal<HashMap<LocalHostId, String>>,
    pub command_errors_by_request: RwSignal<HashMap<String, String>>,
    /// Agent subtrees each host's restoration pass could not bring back, as
    /// last reported by `HostBootstrap` or `AgentRestorationStatus`.
    pub agent_restoration_failures_by_host:
        RwSignal<HashMap<LocalHostId, Vec<protocol::AgentRestorationFailure>>>,
    pub voice_capabilities_by_host:
        RwSignal<HashMap<LocalHostId, protocol::VoiceCapabilitiesPayload>>,
    pub voice_ui: RwSignal<crate::voice::MobileVoiceState>,
    pub voice_generation: RwSignal<u64>,
    pub voice_mode_choice: RwSignal<protocol::VoiceMode>,
    pub backend_setup_by_host: RwSignal<HashMap<LocalHostId, Vec<BackendSetupInfo>>>,
    /// Server-owned subscription-capacity snapshots, keyed by host then backend.
    /// The same `BackendCapacity` event desktop consumes: replayed on subscribe,
    /// re-emitted on change. Mobile renders it verbatim — no mobile-only
    /// capacity model, no mobile-only freshness maths (staleness is the server's
    /// `CapacityFreshness` verdict), and no inference from token usage.
    pub backend_capacity_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<BackendKind, protocol::BackendCapacitySnapshot>>>,
    pub session_schemas_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<BackendKind, SessionSchemaEntry>>>,
    pub launch_profile_catalog_by_host:
        RwSignal<HashMap<LocalHostId, protocol::LaunchProfileCatalog>>,
    pub custom_agents_by_host: RwSignal<HashMap<LocalHostId, HashMap<CustomAgentId, CustomAgent>>>,
    pub mcp_servers_by_host: RwSignal<HashMap<LocalHostId, HashMap<McpServerId, McpServerConfig>>>,
    pub steering_by_host: RwSignal<HashMap<LocalHostId, HashMap<SteeringId, Steering>>>,
    pub skills_by_host: RwSignal<HashMap<LocalHostId, HashMap<SkillId, Skill>>>,

    // Mobile shell error notification
    pub mobile_shell_error: RwSignal<Option<MobileShellError>>,

    // Tab navigation within the per-host workspace
    pub active_tab: RwSignal<MobileTab>,
    pub viewing_chat: RwSignal<bool>,
    pub chat_root_tab: RwSignal<MobileTab>,
    pub chat_origin_tab: RwSignal<MobileTab>,
    pub chat_back_stack: RwSignal<Vec<ActiveAgentRef>>,
    pub chat_draft_id: RwSignal<uuid::Uuid>,
    pub chat_edit_id: RwSignal<uuid::Uuid>,
    pub native_back_progress: RwSignal<Option<u32>>,
    pub native_layout: RwSignal<mobile_shell_types::native::NativeLayout>,
    pub native_sidebar_open: RwSignal<bool>,
    pub native_modal_sources: RwSignal<Vec<Signal<bool>>>,
    pub native_unsaved_sources: RwSignal<Vec<Signal<bool>>>,
    pub native_agents_detail_back: RwSignal<Option<NativeDetailBack>>,
    pub native_chat_destination: RwSignal<Option<NativeChatDestination>>,
    pub native_auth_recovery: RwSignal<Option<NativeAuthRecovery>>,
    pub chat_send_menu_open: RwSignal<bool>,
    pub native_chat_header_owner:
        RwSignal<Option<mobile_shell_types::native::NativeChatHeaderOwner>>,
    pub native_chat_dock_owner: RwSignal<Option<mobile_shell_types::native::NativeChatDockOwner>>,
    pub native_activity_rail_supported: RwSignal<bool>,
    pub native_root_status_owner:
        RwSignal<Option<mobile_shell_types::native::NativeRootStatusOwner>>,
    pub native_chat_action: RwSignal<Option<mobile_shell_types::native::NativeIntent>>,
    pub native_chat_heading: RwSignal<(String, Option<String>)>,

    // Projects
    pub projects: RwSignal<Vec<ProjectInfo>>,
    pub profiles_by_host: RwSignal<crate::profiles::ProfilesByHost>,
    pub agent_lanes_by_host: RwSignal<HashMap<LocalHostId, protocol::AgentLanes>>,
    pub active_project: RwSignal<Option<ActiveProjectRef>>,
    pub board_project: RwSignal<Option<ActiveProjectRef>>,
    pub(crate) hidden_board_lanes:
        RwSignal<HashMap<ActiveProjectRef, HashSet<protocol::BoardLaneId>>>,
    pub boards: RwSignal<HashMap<(LocalHostId, ProjectId), protocol::BoardStatePayload>>,
    pub board_errors: RwSignal<HashMap<(LocalHostId, ProjectId), protocol::BoardErrorPayload>>,
    /// Whether the new-chat project sheet is up. Mobile has no project rail to
    /// carry a persistent scope, so the choice is made per chat, at the one
    /// moment it decides anything: the agent about to be spawned.
    pub project_picker_open: RwSignal<bool>,
    pub git_status: RwSignal<HashMap<(LocalHostId, ProjectId), Vec<ProjectRootGitStatus>>>,
    pub project_file_contents: RwSignal<HashMap<ProjectFileRef, ProjectFileState>>,
    pub project_diffs: RwSignal<HashMap<ProjectDiffRef, ProjectDiffState>>,
    pub review_summaries: RwSignal<HashMap<(LocalHostId, ProjectId), Vec<ReviewSummary>>>,
    pub reviews: RwSignal<HashMap<ReviewRef, Review>>,
    pub review_errors: RwSignal<HashMap<ReviewRef, ReviewErrorPayload>>,
    pub review_streams: RwSignal<HashMap<ReviewRef, StreamPath>>,

    // Agents & Chat
    pub agents: RwSignal<Vec<AgentInfo>>,
    pub active_agent: RwSignal<Option<ActiveAgentRef>>,
    /// Agents whose `AgentBootstrap` has been requested or received on this
    /// frontend connection. Mobile asks for bootstraps lazily when a chat is
    /// opened instead of replaying every transcript on startup.
    pub agent_load_requests: RwSignal<HashSet<AgentRef>>,
    /// Agents whose `AgentBootstrap` snapshot has actually arrived. Distinct
    /// from `agent_load_requests`, which latches as soon as a load is sent —
    /// this only flips once the transcript snapshot lands, so a chat opened on
    /// a slow link can show a loading spinner instead of a premature "empty"
    /// state in the window between the request and its bootstrap reply.
    pub agent_loaded: RwSignal<HashSet<AgentRef>>,
    /// Agents whose load failed, with the typed reason. This is the spinner's
    /// **terminal** state: `agent_loaded` is only ever written by a successful
    /// `AgentBootstrap`, so a spinner gated on it alone spins forever on any
    /// failure. Written on a local admission/enqueue failure and on a server
    /// `CommandError(LoadAgent)`; cleared by a successful bootstrap and by a
    /// disconnect (the next connection re-attempts the load on a fresh stream).
    ///
    /// The load latch in `agent_load_requests` stays set alongside it: a retried
    /// `LoadAgent` on an already-attached stream is a server-side conflict, so
    /// recovery is a deliberate reconnect, never an in-place retry.
    pub agent_load_errors: RwSignal<HashMap<AgentRef, String>>,
    pub chat_messages: RwSignal<HashMap<AgentRef, Vec<ChatMessageEntry>>>,
    /// Per-agent index from server-issued `ChatMessageId` to the position
    /// in `chat_messages[agent]` that carries it. Populated when a row is
    /// pushed (live `MessageAdded`/`StreamEnd`, replayed bootstrap events)
    /// if the message's `message_id` is `Some`, and read when a
    /// `MessageMetadataUpdated` event lands so the existing row can be
    /// patched in place. Cleared anywhere `chat_messages` is cleared
    /// (host runtime reset, agent close, agent bootstrap snapshot).
    pub chat_message_index: RwSignal<HashMap<AgentRef, HashMap<ChatMessageId, usize>>>,
    pub agent_handoffs: RwSignal<HashMap<AgentRef, Vec<PositionedAgentHandoff>>>,
    pub restart_notices: RwSignal<HashMap<AgentRef, Vec<PositionedRestartNotice>>>,
    pub compaction_markers: RwSignal<HashMap<AgentRef, Vec<PositionedCompactionMarker>>>,
    pub compaction_marker_ids: RwSignal<HashMap<AgentRef, HashSet<CompactionObservationId>>>,
    /// Server-owned prior-history availability for each agent. The server
    /// sends only this indicator in `AgentBootstrap`; actual prior transcript
    /// rows are fetched explicitly with `FetchSessionHistory` and prepended
    /// when `SessionHistory` arrives.
    pub session_history: RwSignal<HashMap<AgentRef, SessionHistoryState>>,
    pub streaming_text: RwSignal<HashMap<AgentRef, StreamingState>>,
    pub chat_input: RwSignal<String>,
    pub chat_images: RwSignal<Vec<PendingImage>>,
    pub chat_compress_images: RwSignal<bool>,
    pub recovery_status: RwSignal<crate::recovery::RecoveryStatus>,
    /// Outbound submissions the client is holding on the user's behalf, keyed by
    /// the connection layer's [`LocalSubmissionId`] — one entry per *transport
    /// attempt*. Bounded, in-memory, and non-persistent. Records are held silently
    /// while `QueuedLocally` and surface on transport failure or actor refusal.
    /// Atomic human input is retired only by typed server admission.
    pub pending_submissions: RwSignal<HashMap<LocalSubmissionId, PendingSubmission>>,
    // Buffers a server admission event only until local transport admission settles.
    pub in_flight_human_admissions:
        RwSignal<HashMap<(AgentRef, protocol::HumanInputId), Option<protocol::HumanInputStatus>>>,
    /// Logical submissions the user took back, so the UI that created one can
    /// still say what became of it after its record is gone.
    ///
    /// Without this, "no record" is ambiguous — acknowledged, or discarded? — and
    /// a tool card whose reply the user *threw away* would quietly revert to
    /// claiming it was "queued locally".
    ///
    /// **These are tombstones, and they are never evicted by count.** A tool card
    /// lives in the transcript for as long as the conversation is open: scrolling
    /// past it does not unmount it, and it re-reads its lifecycle reactively
    /// forever. An LRU cap therefore does not drop "old, unreachable" facts — it
    /// drops facts belonging to UI that is still on screen, and the card
    /// immediately resumes telling the user that a message they discarded is on its
    /// way to the agent. That is the exact lie the tombstone exists to prevent, so
    /// there is no count at which discarding one is acceptable.
    ///
    /// They are dropped at the one point where every UI that could consult them is
    /// provably gone: [`AppState::clear_host_runtime`], which unmounts that host's
    /// entire workspace. Otherwise they live for the page lifetime.
    ///
    /// The growth is fine, and it is worth being explicit about why: an entry is
    /// added **only** by an explicit destructive tap (Discard, or Edit pulling text
    /// back), it is a host id plus an integer plus a two-variant enum, and it holds
    /// **no user text**. This is a log of the user's own deliberate actions, not a
    /// cache of server state. A leak would need a bug, and
    /// [`IMPLAUSIBLE_WITHDRAWAL_COUNT`] makes one loud rather than silently eating
    /// the truth.
    pub withdrawn_submissions: RwSignal<HashMap<SubmissionOriginId, WithdrawnSubmission>>,
    /// Monotonic source of [`SubmissionOriginId`]s. Client-local; never on the wire.
    pub(crate) next_submission_origin: RwSignal<u64>,
    pub task_lists: RwSignal<HashMap<AgentRef, TaskList>>,
    pub native_goals: RwSignal<HashMap<AgentRef, protocol::NativeGoal>>,
    pub goal_capabilities: RwSignal<HashMap<AgentRef, protocol::GoalCapabilities>>,
    /// The slash commands each live agent's backend currently accepts, as last
    /// published on its stream. The composer completes `/` drafts from this.
    pub slash_commands: RwSignal<HashMap<AgentRef, protocol::SlashCommandCatalog>>,
    pub agent_message_queue: RwSignal<HashMap<AgentRef, Vec<QueuedMessageEntry>>>,
    pub pending_user_questions: RwSignal<HashMap<AgentRef, Vec<ToolRequest>>>,
    pub pending_permission_requests:
        RwSignal<HashMap<AgentRef, protocol::AgentTydePermissionRequest>>,
    pub completed_tool_results: RwSignal<HashMap<(AgentRef, String), ToolExecutionCompletedData>>,
    user_question_drafts:
        std::sync::Arc<std::sync::Mutex<HashMap<(AgentRef, String), MobileUserQuestionDraftState>>>,
    pub agent_turn_active: RwSignal<HashMap<AgentRef, bool>>,
    /// Agents the server reports as `AgentActivity::AwaitingUser`: parked on
    /// the user's answer, not thinking. Fed only by server activity frames.
    pub agent_awaiting_user: RwSignal<HashSet<AgentRef>>,
    pub agents_with_background_work: RwSignal<HashSet<AgentRef>>,
    pub tool_progress: RwSignal<HashMap<AgentRef, HashMap<String, protocol::ToolProgressData>>>,
    // Completion can precede its request or be followed by replayed progress.
    // Keep tombstones until the authoritative bootstrap replaces this agent.
    pub completed_tool_calls: RwSignal<HashMap<AgentRef, HashSet<String>>>,
    /// The server's per-agent activity stats — the same `AgentActivityStats`
    /// frame desktop consumes, replayed on bootstrap and re-emitted on change.
    /// Mobile reads its current context occupancy.
    pub agent_activity_stats: RwSignal<HashMap<AgentRef, protocol::AgentActivityStats>>,
    pub transient_events: RwSignal<HashMap<AgentRef, Vec<TransientEvent>>>,
    pub agent_session_settings: RwSignal<HashMap<AgentRef, SessionSettingsValues>>,
    /// Schema each running agent validates settings edits against, as last
    /// emitted on its stream. `None` means the agent has no schema.
    pub agent_session_schemas: RwSignal<HashMap<AgentRef, Option<SessionSettingsSchema>>>,
    /// Whether the session-settings sheet is up. Model and reasoning effort are
    /// changed rarely and cost real money when changed by accident, so mobile
    /// keeps them off the chat surface and behind the header's overflow menu
    /// (and, before a chat exists, behind the new-chat options row).
    pub session_settings_open: RwSignal<bool>,
    pub agent_compactions: RwSignal<HashMap<AgentRef, AgentCompactNotifyPayload>>,
    pub context_compaction_operations: RwSignal<HashMap<AgentRef, ContextCompactionNotifyPayload>>,
    pub context_compaction_capabilities:
        RwSignal<HashMap<AgentRef, ContextCompactionCapabilityPayload>>,
    context_compaction_terminal_operations:
        RwSignal<HashMap<AgentRef, VecDeque<(SessionId, CompactionOperationId)>>>,
    next_history_request_id: RwSignal<u64>,

    pub swarm_composer_drafts: RwSignal<Vec<SwarmComposerDraft>>,
    pub swarms_by_host: RwSignal<HashMap<LocalHostId, HashMap<protocol::SwarmId, protocol::Swarm>>>,
    pub swarm_drafts_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<protocol::SwarmDraftId, protocol::SwarmDraft>>>,
    pub swarm_posts: RwSignal<
        HashMap<
            (LocalHostId, protocol::SwarmId),
            HashMap<protocol::SwarmPostId, protocol::SwarmPost>,
        >,
    >,
    pub swarm_board_pages:
        RwSignal<HashMap<(LocalHostId, protocol::SwarmId), Vec<protocol::SwarmBoardPage>>>,
    pub swarm_images: RwSignal<
        HashMap<
            (LocalHostId, protocol::SwarmId, protocol::SwarmImageId),
            protocol::SwarmImageOutcome,
        >,
    >,
    pub swarm_thread_pages: RwSignal<
        HashMap<
            (LocalHostId, protocol::SwarmId, protocol::SwarmThreadId),
            protocol::SwarmThreadPage,
        >,
    >,
    pub swarm_errors_by_host:
        RwSignal<HashMap<LocalHostId, Vec<protocol::SwarmErrorNotifyPayload>>>,

    // Teams
    pub teams_by_host: RwSignal<HashMap<LocalHostId, HashMap<protocol::TeamId, Team>>>,
    pub team_members_by_host: RwSignal<HashMap<LocalHostId, HashMap<TeamMemberId, TeamMember>>>,
    pub team_bindings_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<TeamMemberId, TeamMemberBindingPayload>>>,
    pub team_compactions_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<protocol::TeamId, TeamCompactNotifyPayload>>>,
    pub team_preset_catalog_by_host: RwSignal<HashMap<LocalHostId, TeamPresetCatalog>>,
    pub team_drafts_by_host: RwSignal<HashMap<LocalHostId, HashMap<TeamDraftId, TeamDraft>>>,
    pub team_shuffle_suggestions_by_host:
        RwSignal<HashMap<LocalHostId, HashMap<protocol::TeamId, TeamMemberShuffleSuggestion>>>,

    // Host filesystem browsing
    pub host_browses: RwSignal<HashMap<(LocalHostId, StreamPath), HostBrowseSession>>,

    // Sessions
    pub sessions: RwSignal<Vec<SessionInfo>>,
    pub session_lists_by_host: RwSignal<HashMap<LocalHostId, SessionListLoadState>>,

    // Draft state for new agent
    pub draft_backend_override: RwSignal<Option<BackendKind>>,
    pub draft_custom_agent_id: RwSignal<Option<CustomAgentId>>,
    pub draft_session_settings: RwSignal<SessionSettingsValues>,

    // Appearance
    pub theme: RwSignal<String>,
    pub tool_output_mode: RwSignal<ToolOutputMode>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    /// Settles the host's pending heartbeat if it is the one sent at
    /// `sent_at_ms`, recording why so probers joined to it can act on it.
    pub fn settle_heartbeat(&self, host: &LocalHostId, sent_at_ms: u64, outcome: HeartbeatOutcome) {
        let pending = self
            .heartbeat_pending_since_by_host
            .with_untracked(|pending| pending.get(host) == Some(&sent_at_ms));
        if !pending {
            return;
        }
        batch(|| {
            self.heartbeat_pending_since_by_host.update(|pending| {
                pending.remove(host);
            });
            self.heartbeat_settled_by_host.update(|settled| {
                settled.insert(host.clone(), (sent_at_ms, outcome));
            });
        });
    }

    pub fn set_chat_input(&self, text: String) {
        batch(|| {
            self.chat_edit_id.set(uuid::Uuid::new_v4());
            self.chat_input.set(text);
        });
    }

    pub fn show_chat(&self) {
        self.enter_chat(Vec::new());
    }

    pub(crate) fn show_new_chat(&self) {
        let mut parents = Vec::new();
        if crate::native::activity_rail_owned(self)
            && crate::native::chat_visible(self)
            && let Some(owner) = self.active_agent.get_untracked()
        {
            parents = self.chat_back_stack.get_untracked();
            parents.push(owner);
        }
        self.active_agent.set(None);
        self.enter_chat(parents);
    }

    pub fn open_agent_chat(&self, target: ActiveAgentRef) {
        let path = self.agents.with_untracked(|agents| {
            let mut current = target.clone();
            let mut visited = HashSet::new();
            let mut parents = Vec::new();
            loop {
                if !visited.insert(current.as_agent_ref()) {
                    return Err("The agent hierarchy contains a cycle.");
                }
                let info = agents
                    .iter()
                    .find(|info| info.agent_ref() == current.as_agent_ref())
                    .ok_or("The selected agent's hierarchy is unavailable.")?;
                let Some(parent_id) = &info.parent_agent_id else {
                    break;
                };
                current = ActiveAgentRef {
                    local_host_id: current.local_host_id,
                    agent_id: parent_id.clone(),
                };
                parents.push(current.clone());
            }
            parents.reverse();
            Ok(parents)
        });
        match path {
            Ok(parents) => batch(|| {
                self.active_agent.set(Some(target));
                self.enter_chat(parents);
            }),
            Err(message) => self.mobile_shell_error.set(Some(MobileShellError {
                code: MobileAccessErrorCode::Internal,
                message: message.into(),
            })),
        }
    }

    fn enter_chat(&self, parents: Vec<ActiveAgentRef>) {
        self.native_chat_destination.set(None);
        self.chat_back_stack.set(parents);
        let root_tab = self.chat_root_for_entry();
        self.chat_root_tab.set(root_tab);
        if root_tab == MobileTab::Home && self.active_tab.get_untracked() == MobileTab::Home {
            self.active_tab.set(MobileTab::Agents);
        }
        self.chat_origin_tab.set(self.active_tab.get_untracked());
        self.viewing_chat.set(true);
    }

    pub(crate) fn chat_root_for_entry(&self) -> MobileTab {
        if crate::native::chat_visible(self) {
            return self.chat_root_tab.get_untracked();
        }
        if self.active_tab.get_untracked() == MobileTab::Home
            && self.board_project.get_untracked().is_some_and(|target| {
                Some(target.local_host_id) == self.active_local_host_id.get_untracked()
            })
        {
            MobileTab::Home
        } else {
            MobileTab::Agents
        }
    }

    pub(crate) fn open_project_board(&self, target: ActiveProjectRef) {
        batch(|| {
            // A chat left open on Home would otherwise cover the board.
            if self.chat_origin_tab.get_untracked() == MobileTab::Home {
                self.native_chat_destination.set(None);
                self.viewing_chat.set(false);
            }
            self.board_project.set(Some(target));
            self.active_tab.set(MobileTab::Home);
        });
    }

    pub(crate) fn active_board_project(&self) -> Option<ActiveProjectRef> {
        let host = self.active_local_host_id.get();
        self.board_project
            .get()
            .filter(|target| host.as_ref() == Some(&target.local_host_id))
    }

    pub fn back_destination(&self) -> Option<BackDestination> {
        self.active_local_host_id.get()?;
        if self.app_mode.get() == AppMode::HostPicker {
            return Some(
                if self.viewing_chat.get() && self.chat_origin_tab.get() == MobileTab::Home {
                    BackDestination::Chat(self.active_agent.get())
                } else {
                    BackDestination::Root(MobileTab::Home)
                },
            );
        }
        if !crate::native::chat_visible(self) {
            return None;
        }
        Some(self.chat_back_destination())
    }

    fn chat_back_destination(&self) -> BackDestination {
        self.chat_back_stack.with(|parents| match parents.last() {
            Some(parent) => BackDestination::Chat(Some(parent.clone())),
            None => BackDestination::Root(self.chat_root_tab.get()),
        })
    }

    pub fn back_from_chat(&self) {
        self.native_chat_destination.set(None);
        // Navigation history remains valid when a connection retires live records.
        let destination = self.chat_back_destination();
        batch(|| {
            if let BackDestination::Chat(parent) = destination {
                self.chat_back_stack.update(|parents| {
                    parents.pop();
                });
                self.active_agent.set(parent);
            } else if let BackDestination::Root(tab) = destination {
                self.active_tab.set(tab);
                self.chat_origin_tab.set(tab);
                self.viewing_chat.set(false);
            }
        });
    }

    pub fn chat_back_label(&self) -> String {
        self.chat_back_label_at(0)
    }

    pub(crate) fn back_destination_chat_back_label(&self) -> String {
        self.chat_back_label_at(usize::from(self.app_mode.get() != AppMode::HostPicker))
    }

    fn chat_back_label_at(&self, depth: usize) -> String {
        self.chat_back_stack.with(|parents| {
            parents
                .iter()
                .rev()
                .nth(depth)
                .map(|parent| {
                    self.agents.with(|agents| {
                        agents
                            .iter()
                            .find(|info| info.agent_ref() == parent.as_agent_ref())
                            .map(|info| format!("Back to {}", info.name))
                            .unwrap_or_else(|| "Back to parent chat".into())
                    })
                })
                .unwrap_or_else(|| match self.chat_root_tab.get() {
                    MobileTab::Home => "Back to board".into(),
                    _ => "Back to Agents".into(),
                })
        })
    }

    pub fn new() -> Self {
        Self {
            host_releases: RwSignal::new(HashMap::new()),
            bundle_status: RwSignal::new(crate::bundle::BundleStatus::Idle),
            boot_handoff_complete: RwSignal::new(true),
            app_mode: RwSignal::new(AppMode::Onboarding),
            active_local_host_id: RwSignal::new(None),

            paired_hosts: RwSignal::new(Vec::new()),
            hosts_attached: RwSignal::new(false),
            connection_statuses: RwSignal::new(HashMap::new()),
            active_connection_instance_ids: RwSignal::new(HashMap::new()),
            host_streams: RwSignal::new(HashMap::new()),
            bootstrapped_host_streams: RwSignal::new(HashMap::new()),
            heartbeat_pending_since_by_host: RwSignal::new(HashMap::new()),
            heartbeat_settled_by_host: RwSignal::new(HashMap::new()),
            heartbeat_round_trip_ms_by_host: RwSignal::new(HashMap::new()),
            host_settings_by_host: RwSignal::new(HashMap::new()),
            settings_writes: RwSignal::new(HashMap::new()),
            command_errors_by_host: RwSignal::new(HashMap::new()),
            command_errors_by_request: RwSignal::new(HashMap::new()),
            agent_restoration_failures_by_host: RwSignal::new(HashMap::new()),
            voice_capabilities_by_host: RwSignal::new(HashMap::new()),
            voice_ui: RwSignal::new(crate::voice::MobileVoiceState::Idle),
            voice_generation: RwSignal::new(0),
            voice_mode_choice: RwSignal::new(crate::voice::initial_voice_mode()),
            backend_setup_by_host: RwSignal::new(HashMap::new()),
            backend_capacity_by_host: RwSignal::new(HashMap::new()),
            session_schemas_by_host: RwSignal::new(HashMap::new()),
            launch_profile_catalog_by_host: RwSignal::new(HashMap::new()),
            custom_agents_by_host: RwSignal::new(HashMap::new()),
            mcp_servers_by_host: RwSignal::new(HashMap::new()),
            steering_by_host: RwSignal::new(HashMap::new()),
            skills_by_host: RwSignal::new(HashMap::new()),

            mobile_shell_error: RwSignal::new(None),

            active_tab: RwSignal::new(MobileTab::Home),
            viewing_chat: RwSignal::new(false),
            chat_root_tab: RwSignal::new(MobileTab::Agents),
            chat_origin_tab: RwSignal::new(MobileTab::Home),
            chat_back_stack: RwSignal::new(Vec::new()),
            chat_draft_id: RwSignal::new(uuid::Uuid::new_v4()),
            chat_edit_id: RwSignal::new(uuid::Uuid::new_v4()),
            native_back_progress: RwSignal::new(None),
            native_layout: RwSignal::new(mobile_shell_types::native::NativeLayout::Compact),
            native_sidebar_open: RwSignal::new(true),
            native_modal_sources: RwSignal::new(Vec::new()),
            native_unsaved_sources: RwSignal::new(Vec::new()),
            native_agents_detail_back: RwSignal::new(None),
            native_chat_destination: RwSignal::new(None),
            native_auth_recovery: RwSignal::new(None),
            chat_send_menu_open: RwSignal::new(false),
            native_chat_header_owner: RwSignal::new(None),
            native_chat_dock_owner: RwSignal::new(None),
            native_activity_rail_supported: RwSignal::new(false),
            native_root_status_owner: RwSignal::new(None),
            native_chat_action: RwSignal::new(None),
            native_chat_heading: RwSignal::new(("New Chat".into(), None)),

            projects: RwSignal::new(Vec::new()),
            active_project: RwSignal::new(None),
            board_project: RwSignal::new(None),
            hidden_board_lanes: RwSignal::new(HashMap::new()),
            profiles_by_host: RwSignal::new(HashMap::new()),
            agent_lanes_by_host: RwSignal::new(HashMap::new()),
            boards: RwSignal::new(HashMap::new()),
            board_errors: RwSignal::new(HashMap::new()),
            project_picker_open: RwSignal::new(false),
            git_status: RwSignal::new(HashMap::new()),
            project_file_contents: RwSignal::new(HashMap::new()),
            project_diffs: RwSignal::new(HashMap::new()),
            review_summaries: RwSignal::new(HashMap::new()),
            reviews: RwSignal::new(HashMap::new()),
            review_errors: RwSignal::new(HashMap::new()),
            review_streams: RwSignal::new(HashMap::new()),

            agents: RwSignal::new(Vec::new()),
            active_agent: RwSignal::new(None),
            agent_load_requests: RwSignal::new(HashSet::new()),
            agent_loaded: RwSignal::new(HashSet::new()),
            agent_load_errors: RwSignal::new(HashMap::new()),
            chat_messages: RwSignal::new(HashMap::new()),
            chat_message_index: RwSignal::new(HashMap::new()),
            agent_handoffs: RwSignal::new(HashMap::new()),
            restart_notices: RwSignal::new(HashMap::new()),
            compaction_markers: RwSignal::new(HashMap::new()),
            compaction_marker_ids: RwSignal::new(HashMap::new()),
            session_history: RwSignal::new(HashMap::new()),
            streaming_text: RwSignal::new(HashMap::new()),
            chat_input: RwSignal::new(String::new()),
            chat_images: RwSignal::new(Vec::new()),
            chat_compress_images: RwSignal::new(true),
            recovery_status: RwSignal::new(crate::recovery::RecoveryStatus::Disabled),
            pending_submissions: RwSignal::new(HashMap::new()),
            in_flight_human_admissions: RwSignal::new(HashMap::new()),
            withdrawn_submissions: RwSignal::new(HashMap::new()),
            next_submission_origin: RwSignal::new(0),
            task_lists: RwSignal::new(HashMap::new()),
            native_goals: RwSignal::new(HashMap::new()),
            goal_capabilities: RwSignal::new(HashMap::new()),
            slash_commands: RwSignal::new(HashMap::new()),
            agent_message_queue: RwSignal::new(HashMap::new()),
            pending_user_questions: RwSignal::new(HashMap::new()),
            pending_permission_requests: RwSignal::new(HashMap::new()),
            completed_tool_results: RwSignal::new(HashMap::new()),
            user_question_drafts: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            agent_turn_active: RwSignal::new(HashMap::new()),
            agent_awaiting_user: RwSignal::new(HashSet::new()),
            agents_with_background_work: RwSignal::new(HashSet::new()),
            tool_progress: RwSignal::new(HashMap::new()),
            completed_tool_calls: RwSignal::new(HashMap::new()),
            agent_activity_stats: RwSignal::new(HashMap::new()),
            transient_events: RwSignal::new(HashMap::new()),
            agent_session_settings: RwSignal::new(HashMap::new()),
            agent_session_schemas: RwSignal::new(HashMap::new()),
            session_settings_open: RwSignal::new(false),
            agent_compactions: RwSignal::new(HashMap::new()),
            context_compaction_operations: RwSignal::new(HashMap::new()),
            context_compaction_capabilities: RwSignal::new(HashMap::new()),
            context_compaction_terminal_operations: RwSignal::new(HashMap::new()),
            next_history_request_id: RwSignal::new(0),

            swarm_composer_drafts: RwSignal::new(Vec::new()),
            swarms_by_host: RwSignal::new(HashMap::new()),
            swarm_drafts_by_host: RwSignal::new(HashMap::new()),
            swarm_posts: RwSignal::new(HashMap::new()),
            swarm_board_pages: RwSignal::new(HashMap::new()),
            swarm_images: RwSignal::new(HashMap::new()),
            swarm_thread_pages: RwSignal::new(HashMap::new()),
            swarm_errors_by_host: RwSignal::new(HashMap::new()),
            teams_by_host: RwSignal::new(HashMap::new()),
            team_members_by_host: RwSignal::new(HashMap::new()),
            team_bindings_by_host: RwSignal::new(HashMap::new()),
            team_compactions_by_host: RwSignal::new(HashMap::new()),
            team_preset_catalog_by_host: RwSignal::new(HashMap::new()),
            team_drafts_by_host: RwSignal::new(HashMap::new()),
            team_shuffle_suggestions_by_host: RwSignal::new(HashMap::new()),

            host_browses: RwSignal::new(HashMap::new()),

            sessions: RwSignal::new(Vec::new()),
            session_lists_by_host: RwSignal::new(HashMap::new()),

            draft_backend_override: RwSignal::new(None),
            draft_custom_agent_id: RwSignal::new(None),
            draft_session_settings: RwSignal::new(SessionSettingsValues::default()),

            theme: RwSignal::new("dark".to_owned()),
            tool_output_mode: RwSignal::new(ToolOutputMode::Compact),
        }
    }

    pub fn host_stream_untracked(&self, host: &LocalHostId) -> Option<StreamPath> {
        self.host_streams.get_untracked().get(host).cloned()
    }

    pub fn host_bootstrap_applied_for_current_stream(&self, host: &LocalHostId) -> bool {
        let current = self.host_streams.get().get(host).cloned();
        let bootstrapped = self.bootstrapped_host_streams.get().get(host).cloned();
        matches!((current, bootstrapped), (Some(current), Some(bootstrapped)) if current == bootstrapped)
    }

    pub fn host_bootstrap_applied_for_current_stream_untracked(&self, host: &LocalHostId) -> bool {
        let current = self.host_streams.get_untracked().get(host).cloned();
        let bootstrapped = self
            .bootstrapped_host_streams
            .get_untracked()
            .get(host)
            .cloned();
        matches!((current, bootstrapped), (Some(current), Some(bootstrapped)) if current == bootstrapped)
    }

    /// Append a chat row for `agent_ref` and, if the message carries a
    /// server-issued `message_id`, register it in `chat_message_index` so
    /// a later `ChatEvent::MessageMetadataUpdated` can patch the row in
    /// place. The two writes are performed under separate signal updates
    /// because they target separate signals — there is no torn-state
    /// window for any single observer (each signal is internally
    /// consistent), and consumers only ever read the index after they
    /// can see the row that produced it.
    /// Drop server-provided prior-history state for a single agent. Call
    /// wherever `chat_messages` is cleared for that agent so a re-bootstrap
    /// starts from the server's new authoritative indicator.
    pub fn forget_session_history(&self, agent_ref: &AgentRef) {
        self.session_history.update(|map| {
            map.remove(agent_ref);
        });
    }

    pub fn next_history_page_request_id(&self) -> protocol::HistoryPageRequestId {
        let next = self.next_history_request_id.get_untracked();
        self.next_history_request_id.set(next.wrapping_add(1));
        protocol::HistoryPageRequestId(format!("mobile-history-{next}"))
    }

    pub(crate) fn context_compaction_operation_is_terminal(
        &self,
        agent_ref: &AgentRef,
        logical_session_id: &SessionId,
        operation_id: &CompactionOperationId,
    ) -> bool {
        self.context_compaction_terminal_operations
            .with_untracked(|operations| {
                operations.get(agent_ref).is_some_and(|terminal| {
                    terminal.iter().any(|(session, operation)| {
                        session == logical_session_id && operation == operation_id
                    })
                })
            })
    }

    pub(crate) fn remember_terminal_context_compaction_operation(
        &self,
        agent_ref: &AgentRef,
        logical_session_id: SessionId,
        operation_id: CompactionOperationId,
    ) {
        const TERMINAL_OPERATION_LIMIT: usize = 32;

        self.context_compaction_terminal_operations
            .update(|operations| {
                let terminal = operations.entry(agent_ref.clone()).or_default();
                if let Some(index) = terminal.iter().position(|(session, operation)| {
                    session == &logical_session_id && operation == &operation_id
                }) {
                    terminal.remove(index);
                }
                terminal.push_back((logical_session_id, operation_id));
                while terminal.len() > TERMINAL_OPERATION_LIMIT {
                    terminal.pop_front();
                }
            });
    }

    pub(crate) fn forget_terminal_context_compaction_operations(&self, agent_ref: &AgentRef) {
        self.context_compaction_terminal_operations
            .update(|operations| {
                operations.remove(agent_ref);
            });
    }

    pub(crate) fn forget_host_terminal_context_compaction_operations(&self, host: &LocalHostId) {
        self.context_compaction_terminal_operations
            .update(|operations| {
                operations.retain(|agent_ref, _| agent_ref.local_host_id != *host);
            });
    }

    pub fn push_context_compaction_marker(
        &self,
        agent_ref: &AgentRef,
        event: ContextCompactionTimelineEvent,
    ) -> bool {
        let mut inserted = false;
        self.compaction_marker_ids.update(|indexes| {
            inserted = indexes
                .entry(agent_ref.clone())
                .or_default()
                .insert(event.marker_id.clone());
        });
        if !inserted {
            return false;
        }
        let message_index = self
            .chat_messages
            .with_untracked(|messages| messages.get(agent_ref).map_or(0, Vec::len));
        self.compaction_markers.update(|markers| {
            markers
                .entry(agent_ref.clone())
                .or_default()
                .push(PositionedCompactionMarker {
                    message_index,
                    event,
                });
        });
        true
    }

    /// Read one completed transcript row, tracking the transcript it lives in.
    pub fn with_chat_row<T>(
        &self,
        agent_ref: &AgentRef,
        row_id: ChatRowId,
        read: impl FnOnce(&ChatMessageEntry) -> T,
    ) -> Option<T> {
        self.chat_messages.with(|messages| {
            messages
                .get(agent_ref)?
                .iter()
                .rev()
                .find(|entry| entry.row_id == row_id)
                .map(read)
        })
    }

    pub fn push_chat_message_entry(&self, agent_ref: &AgentRef, entry: ChatMessageEntry) {
        let message_id = entry.message.message_id.clone();
        self.chat_messages.update(|messages| {
            messages.entry(agent_ref.clone()).or_default().push(entry);
        });
        if let Some(message_id) = message_id {
            let position = self
                .chat_messages
                .with_untracked(|m| m.get(agent_ref).map(|v| v.len().saturating_sub(1)));
            if let Some(position) = position {
                self.chat_message_index.update(|indexes| {
                    indexes
                        .entry(agent_ref.clone())
                        .or_default()
                        .entry(message_id)
                        .or_insert(position);
                });
            }
        }
    }

    /// Patch the row matching `update.message_id` with whichever of
    /// `model_info` / `token_usage` / `context_breakdown` are `Some`.
    /// Same semantics as the desktop `apply_chat_message_metadata`.
    pub fn apply_chat_message_metadata(
        &self,
        agent_ref: &AgentRef,
        update: MessageMetadataUpdateData,
    ) {
        let position = self.chat_message_index.with_untracked(|indexes| {
            indexes
                .get(agent_ref)
                .and_then(|index| index.get(&update.message_id).copied())
        });
        let Some(position) = position else {
            log::warn!(
                "chat_event message_metadata_updated unknown message_id host={} agent_id={} message_id={}",
                agent_ref.local_host_id,
                agent_ref.agent_id,
                update.message_id
            );
            return;
        };
        let MessageMetadataUpdateData {
            message_id,
            model_info,
            token_usage,
            context_breakdown,
        } = update;
        let mut patched = false;
        self.chat_messages.update(|messages| {
            if let Some(agent_messages) = messages.get_mut(agent_ref)
                && let Some(entry) = agent_messages.get_mut(position)
                && entry.message.message_id.as_ref() == Some(&message_id)
            {
                if let Some(model_info) = model_info {
                    entry.message.model_info = Some(model_info);
                }
                if let Some(token_usage) = token_usage {
                    entry.message.token_usage = Some(token_usage);
                }
                if let Some(context_breakdown) = context_breakdown {
                    entry.message.context_breakdown = Some(context_breakdown);
                }
                patched = true;
            }
        });
        if !patched {
            log::warn!(
                "chat_event message_metadata_updated row missing after lookup host={} agent_id={} message_id={} position={}",
                agent_ref.local_host_id,
                agent_ref.agent_id,
                message_id,
                position
            );
        }
    }

    // ── Outbound submission recovery ───────────────────────────────────

    /// How many submissions are currently held for `host`.
    pub fn held_submission_count_untracked(&self, host: &LocalHostId) -> usize {
        self.pending_submissions.with_untracked(|records| {
            records
                .values()
                .filter(|record| record.local_host_id == *host)
                .count()
        })
    }

    /// Whether another submission can be taken into custody for `host`.
    ///
    /// This is a **hard gate, checked before the frame reaches the transport**.
    /// Once a frame is admitted the client is committed — it cannot be un-sent —
    /// so a cap enforced *after* admission has only one way to make room:
    /// destroying a record. That is the exact data loss this model exists to
    /// prevent. The refusal therefore has to happen while the text is still
    /// safely in the composer.
    ///
    /// **No record is ever evicted**, including a `QueuedLocally` one. An
    /// in-flight submission is *unresolved*, not safe: it can still come back
    /// `NotSent` or `DeliveryUnknown`, and its record is the only holder of the
    /// text the user would then need back.
    pub fn can_hold_submission_untracked(&self, host: &LocalHostId) -> bool {
        self.held_submission_count_untracked(host) < MAX_PENDING_SUBMISSIONS_PER_HOST
    }

    /// Take custody of an admitted submission.
    ///
    /// Never evicts. The cap is enforced by [`Self::can_hold_submission_untracked`]
    /// *before* admission; by the time we are here the frame is already gone and
    /// refusing to hold its text would simply lose it.
    ///
    /// Records retire on transport/server admission, explicit withdrawal, or
    /// forgetting their host.
    pub fn hold_submission(&self, submission: PendingSubmission) {
        let Some(submission) = crate::recovery::finish_admission(self, submission) else {
            return;
        };
        let admission = match &submission.target {
            SubmissionTarget::Agent(agent) if submission.requires_actor_admission() => {
                let key = (agent.clone(), submission.human_input_id.clone());
                self.in_flight_human_admissions
                    .try_update(|pending| pending.remove(&key))
                    .flatten()
                    .flatten()
                    .map(|status| (agent.clone(), submission.human_input_id.clone(), status))
            }
            _ => None,
        };
        self.pending_submissions.update(|records| {
            records.insert(submission.local_submission_id, submission);
        });
        if let Some((agent, id, status)) = admission {
            self.apply_human_input_status(
                &agent,
                protocol::HumanInputStatusPayload {
                    agent_id: agent.agent_id.clone(),
                    id,
                    status,
                },
            );
        }
    }

    pub fn begin_human_admission(&self, agent: &AgentRef, id: &protocol::HumanInputId) {
        self.in_flight_human_admissions.update(|pending| {
            pending.insert((agent.clone(), id.clone()), None);
        });
    }

    pub fn cancel_human_admission(&self, agent: &AgentRef, id: &protocol::HumanInputId) {
        self.in_flight_human_admissions.update(|pending| {
            pending.remove(&(agent.clone(), id.clone()));
        });
    }

    pub fn apply_human_input_status(
        &self,
        agent: &AgentRef,
        payload: protocol::HumanInputStatusPayload,
    ) {
        if let protocol::HumanInputStatus::Accepted {
            warning: Some(message),
        } = &payload.status
        {
            self.mobile_shell_error.set(Some(MobileShellError {
                code: protocol::MobileAccessErrorCode::TransportFailed,
                message: message.clone(),
            }));
        }
        let key = (agent.clone(), payload.id.clone());
        if self
            .in_flight_human_admissions
            .with_untracked(|pending| pending.contains_key(&key))
        {
            self.in_flight_human_admissions.update(|pending| {
                pending.insert(key, Some(payload.status));
            });
            return;
        }
        self.pending_submissions.update(|records| {
            records.retain(|_, record| {
                if record.target != SubmissionTarget::Agent(agent.clone())
                    || record.human_input_id != payload.id
                {
                    return true;
                }
                match &payload.status {
                    protocol::HumanInputStatus::Accepted { .. } => return false,
                    protocol::HumanInputStatus::Refused { reason } => {
                        record.state = PendingSubmissionState::NotSent;
                        record.failure_reason = Some(reason.clone());
                    }
                    protocol::HumanInputStatus::Unconfirmed { reason } => {
                        record.state = PendingSubmissionState::DeliveryUnknown;
                        record.failure_reason = Some(reason.clone());
                    }
                }
                true
            });
        });
    }

    pub fn disconnect_human_admissions(&self, host: &LocalHostId) {
        let reason =
            "The connection closed before the server confirmed whether this message was accepted.";
        self.in_flight_human_admissions.update(|pending| {
            for ((agent, _), status) in pending.iter_mut() {
                if agent.local_host_id == *host && status.is_none() {
                    *status = Some(protocol::HumanInputStatus::Unconfirmed {
                        reason: reason.to_owned(),
                    });
                }
            }
        });
        self.pending_submissions.update(|records| {
            for record in records.values_mut() {
                if record.local_host_id == *host
                    && record.requires_actor_admission()
                    && record.state == PendingSubmissionState::QueuedLocally
                {
                    record.state = PendingSubmissionState::DeliveryUnknown;
                    record.failure_reason = Some(reason.to_owned());
                }
            }
        });
    }

    /// Apply a transport fact reported by the connection layer for one
    /// submission.
    ///
    /// A socket acknowledgement retires legacy transport-only records, but not
    /// atomic human input: its actor-admission event alone releases custody.
    ///
    /// An outcome from a connection instance other than the one that admitted
    /// the frame is ignored: a dead connection cannot speak for a live one's
    /// submissions.
    ///
    /// **No outcome ever writes the composer.** `NotSent` is provably safe to
    /// resend, and it is still not injected: the composer belongs to the user,
    /// the only control that moves text back into it is the explicit **Edit**
    /// button, and a record carries images the composer cannot hold — so an
    /// automatic restore would quietly drop them.
    pub fn apply_submission_outcome(
        &self,
        local_submission_id: LocalSubmissionId,
        connection_instance_id: u64,
        outcome: SubmissionTransportOutcome,
    ) {
        self.pending_submissions.update(|records| {
            let Some(record) = records.get_mut(&local_submission_id) else {
                // Already discarded by the user, or retired. Not an error.
                return;
            };
            if record.connection_instance_id != Some(connection_instance_id) {
                log::warn!("Ignoring a submission outcome outside its current connection");
                return;
            }
            if record.failure_reason.is_some() {
                return;
            }
            match outcome {
                SubmissionTransportOutcome::QueuedLocally => {
                    record.state = PendingSubmissionState::QueuedLocally;
                }
                SubmissionTransportOutcome::NotSent => {
                    record.state = PendingSubmissionState::NotSent;
                }
                SubmissionTransportOutcome::DeliveryUnknown => {
                    record.state = PendingSubmissionState::DeliveryUnknown;
                }
                SubmissionTransportOutcome::TransportAcknowledged => {
                    if !record.requires_actor_admission() {
                        records.remove(&local_submission_id);
                    }
                }
            }
        });
    }

    /// Mint the next logical-submission identity.
    pub fn mint_submission_origin(&self) -> SubmissionOriginId {
        let next = self.next_submission_origin.get_untracked();
        self.next_submission_origin.set(next + 1);
        SubmissionOriginId(next)
    }

    /// Retire one transport *attempt* without saying anything about the logical
    /// submission it belonged to.
    ///
    /// Used when a deliberate resend supersedes an attempt: the message is still
    /// very much in play — it just has a new record now, carrying the same
    /// `origin`. Marking the lineage terminal here would make the originating card
    /// announce that the user withdrew a message they had in fact just re-sent.
    pub fn retire_submission_attempt(&self, local_submission_id: LocalSubmissionId) {
        self.pending_submissions.update(|records| {
            records.remove(&local_submission_id);
        });
    }

    /// The user took a submission back — discarded it, or pulled it into the
    /// composer. The only path that destroys held text.
    ///
    /// Leaves a **tombstone** against the *lineage*, so the UI that created the
    /// submission can say what happened instead of falling back on "queued
    /// locally" — which, after a discard, is simply false.
    ///
    /// The tombstone is never evicted by count: see [`Self::withdrawn_submissions`].
    pub fn withdraw_submission(
        &self,
        local_submission_id: LocalSubmissionId,
        withdrawal: SubmissionWithdrawal,
    ) {
        let withdrawn = self.pending_submissions.with_untracked(|records| {
            records.get(&local_submission_id).map(|record| {
                (
                    record.origin,
                    WithdrawnSubmission {
                        local_host_id: record.local_host_id.clone(),
                        withdrawal,
                    },
                )
            })
        });
        self.pending_submissions.update(|records| {
            records.remove(&local_submission_id);
        });
        let Some((origin, tombstone)) = withdrawn else {
            return;
        };
        self.withdrawn_submissions.update(|map| {
            map.insert(origin, tombstone);
            if map.len() == IMPLAUSIBLE_WITHDRAWAL_COUNT {
                // Loud, and still lossless. Evicting here would mean a tool card
                // still sitting in the transcript quietly going back to claiming a
                // discarded message is on its way.
                log::error!(
                    "withdrawn_submissions reached {IMPLAUSIBLE_WITHDRAWAL_COUNT} entries — \
                     that is far more explicit discards than a person makes, so something \
                     is minting withdrawals in a loop. Not evicting: a dropped tombstone \
                     makes a rendered card lie."
                );
            }
        });
    }

    /// What became of a logical submission, for the UI that created it.
    ///
    /// Reads the live attempt first, then the terminal record of a withdrawal.
    /// **An absent record is not a delivery claim**: it falls back to
    /// `QueuedLocally`, which is the last thing the client actually knew — a
    /// transport ack retires a record and proves nothing about the host.
    ///
    /// This is a lookup by client-local identity. It never correlates a server
    /// event with a submission.
    pub fn submission_lifecycle(&self, origin: SubmissionOriginId) -> SubmissionLifecycle {
        let live = self.pending_submissions.with(|records| {
            records
                .values()
                .find(|record| record.origin == origin)
                .map(|record| record.state)
        });
        match live {
            Some(PendingSubmissionState::QueuedLocally) => SubmissionLifecycle::QueuedLocally,
            Some(PendingSubmissionState::NotSent) => SubmissionLifecycle::NotSent,
            Some(PendingSubmissionState::DeliveryUnknown) => SubmissionLifecycle::DeliveryUnknown,
            None => self
                .withdrawn_submissions
                .with(|withdrawn| withdrawn.get(&origin).map(|entry| entry.withdrawal))
                .map(SubmissionLifecycle::Withdrawn)
                .unwrap_or(SubmissionLifecycle::QueuedLocally),
        }
    }

    /// Surfaced new-chat records for `host`, oldest first.
    ///
    /// New-chat records are host-scoped because the agent does not exist yet and
    /// the client must not guess which `NewAgent` was "ours".
    pub fn surfaced_new_chat_submissions(&self, host: &LocalHostId) -> Vec<PendingSubmission> {
        self.surfaced_submissions(|record| {
            record.local_host_id == *host && record.target == SubmissionTarget::NewChat
        })
    }

    /// Surfaced records addressed to a specific agent, oldest first. Ownership
    /// is known here — that is the agent we sent to.
    pub fn surfaced_agent_submissions(&self, agent_ref: &AgentRef) -> Vec<PendingSubmission> {
        self.surfaced_submissions(|record| {
            record.target == SubmissionTarget::Agent(agent_ref.clone())
        })
    }

    fn surfaced_submissions(
        &self,
        matches: impl Fn(&PendingSubmission) -> bool,
    ) -> Vec<PendingSubmission> {
        self.pending_submissions.with(|records| {
            let mut found: Vec<PendingSubmission> = records
                .values()
                .filter(|record| record.state.is_surfaced() && matches(record))
                .cloned()
                .collect();
            found.sort_by_key(|record| record.local_submission_id.0);
            found
        })
    }

    pub fn active_host_settings(&self) -> Option<HostSettings> {
        let host = self.active_local_host_id.get()?;
        self.host_settings_by_host.get().get(&host).cloned()
    }

    pub fn default_profile_entry(&self) -> Option<protocol::LaunchProfileEntry> {
        let host = self.active_local_host_id.get()?;
        self.launch_profile_catalog_by_host.with(|catalogs| {
            let catalog = catalogs.get(&host)?;
            let id = catalog.default_profile_id.as_ref()?;
            catalog
                .entries
                .iter()
                .find(|entry| entry.id() == id)
                .cloned()
        })
    }

    pub fn draft_default_profile(&self) -> Option<protocol::LaunchProfileEntry> {
        if self.draft_backend_override.get().is_some() {
            return None;
        }
        self.default_profile_entry()
    }

    pub fn effective_draft_session_settings(&self) -> SessionSettingsValues {
        let mut values = match self.draft_default_profile() {
            Some(protocol::LaunchProfileEntry::Ready { profile }) => profile.session_settings,
            _ => SessionSettingsValues::default(),
        };
        for (key, value) in self.draft_session_settings.get().0 {
            if value == protocol::SessionSettingValue::Null {
                values.0.remove(&key);
            } else {
                values.0.insert(key, value);
            }
        }
        values
    }

    pub fn draft_session_schema(
        &self,
        host: &LocalHostId,
        backend: BackendKind,
    ) -> Option<Option<SessionSchemaEntry>> {
        if let Some(profile) = self.draft_default_profile()
            && profile.kind() == protocol::LaunchProfileKind::Custom
        {
            return self.launch_profile_catalog_by_host.with(|catalogs| {
                Some(
                    catalogs
                        .get(host)?
                        .custom_profile_schemas
                        .iter()
                        .find(|entry| &entry.launch_profile_id == profile.id())
                        .map(|entry| entry.schema.clone()),
                )
            });
        }
        self.session_schemas_by_host.with(|schemas| {
            schemas
                .get(host)
                .map(|schemas| schemas.get(&backend).cloned())
        })
    }

    pub fn active_host_settings_untracked(&self) -> Option<HostSettings> {
        let host = self.active_local_host_id.get_untracked()?;
        self.host_settings_by_host
            .get_untracked()
            .get(&host)
            .cloned()
    }

    pub fn active_host_label(&self) -> Option<String> {
        let host = self.active_local_host_id.get()?;
        self.paired_hosts.with(|hosts| {
            hosts
                .iter()
                .find(|entry| entry.local_host_id == host)
                .map(|entry| entry.host_label.clone())
        })
    }

    pub fn active_host_connection_status(&self) -> ConnectionStatus {
        let Some(host) = self.active_local_host_id.get() else {
            return ConnectionStatus::Disconnected;
        };
        self.host_connection_status(&host)
    }

    /// Connection status for an **explicitly named** host.
    ///
    /// Anything scoped to a specific agent must use this with the host carried on
    /// that agent's own `AgentRef`, never `active_host_connection_status()`.
    /// `active_local_host_id` is mutable navigation state: reading it to decide
    /// what an agent's chat should render infers the agent's host from wherever
    /// the user happens to be pointing, which is a different question and can be
    /// a different answer.
    pub fn host_connection_status(&self, host: &LocalHostId) -> ConnectionStatus {
        self.connection_statuses
            .get()
            .get(host)
            .cloned()
            .unwrap_or(ConnectionStatus::Disconnected)
    }

    /// Whether `host` is in a state where a server snapshot could still arrive.
    ///
    /// This is the spinner's liveness test: if it is false, anything still
    /// waiting on the server is waiting for something that will never come, and
    /// must render a terminal, actionable state instead.
    pub fn host_can_deliver(&self, host: &LocalHostId) -> bool {
        matches!(
            self.host_connection_status(host),
            ConnectionStatus::Connecting
                | ConnectionStatus::Retrying(_)
                | ConnectionStatus::Bootstrapping
                | ConnectionStatus::Connected
        )
    }

    /// Whether `host` is on its way to a fresh snapshot, so nothing can be
    /// requested from it yet and any retained data is about to be replaced.
    pub fn host_reconnecting(&self, host: &LocalHostId) -> bool {
        self.host_can_deliver(host)
            && self.host_connection_status(host) != ConnectionStatus::Connected
    }

    /// The stream `host` can be asked for data on, or `None` until it is
    /// connected. A reconnecting host still holds its lost stream, so matching
    /// streams alone do not mean a request can be delivered.
    pub fn live_host_stream(&self, host: &LocalHostId) -> Option<StreamPath> {
        if self.host_connection_status(host) != ConnectionStatus::Connected
            || !self.host_bootstrap_applied_for_current_stream(host)
        {
            return None;
        }
        self.host_streams.with(|streams| streams.get(host).cloned())
    }

    /// True while the active host is connecting/connected but its
    /// `HostBootstrap` snapshot for the active host stream (the source of the
    /// agent + session lists) hasn't been applied yet. Returns false once the
    /// current stream's snapshot lands (even if the lists are genuinely empty)
    /// and on a failed/disconnected host, so a loading spinner never outlives
    /// a connection that won't deliver data.
    pub fn host_snapshot_pending(&self) -> bool {
        let Some(host) = self.active_local_host_id.get() else {
            return false;
        };
        if self.host_bootstrap_applied_for_current_stream(&host) {
            return false;
        }
        matches!(
            self.active_host_connection_status(),
            ConnectionStatus::Connecting
                | ConnectionStatus::Retrying(_)
                | ConnectionStatus::Bootstrapping
                | ConnectionStatus::Connected
        )
    }

    pub fn set_command_error(&self, host: &LocalHostId, message: String) {
        self.command_errors_by_host.update(|map| {
            map.insert(host.clone(), message);
        });
    }

    /// Hosts whose bootstrap has been applied, so a frame sent now has a stream
    /// to travel on.
    pub fn bootstrapped_host_ids_untracked(&self) -> Vec<LocalHostId> {
        self.bootstrapped_host_streams
            .get_untracked()
            .keys()
            .cloned()
            .collect()
    }

    pub fn active_host_command_error(&self) -> Option<String> {
        let host = self.active_local_host_id.get()?;
        self.command_errors_by_host.get().get(&host).cloned()
    }

    pub fn active_host_backend_setup(&self) -> Vec<BackendSetupInfo> {
        let Some(host) = self.active_local_host_id.get() else {
            return Vec::new();
        };
        self.backend_setup_by_host
            .get()
            .get(&host)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_session_list_state(&self) -> Option<SessionListLoadState> {
        let host = self.active_local_host_id.get()?;
        self.session_lists_by_host.get().get(&host).cloned()
    }

    pub fn active_host_custom_agents(&self) -> HashMap<CustomAgentId, CustomAgent> {
        let Some(host) = self.active_local_host_id.get() else {
            return HashMap::new();
        };
        self.custom_agents_by_host
            .get()
            .get(&host)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_paired_host(&self) -> Option<PairedHostSummary> {
        let host = self.active_local_host_id.get()?;
        self.paired_hosts
            .get()
            .into_iter()
            .find(|h| h.local_host_id == host)
    }

    /// Drops every per-host signal entry for `host`. Called when a host is
    /// forgotten (the user removed the pairing) or fully disconnects in a way
    /// that should clear cached snapshots.
    pub fn clear_host_runtime(&self, host: &LocalHostId) {
        self.boards
            .update(|boards| boards.retain(|(owner, _), _| owner != host));
        self.board_errors
            .update(|errors| errors.retain(|(owner, _), _| owner != host));
        self.host_releases.update(|m| {
            m.remove(host);
        });
        self.active_connection_instance_ids.update(|m| {
            m.remove(host);
        });
        self.host_streams.update(|m| {
            m.remove(host);
        });
        self.bootstrapped_host_streams.update(|m| {
            m.remove(host);
        });
        self.heartbeat_pending_since_by_host.update(|m| {
            m.remove(host);
        });
        self.heartbeat_round_trip_ms_by_host.update(|m| {
            m.remove(host);
        });
        self.host_settings_by_host.update(|m| {
            m.remove(host);
        });
        self.settings_writes.update(|m| {
            m.remove(host);
        });
        self.command_errors_by_host.update(|m| {
            m.remove(host);
        });
        self.agent_restoration_failures_by_host.update(|m| {
            m.remove(host);
        });
        self.backend_setup_by_host.update(|m| {
            m.remove(host);
        });
        self.session_schemas_by_host.update(|m| {
            m.remove(host);
        });
        self.launch_profile_catalog_by_host.update(|m| {
            m.remove(host);
        });
        self.custom_agents_by_host.update(|m| {
            m.remove(host);
        });
        self.mcp_servers_by_host.update(|m| {
            m.remove(host);
        });
        self.steering_by_host.update(|m| {
            m.remove(host);
        });
        self.skills_by_host.update(|m| {
            m.remove(host);
        });

        self.projects
            .update(|projects| projects.retain(|p| p.local_host_id != *host));
        self.agents
            .update(|agents| agents.retain(|a| a.local_host_id != *host));
        self.agent_load_requests.update(|m| {
            m.retain(|k| k.local_host_id != *host);
        });
        self.agent_loaded.update(|m| {
            m.retain(|k| k.local_host_id != *host);
        });
        self.agent_load_errors.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.sessions
            .update(|sessions| sessions.retain(|s| s.local_host_id != *host));
        self.session_lists_by_host.update(|m| {
            m.remove(host);
        });

        self.git_status.update(|m| {
            m.retain(|(h, _), _| h != host);
        });
        self.project_file_contents.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.project_diffs.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.review_summaries.update(|m| {
            m.retain(|(h, _), _| h != host);
        });
        self.reviews.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.review_errors.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.review_streams.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });

        self.chat_messages.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.chat_message_index.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_handoffs.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.restart_notices.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.compaction_markers.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.compaction_marker_ids.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.session_history.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.streaming_text.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        // Forgetting a host is the one path that legitimately destroys held
        // text: there is no longer a host to resend to. A *disconnect* must not
        // do this — the records are exactly what the user recovers from.
        self.pending_submissions.update(|m| {
            m.retain(|_, record| record.local_host_id != *host);
        });
        self.in_flight_human_admissions.update(|pending| {
            pending.retain(|(agent, _), _| agent.local_host_id != *host);
        });
        // …and it is the one point at which a withdrawal tombstone can safely go.
        //
        // This tears down the host's entire workspace — every agent, every
        // transcript, and therefore every tool card that could still be asking what
        // became of its reply. Nothing is left that can consult these, so keeping
        // them would be hoarding. Anywhere short of this (a disconnect, a count
        // cap, a scroll) the originating card is still mounted and still reading,
        // and dropping its tombstone puts the "queued locally" lie straight back.
        self.withdrawn_submissions.update(|m| {
            m.retain(|_, entry| entry.local_host_id != *host);
        });
        self.task_lists.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_message_queue.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.pending_user_questions.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.pending_permission_requests.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.completed_tool_results.update(|m| {
            m.retain(|(agent, _), _| agent.local_host_id != *host);
        });
        if let Ok(mut drafts) = self.user_question_drafts.lock() {
            drafts.retain(|(agent, _), _| agent.local_host_id != *host);
        }
        self.agent_turn_active.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_awaiting_user.update(|m| {
            m.retain(|k| k.local_host_id != *host);
        });
        self.tool_progress.update(|map| {
            map.retain(|agent, _| agent.local_host_id != *host);
        });
        self.completed_tool_calls.update(|map| {
            map.retain(|agent, _| agent.local_host_id != *host);
        });
        self.agents_with_background_work.update(|agents| {
            agents.retain(|agent| agent.local_host_id != *host);
        });
        self.agent_activity_stats.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.transient_events.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_session_settings.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_session_schemas.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.agent_compactions.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.context_compaction_operations.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.context_compaction_capabilities.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.context_compaction_terminal_operations.update(|m| {
            m.retain(|k, _| k.local_host_id != *host);
        });
        self.swarm_composer_drafts
            .update(|drafts| drafts.retain(|draft| draft.host != *host));
        self.swarms_by_host.update(|m| {
            m.remove(host);
        });
        self.profiles_by_host.update(|m| {
            m.remove(host);
        });
        self.agent_lanes_by_host.update(|m| {
            m.remove(host);
        });
        self.swarm_drafts_by_host.update(|m| {
            m.remove(host);
        });
        self.swarm_posts.update(|m| m.retain(|(h, _), _| h != host));
        self.swarm_images
            .update(|m| m.retain(|(h, _, _), _| h != host));
        self.swarm_board_pages
            .update(|m| m.retain(|(h, _), _| h != host));
        self.swarm_thread_pages
            .update(|m| m.retain(|(h, _, _), _| h != host));
        self.swarm_errors_by_host.update(|m| {
            m.remove(host);
        });
        self.teams_by_host.update(|m| {
            m.remove(host);
        });
        self.team_members_by_host.update(|m| {
            m.remove(host);
        });
        self.team_bindings_by_host.update(|m| {
            m.remove(host);
        });
        self.team_compactions_by_host.update(|m| {
            m.remove(host);
        });
        self.team_preset_catalog_by_host.update(|m| {
            m.remove(host);
        });
        self.team_drafts_by_host.update(|m| {
            m.remove(host);
        });
        self.team_shuffle_suggestions_by_host.update(|m| {
            m.remove(host);
        });
        self.host_browses.update(|m| {
            m.retain(|(h, _), _| h != host);
        });

        if self
            .active_project
            .get_untracked()
            .as_ref()
            .is_some_and(|active| active.local_host_id == *host)
        {
            self.active_project.set(None);
        }
        if self
            .active_agent
            .get_untracked()
            .as_ref()
            .is_some_and(|active| active.local_host_id == *host)
        {
            self.active_agent.set(None);
            self.chat_back_stack.set(Vec::new());
            self.viewing_chat.set(false);
        }
        if self
            .active_local_host_id
            .get_untracked()
            .as_ref()
            .is_some_and(|active| active == host)
        {
            self.active_local_host_id.set(None);
        }
    }

    pub fn user_question_draft(
        &self,
        agent_ref: &AgentRef,
        tool_call_id: &str,
        questions: &[protocol::AskUserQuestion],
        answered: bool,
        answers: &[protocol::UserQuestionAnswer],
    ) -> MobileUserQuestionDraftState {
        if answered {
            return MobileUserQuestionDraftState::from_questions(questions, answers);
        }
        let key = (agent_ref.clone(), tool_call_id.to_owned());
        let mut drafts = self
            .user_question_drafts
            .lock()
            .expect("question draft registry lock");
        if let Some(existing) = drafts.get(&key)
            && existing.items.len() == questions.len()
        {
            return existing.clone();
        }
        let draft = MobileUserQuestionDraftState::from_questions(questions, answers);
        drafts.insert(key, draft.clone());
        draft
    }

    pub fn clear_agent_question_drafts(&self, agent_ref: &AgentRef) {
        if let Ok(mut drafts) = self.user_question_drafts.lock() {
            drafts.retain(|(owner, _), _| owner != agent_ref);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageCompressionState {
    #[default]
    NotApplicable,
    Compressed(protocol::ImageData),
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingImage {
    pub name: String,
    pub media_type: String,
    pub data: String,
    #[serde(default)]
    pub compression: ImageCompressionState,
}

impl PendingImage {
    pub fn wire_payload(&self, compress: bool) -> Result<protocol::ImageData, String> {
        if compress {
            match &self.compression {
                ImageCompressionState::Compressed(compressed) => return Ok(compressed.clone()),
                ImageCompressionState::NotApplicable => {}
                ImageCompressionState::Failed { error } => {
                    return Err(format!(
                        "{error} Disable Compress images to send the original file, or remove the attachment."
                    ));
                }
            }
        }
        Ok(protocol::ImageData {
            media_type: self.media_type.clone(),
            data: self.data.clone(),
        })
    }
}
