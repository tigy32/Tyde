//! Browser (PWA) connection manager.
//!
//! This is the surviving wasm single-context implementation of the mobile
//! connection contract. Behaviour preserved: connect → run the framed host-record
//! loop → reconnect with [`ReconnectBackoff`] on retryable drops, surfacing
//! the same `host-line` / `host-disconnected` / `host-error` /
//! connection-status events consumed by the mobile frontend.
//!
//! The removed native manager ran in a separate process that outlived webview
//! reloads, so it buffered host lines and replayed them across frontend
//! reattach (`pending_host_lines`, delivery-id ack, `frontend_attached`). In the
//! browser the manager and the Leptos app share one wasm context that is torn
//! down together on reload — there is no detached frontend to buffer for — so
//! host lines are delivered straight to the live listener with `delivery_id:
//! None`, and the ack / pending-line / replay surface is a no-op.
//!
//! Dropping the ack/replay buffer loses no data because a browser page-reload
//! does not *resume* the old session: it tears down this wasm context entirely
//! and, on the next connect, performs a fresh Tyde handshake whose bootstrap
//! re-syncs the full host state (sessions, projects, agents, …). There is no
//! mid-session continuation to preserve across the reload, so there is nothing
//! the native buffer would have protected. The connection-instance-id handshake
//! the app uses to drop stale lines within a live session is still kept.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use host_config::{HostDisconnectedEvent, HostErrorEvent, HostLineEvent};
use mobile_pairing::{PreSharedKey, ReconnectBackoff};
use mobile_shell_types::{
    LocalHostId, PairedHostConnectionStatus, PairedHostConnectionStatusEvent,
};
use protocol::MobileAccessErrorCode;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

#[cfg(all(test, target_arch = "wasm32"))]
use tokio::sync::oneshot;

use super::events;
use super::service::ManagedCredentialError;
use super::store::{IndexedDbHostStore, IndexedDbPskStore, PskStore, WebPairedHostRecord};
use crate::bridge::{
    Accepted, ConnectionInvalidation, InvalidationRejected, LocalSubmissionId, SendRejected,
    SubmissionTransportOutcome, SubmissionTransportOutcomeEvent,
};

use tyde_time::{sleep, timeout};

const CONNECTION_CHANNEL_CAPACITY: usize = 256;
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const WRITER_LIVENESS_DEADLINE: Duration = Duration::from_secs(45);
const MAX_INTERLEAVED_PER_FRAGMENT: u8 = 4;
#[cfg(all(test, target_arch = "wasm32"))]
#[derive(Default)]
enum TestSendBehavior {
    #[default]
    Disabled,
    Capture {
        lines: Vec<String>,
        attempts: usize,
    },
    Reject {
        attempts: usize,
    },
    Defer {
        lines: Vec<String>,
        attempts: usize,
        replies: Vec<(
            oneshot::Sender<Result<Accepted, SendRejected>>,
            LocalSubmissionId,
        )>,
    },
}

#[cfg(all(test, target_arch = "wasm32"))]
enum TestSendAction {
    Immediate(Result<Accepted, SendRejected>),
    Deferred(oneshot::Receiver<Result<Accepted, SendRejected>>),
}

#[cfg(all(test, target_arch = "wasm32"))]
thread_local! {
    static TEST_SEND_BEHAVIOR: RefCell<TestSendBehavior> = RefCell::new(TestSendBehavior::Disabled);
    static TEST_SEND_GENERATION: Cell<u64> = const { Cell::new(0) };
}

/// The connection instance every test-seam send is accepted on.
#[cfg(all(test, target_arch = "wasm32"))]
pub const TEST_CONNECTION_INSTANCE_ID: u64 = 1;

#[cfg(all(test, target_arch = "wasm32"))]
pub struct TestSendGuard {
    generation: u64,
}

