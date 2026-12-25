use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use protocol::{
    AgentId, EncodedRecord, Envelope, FrameError, FrameKind, FrameReader, MobileDeviceId,
    ProtocolFrame, encode_frame,
};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::Connection;
use crate::error::AppError;
use crate::host::{AgentReplayMode, ConnectedDevice, HostHandle};
use crate::project_stream::ProjectFileDelivery;
use crate::router::{parse_agent_id, reject_agent_request, route_client_envelope};
use crate::stream::{OutputLane, OutputQueue, QueuedOutput, SchedulerToken, Stream};

/// Which client is on the other end. The mobile variant carries the device the
/// transport authenticated as, so frames that act on a device act on *that*
/// device rather than one the client named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionOrigin {
    Desktop {
        device: Option<protocol::ClientDevice>,
    },
    Mobile {
        device_id: MobileDeviceId,
    },
}

impl ConnectionOrigin {
    fn is_mobile(&self) -> bool {
        matches!(self, Self::Mobile { .. })
    }

    fn is_desktop(&self) -> bool {
        matches!(self, Self::Desktop { .. })
    }

    pub(crate) fn device(&self) -> Option<ConnectedDevice> {
        match self {
            Self::Desktop { device } => device.clone().map(ConnectedDevice::Client),
            Self::Mobile { device_id } => Some(ConnectedDevice::Paired(device_id.clone())),
        }
    }
}

const BOOTSTRAP_REPLAY_GRACE: std::time::Duration = std::time::Duration::from_millis(50);
const MOBILE_CLIENT_LIVENESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_PENDING_AGENT_REQUESTS: usize = 32;
static INBOUND_AUDIO_LOG_SAMPLE: AtomicU64 = AtomicU64::new(0);
static OUTBOUND_AUDIO_LOG_SAMPLE: AtomicU64 = AtomicU64::new(0);

fn has_peer_liveness_deadline(origin: &ConnectionOrigin) -> bool {
    origin.is_mobile()
}

struct AppLoopResources {
    host: HostHandle,
    host_stream: protocol::StreamPath,
    host_output_stream: Stream,
    inbound_rx: mpsc::Receiver<ProtocolFrame>,
    incoming_seq: protocol::SeqValidator,
    cancel: CancellationToken,
    origin: ConnectionOrigin,
    first_request: Arc<Notify>,
    voice_providers: crate::voice::VoiceProviders,
}

#[derive(Default)]
struct VoiceIngressState {
    latest_generation: Option<u64>,
    current_session: Option<(u64, protocol::VoiceSessionId)>,
    stale_session: Option<(u64, protocol::VoiceSessionId)>,
}

impl VoiceIngressState {
    fn should_ignore_stale_audio(&self, envelope: &Envelope, binary: &[u8]) -> bool {
        if envelope.kind != FrameKind::VoiceAudio {
            return false;
        }
        let Ok(payload) = envelope.parse_payload::<protocol::VoiceAudioPayload>() else {
            return false;
        };
        let Some((generation, session_id)) = &self.stale_session else {
            return false;
        };
        payload.generation == *generation
            && payload.session_id == *session_id
            && payload.direction == protocol::VoiceDirection::Input
            && payload.validate_body(binary.len()).is_ok()
            && payload.timestamp_samples_48k == payload.first_media_seq.saturating_mul(960)
            && envelope.stream.0.strip_prefix("/voice/") == Some(payload.session_id.0.as_str())
    }

    fn observe_validated(&mut self, envelope: &Envelope) {
        if envelope.kind == FrameKind::VoiceStart {
            if let Ok(start) = envelope.parse_payload::<protocol::VoiceStartPayload>()
                && self
                    .latest_generation
                    .is_none_or(|generation| start.generation > generation)
            {
                self.stale_session = self.current_session.take();
                self.latest_generation = Some(start.generation);
            }
            return;
        }
        let identity = match envelope.kind {
            FrameKind::VoiceAudio => envelope
                .parse_payload::<protocol::VoiceAudioPayload>()
                .ok()
                .map(|payload| (payload.generation, payload.session_id)),
            FrameKind::VoiceInputEnd | FrameKind::VoiceInterrupt => envelope
                .parse_payload::<protocol::VoiceSessionPayload>()
                .ok()
                .map(|payload| (payload.generation, payload.session_id)),
            FrameKind::VoiceStop => envelope
                .parse_payload::<protocol::VoiceStopPayload>()
                .ok()
                .map(|payload| (payload.generation, payload.session_id)),
            _ => None,
        };
        if let Some(identity) = identity
            && self.latest_generation == Some(identity.0)
            && self
                .current_session
                .as_ref()
                .is_none_or(|current| current == &identity)
        {
            self.current_session = Some(identity);
        }
    }
}

pub async fn run_connection(connection: Connection, host: HostHandle) -> Result<(), FrameError> {
    let origin = ConnectionOrigin::Desktop {
        device: connection.device.clone(),
    };
    run_connection_with_origin(
        connection,
        host,
        origin,
        crate::voice::VoiceProviders {
            nova: Arc::new(crate::voice_aws::AwsNovaProvider),
            dictation: Arc::new(crate::voice_aws::AwsTranscribeProvider),
        },
        #[cfg(feature = "test-support")]
        None,
    )
    .await
}

