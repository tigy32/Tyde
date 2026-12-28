use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use protocol::{Envelope, FrameKind, ProtocolFrame, StreamPath, VoiceAudioPayload};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

const AUDIO_PACKET_LIMIT: usize = 8;
// Every lane shares one generous byte bound. An overflow means a producer is
// outrunning the transport, which must surface as a loud close, not a quiet
// frame-count trip.
pub(crate) const LANE_BYTE_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputLane {
    Control,
    Chat,
    Bulk,
    Replay,
    Audio,
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedOutput {
    pub frame: ProtocolFrame,
    pub lane: OutputLane,
    pub audio_packets: usize,
    pub bytes: usize,
    pub(crate) admission: Option<Arc<OwnedSemaphorePermit>>,
    prerequisites: Vec<SchedulerToken>,
    pub(crate) completions: Vec<SchedulerToken>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SchedulerToken {
    Registered(StreamPath),
    Bootstrapped(StreamPath),
}

#[derive(Default)]
struct Queues {
    control: VecDeque<QueuedOutput>,
    chat: VecDeque<QueuedOutput>,
    pending_mobile_stats: HashMap<StreamPath, u8>,
    bulk: VecDeque<QueuedOutput>,
    replay: VecDeque<QueuedOutput>,
    prefer_replay: bool,
    audio: VecDeque<QueuedOutput>,
    audio_packets: usize,
    control_bytes: usize,
    chat_bytes: usize,
    bulk_bytes: usize,
    fatal_overflow: bool,
    closed: bool,
    audio_streak: u8,
    prefer_bulk: bool,
    streams: usize,
    close_on_no_streams: bool,
    pending_tokens: HashMap<SchedulerToken, usize>,
    waiting_bootstraps: HashMap<StreamPath, tokio_util::sync::CancellationToken>,
}

#[derive(Clone)]
pub(crate) struct OutputQueue {
    mobile: bool,
    inner: Arc<Mutex<Queues>>,
    ready: Arc<Notify>,
    replay_capacity: Arc<Semaphore>,
    closed: tokio_util::sync::CancellationToken,
    #[cfg(feature = "test-support")]
    replay_requests: Arc<AtomicU64>,
    #[cfg(feature = "test-support")]
    replay_changed: Arc<Notify>,
    records_written: Arc<AtomicU64>,
    dropped_audio_packets: Arc<AtomicU64>,
    dropped_audio_bytes: Arc<AtomicU64>,
    audio_high_water_packets: Arc<AtomicU64>,
}

impl OutputQueue {
    pub fn new(mobile: bool) -> Self {
        Self {
            mobile,
            inner: Arc::default(),
            ready: Arc::default(),
            replay_capacity: Arc::new(Semaphore::new(2)),
            closed: tokio_util::sync::CancellationToken::new(),
            records_written: Arc::default(),
            dropped_audio_packets: Arc::default(),
            dropped_audio_bytes: Arc::default(),
            audio_high_water_packets: Arc::default(),
            #[cfg(feature = "test-support")]
            replay_requests: Arc::default(),
            #[cfg(feature = "test-support")]
            replay_changed: Arc::default(),
        }
    }

    pub fn is_mobile(&self) -> bool {
        self.mobile
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct ReplayAdmissionProbe {
    requested: Arc<AtomicU64>,
    changed: Arc<Notify>,
    queues: Arc<Mutex<Queues>>,
}

#[cfg(feature = "test-support")]
impl ReplayAdmissionProbe {
    pub fn waiting_streams(&self) -> Vec<StreamPath> {
        self.queues
            .lock()
            .expect("output queue lock poisoned")
            .waiting_bootstraps
            .keys()
            .cloned()
            .collect()
    }

    pub async fn requested(&self, count: u64) {
        loop {
            let changed = self.changed.notified();
            if self.requested.load(Ordering::Acquire) >= count {
                return;
            }
            changed.await;
        }
    }
}

impl std::fmt::Debug for OutputQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputQueue").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamClosed;

#[derive(Debug)]
pub(crate) struct OutputReceiver {
    queue: OutputQueue,
}

pub(crate) fn output_channel() -> (OutputQueue, OutputReceiver) {
    let queue = OutputQueue::new(false);
    queue.set_close_on_no_streams();
    (queue.clone(), OutputReceiver { queue })
}

impl OutputReceiver {
    pub async fn recv(&mut self) -> Option<Envelope> {
        let output = self.queue.pop().await.ok().flatten()?;
        self.queue.complete(&output);
        Some(output.frame.envelope)
    }

    pub fn try_recv(&mut self) -> Result<Envelope, tokio::sync::mpsc::error::TryRecvError> {
        match self.queue.try_pop() {
            Ok(Some(output)) => {
                self.queue.complete(&output);
                Ok(output.frame.envelope)
            }
            Ok(None) if self.queue.is_closed() => {
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            }
            Ok(None) => Err(tokio::sync::mpsc::error::TryRecvError::Empty),
            Err(StreamClosed) => Err(tokio::sync::mpsc::error::TryRecvError::Disconnected),
        }
    }
}

impl Drop for OutputReceiver {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl OutputQueue {
    #[cfg(feature = "test-support")]
    pub fn replay_probe(&self) -> ReplayAdmissionProbe {
        ReplayAdmissionProbe {
            requested: self.replay_requests.clone(),
            changed: self.replay_changed.clone(),
            queues: self.inner.clone(),
        }
    }

    fn queue_mut(queues: &mut Queues, lane: OutputLane) -> &mut VecDeque<QueuedOutput> {
        match lane {
            OutputLane::Control => &mut queues.control,
            OutputLane::Chat => &mut queues.chat,
            OutputLane::Bulk => &mut queues.bulk,
            OutputLane::Replay => &mut queues.replay,
            OutputLane::Audio => &mut queues.audio,
        }
    }

    fn queue(queues: &Queues, lane: OutputLane) -> &VecDeque<QueuedOutput> {
        match lane {
            OutputLane::Control => &queues.control,
            OutputLane::Chat => &queues.chat,
            OutputLane::Bulk => &queues.bulk,
            OutputLane::Replay => &queues.replay,
            OutputLane::Audio => &queues.audio,
        }
    }

    fn eligible(queues: &Queues, candidate: &QueuedOutput) -> bool {
        candidate
            .prerequisites
            .iter()
            .all(|token| !queues.pending_tokens.contains_key(token))
    }

    fn lane_bytes(queues: &Queues, lane: OutputLane) -> usize {
        match lane {
            OutputLane::Control => queues.control_bytes,
            OutputLane::Chat => queues.chat_bytes,
            OutputLane::Bulk => queues.bulk_bytes,
            OutputLane::Audio | OutputLane::Replay => 0,
        }
    }
    fn add_lane_bytes(queues: &mut Queues, lane: OutputLane, bytes: usize) {
        match lane {
            OutputLane::Control => queues.control_bytes += bytes,
            OutputLane::Chat => queues.chat_bytes += bytes,
            OutputLane::Bulk => queues.bulk_bytes += bytes,
            OutputLane::Audio | OutputLane::Replay => {}
        }
    }
    fn account_removal(queues: &mut Queues, item: &QueuedOutput) {
        let envelope = &item.frame.envelope;
        if envelope.kind == FrameKind::AgentActivityStats
            && let Some(count) = queues.pending_mobile_stats.get_mut(&envelope.stream)
        {
            *count -= 1;
            if *count == 0 {
                queues.pending_mobile_stats.remove(&envelope.stream);
            }
        }
        match item.lane {
            OutputLane::Control => {
                queues.control_bytes = queues.control_bytes.saturating_sub(item.bytes)
            }
            OutputLane::Chat => queues.chat_bytes = queues.chat_bytes.saturating_sub(item.bytes),
            OutputLane::Bulk => queues.bulk_bytes = queues.bulk_bytes.saturating_sub(item.bytes),
            OutputLane::Audio | OutputLane::Replay => {}
        }
    }
    fn pop_lane(queues: &mut Queues, lane: OutputLane) -> Option<QueuedOutput> {
        let mut earlier_closure = false;
        let position = Self::queue(queues, lane).iter().position(|candidate| {
            if candidate.frame.envelope.kind == FrameKind::AgentClosed {
                // Preserve host post-order without copying bootstrap tokens:
                // only the first queued closure may become eligible, while
                // non-closure frames can still drain its prerequisites.
                if earlier_closure {
                    return false;
                }
                earlier_closure = true;
            }
            Self::eligible(queues, candidate)
        });
        if let Some(position) = position {
            let queue = Self::queue(queues, lane);
            if queue[position].frame.envelope.kind == FrameKind::AgentClosed {
                let blocked_closures = queue
                    .iter()
                    .take(position)
                    .filter(|item| item.frame.envelope.kind == FrameKind::AgentClosed)
                    .count();
                if blocked_closures != 0 {
                    tracing::warn!(
                        blocked_closures,
                        ?lane,
                        "agent closure overtook earlier blocked closures"
                    );
                }
            }
        }
        let item = position.and_then(|position| Self::queue_mut(queues, lane).remove(position));
        if let Some(item) = &item {
            if item.frame.envelope.kind == FrameKind::AgentClosed {
                let payload: protocol::AgentClosedPayload = item
                    .frame
                    .envelope
                    .parse_payload()
                    .expect("server emitted invalid AgentClosed payload");
                let prefix = format!("/agent/{}/", payload.agent_id);
                let pending_bootstraps = queues
                    .pending_tokens
                    .keys()
                    .filter(|token| {
                        matches!(token, SchedulerToken::Bootstrapped(path) if path.0.starts_with(&prefix))
                    })
                    .count();
                if pending_bootstraps != 0 {
                    tracing::error!(
                        pending_bootstraps,
                        "agent closure overtook pending bootstrap delivery"
                    );
                }
                debug_assert_eq!(
                    pending_bootstraps, 0,
                    "agent closure must follow pending bootstrap delivery"
                );
            }
            if lane == OutputLane::Audio {
                queues.audio_packets = queues.audio_packets.saturating_sub(item.audio_packets)
            } else {
                Self::account_removal(queues, item)
            }
        }
        item
    }

    pub fn try_push(&self, mut output: QueuedOutput) -> Result<(), StreamClosed> {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        if queues.closed || queues.fatal_overflow {
            return Err(StreamClosed);
        }
        if output.frame.envelope.kind == FrameKind::AgentClosed {
            let mut payload: protocol::AgentClosedPayload = output
                .frame
                .envelope
                .parse_payload()
                .map_err(|_| StreamClosed)?;
            let prefix = format!("/agent/{}/", payload.agent_id);
            let cancelled: Vec<_> = queues
                .waiting_bootstraps
                .keys()
                .filter(|path| path.0.starts_with(&prefix))
                .cloned()
                .collect();
            for path in &cancelled {
                if let Some(cancelled) = queues.waiting_bootstraps.remove(path) {
                    cancelled.cancel();
                }
                queues
                    .pending_tokens
                    .remove(&SchedulerToken::Bootstrapped(path.clone()));
            }
            payload.cancelled_bootstraps = cancelled;
            output.frame.envelope.payload =
                serde_json::to_value(payload).map_err(|_| StreamClosed)?;
            output.bytes = serde_json::to_vec(&output.frame.envelope)
                .map_err(|_| StreamClosed)?
                .len();
        }
        if output.lane == OutputLane::Audio {
            while queues.audio_packets + output.audio_packets > AUDIO_PACKET_LIMIT {
                let Some(dropped) = queues.audio.pop_front() else {
                    break;
                };
                queues.audio_packets = queues.audio_packets.saturating_sub(dropped.audio_packets);
                self.dropped_audio_packets
                    .fetch_add(dropped.audio_packets as u64, Ordering::Relaxed);
                self.dropped_audio_bytes
                    .fetch_add(dropped.frame.binary.len() as u64, Ordering::Relaxed);
            }
            if output.audio_packets > AUDIO_PACKET_LIMIT {
                self.dropped_audio_packets
                    .fetch_add(output.audio_packets as u64, Ordering::Relaxed);
                self.dropped_audio_bytes
                    .fetch_add(output.frame.binary.len() as u64, Ordering::Relaxed);
                return Err(StreamClosed);
            }
            queues.audio_packets += output.audio_packets;
            self.audio_high_water_packets
                .fetch_max(queues.audio_packets as u64, Ordering::Relaxed);
            queues.audio.push_back(output);
            drop(queues);
            self.ready.notify_one();
            return Ok(());
        }
        // Keep the first pending snapshot in place so continuous streaming
        // cannot postpone it forever. Only the newer, unsent tail is superseded.
        let envelope = &output.frame.envelope;
        let mobile_stats = self.mobile && envelope.kind == FrameKind::AgentActivityStats;
        if mobile_stats && queues.pending_mobile_stats.get(&envelope.stream) == Some(&2) {
            let stale = queues
                .chat
                .iter()
                .rposition(|item| {
                    item.frame.envelope.kind == FrameKind::AgentActivityStats
                        && item.frame.envelope.stream == envelope.stream
                })
                .and_then(|index| queues.chat.remove(index))
                .expect("counted mobile stats must be in the chat queue");
            Self::account_removal(&mut queues, &stale);
        }
        let (limit, byte_limit) = match output.lane {
            OutputLane::Control | OutputLane::Chat | OutputLane::Bulk => (None, LANE_BYTE_LIMIT),
            // A ready actor acquires a slot before constructing its snapshot.
            // Its separate window cannot consume ordinary bulk/control capacity.
            OutputLane::Replay => (Some(2), protocol::framing::MAX_LOGICAL_HEADER),
            OutputLane::Audio => unreachable!(),
        };
        if Self::lane_bytes(&queues, output.lane).saturating_add(output.bytes) > byte_limit {
            tracing::warn!(stream = %output.frame.envelope.stream, kind = %output.frame.envelope.kind,
                lane = ?output.lane, frame_bytes = output.bytes,
                queued_bytes = Self::lane_bytes(&queues, output.lane), byte_limit,
                "closing connection after output byte limit exceeded");
            if output.lane == OutputLane::Control {
                queues.fatal_overflow = true;
            } else {
                queues.closed = true;
            }
            self.replay_capacity.close();
            self.closed.cancel();
            self.ready.notify_waiters();
            return Err(StreamClosed);
        }
        let lane = output.lane;
        let bytes = output.bytes;
        if let Some(limit) = limit
            && Self::queue(&queues, lane).len() >= limit
        {
            tracing::warn!(stream = %output.frame.envelope.stream, kind = %output.frame.envelope.kind,
                ?lane, limit, "closing connection after output frame limit exceeded");
            if lane == OutputLane::Control {
                queues.fatal_overflow = true;
            } else {
                queues.closed = true;
            }
            self.replay_capacity.close();
            self.closed.cancel();
            self.ready.notify_waiters();
            return Err(StreamClosed);
        }
        if output.frame.envelope.kind == FrameKind::AgentClosed {
            let payload: protocol::AgentClosedPayload = output
                .frame
                .envelope
                .parse_payload()
                .expect("server emitted invalid AgentClosed payload");
            let prefix = format!("/agent/{}/", payload.agent_id);
            // Closing an actor flushes its bootstrap before acknowledging close,
            // but the chat lane can otherwise overtake that queued bulk frame.
            output.prerequisites.extend(
                queues
                    .pending_tokens
                    .keys()
                    .filter(|token| {
                        matches!(token, SchedulerToken::Bootstrapped(path) if path.0.starts_with(&prefix))
                    })
                    .cloned(),
            );
        }
        let registered = output.frame.envelope.kind == FrameKind::AgentBootstrap
            && queues
                .waiting_bootstraps
                .remove(&output.frame.envelope.stream)
                .is_some();
        for token in &output.completions {
            if registered
                && *token == SchedulerToken::Bootstrapped(output.frame.envelope.stream.clone())
            {
                continue;
            }
            *queues.pending_tokens.entry(token.clone()).or_default() += 1;
        }
        if mobile_stats {
            *queues
                .pending_mobile_stats
                .entry(envelope.stream.clone())
                .or_default() += 1;
        }
        Self::queue_mut(&mut queues, lane).push_back(output);
        Self::add_lane_bytes(&mut queues, lane, bytes);
        drop(queues);
        self.ready.notify_one();
        Ok(())
    }

    pub fn complete(&self, output: &QueuedOutput) {
        self.complete_tokens(&output.completions);
    }

    pub fn complete_tokens(&self, completions: &[SchedulerToken]) {
        if completions.is_empty() {
            return;
        }
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        for token in completions {
            let remove = if let Some(count) = queues.pending_tokens.get_mut(token) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
            if remove {
                queues.pending_tokens.remove(token);
            }
        }
        drop(queues);
        self.ready.notify_waiters();
    }

    pub async fn pop(&self) -> Result<Option<QueuedOutput>, StreamClosed> {
        loop {
            let notified = self.ready.notified();
            {
                let mut queues = self.inner.lock().expect("output queue lock poisoned");
                if queues.fatal_overflow {
                    return Err(StreamClosed);
                }
                let item = Self::pop_fair(&mut queues, true);
                if item.is_some() {
                    return Ok(item);
                }
                if queues.closed {
                    return Ok(None);
                }
            }
            notified.await;
        }
    }

    pub fn try_pop_urgent(
        &self,
        include_audio: bool,
    ) -> Result<Option<QueuedOutput>, StreamClosed> {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        if queues.fatal_overflow {
            return Err(StreamClosed);
        }
        if let Some(item) = Self::pop_lane(&mut queues, OutputLane::Control) {
            return Ok(Some(item));
        }
        Ok(include_audio
            .then(|| Self::pop_lane(&mut queues, OutputLane::Audio))
            .flatten())
    }

    fn try_pop(&self) -> Result<Option<QueuedOutput>, StreamClosed> {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        if queues.fatal_overflow {
            return Err(StreamClosed);
        }
        Ok(Self::pop_fair(&mut queues, true))
    }

    fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .expect("output queue lock poisoned")
            .closed
    }

    fn add_stream(&self) {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        queues.streams = queues.streams.saturating_add(1);
    }

    fn set_close_on_no_streams(&self) {
        self.inner
            .lock()
            .expect("output queue lock poisoned")
            .close_on_no_streams = true;
    }

    fn remove_stream(&self) {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        queues.streams = queues.streams.saturating_sub(1);
        if queues.streams == 0 && queues.close_on_no_streams {
            queues.closed = true;
            self.closed.cancel();
            self.replay_capacity.close();
            drop(queues);
            self.ready.notify_waiters();
        }
    }

    fn pop_fair(queues: &mut Queues, include_bulk: bool) -> Option<QueuedOutput> {
        if let Some(item) = Self::pop_lane(queues, OutputLane::Control) {
            return Some(item);
        }
        if queues.audio_streak >= 8 {
            let lower = Self::pop_lower(queues, include_bulk);
            if lower.is_some() {
                queues.audio_streak = 0;
                queues.prefer_bulk = !queues.prefer_bulk;
                return lower;
            }
        }
        if let Some(item) = Self::pop_lane(queues, OutputLane::Audio) {
            queues.audio_streak = queues.audio_streak.saturating_add(1);
            return Some(item);
        }
        let lower = Self::pop_lower(queues, include_bulk);
        if lower.is_some() {
            queues.audio_streak = 0;
            queues.prefer_bulk = !queues.prefer_bulk
        }
        lower
    }

    fn pop_bulk(queues: &mut Queues) -> Option<QueuedOutput> {
        let (first, second) = if queues.prefer_replay {
            (OutputLane::Replay, OutputLane::Bulk)
        } else {
            (OutputLane::Bulk, OutputLane::Replay)
        };
        let output = Self::pop_lane(queues, first).or_else(|| Self::pop_lane(queues, second));
        if output.is_some() {
            queues.prefer_replay = !queues.prefer_replay;
        }
        output
    }

    fn pop_lower(queues: &mut Queues, include_bulk: bool) -> Option<QueuedOutput> {
        if queues.prefer_bulk && include_bulk {
            if let Some(item) = Self::pop_bulk(queues) {
                return Some(item);
            }
            return Self::pop_lane(queues, OutputLane::Chat);
        }
        if let Some(item) = Self::pop_lane(queues, OutputLane::Chat) {
            return Some(item);
        }
        if include_bulk {
            Self::pop_bulk(queues)
        } else {
            None
        }
    }

    pub fn discard_voice_audio(
        &self,
        session_id: &protocol::VoiceSessionId,
        generation: u64,
    ) -> (u64, u64) {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        let mut dropped_packets = 0u64;
        let mut dropped_bytes = 0u64;
        let audio = std::mem::take(&mut queues.audio);
        queues.audio = audio
            .into_iter()
            .filter(|item| {
                let stale = item
                    .frame
                    .envelope
                    .parse_payload::<VoiceAudioPayload>()
                    .is_ok_and(|payload| {
                        payload.session_id == *session_id && payload.generation == generation
                    });
                if stale {
                    dropped_packets += item.audio_packets as u64;
                    dropped_bytes += item.frame.binary.len() as u64;
                    queues.audio_packets = queues.audio_packets.saturating_sub(item.audio_packets);
                }
                !stale
            })
            .collect();
        (dropped_packets, dropped_bytes)
    }

    pub fn close(&self) {
        let mut queues = self.inner.lock().expect("output queue lock poisoned");
        queues.closed = true;
        self.replay_capacity.close();
        self.closed.cancel();
        queues.audio.clear();
        queues.audio_packets = 0;
        drop(queues);
        self.ready.notify_waiters();
    }

    pub fn record_written(&self) {
        self.records_written.fetch_add(1, Ordering::Relaxed);
    }
    pub fn records_written(&self) -> u64 {
        self.records_written.load(Ordering::Relaxed)
    }
    pub fn audio_metrics(&self) -> (u64, u64, u8) {
        (
            self.dropped_audio_packets.load(Ordering::Relaxed),
            self.dropped_audio_bytes.load(Ordering::Relaxed),
            self.audio_high_water_packets
                .load(Ordering::Relaxed)
                .min(u64::from(u8::MAX)) as u8,
        )
    }
}

#[derive(Debug)]
pub(crate) struct Stream {
    path: StreamPath,
    queue: OutputQueue,
    bootstrap_admission: Option<OwnedSemaphorePermit>,
    bootstrap_cancelled: Option<tokio_util::sync::CancellationToken>,
    #[cfg(feature = "test-support")]
    replay_recorded: bool,
}

impl Stream {
    pub fn register_bootstrap(&mut self) {
        if self.bootstrap_cancelled.is_some() {
            return;
        }
        let mut queues = self.queue.inner.lock().expect("output queue lock poisoned");
        let cancelled = tokio_util::sync::CancellationToken::new();
        queues
            .waiting_bootstraps
            .insert(self.path.clone(), cancelled.clone());
        *queues
            .pending_tokens
            .entry(SchedulerToken::Bootstrapped(self.path.clone()))
            .or_default() += 1;
        self.bootstrap_cancelled = Some(cancelled);
    }

    pub async fn closed(&self) {
        match &self.bootstrap_cancelled {
            Some(cancelled) => tokio::select! {
                _ = self.queue.closed.cancelled() => {},
                _ = cancelled.cancelled() => {},
            },
            None => self.queue.closed.cancelled().await,
        }
    }

    #[cfg(feature = "test-support")]
    pub fn record_replay_request(&mut self) {
        if !self.replay_recorded {
            self.replay_recorded = true;
            self.queue.replay_requests.fetch_add(1, Ordering::Release);
            self.queue.replay_changed.notify_waiters();
        }
    }

    pub fn close(&self) {
        self.queue.close();
    }

    pub fn new(path: StreamPath, queue: OutputQueue) -> Self {
        queue.add_stream();
        Self {
            path,
            queue,
            bootstrap_admission: None,
            bootstrap_cancelled: None,
            #[cfg(feature = "test-support")]
            replay_recorded: false,
        }
    }

    pub fn try_reserve_bootstrap(&mut self) -> Result<bool, StreamClosed> {
        if self.bootstrap_admission.is_some() {
            return Ok(true);
        }
        match self.queue.replay_capacity.clone().try_acquire_owned() {
            Ok(admission) => {
                self.bootstrap_admission = Some(admission);
                Ok(true)
            }
            Err(tokio::sync::TryAcquireError::Closed) => Err(StreamClosed),
            Err(tokio::sync::TryAcquireError::NoPermits) => Ok(false),
        }
    }

    pub async fn reserve_bootstrap(&mut self) -> Result<(), StreamClosed> {
        if self.try_reserve_bootstrap()? {
            return Ok(());
        }
        #[cfg(feature = "test-support")]
        self.record_replay_request();
        let admission = tokio::select! {
            admission = self.queue.replay_capacity.clone().acquire_owned() => admission.map_err(|_| StreamClosed)?,
            () = self.closed() => return Err(StreamClosed),
        };
        self.bootstrap_admission = Some(admission);
        Ok(())
    }

    pub fn send_bootstrap(&mut self, payload: serde_json::Value) -> Result<(), StreamClosed> {
        if self
            .bootstrap_cancelled
            .as_ref()
            .is_some_and(|cancelled| cancelled.is_cancelled())
        {
            return Err(StreamClosed);
        }
        let admission = self.bootstrap_admission.take().map(Arc::new);
        self.send_frame_with_admission(FrameKind::AgentBootstrap, payload, Vec::new(), admission)
    }

    pub fn with_path(&self, path: StreamPath) -> Self {
        Self::new(path, self.queue.clone())
    }
    pub fn path(&self) -> &StreamPath {
        &self.path
    }
    pub fn discard_voice_audio(
        &self,
        session_id: &protocol::VoiceSessionId,
        generation: u64,
    ) -> (u64, u64) {
        self.queue.discard_voice_audio(session_id, generation)
    }
    pub fn audio_metrics(&self) -> (u64, u64, u8) {
        self.queue.audio_metrics()
    }

    pub fn send_value(
        &self,
        kind: FrameKind,
        payload: serde_json::Value,
    ) -> Result<(), StreamClosed> {
        self.send_frame(kind, payload, Vec::new())
    }

    pub fn send_binary(
        &self,
        kind: FrameKind,
        payload: serde_json::Value,
        binary: Vec<u8>,
    ) -> Result<(), StreamClosed> {
        self.send_frame(kind, payload, binary)
    }

    fn send_frame(
        &self,
        kind: FrameKind,
        payload: serde_json::Value,
        binary: Vec<u8>,
    ) -> Result<(), StreamClosed> {
        self.send_frame_with_admission(kind, payload, binary, None)
    }

    fn send_frame_with_admission(
        &self,
        kind: FrameKind,
        payload: serde_json::Value,
        binary: Vec<u8>,
        admission: Option<Arc<OwnedSemaphorePermit>>,
    ) -> Result<(), StreamClosed> {
        let envelope = Envelope {
            stream: self.path.clone(),
            kind,
            seq: 0,
            payload,
        };
        let lane = if admission.is_some() {
            OutputLane::Replay
        } else {
            classify_envelope(&envelope)
        };
        let audio_packets = if lane == OutputLane::Audio {
            let audio = envelope
                .parse_payload::<VoiceAudioPayload>()
                .map_err(|_| StreamClosed)?;
            audio
                .validate_body(binary.len())
                .map_err(|_| StreamClosed)?;
            if audio.direction != protocol::VoiceDirection::Output {
                return Err(StreamClosed);
            }
            audio.packet_lengths.len()
        } else {
            0
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|_| StreamClosed)?
            .len()
            .saturating_add(binary.len());
        let (prerequisites, completions) = scheduler_metadata(&envelope);
        self.queue.try_push(QueuedOutput {
            frame: ProtocolFrame { envelope, binary },
            lane,
            audio_packets,
            bytes,
            admission,
            prerequisites,
            completions,
        })
    }
}

fn classify_envelope(envelope: &Envelope) -> OutputLane {
    if envelope.kind == FrameKind::AgentCompactNotify
        && envelope
            .parse_payload::<protocol::AgentCompactNotifyPayload>()
            .is_ok_and(|payload| payload.status == protocol::AgentCompactStatus::Completed)
    {
        return OutputLane::Chat;
    }
    if envelope.kind == FrameKind::AgentError
        && envelope
            .parse_payload::<protocol::AgentErrorPayload>()
            .is_ok_and(|payload| payload.fatal)
    {
        return OutputLane::Chat;
    }
    classify(envelope.kind)
}

fn scheduler_metadata(envelope: &Envelope) -> (Vec<SchedulerToken>, Vec<SchedulerToken>) {
    let stream = envelope.stream.clone();
    let is_bootstrap = matches!(
        envelope.kind,
        FrameKind::HostBootstrap
            | FrameKind::AgentBootstrap
            | FrameKind::ProjectBootstrap
            | FrameKind::ReviewBootstrap
            | FrameKind::BrowseBootstrap
            | FrameKind::TerminalBootstrap
    );
    let mut prerequisites = Vec::new();
    if let Some(parent) = envelope.stream.spawn_parent() {
        prerequisites.push(SchedulerToken::Bootstrapped(parent));
    } else if envelope.stream.0.starts_with("/host/") && !is_bootstrap {
        prerequisites.push(SchedulerToken::Bootstrapped(stream.clone()));
    } else if envelope.stream.0.starts_with("/agent/")
        || envelope.stream.0.starts_with("/terminal/")
    {
        prerequisites.push(SchedulerToken::Registered(stream.clone()));
        if !is_bootstrap {
            prerequisites.push(SchedulerToken::Bootstrapped(stream.clone()));
        }
    } else if (envelope.stream.0.starts_with("/project/")
        || envelope.stream.0.starts_with("/review/")
        || envelope.stream.0.starts_with("/browse/"))
        && !is_bootstrap
    {
        prerequisites.push(SchedulerToken::Bootstrapped(stream.clone()));
    }
    let mut completions = Vec::new();
    if is_bootstrap {
        completions.push(SchedulerToken::Bootstrapped(stream));
    }
    if envelope.kind == FrameKind::HostBootstrap
        && let Some(agents) = envelope
            .payload
            .get("agents")
            .and_then(serde_json::Value::as_array)
    {
        completions.extend(agents.iter().filter_map(|agent| {
            agent
                .get("instance_stream")
                .and_then(serde_json::Value::as_str)
                .map(|path| SchedulerToken::Registered(StreamPath(path.to_owned())))
        }));
    }
    let registration_path = match envelope.kind {
        FrameKind::NewAgent => envelope.payload.get("instance_stream"),
        FrameKind::NewTerminal => envelope.payload.get("stream"),
        _ => None,
    };
    if let Some(path) = registration_path.and_then(serde_json::Value::as_str) {
        completions.push(SchedulerToken::Registered(StreamPath(path.to_owned())));
    }
    (prerequisites, completions)
}

impl Clone for Stream {
    fn clone(&self) -> Self {
        self.queue.add_stream();
        Self {
            path: self.path.clone(),
            queue: self.queue.clone(),
            bootstrap_admission: None,
            bootstrap_cancelled: self.bootstrap_cancelled.clone(),
            #[cfg(feature = "test-support")]
            replay_recorded: self.replay_recorded,
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.queue.remove_stream();
    }
}

pub(crate) fn classify(kind: FrameKind) -> OutputLane {
    match kind {
        FrameKind::VoiceAudio => OutputLane::Audio,
        FrameKind::ChatEvent
        | FrameKind::AgentActivitySummary
        | FrameKind::AgentActivityStats
        | FrameKind::AgentActivityChanged
        | FrameKind::AgentTydePermissionsChanged
        | FrameKind::AgentOwnerChanged
        | FrameKind::AgentParentChanged
        | FrameKind::AgentBackgroundWorkNotify
        | FrameKind::AgentTurnStateNotify
        | FrameKind::TaskTokenUsage
        | FrameKind::QueuedMessages
        | FrameKind::SessionList
        | FrameKind::SessionSummaryCountUpdated
        | FrameKind::ProjectNotify
        | FrameKind::ProjectOperation
        | FrameKind::CustomAgentNotify
        | FrameKind::SteeringNotify
        | FrameKind::SkillNotify
        | FrameKind::McpServerNotify
        | FrameKind::SwarmNotify
        | FrameKind::SwarmDraftNotify
        | FrameKind::SwarmPostNotify
        | FrameKind::TeamNotify
        | FrameKind::TeamsStoreStatusNotify
        | FrameKind::AgentRestorationStatus
        | FrameKind::TeamMemberNotify
        | FrameKind::TeamMemberBindingNotify
        | FrameKind::TeamCompactNotify
        | FrameKind::TeamContextCompactionNotify
        | FrameKind::TeamPresetCatalogNotify
        | FrameKind::TeamDraftNotify
        | FrameKind::TeamMemberShuffleSuggestionNotify
        | FrameKind::ReviewEvent
        | FrameKind::ProjectEvent
        | FrameKind::WorkflowNotify
        | FrameKind::WorkflowRunNotify
        | FrameKind::AgentClosed => OutputLane::Chat,
        FrameKind::SwarmBoardNotify
        | FrameKind::SwarmImageNotify
        | FrameKind::SwarmThreadNotify
        | FrameKind::ProjectGitDiff
        | FrameKind::ProjectGitStatus
        | FrameKind::ProjectFileContents
        | FrameKind::ProjectFileViewState
        | FrameKind::ProjectFileList
        | FrameKind::ProjectSearchResults
        | FrameKind::ProjectSearchComplete
        | FrameKind::CodeIntelOverview
        | FrameKind::CodeIntelStatus
        | FrameKind::CodeIntelFileModel
        | FrameKind::CodeIntelDiagnostics
        | FrameKind::CodeIntelHoverResult
        | FrameKind::CodeIntelNavigateResult
        | FrameKind::CodeIntelReferencesResults
        | FrameKind::CodeIntelReferencesComplete
        | FrameKind::ProjectGitCommitResult
        | FrameKind::SessionHistory
        | FrameKind::TerminalOutput
        | FrameKind::HostBrowseEntries
        | FrameKind::BackendConfigSchemas
        | FrameKind::BackendConfigSnapshots
        | FrameKind::SessionSchemas
        | FrameKind::SessionSettings
        | FrameKind::LaunchProfileCatalogNotify
        | FrameKind::SelfImprovementNotify
        | FrameKind::HostBootstrap
        | FrameKind::AgentBootstrap
        | FrameKind::ProjectBootstrap
        | FrameKind::ReviewBootstrap
        | FrameKind::BrowseBootstrap
        | FrameKind::TerminalBootstrap => OutputLane::Bulk,
        FrameKind::Hello
        | FrameKind::Welcome
        | FrameKind::Reject
        | FrameKind::HumanInput
        | FrameKind::HumanInputStatus
        | FrameKind::SelfImprovementAction
        | FrameKind::SettingsWrite
        | FrameKind::BackendNativeSettingsWrite
        | FrameKind::InvokeSettingsAction
        | FrameKind::SettingsRecordWrite
        | FrameKind::SettingsRecordWriteResult
        | FrameKind::SettingsWriteResult
        | FrameKind::SetAgentsViewPreferences
        | FrameKind::SetAgentsSmartViews
        | FrameKind::SetAgentTags
        | FrameKind::SetAgentPins
        | FrameKind::SetAgentGroups
        | FrameKind::SpawnAgent
        | FrameKind::LoadAgent
        | FrameKind::FetchSessionHistory
        | FrameKind::ListSessions
        | FrameKind::DeleteSession
        | FrameKind::SendMessage
        | FrameKind::SteerMessage
        | FrameKind::GoalControl
        | FrameKind::EditQueuedMessage
        | FrameKind::CancelQueuedMessage
        | FrameKind::CancelBackgroundTask
        | FrameKind::SendQueuedMessageNow
        | FrameKind::SetAgentName
        | FrameKind::DenyAgentTydePermissionRequest
        | FrameKind::AgentTydePermissionRequestChanged
        | FrameKind::SetAgentTydePermissions
        | FrameKind::ProfileCommand
        | FrameKind::ProfilesState
        | FrameKind::AgentLanes
        | FrameKind::AgentCompact
        | FrameKind::SwitchAgentBackend
        | FrameKind::ResetTaskUsage
        | FrameKind::Interrupt
        | FrameKind::CloseAgent
        | FrameKind::BackendSetupRefresh
        | FrameKind::RunBackendSetup
        | FrameKind::ProjectCreate
        | FrameKind::AgentMove
        | FrameKind::ProjectRename
        | FrameKind::ProjectReorder
        | FrameKind::ProjectAddRoot
        | FrameKind::ProjectDeleteRoot
        | FrameKind::ProjectDelete
        | FrameKind::WorkbenchCreate
        | FrameKind::WorkbenchRemove
        | FrameKind::WorkbenchRecover
        | FrameKind::CustomAgentUpsert
        | FrameKind::CustomAgentDelete
        | FrameKind::SteeringUpsert
        | FrameKind::SteeringDelete
        | FrameKind::SkillRefresh
        | FrameKind::BackendSettingsRefresh
        | FrameKind::BackendCapacityRefresh
        | FrameKind::McpServerUpsert
        | FrameKind::McpServerDelete
        | FrameKind::TeamCreate
        | FrameKind::TeamRename
        | FrameKind::TeamDelete
        | FrameKind::TeamsStoreReset
        | FrameKind::TeamSetManager
        | FrameKind::TeamMemberCreate
        | FrameKind::TeamMemberUpdate
        | FrameKind::TeamMemberDelete
        | FrameKind::TeamMemberActivate
        | FrameKind::TeamCompact
        | FrameKind::TeamMemberShuffle
        | FrameKind::TeamDraftCreate
        | FrameKind::TeamDraftUpdate
        | FrameKind::TeamDraftShuffle
        | FrameKind::TeamDraftApplyTemplate
        | FrameKind::TeamDraftCommit
        | FrameKind::TeamDraftDiscard
        | FrameKind::ProjectReadDiff
        | FrameKind::ProjectReadFile
        | FrameKind::ProjectOpenPath
        | FrameKind::ProjectSearch
        | FrameKind::ProjectSearchCancel
        | FrameKind::ProjectAccessed
        | FrameKind::CodeIntelSubscribeFile
        | FrameKind::CodeIntelUnsubscribeFile
        | FrameKind::CodeIntelSetVisibleRange
        | FrameKind::CodeIntelHover
        | FrameKind::CodeIntelNavigate
        | FrameKind::CodeIntelFindReferences
        | FrameKind::CodeIntelCancelReferences
        | FrameKind::ProjectStageFile
        | FrameKind::ProjectStageHunk
        | FrameKind::ProjectUnstageFiles
        | FrameKind::ProjectDiscardFile
        | FrameKind::ProjectGitCommit
        | FrameKind::ProjectFileView
        | FrameKind::HostBrowseStart
        | FrameKind::HostBrowseList
        | FrameKind::HostBrowseClose
        | FrameKind::TerminalCreate
        | FrameKind::TerminalSend
        | FrameKind::TerminalResize
        | FrameKind::TerminalClose
        | FrameKind::MobilePairingStart
        | FrameKind::MobilePairingCancel
        | FrameKind::MobileDeviceRevoke
        | FrameKind::MobileDeviceRename
        | FrameKind::MobilePushSubscribe
        | FrameKind::MobilePushUnsubscribe
        | FrameKind::ClientError
        | FrameKind::Heartbeat
        | FrameKind::VoiceStart
        | FrameKind::VoiceInputEnd
        | FrameKind::VoiceInterrupt
        | FrameKind::VoiceStop
        | FrameKind::SetSessionSettings
        | FrameKind::TriggerWorkflow
        | FrameKind::CancelWorkflow
        | FrameKind::WorkflowRefresh
        | FrameKind::HostSettings
        | FrameKind::AgentsViewPreferencesNotify
        | FrameKind::BackendSetup
        | FrameKind::NewAgent
        | FrameKind::AgentStart
        | FrameKind::AgentMoveResult
        | FrameKind::AgentProjectChanged
        | FrameKind::AgentRenamed
        | FrameKind::AgentCompactNotify
        | FrameKind::ContextCompactionNotify
        | FrameKind::ContextCompactionCapability
        | FrameKind::AgentError
        | FrameKind::CodeIntelError
        | FrameKind::NewTerminal
        | FrameKind::TerminalStart
        | FrameKind::TerminalExit
        | FrameKind::TerminalError
        | FrameKind::HostBrowseOpened
        | FrameKind::HostBrowseError
        | FrameKind::HostBrowseSubmit
        | FrameKind::HostBrowseOperation
        | FrameKind::SwarmCommand
        | FrameKind::SwarmErrorNotify
        | FrameKind::CommandError
        | FrameKind::BackendCapacity
        | FrameKind::MobileAccessState
        | FrameKind::MobilePairingOffer
        | FrameKind::ReviewCreate
        | FrameKind::ReviewAction
        | FrameKind::ReviewSubscribe
        | FrameKind::HeartbeatAck
        | FrameKind::VoiceCapabilities
        | FrameKind::VoiceAccepted
        | FrameKind::VoiceTranscript
        | FrameKind::VoiceState
        | FrameKind::VoiceOutput
        | FrameKind::BoardCommand
        | FrameKind::BoardState
        | FrameKind::BoardError
        | FrameKind::DotsCommand
        | FrameKind::DotsState
        | FrameKind::TychatCommand
        | FrameKind::TychatState
        | FrameKind::VoiceError => OutputLane::Control,
    }
}