#[cfg(all(test, target_arch = "wasm32"))]
impl Drop for TestSendGuard {
    fn drop(&mut self) {
        TEST_SEND_GENERATION.with(|generation| {
            if generation.get() != self.generation {
                return;
            }
            TEST_SEND_BEHAVIOR.with(|behavior| {
                *behavior.borrow_mut() = TestSendBehavior::Disabled;
            });
            generation.set(self.generation.wrapping_add(1));
        });
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
fn test_send_guard(behavior: TestSendBehavior) -> TestSendGuard {
    let generation = TEST_SEND_GENERATION.with(|current| {
        let next = current.get().wrapping_add(1);
        current.set(next);
        next
    });
    TEST_SEND_BEHAVIOR.with(|current| {
        *current.borrow_mut() = behavior;
    });
    TestSendGuard { generation }
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_clean_sends() -> TestSendGuard {
    test_send_guard(TestSendBehavior::Disabled)
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_outgoing_queue(host: LocalHostId) -> impl FnOnce() -> usize {
    let guard = test_clean_sends();
    let (tx, rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
    let (control, control_rx) = watch::channel(ConnectionControl::Running);
    let manager = manager();
    let active = ActiveConnection {
        tx,
        control,
        actor_instance_id: 0,
        connection_instance_id: Some(TEST_CONNECTION_INSTANCE_ID),
        audio_pending: Rc::default(),
    };
    let previous = manager
        .inner
        .borrow_mut()
        .active
        .insert(host.clone(), active);
    assert!(previous.is_none());
    move || {
        let active = manager.inner.borrow_mut().active.remove(&host);
        assert!(active.is_some());
        drop(control_rx);
        drop(guard);
        rx.len()
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_capture_sends() -> TestSendGuard {
    test_send_guard(TestSendBehavior::Capture {
        lines: Vec::new(),
        attempts: 0,
    })
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_reject_sends() -> TestSendGuard {
    test_send_guard(TestSendBehavior::Reject { attempts: 0 })
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_defer_sends() -> TestSendGuard {
    test_send_guard(TestSendBehavior::Defer {
        lines: Vec::new(),
        attempts: 0,
        replies: Vec::new(),
    })
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_resolve_next_send() {
    TEST_SEND_BEHAVIOR.with(|behavior| {
        let TestSendBehavior::Defer { replies, .. } = &mut *behavior.borrow_mut() else {
            panic!("test send behavior is not deferred");
        };
        let (reply, local_submission_id) = replies.remove(0);
        let _ = reply.send(Ok(Accepted {
            connection_instance_id: TEST_CONNECTION_INSTANCE_ID,
            local_submission_id,
        }));
    });
}

/// Reports a transport outcome for the `attempt`th test-seam send through the
/// production outcome listeners.
#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_emit_send_outcome(
    local_host_id: &LocalHostId,
    attempt: usize,
    outcome: SubmissionTransportOutcome,
) {
    emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
        local_host_id: local_host_id.clone(),
        connection_instance_id: TEST_CONNECTION_INSTANCE_ID,
        local_submission_id: LocalSubmissionId(attempt as u64),
        outcome,
    });
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_sent_lines() -> Vec<String> {
    TEST_SEND_BEHAVIOR.with(|behavior| match &*behavior.borrow() {
        TestSendBehavior::Capture { lines, .. } | TestSendBehavior::Defer { lines, .. } => {
            lines.clone()
        }
        _ => Vec::new(),
    })
}

#[cfg(all(test, target_arch = "wasm32"))]
pub fn test_send_attempts() -> usize {
    TEST_SEND_BEHAVIOR.with(|behavior| match &*behavior.borrow() {
        TestSendBehavior::Capture { attempts, .. }
        | TestSendBehavior::Reject { attempts }
        | TestSendBehavior::Defer { attempts, .. } => *attempts,
        TestSendBehavior::Disabled => 0,
    })
}

#[cfg(all(test, target_arch = "wasm32"))]
fn test_send_action(line: &str) -> Option<TestSendAction> {
    TEST_SEND_BEHAVIOR.with(|behavior| match &mut *behavior.borrow_mut() {
        TestSendBehavior::Disabled => None,
        TestSendBehavior::Capture { lines, attempts } => {
            *attempts += 1;
            lines.push(line.to_owned());
            Some(TestSendAction::Immediate(Ok(Accepted {
                connection_instance_id: TEST_CONNECTION_INSTANCE_ID,
                local_submission_id: LocalSubmissionId(*attempts as u64),
            })))
        }
        TestSendBehavior::Reject { attempts } => {
            *attempts += 1;
            Some(TestSendAction::Immediate(Err(
                SendRejected::ConnectionClosed,
            )))
        }
        TestSendBehavior::Defer {
            lines,
            attempts,
            replies,
        } => {
            *attempts += 1;
            lines.push(line.to_owned());
            let (reply, response) = oneshot::channel();
            replies.push((reply, LocalSubmissionId(*attempts as u64)));
            Some(TestSendAction::Deferred(response))
        }
    })
}

type TransportOutcomeCallback = Rc<dyn Fn(SubmissionTransportOutcomeEvent)>;

#[derive(Default)]
struct TransportOutcomeListeners {
    next_id: u64,
    callbacks: Vec<(u64, TransportOutcomeCallback)>,
}

thread_local! {
    static TRANSPORT_OUTCOME_LISTENERS: RefCell<TransportOutcomeListeners> =
        RefCell::new(TransportOutcomeListeners::default());
}

pub fn on_submission_transport_outcome(
    callback: impl Fn(SubmissionTransportOutcomeEvent) + 'static,
) -> impl FnOnce() {
    let callback = Rc::new(callback) as TransportOutcomeCallback;
    let id = TRANSPORT_OUTCOME_LISTENERS.with(|listeners| {
        let mut listeners = listeners.borrow_mut();
        let id = listeners.next_id;
        listeners.next_id = listeners.next_id.wrapping_add(1);
        listeners.callbacks.push((id, callback));
        id
    });
    move || {
        TRANSPORT_OUTCOME_LISTENERS.with(|listeners| {
            listeners
                .borrow_mut()
                .callbacks
                .retain(|(existing, _)| *existing != id);
        });
    }
}

fn emit_submission_transport_outcome(event: SubmissionTransportOutcomeEvent) {
    log::info!(
        "mobile_submission_transport host={} connection_instance_id={} local_submission_id={} outcome={:?}",
        event.local_host_id,
        event.connection_instance_id,
        event.local_submission_id.0,
        event.outcome,
    );
    let callbacks = TRANSPORT_OUTCOME_LISTENERS.with(|listeners| {
        listeners
            .borrow()
            .callbacks
            .iter()
            .map(|(_, callback)| callback.clone())
            .collect::<Vec<_>>()
    });
    for callback in callbacks {
        callback(event.clone());
    }
}

#[derive(Clone)]
struct StoredConnectionStatus {
    status: PairedHostConnectionStatus,
    connection_instance_id: Option<u64>,
}

struct ActiveConnection {
    tx: mpsc::Sender<ConnectionCommand>,
    control: watch::Sender<ConnectionControl>,
    actor_instance_id: u64,
    connection_instance_id: Option<u64>,
    audio_pending: Rc<Cell<u8>>,
}

struct AudioPermit(Rc<Cell<u8>>);
impl Drop for AudioPermit {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

enum ConnectionCommand {
    SendLine {
        line: String,
        connection_instance_id: u64,
        local_submission_id: LocalSubmissionId,
    },
    SendFrame {
        frame: protocol::ProtocolFrame,
        connection_instance_id: u64,
        local_submission_id: LocalSubmissionId,
        permit: Option<AudioPermit>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ConnectionControl {
    #[default]
    Running,
    Stop,
    Invalidate(ConnectionInvalidation),
}

#[derive(Default)]
struct ManagerInner {
    active: HashMap<LocalHostId, ActiveConnection>,
    statuses: HashMap<LocalHostId, StoredConnectionStatus>,
    next_connection_instance_id: u64,
    next_actor_instance_id: u64,
    next_local_submission_id: u64,
}

#[derive(Clone)]
pub struct ConnectionManager {
    inner: Rc<RefCell<ManagerInner>>,
}

thread_local! {
    static MANAGER: ConnectionManager = ConnectionManager {
        inner: Rc::new(RefCell::new(ManagerInner::default())),
    };
}

pub fn manager() -> ConnectionManager {
    MANAGER.with(Clone::clone)
}

impl ConnectionManager {
    pub(crate) fn reserve_recovered_submission_ids(&self, next: u64) {
        let mut inner = self.inner.borrow_mut();
        inner.next_local_submission_id = inner.next_local_submission_id.max(next);
    }
    pub(crate) fn reserve_unsent_submission_id(&self, minimum: u64) -> LocalSubmissionId {
        let mut inner = self.inner.borrow_mut();
        let id = inner.next_local_submission_id.max(minimum);
        inner.next_local_submission_id = id + 1;
        LocalSubmissionId(id)
    }

    pub async fn connect(&self, local_host_id: LocalHostId) -> Result<(), String> {
        if self.inner.borrow().active.contains_key(&local_host_id) {
            return Ok(());
        }
        self.spawn_connection(local_host_id).await
    }

    pub async fn reconnect(&self, local_host_id: LocalHostId) -> Result<(), String> {
        if self.inner.borrow().active.contains_key(&local_host_id) {
            self.disconnect(local_host_id.clone())?;
        }
        log::info!("mobile_connection_control host={local_host_id} control=Reconnect");
        self.connect(local_host_id).await
    }

    pub fn disconnect_others(&self, selected: &LocalHostId) -> Result<(), String> {
        let active = self
            .inner
            .borrow()
            .active
            .keys()
            .filter(|host| *host != selected)
            .cloned()
            .collect::<Vec<_>>();
        for host in active {
            self.disconnect(host)?;
        }
        Ok(())
    }

    pub fn disconnect(&self, local_host_id: LocalHostId) -> Result<(), String> {
        let active = self
            .inner
            .borrow_mut()
            .active
            .remove(&local_host_id)
            .ok_or_else(|| format!("paired host {local_host_id} has no active connection"))?;
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Disconnected {
                reason: "disconnect requested".to_owned(),
            },
            None,
        );
        active.control.send_replace(ConnectionControl::Stop);
        log::info!("mobile_connection_control host={local_host_id} control=Stop signalled=true");
        Ok(())
    }

    pub fn invalidate(
        &self,
        local_host_id: &LocalHostId,
        reason: ConnectionInvalidation,
    ) -> Result<(), InvalidationRejected> {
        #[cfg(target_arch = "wasm32")]
        let interrupt_connect = matches!(&reason, ConnectionInvalidation::ForegroundResume { .. });
        #[cfg(not(target_arch = "wasm32"))]
        let interrupt_connect = false;
        let control = self
            .inner
            .borrow()
            .active
            .get(local_host_id)
            .filter(|active| active.connection_instance_id.is_some() || interrupt_connect)
            .map(|active| active.control.clone())
            .ok_or(InvalidationRejected::NotConnected)?;
        if control.is_closed() {
            return Err(InvalidationRejected::ConnectionClosed);
        }
        log::error!(
            "mobile_connection_control host={local_host_id} control=Invalidate reason={reason}"
        );
        control.send_replace(ConnectionControl::Invalidate(reason));
        Ok(())
    }

    pub async fn send_line(
        &self,
        local_host_id: LocalHostId,
        line: String,
        custody: Option<crate::recovery::InputCustody>,
    ) -> Result<Accepted, SendRejected> {
        #[cfg(all(test, target_arch = "wasm32"))]
        if let Some(action) = test_send_action(&line) {
            return match action {
                TestSendAction::Immediate(result) => result,
                TestSendAction::Deferred(response) => {
                    response.await.map_err(|_| SendRejected::ConnectionClosed)?
                }
            };
        }

        let (tx, connection_instance_id, local_submission_id) = {
            let mut inner = self.inner.borrow_mut();
            let Some(active) = inner.active.get(&local_host_id) else {
                log::warn!(
                    "mobile_send_rejected host={local_host_id} reason={:?} queue_depth=0",
                    SendRejected::NotConnected
                );
                return Err(SendRejected::NotConnected);
            };
            let Some(connection_instance_id) = active.connection_instance_id else {
                log::warn!(
                    "mobile_send_rejected host={local_host_id} reason={:?} queue_depth=0",
                    SendRejected::NotConnected
                );
                return Err(SendRejected::NotConnected);
            };
            let tx = active.tx.clone();
            let local_submission_id = LocalSubmissionId(inner.next_local_submission_id);
            inner.next_local_submission_id = inner.next_local_submission_id.wrapping_add(1);
            (tx, connection_instance_id, local_submission_id)
        };
        let accepted = Accepted {
            connection_instance_id,
            local_submission_id,
        };
        crate::recovery::prepare_transport(&local_host_id, &line, accepted, custody).await?;
        let still_current = self
            .inner
            .borrow()
            .active
            .get(&local_host_id)
            .is_some_and(|active| active.connection_instance_id == Some(connection_instance_id));
        if !still_current {
            crate::recovery::reject_prepared(accepted).await;
            return Err(SendRejected::ConnectionClosed);
        }
        match tx.try_send(ConnectionCommand::SendLine {
            line,
            connection_instance_id,
            local_submission_id,
        }) {
            Ok(()) => {
                let queue_depth = CONNECTION_CHANNEL_CAPACITY.saturating_sub(tx.capacity());
                log::info!(
                    "mobile_send_admission host={local_host_id} result=Accepted outcome={:?} connection_instance_id={connection_instance_id} local_submission_id={} queue_depth={queue_depth}",
                    SubmissionTransportOutcome::QueuedLocally,
                    local_submission_id.0,
                );
                emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
                    local_host_id,
                    connection_instance_id,
                    local_submission_id,
                    outcome: SubmissionTransportOutcome::QueuedLocally,
                });
                Ok(Accepted {
                    connection_instance_id,
                    local_submission_id,
                })
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                crate::recovery::reject_prepared(accepted).await;
                log::warn!(
                    "mobile_send_rejected host={local_host_id} reason={:?} queue_depth={CONNECTION_CHANNEL_CAPACITY}",
                    SendRejected::QueueFull
                );
                Err(SendRejected::QueueFull)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                crate::recovery::reject_prepared(accepted).await;
                log::warn!(
                    "mobile_send_rejected host={local_host_id} reason={:?} queue_depth=0",
                    SendRejected::ConnectionClosed
                );
                Err(SendRejected::ConnectionClosed)
            }
        }
    }

    pub async fn send_frame(
        &self,
        local_host_id: LocalHostId,
        frame: protocol::ProtocolFrame,
    ) -> Result<(), SendRejected> {
        let (tx, connection_instance_id, local_submission_id, permit) = {
            let mut inner = self.inner.borrow_mut();
            let active = inner
                .active
                .get(&local_host_id)
                .ok_or(SendRejected::NotConnected)?;
            let id = active
                .connection_instance_id
                .ok_or(SendRejected::NotConnected)?;
            let permit = if frame.binary.is_empty() {
                None
            } else {
                if active.audio_pending.get() >= 8 {
                    return Err(SendRejected::QueueFull);
                }
                active.audio_pending.set(active.audio_pending.get() + 1);
                Some(AudioPermit(active.audio_pending.clone()))
            };
            let tx = active.tx.clone();
            let submission = LocalSubmissionId(inner.next_local_submission_id);
            inner.next_local_submission_id = inner.next_local_submission_id.wrapping_add(1);
            (tx, id, submission, permit)
        };
        tx.try_send(ConnectionCommand::SendFrame {
            frame,
            connection_instance_id,
            local_submission_id,
            permit,
        })
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => SendRejected::QueueFull,
            mpsc::error::TrySendError::Closed(_) => SendRejected::ConnectionClosed,
        })
    }

    pub fn connection_statuses(&self) -> Vec<PairedHostConnectionStatusEvent> {
        self.inner
            .borrow()
            .statuses
            .iter()
            .map(|(local_host_id, stored)| PairedHostConnectionStatusEvent {
                local_host_id: local_host_id.clone(),
                status: stored.status.clone(),
                connection_instance_id: stored.connection_instance_id,
            })
            .collect()
    }

    /// Re-emits the current connection statuses. The browser has no detached
    /// frontend to reconcile, so (unlike Tauri) this never restarts connections.
    pub fn frontend_attached(&self) {
        let statuses = self.connection_statuses();
        for event in statuses {
            events::emit_connection_status(event);
        }
    }

    async fn spawn_connection(&self, local_host_id: LocalHostId) -> Result<(), String> {
        let host_store = IndexedDbHostStore;
        let record = match host_store.get(&local_host_id).await {
            Ok(Some(record)) => record,
            Ok(None) => return Err(self.startup_failed(
                local_host_id,
                MobileAccessErrorCode::UnknownDevice,
                "This saved host is unavailable. Pair it again from the host's Settings → Mobile."
                    .into(),
            )),
            Err(message) => {
                return Err(self.startup_failed(
                    local_host_id,
                    MobileAccessErrorCode::StoreLoadFailed,
                    message,
                ));
            }
        };
        let psk = match record.psk_keychain_key_id.as_ref() {
            Some(key_id) => match IndexedDbPskStore.load(key_id).await {
                Ok(psk) => Some(psk),
                Err(error) => {
                    return Err(self.startup_failed(
                        local_host_id,
                        error.code(),
                        error.to_string(),
                    ));
                }
            },
            None => None,
        };

        let actor_instance_id = {
            let mut inner = self.inner.borrow_mut();
            let id = inner.next_actor_instance_id;
            inner.next_actor_instance_id = inner.next_actor_instance_id.wrapping_add(1);
            id
        };
        let (tx, rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
        let (control, control_rx) = watch::channel(ConnectionControl::Running);
        self.inner.borrow_mut().active.insert(
            local_host_id.clone(),
            ActiveConnection {
                tx,
                control: control.clone(),
                actor_instance_id,
                connection_instance_id: None,
                audio_pending: Rc::new(Cell::new(0)),
            },
        );
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );

        let manager = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            run_connection_actor(
                manager.clone(),
                record,
                psk,
                actor_instance_id,
                rx,
                control,
                control_rx,
            )
            .await;
            manager.actor_ended(local_host_id, actor_instance_id);
        });
        Ok(())
    }

    fn startup_failed(
        &self,
        local_host_id: LocalHostId,
        code: MobileAccessErrorCode,
        message: String,
    ) -> String {
        self.set_status_and_emit(
            local_host_id,
            PairedHostConnectionStatus::Failed {
                code,
                message: message.clone(),
            },
            None,
        );
        message
    }

    fn allocate_connection_instance_id(&self) -> u64 {
        let mut inner = self.inner.borrow_mut();
        let id = inner.next_connection_instance_id;
        inner.next_connection_instance_id = inner.next_connection_instance_id.wrapping_add(1);
        id
    }

    fn is_current_actor(&self, local_host_id: &LocalHostId, actor_instance_id: u64) -> bool {
        self.inner
            .borrow()
            .active
            .get(local_host_id)
            .is_some_and(|active| active.actor_instance_id == actor_instance_id)
    }

    fn clear_connection_instance_id(&self, local_host_id: &LocalHostId, actor_instance_id: u64) {
        if let Some(active) = self.inner.borrow_mut().active.get_mut(local_host_id)
            && active.actor_instance_id == actor_instance_id
        {
            active.connection_instance_id = None;
        }
    }

    fn actor_ended(&self, local_host_id: LocalHostId, actor_instance_id: u64) {
        let should_mark = {
            let mut inner = self.inner.borrow_mut();
            if inner
                .active
                .get(&local_host_id)
                .is_some_and(|active| active.actor_instance_id == actor_instance_id)
            {
                let mark = inner.statuses.get(&local_host_id).is_none_or(|stored| {
                    matches!(
                        stored.status,
                        PairedHostConnectionStatus::Connecting
                            | PairedHostConnectionStatus::Connected
                    )
                });
                inner.active.remove(&local_host_id);
                mark
            } else {
                false
            }
        };
        if should_mark {
            self.set_status_and_emit(
                local_host_id,
                PairedHostConnectionStatus::Disconnected {
                    reason: "connection actor ended".to_owned(),
                },
                None,
            );
        }
    }

    fn set_status_and_emit(
        &self,
        local_host_id: LocalHostId,
        status: PairedHostConnectionStatus,
        connection_instance_id: Option<u64>,
    ) {
        self.inner.borrow_mut().statuses.insert(
            local_host_id.clone(),
            StoredConnectionStatus {
                status: status.clone(),
                connection_instance_id,
            },
        );
        if matches!(
            status,
            PairedHostConnectionStatus::Disconnected { .. }
                | PairedHostConnectionStatus::Failed { .. }
        ) {
            events::emit_host_disconnected(HostDisconnectedEvent {
                host_id: local_host_id.0.clone(),
            });
        }
        events::emit_connection_status(PairedHostConnectionStatusEvent {
            local_host_id,
            status,
            connection_instance_id,
        });
    }

    fn emit_connecting(&self, local_host_id: &LocalHostId, actor_instance_id: u64) {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return;
        }
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );
    }

    /// Marks the connection live: allocates a connection-instance id, records it
    /// on the active entry, emits `Connected`, and persists `last_connected_at`.
    /// Returns the new connection-instance id, or `None` if this actor is stale.
    async fn on_connected(
        &self,
        local_host_id: &LocalHostId,
        actor_instance_id: u64,
    ) -> Option<u64> {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return None;
        }
        let connection_instance_id = self.allocate_connection_instance_id();
        if let Some(active) = self.inner.borrow_mut().active.get_mut(local_host_id) {
            active.connection_instance_id = Some(connection_instance_id);
        }
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Connected,
            Some(connection_instance_id),
        );
        if let Err(error) = IndexedDbHostStore
            .set_last_connected_at_ms(local_host_id, Some(now_ms()))
            .await
        {
            log::warn!("failed to persist last_connected_at_ms for {local_host_id}: {error}");
        } else {
            emit_paired_hosts_changed().await;
        }
        Some(connection_instance_id)
    }