#[cfg(feature = "test-support")]
pub async fn run_connection_observing_replay(
    connection: Connection,
    host: HostHandle,
    observer: oneshot::Sender<crate::stream::ReplayAdmissionProbe>,
) -> Result<(), FrameError> {
    let origin = ConnectionOrigin::Desktop {
        device: connection.device.clone(),
    };
    run_connection_with_origin(
        connection,
        host,
        origin,
        crate::voice::VoiceProviders {
            nova: Arc::new(crate::voice_aws::AwsNovaProvider),
            dictation: Arc::new(crate::voice_aws::AwsTranscribeProvider),
        },
        Some(observer),
    )
    .await
}

pub async fn run_mobile_connection(
    connection: Connection,
    host: HostHandle,
    device_id: MobileDeviceId,
) -> Result<(), FrameError> {
    run_connection_with_origin(
        connection,
        host,
        ConnectionOrigin::Mobile { device_id },
        crate::voice::VoiceProviders {
            nova: Arc::new(crate::voice_aws::AwsNovaProvider),
            dictation: Arc::new(crate::voice_aws::AwsTranscribeProvider),
        },
        #[cfg(feature = "test-support")]
        None,
    )
    .await
}

#[cfg(feature = "test-support")]
pub async fn run_connection_with_synthetic_voice(
    connection: Connection,
    host: HostHandle,
) -> Result<(), FrameError> {
    let origin = ConnectionOrigin::Desktop {
        device: connection.device.clone(),
    };
    run_connection_with_origin(
        connection,
        host,
        origin,
        crate::voice::VoiceProviders {
            nova: Arc::new(crate::voice::SyntheticNovaProvider),
            dictation: Arc::new(crate::voice::SyntheticDictationProvider),
        },
        None,
    )
    .await
}

struct ConnectionLifetime {
    output: OutputQueue,
    cancel: CancellationToken,
}

impl Drop for ConnectionLifetime {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.output.close();
        tracing::debug!("connection transport scope closed");
    }
}

async fn run_connection_with_origin(
    connection: Connection,
    host: HostHandle,
    origin: ConnectionOrigin,
    voice_providers: crate::voice::VoiceProviders,
    #[cfg(feature = "test-support")] observer: Option<
        oneshot::Sender<crate::stream::ReplayAdmissionProbe>,
    >,
) -> Result<(), FrameError> {
    let cancel = CancellationToken::new();
    let cancellation = cancel.clone().drop_guard();
    let task = tokio::spawn(supervise_connection_scope(
        connection,
        host,
        origin,
        voice_providers,
        #[cfg(feature = "test-support")]
        observer,
        cancel,
    ));
    let result = task.await.map_err(|error| {
        tracing::error!(
            cancelled = error.is_cancelled(),
            panicked = error.is_panic(),
            "connection supervisor failed"
        );
        FrameError::Io(std::io::Error::other("connection supervisor failed"))
    })?;
    drop(cancellation);
    result
}