    fn emit_host_line(
        &self,
        local_host_id: &LocalHostId,
        actor_instance_id: u64,
        connection_instance_id: u64,
        line: String,
    ) {
        let current = self
            .inner
            .borrow()
            .active
            .get(local_host_id)
            .is_some_and(|active| {
                active.actor_instance_id == actor_instance_id
                    && active.connection_instance_id == Some(connection_instance_id)
            });
        if !current {
            return;
        }
        events::emit_host_line(HostLineEvent {
            host_id: local_host_id.0.clone(),
            line,
            connection_instance_id: Some(connection_instance_id),
            delivery_id: None,
        });
    }

    fn emit_host_error(
        &self,
        local_host_id: &LocalHostId,
        actor_instance_id: u64,
        message: String,
    ) {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return;
        }
        events::emit_host_error(HostErrorEvent {
            host_id: local_host_id.0.clone(),
            message,
        });
    }

    fn emit_disconnected(
        &self,
        local_host_id: &LocalHostId,
        actor_instance_id: u64,
        reason: String,
    ) {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return;
        }
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Disconnected { reason },
            None,
        );
    }

    fn emit_final_failure(
        &self,
        local_host_id: &LocalHostId,
        actor_instance_id: u64,
        error: &ConnectErr,
    ) {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return;
        }
        let message = error.to_string();
        self.emit_host_error(local_host_id, actor_instance_id, message.clone());
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Failed {
                code: error.error_code(),
                message,
            },
            None,
        );
    }

    fn emit_retrying(&self, local_host_id: &LocalHostId, actor_instance_id: u64, message: String) {
        if !self.is_current_actor(local_host_id, actor_instance_id) {
            return;
        }
        self.set_status_and_emit(
            local_host_id.clone(),
            PairedHostConnectionStatus::Retrying { message },
            None,
        );
    }
}