async fn supervise_connection_scope(
    connection: Connection,
    host: HostHandle,
    origin: ConnectionOrigin,
    voice_providers: crate::voice::VoiceProviders,
    #[cfg(feature = "test-support")] observer: Option<
        oneshot::Sender<crate::stream::ReplayAdmissionProbe>,
    >,
    cancel: CancellationToken,
) -> Result<(), FrameError> {
    let mobile_connection = origin.is_mobile();
    let started = std::time::Instant::now();
    let host_stream = connection
        .outgoing_seq
        .keys()
        .find(|stream| stream.0.starts_with("/host/"))
        .cloned()
        .expect("missing /host/<uuid> stream in connection outgoing sequence map");

    let Connection {
        reader,
        writer,
        incoming_seq,
        outgoing_seq,
        device: _,
    } = connection;

    let output_queue = OutputQueue::new(mobile_connection);
    let lifetime = ConnectionLifetime {
        output: output_queue.clone(),
        cancel: cancel.clone(),
    };
    #[cfg(feature = "test-support")]
    if let Some(observer) = observer {
        let _ = observer.send(output_queue.replay_probe());
    }
    let (inbound_tx, inbound_rx) = mpsc::channel::<ProtocolFrame>(256);

    let host_output_stream = Stream::new(host_stream.clone(), output_queue.clone());

    let agent_replay = match origin {
        ConnectionOrigin::Desktop { .. } => AgentReplayMode::Eager,
        ConnectionOrigin::Mobile { .. } => AgentReplayMode::Lazy,
    };
    // Mobile has no file browser and no code intelligence, so it never reads a
    // project file listing. Sending one anyway cost ~1.1 MB per connect across
    // all projects and repeatedly exhausted the transport's receiver-credit
    // window, which kills the connection outright.
    let project_files = match origin {
        ConnectionOrigin::Desktop { .. } => ProjectFileDelivery::Full,
        ConnectionOrigin::Mobile { .. } => ProjectFileDelivery::Off,
    };
    let deferred_attachments = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            drop(lifetime);
            host.unregister_host_stream(&host_stream).await;
            return Ok(());
        },
        attachments = host.register_connection_host_stream(
            host_output_stream.clone(), agent_replay, origin.is_desktop(), project_files,
            origin.device(),
        ) => attachments,
    };
    // Replay may be held independently on each actor. Awaiting one attach
    // before starting the next strands unrelated agents behind that replay.
    let mut bootstrap_attachments = tokio::task::JoinSet::new();
    for attachment in deferred_attachments {
        let host = host.clone();
        bootstrap_attachments.spawn(async move {
            host.attach_deferred_agent_stream(attachment).await;
        });
    }

    let reader_task = {
        let cancel = cancel.clone();
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(reader_loop(
            reader, inbound_tx, cancel,
        )))
    };
    let (bootstrap_written_tx, bootstrap_written_rx) = oneshot::channel();
    let writer_task = {
        let cancel = cancel.clone();
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(writer_loop(
            writer,
            output_queue.clone(),
            outgoing_seq,
            cancel,
            Some(bootstrap_written_tx),
        )))
    };
    let catalog_refresh_host = host.clone();
    let catalog_refresh_cancel = cancel.clone();
    let catalog_refresh_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        if agent_replay != AgentReplayMode::Lazy {
            return;
        }
        tokio::select! {
            _ = catalog_refresh_cancel.cancelled() => return,
            written = bootstrap_written_rx => {
                if written.is_err() {
                    return;
                }
            }
        }
        // Nonessential discovery starts only after the complete bootstrap is
        // flushed, with the same first-client-work grace as capacity replay.
        tokio::select! {
            _ = catalog_refresh_cancel.cancelled() => return,
            _ = tokio::time::sleep(BOOTSTRAP_REPLAY_GRACE) => {}
        }
        catalog_refresh_host
            .refresh_lazy_connection_catalogs()
            .await;
    }));
    let first_request = Arc::new(Notify::new());
    let app_task = {
        let cancel = cancel.clone();
        let host = host.clone();
        let host_stream = host_stream.clone();
        let host_output_stream = host_output_stream.clone();
        let app_first_request = Arc::clone(&first_request);
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            app_loop(AppLoopResources {
                host,
                host_stream,
                host_output_stream,
                inbound_rx,
                incoming_seq,
                cancel,
                origin,
                first_request: app_first_request,
                voice_providers,
            })
            .await
        }))
    };

    let capacity_replay_host = host.clone();
    let capacity_replay_stream = host_stream.clone();
    let capacity_replay_cancel = cancel.clone();
    let capacity_replay_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        tokio::select! {
            _ = capacity_replay_cancel.cancelled() => return,
            _ = first_request.notified() => {}
            _ = tokio::time::sleep(BOOTSTRAP_REPLAY_GRACE) => {}
        }
        capacity_replay_host
            .replay_backend_capacity_for_host_stream(&capacity_replay_stream)
            .await;
    }));

    // Wait for the first task to finish, then tear the scope down.
    // Drain only the two losers — re-polling a JoinHandle that tokio::select!
    // already resolved panics with "JoinHandle polled after completion".
    #[derive(Debug)]
    enum SelectWinner {
        Reader,
        Writer,
        App,
        Cancelled,
    }
    let mut reader_task = reader_task;
    let mut writer_task = writer_task;
    let mut app_task = app_task;
    let (result, winner) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            reader_task.abort();
            writer_task.abort();
            app_task.abort();
            (Ok(()), SelectWinner::Cancelled)
        },
        res = &mut reader_task => {
            cancel.cancel();
            writer_task.abort();
            app_task.abort();
            (res.unwrap_or(Ok(())), SelectWinner::Reader)
        }
        res = &mut writer_task => {
            cancel.cancel();
            reader_task.abort();
            app_task.abort();
            (res.unwrap_or(Ok(())), SelectWinner::Writer)
        }
        res = &mut app_task => {
            cancel.cancel();
            reader_task.abort();
            writer_task.abort();
            (res.unwrap_or(Ok(())), SelectWinner::App)
        }
    };

    if mobile_connection {
        tracing::info!(
            stream = %host_stream,
            closed_by = ?winner,
            elapsed_ms = started.elapsed().as_millis(),
            failed = result.is_err(),
            "mobile connection task ended",
        );
    }

    // Drain the two aborted tasks so their Drop runs (socket halves close, fd released).
    match winner {
        SelectWinner::Cancelled => {
            let _ = reader_task.await;
            let _ = writer_task.await;
            let _ = app_task.await;
        }
        SelectWinner::Reader => {
            let _ = writer_task.await;
            let _ = app_task.await;
        }
        SelectWinner::Writer => {
            let _ = reader_task.await;
            let _ = app_task.await;
        }
        SelectWinner::App => {
            let _ = reader_task.await;
            let _ = writer_task.await;
        }
    }
    capacity_replay_task.abort();
    let _ = capacity_replay_task.await;
    catalog_refresh_task.abort();
    let _ = catalog_refresh_task.await;

    drop(lifetime);
    bootstrap_attachments.abort_all();
    let mut result = result;
    while let Some(attachment) = bootstrap_attachments.join_next().await {
        if let Err(error) = attachment
            && !error.is_cancelled()
        {
            tracing::error!("Bootstrap attachment task failed");
            result = Err(FrameError::Io(std::io::Error::other(
                "Bootstrap attachment task failed",
            )));
        }
    }
    host.unregister_host_stream(&host_stream).await;
    normalize_peer_disconnect(result)
}

fn normalize_peer_disconnect(result: Result<(), FrameError>) -> Result<(), FrameError> {
    match result {
        Err(FrameError::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

async fn reader_loop<R>(
    reader: R,
    inbound_tx: mpsc::Sender<ProtocolFrame>,
    cancel: CancellationToken,
) -> Result<(), FrameError>
where
    R: AsyncBufRead + Unpin + Send + 'static,
{
    let mut reader = FrameReader::new(reader);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            read = reader.read_frame() => {
                match read? {
                    Some(envelope) => {
                        if inbound_tx.send(envelope).await.is_err() {
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
        }
    }
}

async fn writer_loop<W>(
    mut writer: W,
    output: OutputQueue,
    mut outgoing_seq: std::collections::HashMap<protocol::StreamPath, u64>,
    cancel: CancellationToken,
    mut bootstrap_written: Option<oneshot::Sender<()>>,
) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut pending_records = std::collections::VecDeque::<EncodedRecord>::new();
    let mut pending_record_stream: Option<protocol::StreamPath> = None;
    let mut pending_host_bootstrap = false;
    let mut flush_pending = false;
    let mut pending_record_completions = Vec::<SchedulerToken>::new();
    let mut pending_record_admission = None;
    let mut deferred_same_stream = std::collections::VecDeque::<QueuedOutput>::new();
    let mut deferred_same_stream_bytes = 0usize;
    let mut interleaved_audio_streak = 0u8;
    let mut message_id = 1u64;
    enum WriterNext {
        Output(QueuedOutput),
        LogicalChunk {
            record: EncodedRecord,
            final_record: bool,
        },
        Closed,
    }
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            // RTC flush waits for peer ACKs. While it is pending, poll_write
            // can still fill the transport's bounded window with later frames.
            flushed = writer.flush(), if flush_pending => {
                flushed?;
                flush_pending = false;
            }
            next = async {
                if pending_records.is_empty()
                    && let Some(item) = deferred_same_stream.pop_front()
                {
                    deferred_same_stream_bytes =
                        deferred_same_stream_bytes.saturating_sub(item.bytes);
                    return Ok(WriterNext::Output(item));
                }
                if let Some(item) = output
                    .try_pop_urgent(
                        pending_records.is_empty() || interleaved_audio_streak < 8,
                    )?
                {
                    if pending_record_stream
                        .as_ref()
                        .is_some_and(|stream| stream == &item.frame.envelope.stream)
                    {
                        if deferred_same_stream_bytes.saturating_add(item.bytes)
                            > crate::stream::LANE_BYTE_LIMIT
                        {
                            tracing::warn!(stream = %item.frame.envelope.stream,
                                kind = %item.frame.envelope.kind,
                                frame_bytes = item.bytes,
                                deferred_bytes = deferred_same_stream_bytes,
                                "closing connection after deferred same-stream output limit exceeded");
                            return Err(crate::stream::StreamClosed);
                        }
                        deferred_same_stream_bytes =
                            deferred_same_stream_bytes.saturating_add(item.bytes);
                        deferred_same_stream.push_back(item);
                    } else {
                        if item.lane == OutputLane::Audio {
                            interleaved_audio_streak =
                                interleaved_audio_streak.saturating_add(1);
                        }
                        return Ok(WriterNext::Output(item));
                    }
                }
                if let Some(chunk) = pending_records.pop_front() {
                    interleaved_audio_streak = 0;
                    let final_record = pending_records.is_empty();
                    return Ok(WriterNext::LogicalChunk {
                        record: chunk,
                        final_record,
                    });
                }
                Ok(match output.pop().await? {
                    Some(item) => WriterNext::Output(item),
                    None => WriterNext::Closed,
                })
            } => {
                let next: Result<WriterNext, crate::stream::StreamClosed> = next;
                let next = next.map_err(|_| {
                    FrameError::Protocol("connection output queue overflow".into())
                })?;
                let WriterNext::Output(mut queued) = next else {
                    match next {
                        WriterNext::LogicalChunk {
                            record,
                            final_record,
                        } => {
                            writer.write_all(&record.bytes).await?;
                            output.record_written();
                            if final_record {
                                output.complete_tokens(&pending_record_completions);
                                pending_record_completions.clear();
                                drop(pending_record_admission.take());
                                pending_record_stream = None;
                                writer.flush().await?;
                                flush_pending = false;
                                if pending_host_bootstrap {
                                    pending_host_bootstrap = false;
                                    if let Some(written) = bootstrap_written.take() {
                                        let _ = written.send(());
                                    }
                                }
                            } else {
                                tokio::task::yield_now().await;
                            }
                            continue;
                        }
                        WriterNext::Closed => {
                            if flush_pending {
                                writer.flush().await?;
                            }
                            return Ok(());
                        }
                        WriterNext::Output(_) => unreachable!(),
                    }
                };
                let interleaved = !pending_records.is_empty();
                assign_sequence(&mut outgoing_seq, &mut queued.frame.envelope);
                log_outgoing(&queued.frame.envelope);
                let mut records = encode_frame(&queued.frame, message_id).inspect_err(|error| {
                    tracing::error!(stream = %queued.frame.envelope.stream,
                        kind = %queued.frame.envelope.kind, %error,
                        "failed to encode outgoing connection frame");
                })?;
                message_id = message_id.wrapping_add(1).max(1);
                let first = records.remove(0);
                let write_started = std::time::Instant::now();
                if queued.frame.envelope.kind == FrameKind::HostBootstrap {
                    tracing::info!(target: "tyde::connection_bootstrap", bytes = first.bytes.len(), records = records.len() + 1, "host bootstrap transport write started");
                }
                writer.write_all(&first.bytes).await?;
                if queued.frame.envelope.kind == FrameKind::HostBootstrap {
                    tracing::info!(target: "tyde::connection_bootstrap", bytes = first.bytes.len(), elapsed_ms = write_started.elapsed().as_millis(), "host bootstrap transport write completed");
                }
                output.record_written();
                if records.is_empty() {
                    output.complete(&queued);
                    if output.is_mobile() && queued.frame.envelope.kind != FrameKind::HostBootstrap {
                        flush_pending = true;
                        continue;
                    }
                } else {
                    if interleaved {
                        return Err(FrameError::Protocol(
                            "fragmented urgent frame cannot replace in-flight reassembly".into(),
                        ));
                    }
                    interleaved_audio_streak = 0;
                    pending_record_stream = Some(queued.frame.envelope.stream.clone());
                    pending_host_bootstrap = queued.frame.envelope.kind == FrameKind::HostBootstrap;
                    pending_record_completions.clone_from(&queued.completions);
                    pending_record_admission = queued.admission.take();
                    pending_records.extend(records);
                    tokio::task::yield_now().await;
                }
                if interleaved || pending_records.is_empty() {
                    writer.flush().await?;
                    flush_pending = false;
                    if queued.frame.envelope.kind == FrameKind::HostBootstrap {
                        tracing::info!(target: "tyde::connection_bootstrap", elapsed_ms = write_started.elapsed().as_millis(), "host bootstrap transport flush completed");
                        if let Some(written) = bootstrap_written.take() {
                            let _ = written.send(());
                        }
                    }
                }
            }
        }
    }
}

fn assign_sequence(
    outgoing_seq: &mut std::collections::HashMap<protocol::StreamPath, u64>,
    envelope: &mut Envelope,
) {
    let seq = outgoing_seq.get(&envelope.stream).copied().unwrap_or(0);
    outgoing_seq.insert(envelope.stream.clone(), seq + 1);
    envelope.seq = seq;
    if envelope.stream.0.starts_with("/agent/") {
        if envelope.seq == 0 && envelope.kind != FrameKind::AgentBootstrap {
            tracing::warn!(
                stream = %envelope.stream,
                seq = envelope.seq,
                kind = %envelope.kind,
                "agent stream first envelope is not AgentBootstrap"
            );
        }
        if envelope.kind == FrameKind::AgentBootstrap && envelope.seq != 0 {
            tracing::error!(
                stream = %envelope.stream,
                seq = envelope.seq,
                kind = %envelope.kind,
                "AgentBootstrap assigned nonzero sequence"
            );
        }
    }
}

fn log_outgoing(envelope: &Envelope) {
    if envelope.kind == FrameKind::VoiceAudio {
        let count = OUTBOUND_AUDIO_LOG_SAMPLE.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(256) {
            tracing::debug!(
                stream = %envelope.stream,
                seq = envelope.seq,
                sample_count = count,
                suppressed = 255,
                "server voice audio output sample"
            );
        }
    } else if is_high_volume_code_intel_frame(envelope.kind) {
        tracing::debug!(
            stream = %envelope.stream,
            seq = envelope.seq,
            kind = %envelope.kind,
            "server sending high-volume code-intel envelope"
        );
    } else {
        tracing::info!(
            stream = %envelope.stream,
            seq = envelope.seq,
            kind = %envelope.kind,
            "server sending envelope"
        );
    }
}

#[cfg(feature = "test-support")]
pub struct ProductionWriterProbe {
    stream: Stream,
    queue: OutputQueue,
}

#[cfg(feature = "test-support")]
impl ProductionWriterProbe {
    pub fn send(
        &self,
        path: protocol::StreamPath,
        kind: FrameKind,
        payload: serde_json::Value,
        binary: Vec<u8>,
    ) -> Result<(), String> {
        self.stream
            .with_path(path)
            .send_binary(kind, payload, binary)
            .map_err(|_| "production writer queue closed".to_owned())
    }

    pub fn close(&self) {
        self.queue.close();
    }
    pub fn records_written(&self) -> u64 {
        self.queue.records_written()
    }
}

#[cfg(feature = "test-support")]
pub fn start_production_writer_probe(
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    initial_sequences: std::collections::HashMap<protocol::StreamPath, u64>,
) -> (
    ProductionWriterProbe,
    tokio::task::JoinHandle<Result<(), FrameError>>,
) {
    let queue = OutputQueue::new(true);
    let stream = Stream::new(protocol::StreamPath("/host/test".into()), queue.clone());
    let task_queue = queue.clone();
    let task = tokio::spawn(async move {
        writer_loop(
            writer,
            task_queue,
            initial_sequences,
            CancellationToken::new(),
            None,
        )
        .await
    });
    (ProductionWriterProbe { stream, queue }, task)
}

async fn app_loop(resources: AppLoopResources) -> Result<(), FrameError> {
    let AppLoopResources {
        host,
        host_stream,
        host_output_stream,
        mut inbound_rx,
        mut incoming_seq,
        cancel,
        origin,
        first_request,
        voice_providers,
    } = resources;
    let (voice_tx, mut voice_rx) = mpsc::channel::<ProtocolFrame>(32);
    let voice_host = host.clone();
    let voice_output = host_output_stream.clone();
    let voice_cancel = cancel.clone();
    tokio::spawn(async move {
        let mut voice =
            crate::voice::VoiceConnection::new(voice_host, voice_output, voice_providers);
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = voice_cancel.cancelled() => {
                    voice.shutdown();
                    break;
                }
                _ = tick.tick() => {
                    if voice.drain_output().await.is_err() {
                        voice.shutdown();
                    }
                }
                command = voice_rx.recv() => match command {
                    Some(frame) => {
                        if voice.handle(frame).await.is_err() {
                            voice.fail_invalid_frame();
                        }
                    },
                    None => break,
                }
            }
        }
    });
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum ProjectRequestLane {
        FileViews,
        Operations,
    }
    let mut project_queues =
        HashMap::<(protocol::StreamPath, ProjectRequestLane), mpsc::Sender<Envelope>>::new();
    let mut project_tasks = JoinSet::<()>::new();
    // A load waits for its agent's actor, so each agent needs its own queue.
    let mut agent_load_queues = HashMap::<AgentId, mpsc::Sender<Envelope>>::new();
    // Hold the ordering barrier for one agent, not the entire connection.
    // Only agents with in-flight work have lanes, keyed by agent rather than
    // subscription instance so commands sent on another instance cannot pass.
    let mut agent_queues = HashMap::<AgentId, VecDeque<Envelope>>::new();
    let mut agent_tasks = JoinSet::new();
    let start_agent_request = |tasks: &mut JoinSet<_>, agent_id, envelope| {
        let host = host.clone();
        let host_stream = host_stream.clone();
        let output = host_output_stream.clone();
        let origin = origin.clone();
        tasks.spawn(async move {
            let fatal = route_request(&host, &host_stream, &output, &origin, envelope).await;
            (agent_id, fatal)
        });
    };
    let mut voice_ingress = VoiceIngressState::default();
    loop {
        tokio::select! {
            Some(result) = agent_tasks.join_next(), if !agent_tasks.is_empty() => {
                let (agent_id, fatal) = result.map_err(|error|
                    FrameError::Protocol(format!("agent request task failed: {error}")))?;
                if fatal {
                    return Ok(());
                }
                let Entry::Occupied(mut lane) = agent_queues.entry(agent_id) else {
                    return Err(FrameError::Protocol("agent request completed without its lane".into()));
                };
                if let Some(next) = lane.get_mut().pop_front() {
                    start_agent_request(&mut agent_tasks, lane.key().clone(), next);
                } else {
                    lane.remove();
                }
            }
            result = project_tasks.join_next(), if !project_tasks.is_empty() => {
                if let Some(Err(error)) = result {
                    return Err(FrameError::Protocol(format!("project request task failed: {error}")));
                }
            }
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(MOBILE_CLIENT_LIVENESS_TIMEOUT),
                if has_peer_liveness_deadline(&origin) =>
            {
                tracing::warn!(
                    stream = %host_stream,
                    timeout_ms = MOBILE_CLIENT_LIVENESS_TIMEOUT.as_millis(),
                    "closing mobile connection after client liveness timeout",
                );
                return Ok(());
            }
            maybe_frame = inbound_rx.recv() => {
                let Some(frame) = maybe_frame else {
                    return Ok(());
                };
                let ProtocolFrame { envelope, binary } = frame;

                if envelope.kind == FrameKind::VoiceAudio {
                    let count = INBOUND_AUDIO_LOG_SAMPLE.fetch_add(1, Ordering::Relaxed) + 1;
                    if count.is_multiple_of(256) {
                        tracing::debug!(
                            stream = %envelope.stream,
                            seq = envelope.seq,
                            sample_count = count,
                            suppressed = 255,
                            "server voice audio input sample"
                        );
                    }
                } else if is_high_volume_code_intel_frame(envelope.kind) {
                    tracing::debug!(
                        stream = %envelope.stream,
                        seq = envelope.seq,
                        kind = %envelope.kind,
                        "server received high-volume code-intel envelope"
                    );
                } else {
                    tracing::info!(
                        stream = %envelope.stream,
                        seq = envelope.seq,
                        kind = %envelope.kind,
                        "server received envelope"
                    );
                }

                if let Err(error) =
                    incoming_seq.validate(&envelope.stream, envelope.seq, envelope.kind)
                {
                    tracing::warn!(
                        stream = %envelope.stream,
                        seq = envelope.seq,
                        kind = %envelope.kind,
                        %error,
                        "closing connection after protocol violation",
                    );
                    return Err(error.into());
                }

                if envelope.stream.spawn_parent().is_some() && envelope.seq != 0 {
                    return Err(FrameError::Protocol("creation stream may be submitted only once".into()));
                }

                if voice_ingress.should_ignore_stale_audio(&envelope, &binary) {
                    tracing::debug!(
                        stream = %envelope.stream,
                        seq = envelope.seq,
                        "ignored isolated stale-generation voice audio after sequence admission"
                    );
                    continue;
                }

                if envelope.stream.0.starts_with("/voice") {
                    voice_ingress.observe_validated(&envelope);
                    voice_tx
                        .send(ProtocolFrame { envelope, binary })
                        .await
                        .map_err(|_| FrameError::Protocol("voice actor closed".into()))?;
                    first_request.notify_one();
                    continue;
                }

                let request_context = command_error_context(&envelope);
                let request_stream = envelope.stream.clone();
                let request_kind = envelope.kind;
                let request_id = command_request_id(&envelope);
                if origin.is_mobile() && is_terminal_control_command(request_kind)
                {
                    let error = AppError::invalid(
                        "mobile_terminal_command",
                        "terminal commands are not allowed from Tyde Mobile",
                    );
                    emit_command_error(
                        &host_output_stream,
                        request_stream,
                        request_kind,
                        request_id,
                        request_context,
                        &error,
                    );
                    first_request.notify_one();
                    continue;
                }

                if request_kind == FrameKind::LoadAgent {
                    let agent_id = match parse_agent_id(&request_stream) {
                        Ok(agent_id) => agent_id,
                        Err(error) => {
                            emit_command_error(&host_output_stream, request_stream, request_kind, request_id, request_context, &error);
                            first_request.notify_one();
                            continue;
                        }
                    };
                    let queue = agent_load_queues.entry(agent_id).or_insert_with(|| {
                        let (tx, rx) = mpsc::channel(32);
                        project_tasks.spawn(route_queued_requests(
                            host.clone(),
                            host_stream.clone(),
                            host_output_stream.clone(),
                            origin.clone(),
                            cancel.clone(),
                            rx,
                        ));
                        tx
                    });
                    if queue.try_send(envelope).is_err() {
                        let error = AppError::invalid("load_agent", "agent load queue is full or closed");
                        emit_command_error(&host_output_stream, request_stream, request_kind, request_id, request_context, &error);
                    }
                    first_request.notify_one();
                    continue;
                }

                if envelope.stream.0.starts_with("/project/") {
                    // Closing a view cancels native watch installation; a read awaiting
                    // that installation must not sit ahead of its cancellation.
                    let lane = if envelope.kind == FrameKind::ProjectFileView { ProjectRequestLane::FileViews } else { ProjectRequestLane::Operations };
                    let queue = project_queues.entry((envelope.stream.clone(), lane)).or_insert_with(|| {
                        let (tx, rx) = mpsc::channel::<Envelope>(32);
                        let host = host.clone();
                        let host_stream = host_stream.clone();
                        let output = host_output_stream.clone();
                        let origin = origin.clone();
                        let cancel = cancel.clone();
                        project_tasks.spawn(route_queued_requests(host, host_stream, output, origin, cancel, rx));
                        tx
                    });
                    let (failed, message) = match lane {
                        ProjectRequestLane::FileViews => {
                            let delivery = queue.send(envelope);
                            tokio::pin!(delivery);
                            let accepted = std::future::poll_fn(|context| {
                                let accepted = std::future::Future::poll(delivery.as_mut(), context);
                                #[cfg(feature = "test-support")]
                                if accepted.is_pending() {
                                    crate::project_stream::scan_test_support::run(std::path::Path::new(&request_stream.0), crate::project_stream::scan_test_support::ScanPoint::FileViewBackpressure);
                                }
                                accepted
                            }).await;
                            (accepted.is_err(), "file view control queue is closed")
                        },
                        ProjectRequestLane::Operations => (queue.try_send(envelope).is_err(), "project request queue is full or closed"),
                    };
                    if failed {
                        let error = AppError::invalid("project_request", message);
                        emit_command_error(&host_output_stream, request_stream, request_kind, request_id, request_context, &error);
                    }
                    first_request.notify_one();
                    continue;
                }

                if request_stream.0.starts_with("/agent/") {
                    let agent_id = match parse_agent_id(&request_stream) {
                        Ok(agent_id) => agent_id,
                        Err(error) => {
                            emit_command_error(&host_output_stream, request_stream, request_kind, request_id, request_context, &error);
                            first_request.notify_one();
                            continue;
                        }
                    };
                    match agent_queues.entry(agent_id) {
                        Entry::Occupied(mut lane) => {
                            if lane.get().len() == MAX_PENDING_AGENT_REQUESTS {
                                let error = reject_agent_request(&host_output_stream, lane.key().clone(), &envelope);
                                emit_command_error(&host_output_stream, request_stream, request_kind, request_id, request_context, &error);
                            } else {
                                lane.get_mut().push_back(envelope);
                            }
                        }
                        Entry::Vacant(lane) => {
                            let agent_id = lane.key().clone();
                            lane.insert(VecDeque::new());
                            start_agent_request(&mut agent_tasks, agent_id, envelope);
                        }
                    }
                    first_request.notify_one();
                    continue;
                }

                if route_request(&host, &host_stream, &host_output_stream, &origin, envelope).await {
                    return Ok(());
                }
                first_request.notify_one();
            }
        }
    }
}