// ── Connection actor ──────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum ConnectionStage {
    Credentials,
    Direct,
    Rtc(rtc_transport::ConnectStage),
}

impl ConnectionStage {
    fn timeout_message(self) -> &'static str {
        match self {
            Self::Credentials => {
                "The mobile service did not finish issuing connection credentials. Check your network."
            }
            Self::Direct => {
                "The host did not open its authenticated connection. Check that Tyde is running."
            }
            Self::Rtc(stage) => stage.timeout_message(),
        }
    }
}

enum ConnectErr {
    Rtc(rtc_transport::Error),
    Io(std::io::Error),
    /// The host answered the handshake with a typed rejection.
    Rejected(String),
    Timeout(ConnectionStage),
    WriterDeadline {
        local_submission_id: LocalSubmissionId,
    },
    Invalidated(ConnectionInvalidation),
    NeedsRepair(String),
    /// The managed pairing could not obtain relay credentials from `tycode.dev`
    /// (session expired, service unavailable, pairing revoked, …).
    ManagedCredentials(ManagedCredentialError),
}

impl std::fmt::Display for ConnectErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rtc(error) => write!(f, "{error}"),
            Self::Io(error) if io_error_is_retryable(error) => {
                write!(f, "The connection to the host could not be completed.")
            }
            Self::Io(error) => write!(f, "I/O error on Tyde byte stream: {error}"),
            Self::Rejected(message) => write!(f, "{message}"),
            Self::Timeout(stage) => write!(f, "{}", stage.timeout_message()),
            Self::WriterDeadline {
                local_submission_id,
            } => write!(
                f,
                "Transport writer work for local submission {} exceeded the session liveness deadline \
                 of {WRITER_LIVENESS_DEADLINE:?}",
                local_submission_id.0
            ),
            Self::Invalidated(reason) => write!(f, "connected session invalidated: {reason}"),
            Self::NeedsRepair(message) => write!(f, "{message}"),
            Self::ManagedCredentials(error) => write!(f, "{}", error.message),
        }
    }
}

impl ConnectErr {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Rtc(error) => matches!(
                error,
                rtc_transport::Error::Connection { .. }
                    | rtc_transport::Error::NegotiationTimeout { .. }
            ),
            Self::Io(error) => io_error_is_retryable(error),
            Self::Rejected(_)
            | Self::Timeout(_)
            | Self::WriterDeadline { .. }
            | Self::Invalidated(_) => true,
            Self::NeedsRepair(_) => false,
            Self::ManagedCredentials(error) => error.retryable,
        }
    }

    /// Whether this only ended a transport, as opposed to showing that the
    /// host or service could not be used.
    fn is_interruption(&self, phase: FailedPhase) -> bool {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Invalidated(ConnectionInvalidation::ForegroundResume { .. }) => true,
            Self::Invalidated(
                ConnectionInvalidation::SequenceViolation { .. }
                | ConnectionInvalidation::ProtocolViolation { .. },
            ) => false,
            _ => phase == FailedPhase::Established,
        }
    }

    fn error_code(&self) -> MobileAccessErrorCode {
        match self {
            Self::Rtc(_) => MobileAccessErrorCode::TransportFailed,
            Self::Io(_) | Self::Rejected(_) => MobileAccessErrorCode::TransportFailed,
            Self::Timeout(_) => MobileAccessErrorCode::TransportFailed,
            Self::WriterDeadline { .. } => MobileAccessErrorCode::TransportFailed,
            Self::Invalidated(ConnectionInvalidation::HeartbeatTimeout { .. }) => {
                MobileAccessErrorCode::TransportFailed
            }
            #[cfg(target_arch = "wasm32")]
            Self::Invalidated(ConnectionInvalidation::ForegroundResume { .. }) => {
                MobileAccessErrorCode::TransportFailed
            }
            Self::Invalidated(_) => MobileAccessErrorCode::TransportFailed,
            Self::NeedsRepair(_) => MobileAccessErrorCode::RepairRequired,
            Self::ManagedCredentials(error) => error.code,
        }
    }
}

enum ConnectedOutcome {
    StopRequested,
    Disconnected(ConnectErr),
}

enum ConnectWaitOutcome {
    Connected(Result<BoxedTransport, ConnectErr>),
    Control(ConnectionControl),
}