async fn route_queued_requests(
    host: HostHandle,
    host_stream: protocol::StreamPath,
    output: Stream,
    origin: ConnectionOrigin,
    cancel: CancellationToken,
    mut requests: mpsc::Receiver<Envelope>,
) {
    while let Some(envelope) = requests.recv().await {
        if route_request(&host, &host_stream, &output, &origin, envelope).await {
            cancel.cancel();
            return;
        }
    }
}

async fn route_request(
    host: &HostHandle,
    host_stream: &protocol::StreamPath,
    output: &Stream,
    origin: &ConnectionOrigin,
    envelope: Envelope,
) -> bool {
    let request_context = command_error_context(&envelope);
    let request_stream = envelope.stream.clone();
    let request_kind = envelope.kind;
    let request_id = command_request_id(&envelope);
    let Err(error) = route_client_envelope(host, host_stream, output, origin, envelope).await
    else {
        return false;
    };
    let error_stream = if request_kind == FrameKind::SpawnAgent
        && request_stream.spawn_parent().as_ref() == Some(host_stream)
    {
        output.with_path(request_stream.clone())
    } else {
        output.clone()
    };
    emit_command_error(
        &error_stream,
        request_stream,
        request_kind,
        request_id,
        request_context,
        &error,
    );
    error.fatal
}