async fn run_connection_actor(
    manager: ConnectionManager,
    record: WebPairedHostRecord,
    psk: Option<PreSharedKey>,
    actor_instance_id: u64,
    mut rx: mpsc::Receiver<ConnectionCommand>,
    control_tx: watch::Sender<ConnectionControl>,
    mut control_rx: watch::Receiver<ConnectionControl>,
) {
    let local_host_id = record.local_host_id.clone();
    let mut backoff = ReconnectBackoff::default();
    let mut last_failure: Option<String> = None;
    loop {
        if last_failure.is_none() {
            manager.emit_connecting(&local_host_id, actor_instance_id);
        }

        let connect_outcome = tokio::select! {
            biased;
            control = next_control(&mut control_rx) => ConnectWaitOutcome::Control(control),
            result = connect_once(&record, psk.as_ref()) => ConnectWaitOutcome::Connected(result),
        };

        let stream = match connect_outcome {
            ConnectWaitOutcome::Connected(Ok(stream)) => stream,
            ConnectWaitOutcome::Connected(Err(error)) => {
                if !handle_connection_failure(
                    &manager,
                    &local_host_id,
                    actor_instance_id,
                    &mut last_failure,
                    FailedPhase::Connecting,
                    &error,
                ) {
                    return;
                }
                match wait_backoff_or_control(&mut control_rx, &mut backoff).await {
                    ConnectionControl::Running => {}
                    ConnectionControl::Stop => {
                        manager.emit_disconnected(
                            &local_host_id,
                            actor_instance_id,
                            "disconnected by user".to_owned(),
                        );
                        return;
                    }
                    ConnectionControl::Invalidate(reason) => {
                        log::error!(
                            "mobile_connection_control host={local_host_id} control=Invalidate reason={reason} while=reconnect_backoff"
                        );
                        backoff.reset();
                        control_tx.send_replace(ConnectionControl::Running);
                    }
                }
                continue;
            }
            ConnectWaitOutcome::Control(ConnectionControl::Stop) => {
                manager.emit_disconnected(
                    &local_host_id,
                    actor_instance_id,
                    "disconnected by user".to_owned(),
                );
                return;
            }
            ConnectWaitOutcome::Control(ConnectionControl::Invalidate(reason)) => {
                control_tx.send_replace(ConnectionControl::Running);
                backoff.reset();
                let error = ConnectErr::Invalidated(reason);
                if !handle_connection_failure(
                    &manager,
                    &local_host_id,
                    actor_instance_id,
                    &mut last_failure,
                    FailedPhase::Connecting,
                    &error,
                ) {
                    return;
                }
                match wait_backoff_or_control(&mut control_rx, &mut backoff).await {
                    ConnectionControl::Running => {}
                    ConnectionControl::Stop => {
                        manager.emit_disconnected(
                            &local_host_id,
                            actor_instance_id,
                            "disconnected by user".to_owned(),
                        );
                        return;
                    }
                    ConnectionControl::Invalidate(next_reason) => {
                        log::error!(
                            "mobile_connection_control host={local_host_id} control=Invalidate reason={next_reason} while=reconnect_backoff"
                        );
                        backoff.reset();
                        control_tx.send_replace(ConnectionControl::Running);
                    }
                }
                continue;
            }
            ConnectWaitOutcome::Control(ConnectionControl::Running) => continue,
        };

        let Some(connection_instance_id) = manager
            .on_connected(&local_host_id, actor_instance_id)
            .await
        else {
            return;
        };

        let handshake = RefCell::new(Handshake::Pending);
        let outcome = run_connected_loop(
            ConnectedSessionContext {
                handshake: &handshake,
                manager: &manager,
                local_host_id: &local_host_id,
                actor_instance_id,
                connection_instance_id,
                writer_deadline: WRITER_LIVENESS_DEADLINE,
            },
            stream,
            &mut rx,
            &mut control_rx,
        )
        .await;
        manager.clear_connection_instance_id(&local_host_id, actor_instance_id);

        // Only a bootstrapped session proves the host usable; an opened
        // transport that ends sooner is another failed attempt.
        let (phase, rejection) = match handshake.into_inner() {
            Handshake::Bootstrapped => {
                backoff.reset();
                last_failure = None;
                (FailedPhase::Established, None)
            }
            Handshake::Rejected(message) => (FailedPhase::Connecting, Some(message)),
            Handshake::Pending => (FailedPhase::Connecting, None),
        };

        match outcome {
            ConnectedOutcome::StopRequested => {
                manager.emit_disconnected(
                    &local_host_id,
                    actor_instance_id,
                    "disconnected by user".to_owned(),
                );
                return;
            }
            ConnectedOutcome::Disconnected(error) => {
                if matches!(&error, ConnectErr::Invalidated(_)) {
                    control_tx.send_replace(ConnectionControl::Running);
                }
                let error = match rejection {
                    Some(message) => {
                        log::warn!("mobile_handshake_rejected host={local_host_id} ended={error}");
                        ConnectErr::Rejected(message)
                    }
                    None => error,
                };
                if !handle_connection_failure(
                    &manager,
                    &local_host_id,
                    actor_instance_id,
                    &mut last_failure,
                    phase,
                    &error,
                ) {
                    return;
                }
                match wait_backoff_or_control(&mut control_rx, &mut backoff).await {
                    ConnectionControl::Running => {}
                    ConnectionControl::Stop => {
                        manager.emit_disconnected(
                            &local_host_id,
                            actor_instance_id,
                            "disconnected by user".to_owned(),
                        );
                        return;
                    }
                    ConnectionControl::Invalidate(reason) => {
                        log::error!(
                            "mobile_connection_control host={local_host_id} control=Invalidate reason={reason} while=reconnect_backoff"
                        );
                        backoff.reset();
                        control_tx.send_replace(ConnectionControl::Running);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailedPhase {
    Connecting,
    Established,
}

/// Publishes a failure and returns whether the actor keeps retrying.
fn handle_connection_failure(
    manager: &ConnectionManager,
    local_host_id: &LocalHostId,
    actor_instance_id: u64,
    last_failure: &mut Option<String>,
    phase: FailedPhase,
    error: &ConnectErr,
) -> bool {
    if !error.is_retryable() {
        manager.emit_final_failure(local_host_id, actor_instance_id, error);
        return false;
    }
    if let ConnectErr::Io(cause) = error {
        log::warn!("mobile_connection_retry host={local_host_id} io_error={cause}");
    } else {
        log::warn!("mobile_connection_retry host={local_host_id} error={error}");
    }
    if error.is_interruption(phase) {
        // Losing a working transport requests a fresh one; it is not a verdict
        // on the host. An already observed failure remains authoritative, and
        // is published again in case this transport had been reported live.
        match last_failure {
            Some(message) => {
                manager.emit_retrying(local_host_id, actor_instance_id, message.clone())
            }
            None => manager.emit_connecting(local_host_id, actor_instance_id),
        }
        return true;
    }
    let message = error.to_string();
    *last_failure = Some(message.clone());
    manager.emit_retrying(local_host_id, actor_instance_id, message);
    true
}

async fn connect_once(
    record: &WebPairedHostRecord,
    psk: Option<&PreSharedKey>,
) -> Result<BoxedTransport, ConnectErr> {
    if crate::native::is_native() {
        match crate::bridge::loader::native_admission("nativeAdmitHost", &record.local_host_id.0)
            .await
        {
            crate::bridge::loader::BrowserOutcome::Matching => {}
            crate::bridge::loader::BrowserOutcome::Unavailable { reason } => {
                return Err(ConnectErr::ManagedCredentials(ManagedCredentialError {
                    code: match reason {
                        crate::bridge::loader::UnavailableReason::BootstrapTransport
                        | crate::bridge::loader::UnavailableReason::HostUnavailable => {
                            MobileAccessErrorCode::ServiceUnavailable
                        }
                        crate::bridge::loader::UnavailableReason::AuthenticationRequired => {
                            MobileAccessErrorCode::ServiceAuthRequired
                        }
                        crate::bridge::loader::UnavailableReason::PassRequired => {
                            MobileAccessErrorCode::PassRequired
                        }
                        crate::bridge::loader::UnavailableReason::PairingRevoked
                        | crate::bridge::loader::UnavailableReason::PairingSecretMissing => {
                            MobileAccessErrorCode::RepairRequired
                        }
                        crate::bridge::loader::UnavailableReason::CredentialStorageUnavailable => {
                            MobileAccessErrorCode::KeystoreFailed
                        }
                        _ => MobileAccessErrorCode::VersionMismatch,
                    },
                    message: reason.message().into(),
                    retryable: matches!(
                        reason,
                        crate::bridge::loader::UnavailableReason::BootstrapTransport
                            | crate::bridge::loader::UnavailableReason::HostUnavailable
                    ),
                }));
            }
            _ => {
                return Err(ConnectErr::ManagedCredentials(ManagedCredentialError {
                    code: MobileAccessErrorCode::VersionMismatch,
                    message: "The exact host client is loading".into(),
                    retryable: false,
                }));
            }
        }
    }
    // Direct first: a host that serves this bundle itself is reached over the
    // origin the bundle came from, with no broker and no credentials to mint.
    if let Some(direct) = record.direct.as_ref() {
        return connect_direct_once(record, direct).await;
    }
    match (&record.managed, psk) {
        (Some(_), Some(psk)) => connect_managed_once(record, psk)
            .await
            .map(|stream| Box::new(stream) as BoxedTransport),
        (Some(_), None) => Err(ConnectErr::NeedsRepair(
            "The pairing key is missing on this device. Re-pair from the host's Settings → Mobile."
                .into(),
        )),
        (None, _) => Err(ConnectErr::NeedsRepair(format!(
            "\"{}\" was paired before managed mobile access and can't connect anymore. Re-pair from the host's current QR code in the Mobile tab under Settings (Settings → Mobile) to move it to managed access, or forget it.",
            record.host_label
        ))),
    }
}

/// Any byte stream the connection loop can run the protocol over.
pub(crate) trait ClientTransport: tokio::io::AsyncRead + tokio::io::AsyncWrite {}

impl<T> ClientTransport for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite {}

pub(crate) type BoxedTransport = Box<dyn ClientTransport + Unpin>;

async fn connect_direct_once(
    record: &WebPairedHostRecord,
    direct: &super::store::DirectPairingRecord,
) -> Result<BoxedTransport, ConnectErr> {
    let origin = if crate::native::is_native() {
        direct.native_origin.clone().ok_or_else(|| {
            ConnectErr::NeedsRepair(
                "This native pairing has no approved host origin; pair this host again".into(),
            )
        })?
    } else {
        super::direct::document_origin().map_err(ConnectErr::NeedsRepair)?
    };
    let token = super::store::load_device_token(&direct.device_token_key_id)
        .await
        .map_err(|cause| {
            ConnectErr::ManagedCredentials(ManagedCredentialError {
                code: cause.code(),
                message: cause.to_string(),
                retryable: false,
            })
        })?;
    match timeout(
        CONNECT_ATTEMPT_TIMEOUT,
        super::direct::DirectWebSocketStream::connect(&origin, &token),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(Box::new(stream) as BoxedTransport),
        Ok(Err(message)) => {
            if crate::native::is_native() {
                // Each native retry revalidates bootstrap authority; a socket
                // loss itself cannot establish that the pairing was revoked.
                Err(ConnectErr::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "Authenticated direct transport could not open",
                )))
            } else {
                Err(ConnectErr::NeedsRepair(format!(
                    "\"{}\": {message}",
                    record.host_label
                )))
            }
        }
        Err(_) => Err(ConnectErr::Timeout(ConnectionStage::Direct)),
    }
}

async fn connect_managed_once(
    record: &WebPairedHostRecord,
    psk: &PreSharedKey,
) -> Result<rtc_transport::RtcStream, ConnectErr> {
    let stage = Cell::new(ConnectionStage::Credentials);
    let attempt = async {
        log::info!(
            "mobile_connect_attempt host={} stage=credentials",
            record.local_host_id
        );
        let credentials = super::service::obtain_rtc_credentials(record).await?;
        log::info!(
            "mobile_connect_attempt host={} stage=signaling",
            record.local_host_id
        );
        rtc_transport::connect(credentials, psk.as_bytes(), |progress| {
            stage.set(ConnectionStage::Rtc(progress))
        })
        .await
        .map_err(ConnectErr::Rtc)
    };
    match timeout(CONNECT_ATTEMPT_TIMEOUT, attempt).await {
        Ok(result) => result,
        Err(_) => Err(ConnectErr::Timeout(stage.get())),
    }
}

impl From<ManagedCredentialError> for ConnectErr {
    fn from(error: ManagedCredentialError) -> Self {
        ConnectErr::ManagedCredentials(error)
    }
}

enum WriteAttemptFailure {
    Io(std::io::Error),
    Deadline,
}

/// How far the host took the Tyde handshake on one transport.
enum Handshake {
    Pending,
    Rejected(String),
    Bootstrapped,
}

struct ConnectedSessionContext<'a> {
    handshake: &'a RefCell<Handshake>,
    manager: &'a ConnectionManager,
    local_host_id: &'a LocalHostId,
    actor_instance_id: u64,
    connection_instance_id: u64,
    writer_deadline: Duration,
}

struct CompletedWrite<S> {
    writer: tokio::io::WriteHalf<S>,
    result: Result<(), WriteAttemptFailure>,
}

type PendingWrite<S> = Pin<Box<dyn Future<Output = CompletedWrite<S>>>>;

struct PreparedCommand {
    connection_instance_id: u64,
    local_submission_id: LocalSubmissionId,
    stream: protocol::StreamPath,
    kind: protocol::FrameKind,
    records: VecDeque<protocol::EncodedRecord>,
    permit: Option<AudioPermit>,
}

struct ActiveFragmented {
    connection_instance_id: u64,
    local_submission_id: LocalSubmissionId,
    stream: protocol::StreamPath,
    remaining: VecDeque<protocol::EncodedRecord>,
    permit: Option<AudioPermit>,
}

struct InFlightWrite {
    connection_instance_id: u64,
    local_submission_id: LocalSubmissionId,
    completes_submission: bool,
    permit: Option<AudioPermit>,
}

fn is_urgent_frame_kind(kind: protocol::FrameKind) -> bool {
    matches!(
        kind,
        protocol::FrameKind::Heartbeat
            | protocol::FrameKind::VoiceAudio
            | protocol::FrameKind::Interrupt
    )
}

fn command_submission_ids(command: &ConnectionCommand) -> (u64, LocalSubmissionId) {
    match command {
        ConnectionCommand::SendLine {
            connection_instance_id,
            local_submission_id,
            ..
        }
        | ConnectionCommand::SendFrame {
            connection_instance_id,
            local_submission_id,
            ..
        } => (*connection_instance_id, *local_submission_id),
    }
}

fn prepare_command(
    command: ConnectionCommand,
    message_id: &mut u64,
) -> Result<PreparedCommand, (u64, LocalSubmissionId, std::io::Error)> {
    let (connection_instance_id, local_submission_id) = command_submission_ids(&command);
    let (frame, permit) = match command {
        ConnectionCommand::SendLine { line, .. } => {
            let envelope: protocol::Envelope = serde_json::from_str(&line).map_err(|error| {
                (
                    connection_instance_id,
                    local_submission_id,
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error),
                )
            })?;
            (protocol::ProtocolFrame::json(envelope), None)
        }
        ConnectionCommand::SendFrame { frame, permit, .. } => (frame, permit),
    };
    let stream = frame.envelope.stream.clone();
    let kind = frame.envelope.kind;
    let records = protocol::encode_frame(&frame, *message_id).map_err(|error| {
        (
            connection_instance_id,
            local_submission_id,
            std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        )
    })?;
    *message_id = message_id.wrapping_add(1).max(1);
    Ok(PreparedCommand {
        connection_instance_id,
        local_submission_id,
        stream,
        kind,
        records: records.into(),
        permit,
    })
}

fn dequeue_interleaved_command(
    pending: &mut VecDeque<PreparedCommand>,
    active_stream: &protocol::StreamPath,
) -> Option<PreparedCommand> {
    let urgent_stream = pending
        .iter()
        .find(|cmd| is_urgent_frame_kind(cmd.kind) && &cmd.stream != active_stream)
        .map(|cmd| cmd.stream.clone())?;
    // Preserve strict per-stream sequence ordering: always take the earliest
    // queued frame on the target stream, and only interleave single-record frames.
    let earliest_idx = pending.iter().position(|cmd| cmd.stream == urgent_stream)?;
    if pending[earliest_idx].records.len() == 1 {
        pending.remove(earliest_idx)
    } else {
        None
    }
}

fn spawn_record_write<S>(
    mut writer: tokio::io::WriteHalf<S>,
    bytes: Vec<u8>,
    flush: bool,
    writer_deadline: Duration,
) -> PendingWrite<S>
where
    S: AsyncWrite + Unpin + 'static,
{
    Box::pin(async move {
        let write = async {
            writer.write_all(&bytes).await?;
            if flush {
                writer.flush().await?;
            }
            Ok::<(), std::io::Error>(())
        };
        let result = match timeout(writer_deadline, write).await {
            Ok(result) => result.map_err(WriteAttemptFailure::Io),
            Err(_) => Err(WriteAttemptFailure::Deadline),
        };
        CompletedWrite { writer, result }
    })
}

/// A frame read owns the reader for its whole duration and hands it back on
/// completion, exactly like [`CompletedWrite`] does for the writer. A TYD2
/// record read is a multi-step `read_exact` sequence; if its future were
/// recreated per `select!` iteration, any other branch completing mid-record
/// (a finished write, a control change) would drop it after it had already
/// consumed part of the record, desyncing the byte stream and failing the
/// next read with "invalid TYD2 record magic".
struct CompletedRead<R> {
    frames: protocol::FrameReader<R>,
    result: Result<Option<protocol::ProtocolFrame>, protocol::FrameError>,
}

type PendingRead<S> =
    Pin<Box<dyn Future<Output = CompletedRead<BufReader<tokio::io::ReadHalf<S>>>>>>;

async fn run_connected_loop<S>(
    context: ConnectedSessionContext<'_>,
    stream: S,
    rx: &mut mpsc::Receiver<ConnectionCommand>,
    control_rx: &mut watch::Receiver<ConnectionControl>,
) -> ConnectedOutcome
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
{
    let ConnectedSessionContext {
        handshake,
        manager,
        local_host_id,
        actor_instance_id,
        connection_instance_id,
        writer_deadline,
    } = context;
    let (read_half, write_half) = tokio::io::split(stream);
    let mut frames_slot = Some(protocol::FrameReader::new(BufReader::new(read_half)));
    let mut read_future: Option<PendingRead<S>> = None;
    let mut write_half = Some(write_half);
    let mut in_flight: Option<InFlightWrite> = None;
    let mut active_fragmented: Option<ActiveFragmented> = None;
    let mut pending: VecDeque<PreparedCommand> = VecDeque::new();
    let mut interleaved_streak: u8 = 0;
    let mut message_id: u64 = 1;
    let mut write_future: Option<PendingWrite<S>> = None;

    loop {
        // The in-progress frame read is retained across select iterations (see
        // [`CompletedRead`]); it is only recreated after the previous read
        // completed and parked the reader back in `frames_slot`.
        if read_future.is_none() {
            let mut frames = frames_slot
                .take()
                .expect("frame reader is parked whenever no read is in flight");
            read_future = Some(Box::pin(async move {
                let result = frames.read_frame().await;
                CompletedRead { frames, result }
            }));
        }
        // A ready Stop/invalidation must win this poll even when inbound,
        // writer, and data work remain continuously ready.
        tokio::select! {
            biased;
            control = next_control(control_rx) => {
                match control {
                    ConnectionControl::Running => continue,
                    ConnectionControl::Stop => {
                        settle_connected_teardown(
                            local_host_id,
                            in_flight.take(),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        log::info!(
                            "mobile_connection_control host={local_host_id} control=Stop received=true"
                        );
                        return ConnectedOutcome::StopRequested;
                    }
                    ConnectionControl::Invalidate(reason) => {
                        settle_connected_teardown(
                            local_host_id,
                            in_flight.take(),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        return ConnectedOutcome::Disconnected(ConnectErr::Invalidated(reason));
                    }
                }
            }
            write_result = async {
                match write_future.as_mut() {
                    Some(future) => Some(future.await),
                    None => std::future::pending().await,
                }
            }, if write_future.is_some() => {
                let Some(CompletedWrite { writer, result }) = write_result else {
                    settle_connected_teardown(
                        local_host_id,
                        in_flight.take(),
                        active_fragmented.take(),
                        &mut pending,
                        rx,
                    );
                    return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::other(
                        "mobile writer readiness changed before completion",
                    )));
                };
                write_future = None;
                let Some(completed) = in_flight.take() else {
                    settle_connected_teardown(
                        local_host_id,
                        None,
                        active_fragmented.take(),
                        &mut pending,
                        rx,
                    );
                    return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::other(
                        "mobile writer completed without an in-flight submission",
                    )));
                };
                let submission_connection_id = completed.connection_instance_id;
                let local_submission_id = completed.local_submission_id;
                let completes_submission = completed.completes_submission;
                drop(completed.permit);
                match result {
                    Ok(()) => {
                        write_half = Some(writer);
                        if completes_submission {
                            emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
                                local_host_id: local_host_id.clone(),
                                connection_instance_id: submission_connection_id,
                                local_submission_id,
                                outcome: SubmissionTransportOutcome::TransportAcknowledged,
                            });
                        }
                    }
                    Err(WriteAttemptFailure::Io(error)) => {
                        settle_connected_teardown(
                            local_host_id,
                            Some(InFlightWrite {
                                connection_instance_id: submission_connection_id,
                                local_submission_id,
                                completes_submission,
                                permit: None,
                            }),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        return ConnectedOutcome::Disconnected(ConnectErr::Io(error));
                    }
                    Err(WriteAttemptFailure::Deadline) => {
                        settle_connected_teardown(
                            local_host_id,
                            Some(InFlightWrite {
                                connection_instance_id: submission_connection_id,
                                local_submission_id,
                                completes_submission,
                                permit: None,
                            }),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        log::error!(
                            "mobile_writer_deadline host={local_host_id} local_submission_id={} code={:?} session_cancelled=true",
                            local_submission_id.0,
                            MobileAccessErrorCode::TransportFailed,
                        );
                        return ConnectedOutcome::Disconnected(ConnectErr::WriterDeadline {
                            local_submission_id,
                        });
                    }
                }
            }
            read_completed = async {
                match read_future.as_mut() {
                    Some(future) => future.await,
                    None => std::future::pending().await,
                }
            } => {
                let CompletedRead { frames, result } = read_completed;
                read_future = None;
                frames_slot = Some(frames);
                match result {
                    Ok(None) => {
                        settle_connected_teardown(
                            local_host_id,
                            in_flight.take(),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "Tyde byte stream closed",
                        )));
                    }
                    Ok(Some(frame)) => {
                        match frame.envelope.kind {
                            protocol::FrameKind::HostBootstrap => {
                                handshake.replace(Handshake::Bootstrapped);
                            }
                            protocol::FrameKind::Reject => {
                                if let Ok(payload) =
                                    frame.envelope.parse_payload::<protocol::RejectPayload>()
                                {
                                    handshake.replace(Handshake::Rejected(payload.message));
                                }
                            }
                            _ => {}
                        }
                        if frame.binary.is_empty() {
                            let line = match serde_json::to_string(&frame.envelope) {
                                Ok(line) => line,
                                Err(error) => {
                                    settle_connected_teardown(
                                        local_host_id,
                                        in_flight.take(),
                                        active_fragmented.take(),
                                        &mut pending,
                                        rx,
                                    );
                                    return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error)));
                                }
                            };
                            manager.emit_host_line(
                                local_host_id,
                                actor_instance_id,
                                connection_instance_id,
                                line,
                            );
                        } else if let Err(error) = crate::voice::handle_binary_frame(frame) {
                            settle_connected_teardown(
                                local_host_id,
                                in_flight.take(),
                                active_fragmented.take(),
                                &mut pending,
                                rx,
                            );
                            return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error)));
                        }
                    }
                    Err(error) => {
                        settle_connected_teardown(
                            local_host_id,
                            in_flight.take(),
                            active_fragmented.take(),
                            &mut pending,
                            rx,
                        );
                        // A transport failure (e.g. the planned renewal-deadline
                        // teardown) reaches here as `FrameError::Io`; keep the
                        // original io error so retryability and credential
                        // classification can still see the typed error inside.
                        // Genuine framing corruption keeps `InvalidData`.
                        let io_error = match error {
                            protocol::FrameError::Io(io_error) => io_error,
                            other => std::io::Error::new(std::io::ErrorKind::InvalidData, other),
                        };
                        return ConnectedOutcome::Disconnected(ConnectErr::Io(io_error));
                    }
                }
            }
            () = std::future::ready(()), if write_future.is_none() && (active_fragmented.is_some() || !pending.is_empty()) => {
                // Drain any newly arrived commands so urgent frames (e.g. Heartbeat)
                // can interleave between 48 KiB fragments without head-of-line blocking.
                loop {
                    match rx.try_recv() {
                        Ok(command) => {
                            let (submission_connection_id, local_submission_id) =
                                command_submission_ids(&command);
                            if submission_connection_id != connection_instance_id {
                                emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
                                    local_host_id: local_host_id.clone(),
                                    connection_instance_id: submission_connection_id,
                                    local_submission_id,
                                    outcome: SubmissionTransportOutcome::DeliveryUnknown,
                                });
                                continue;
                            }
                            match prepare_command(command, &mut message_id) {
                                Ok(prepared) => pending.push_back(prepared),
                                Err((submission_connection_id, local_submission_id, error)) => {
                                    settle_connected_teardown(
                                        local_host_id,
                                        Some(InFlightWrite {
                                            connection_instance_id: submission_connection_id,
                                            local_submission_id,
                                            completes_submission: true,
                                            permit: None,
                                        }),
                                        active_fragmented.take(),
                                        &mut pending,
                                        rx,
                                    );
                                    return ConnectedOutcome::Disconnected(ConnectErr::Io(error));
                                }
                            }
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            settle_connected_teardown(
                                local_host_id,
                                None,
                                active_fragmented.take(),
                                &mut pending,
                                rx,
                            );
                            return ConnectedOutcome::StopRequested;
                        }
                    }
                }

                let Some(writer) = write_half.take() else {
                    settle_connected_teardown(
                        local_host_id,
                        None,
                        active_fragmented.take(),
                        &mut pending,
                        rx,
                    );
                    return ConnectedOutcome::Disconnected(ConnectErr::Io(std::io::Error::other(
                        "mobile writer was unavailable after dequeue",
                    )));
                };

                if active_fragmented.is_some() {
                    let interleaved = if interleaved_streak < MAX_INTERLEAVED_PER_FRAGMENT {
                        let active_stream = &active_fragmented.as_ref().unwrap().stream;
                        dequeue_interleaved_command(&mut pending, active_stream)
                    } else {
                        None
                    };
                    if let Some(mut urgent) = interleaved {
                        interleaved_streak = interleaved_streak.saturating_add(1);
                        let record = urgent
                            .records
                            .pop_front()
                            .expect("interleaved command has one encoded record");
                        in_flight = Some(InFlightWrite {
                            connection_instance_id: urgent.connection_instance_id,
                            local_submission_id: urgent.local_submission_id,
                            completes_submission: true,
                            permit: urgent.permit,
                        });
                        write_future = Some(spawn_record_write(
                            writer,
                            record.bytes,
                            true,
                            writer_deadline,
                        ));
                    } else {
                        interleaved_streak = 0;
                        let active = active_fragmented.as_mut().unwrap();
                        let record = active
                            .remaining
                            .pop_front()
                            .expect("active fragmented submission has remaining records");
                        let final_record = active.remaining.is_empty();
                        let (submission_connection_id, local_submission_id, permit) = if final_record
                        {
                            let finished = active_fragmented.take().unwrap();
                            (
                                finished.connection_instance_id,
                                finished.local_submission_id,
                                finished.permit,
                            )
                        } else {
                            (active.connection_instance_id, active.local_submission_id, None)
                        };
                        in_flight = Some(InFlightWrite {
                            connection_instance_id: submission_connection_id,
                            local_submission_id,
                            completes_submission: final_record,
                            permit,
                        });
                        write_future = Some(spawn_record_write(
                            writer,
                            record.bytes,
                            final_record,
                            writer_deadline,
                        ));
                    }
                } else if let Some(mut cmd) = pending.pop_front() {
                    let record = cmd
                        .records
                        .pop_front()
                        .expect("prepared command has at least one encoded record");
                    let final_record = cmd.records.is_empty();
                    let permit = if final_record {
                        cmd.permit
                    } else {
                        interleaved_streak = 0;
                        active_fragmented = Some(ActiveFragmented {
                            connection_instance_id: cmd.connection_instance_id,
                            local_submission_id: cmd.local_submission_id,
                            stream: cmd.stream,
                            remaining: cmd.records,
                            permit: cmd.permit,
                        });
                        None
                    };
                    in_flight = Some(InFlightWrite {
                        connection_instance_id: cmd.connection_instance_id,
                        local_submission_id: cmd.local_submission_id,
                        completes_submission: final_record,
                        permit,
                    });
                    write_future = Some(spawn_record_write(
                        writer,
                        record.bytes,
                        final_record,
                        writer_deadline,
                    ));
                } else {
                    write_half = Some(writer);
                }
            }
            command = rx.recv(), if write_future.is_none() && active_fragmented.is_none() && pending.is_empty() => {
                let Some(command) = command else {
                    settle_connected_teardown(local_host_id, None, None, &mut pending, rx);
                    return ConnectedOutcome::StopRequested;
                };
                let (submission_connection_id, local_submission_id) =
                    command_submission_ids(&command);
                if submission_connection_id != connection_instance_id {
                    emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
                        local_host_id: local_host_id.clone(),
                        connection_instance_id: submission_connection_id,
                        local_submission_id,
                        outcome: SubmissionTransportOutcome::DeliveryUnknown,
                    });
                    continue;
                }
                match prepare_command(command, &mut message_id) {
                    Ok(prepared) => pending.push_back(prepared),
                    Err((submission_connection_id, local_submission_id, error)) => {
                        settle_connected_teardown(
                            local_host_id,
                            Some(InFlightWrite {
                                connection_instance_id: submission_connection_id,
                                local_submission_id,
                                completes_submission: true,
                                permit: None,
                            }),
                            None,
                            &mut pending,
                            rx,
                        );
                        return ConnectedOutcome::Disconnected(ConnectErr::Io(error));
                    }
                }
            }
        }
    }
}