fn is_terminal_control_command(kind: FrameKind) -> bool {
    matches!(
        kind,
        FrameKind::TerminalCreate
            | FrameKind::TerminalSend
            | FrameKind::TerminalResize
            | FrameKind::TerminalClose
    )
}

fn is_high_volume_code_intel_frame(kind: FrameKind) -> bool {
    matches!(
        kind,
        FrameKind::CodeIntelSubscribeFile
            | FrameKind::CodeIntelUnsubscribeFile
            | FrameKind::CodeIntelSetVisibleRange
            | FrameKind::CodeIntelHover
            | FrameKind::CodeIntelNavigate
            | FrameKind::CodeIntelFindReferences
            | FrameKind::CodeIntelCancelReferences
            | FrameKind::CodeIntelOverview
            | FrameKind::CodeIntelStatus
            | FrameKind::CodeIntelFileModel
            | FrameKind::CodeIntelDiagnostics
            | FrameKind::CodeIntelHoverResult
            | FrameKind::CodeIntelNavigateResult
            | FrameKind::CodeIntelReferencesResults
            | FrameKind::CodeIntelReferencesComplete
    )
}

// Admission and routing errors are terminal for a search; no completion
// event follows them. Echo its typed ID using the command error's ID field.
fn command_request_id(envelope: &Envelope) -> Option<String> {
    if envelope.kind == FrameKind::ProjectSearch {
        return envelope
            .payload
            .get("search_id")?
            .as_u64()
            .map(|id| id.to_string());
    }
    envelope
        .payload
        .get("request_id")?
        .as_str()
        .map(ToOwned::to_owned)
}