fn settle_connected_teardown(
    local_host_id: &LocalHostId,
    in_flight: Option<InFlightWrite>,
    active_fragmented: Option<ActiveFragmented>,
    pending: &mut VecDeque<PreparedCommand>,
    rx: &mut mpsc::Receiver<ConnectionCommand>,
) {
    let mut delivery_unknown_count = 0usize;
    let in_flight_ids = in_flight.map(|item| {
        drop(item.permit);
        (item.connection_instance_id, item.local_submission_id)
    });
    if let Some((connection_instance_id, local_submission_id)) = in_flight_ids {
        delivery_unknown_count += 1;
        emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
            local_host_id: local_host_id.clone(),
            connection_instance_id,
            local_submission_id,
            outcome: SubmissionTransportOutcome::DeliveryUnknown,
        });
    }
    if let Some(active) = active_fragmented {
        drop(active.permit);
        let active_ids = (active.connection_instance_id, active.local_submission_id);
        if in_flight_ids != Some(active_ids) {
            delivery_unknown_count += 1;
            emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
                local_host_id: local_host_id.clone(),
                connection_instance_id: active.connection_instance_id,
                local_submission_id: active.local_submission_id,
                outcome: SubmissionTransportOutcome::DeliveryUnknown,
            });
        }
    }

    let mut not_sent_count = 0usize;
    while let Some(prepared) = pending.pop_front() {
        drop(prepared.permit);
        not_sent_count += 1;
        emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
            local_host_id: local_host_id.clone(),
            connection_instance_id: prepared.connection_instance_id,
            local_submission_id: prepared.local_submission_id,
            outcome: SubmissionTransportOutcome::NotSent,
        });
    }
    while let Ok(command) = rx.try_recv() {
        let (connection_instance_id, local_submission_id) = command_submission_ids(&command);
        not_sent_count += 1;
        emit_submission_transport_outcome(SubmissionTransportOutcomeEvent {
            local_host_id: local_host_id.clone(),
            connection_instance_id,
            local_submission_id,
            outcome: SubmissionTransportOutcome::NotSent,
        });
    }
    log::info!(
        "mobile_submission_teardown host={local_host_id} outcome={:?} count={not_sent_count} outcome_after_dequeue={:?} count_after_dequeue={delivery_unknown_count}",
        SubmissionTransportOutcome::NotSent,
        SubmissionTransportOutcome::DeliveryUnknown,
    );
}