fn command_error_context(envelope: &Envelope) -> Option<protocol::CommandErrorContext> {
    match envelope.kind {
        FrameKind::SelfImprovementAction => envelope
            .parse_payload::<protocol::SelfImprovementAction>()
            .ok()
            .map(
                |action| protocol::CommandErrorContext::SelfImprovementChange {
                    id: action.id().clone(),
                },
            ),
        FrameKind::ProjectReadFile => envelope
            .parse_payload::<protocol::ProjectReadFilePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectFile { path: payload.path }),
        FrameKind::WorkbenchCreate => envelope
            .parse_payload::<protocol::WorkbenchCreatePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::WorkbenchCreate {
                parent_project_id: payload.parent_project_id,
                branch: payload.branch,
            }),
        FrameKind::WorkbenchRemove => envelope
            .parse_payload::<protocol::WorkbenchRemovePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::WorkbenchRemove {
                project_id: payload.id,
            }),
        FrameKind::ProjectCreate => envelope
            .parse_payload::<protocol::ProjectCreatePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::Create(payload),
            }),
        FrameKind::ProjectDelete => envelope
            .parse_payload::<protocol::ProjectDeletePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::Delete(payload),
            }),
        FrameKind::ProjectAddRoot => envelope
            .parse_payload::<protocol::ProjectAddRootPayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::AddRoot(payload),
            }),
        FrameKind::ProjectDeleteRoot => envelope
            .parse_payload::<protocol::ProjectDeleteRootPayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::DeleteRoot(payload),
            }),
        FrameKind::ProjectRename => envelope
            .parse_payload::<protocol::ProjectRenamePayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::Rename(payload),
            }),
        FrameKind::ProjectReorder => envelope
            .parse_payload::<protocol::ProjectReorderPayload>()
            .ok()
            .map(|payload| protocol::CommandErrorContext::ProjectMutation {
                mutation: protocol::ProjectMutation::Reorder(payload),
            }),
        _ => None,
    }
}

pub(crate) fn emit_command_error(
    host_output_stream: &Stream,
    request_stream: protocol::StreamPath,
    request_kind: FrameKind,
    request_id: Option<String>,
    context: Option<protocol::CommandErrorContext>,
    error: &AppError,
) {
    if let Some(source) = error.source.as_ref() {
        tracing::warn!(
            operation = error.operation,
            request_kind = %request_kind,
            request_stream = %request_stream,
            code = ?error.kind,
            fatal = error.fatal,
            error = %error,
            source = %source,
            "client command failed"
        );
    } else {
        tracing::warn!(
            operation = error.operation,
            request_kind = %request_kind,
            request_stream = %request_stream,
            code = ?error.kind,
            fatal = error.fatal,
            error = %error,
            "client command failed"
        );
    }

    let mut payload = error.to_payload(request_stream, request_kind);
    payload.request_id = request_id;
    payload.context = context;
    let payload = match serde_json::to_value(&payload) {
        Ok(value) => value,
        Err(err) => {
            tracing::error!(error = %err, "failed to serialize command error payload");
            return;
        }
    };
    let _ = host_output_stream.send_value(FrameKind::CommandError, payload);
}