async fn next_control(control_rx: &mut watch::Receiver<ConnectionControl>) -> ConnectionControl {
    loop {
        let control = control_rx.borrow_and_update().clone();
        if control != ConnectionControl::Running {
            return control;
        }
        if control_rx.changed().await.is_err() {
            return ConnectionControl::Stop;
        }
    }
}

async fn wait_backoff_or_control(
    control_rx: &mut watch::Receiver<ConnectionControl>,
    backoff: &mut ReconnectBackoff,
) -> ConnectionControl {
    let delay = match backoff.next_delay() {
        Ok(delay) => delay,
        Err(_) => Duration::from_secs(1),
    };
    tokio::select! {
        biased;
        control = next_control(control_rx) => control,
        _ = sleep(delay) => ConnectionControl::Running,
    }
}

fn io_error_is_retryable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::TimedOut
    )
}

async fn emit_paired_hosts_changed() {
    match IndexedDbHostStore.list_summaries().await {
        Ok(hosts) => {
            events::emit_paired_hosts_changed(mobile_shell_types::PairedHostsChangedEvent { hosts })
        }
        Err(error) => log::warn!("failed to list paired hosts for changed event: {error}"),
    }
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    #[wasm_bindgen_test]
    async fn heartbeat_interleaves_between_fragments_without_breaking_stream_order() {
        let host = LocalHostId("interleave-host".to_owned());
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let (tx, mut rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
        let (control_tx, mut control_rx) = watch::channel(ConnectionControl::Running);
        let connection_instance_id = 42;
        let manager = manager();

        let large_body = "x".repeat(protocol::framing::MAX_RECORD_HEADER + 256 * 1024);
        let large_envelope = protocol::Envelope {
            stream: protocol::StreamPath("/agent/a1/s1".to_owned()),
            seq: 0,
            kind: protocol::FrameKind::SendMessage,
            payload: serde_json::json!({
                "message": large_body,
                "images": null,
                "origin": null,
                "tool_response": null,
            }),
        };
        let follow_up_envelope = protocol::Envelope {
            stream: protocol::StreamPath("/agent/a1/s1".to_owned()),
            seq: 1,
            kind: protocol::FrameKind::SendMessage,
            payload: serde_json::json!({
                "message": "same-stream-after-fragment",
                "images": null,
                "origin": null,
                "tool_response": null,
            }),
        };
        let heartbeat_envelope = protocol::Envelope {
            stream: protocol::StreamPath("/host/h1".to_owned()),
            seq: 0,
            kind: protocol::FrameKind::Heartbeat,
            payload: serde_json::json!({ "client_sent_at_ms": 12345 }),
        };

        tx.try_send(ConnectionCommand::SendLine {
            line: serde_json::to_string(&large_envelope).unwrap(),
            connection_instance_id,
            local_submission_id: LocalSubmissionId(1),
        })
        .unwrap();
        tx.try_send(ConnectionCommand::SendLine {
            line: serde_json::to_string(&follow_up_envelope).unwrap(),
            connection_instance_id,
            local_submission_id: LocalSubmissionId(2),
        })
        .unwrap();
        tx.try_send(ConnectionCommand::SendLine {
            line: serde_json::to_string(&heartbeat_envelope).unwrap(),
            connection_instance_id,
            local_submission_id: LocalSubmissionId(3),
        })
        .unwrap();

        let peer = async move {
            let mut reader = protocol::FrameReader::new(BufReader::new(server_stream));
            let first = reader.read_envelope().await.unwrap().expect("first frame");
            let second = reader.read_envelope().await.unwrap().expect("second frame");
            let third = reader.read_envelope().await.unwrap().expect("third frame");
            let _ = control_tx.send(ConnectionControl::Stop);
            (first, second, third)
        };

        let handshake = RefCell::new(Handshake::Pending);
        let loop_task = run_connected_loop(
            ConnectedSessionContext {
                handshake: &handshake,
                manager: &manager,
                local_host_id: &host,
                actor_instance_id: 1,
                connection_instance_id,
                writer_deadline: Duration::from_secs(10),
            },
            client_stream,
            &mut rx,
            &mut control_rx,
        );

        let ((first, second, third), outcome) = tokio::join!(peer, loop_task);
        assert!(matches!(outcome, ConnectedOutcome::StopRequested));
        assert_eq!(
            first.kind,
            protocol::FrameKind::Heartbeat,
            "Heartbeat on /host stream must interleave ahead of completing a fragmented /agent upload"
        );
        assert_eq!(second.kind, protocol::FrameKind::SendMessage);
        assert_eq!(second.seq, 0);
        assert_eq!(
            second.payload["message"].as_str().map(str::len),
            Some(large_body.len()),
            "Fragmented envelope payload must reassemble intact"
        );
        assert_eq!(third.kind, protocol::FrameKind::SendMessage);
        assert_eq!(
            third.seq, 1,
            "Same-stream follow-up must remain strictly ordered after the fragmented envelope"
        );
        assert_eq!(
            third.payload["message"].as_str(),
            Some("same-stream-after-fragment")
        );
    }
}
