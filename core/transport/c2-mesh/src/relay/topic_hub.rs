//! Registration-scoped shared upstream subscriptions for relay topics.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::{
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::Response,
};
use bytes::Buf;
use c2_config::CallMetadata;
use c2_error::{C2Error, ErrorCode};
use c2_ipc::{IpcForwardTopic, IpcTopicSynchronizer, RouteBinding};
use c2_mem::{DomainBudget, OperationPermit};
use c2_wire::rpc::{CancelCause, WireLagPolicy, WireSubscribeOptions, WireTopicStart};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::compression::{self, BudgetedZstdEncoder};
use super::conn_pool::UpstreamLease;
use super::forwarding::StreamCancellation;
use super::state::RelayState;
use super::stream_control::ResponseStreamControl;
use super::topic_remote::{
    HttpTopicUpstream, HubUpstreamRecord, RemoteConfirm, isolates_hub, open_remote_upstream,
};
use super::types::{RouteEntry, local_route_matches};
use c2_http::http_wire::{TOPIC_ADMISSION_REQUIRED_HEADER, TOPIC_HEAD_SEQ_HEADER};
use c2_http::topic_wire::{self, RecordKind, Status, Terminal};

/// One hub serves exactly one registration of one topic. A local scope names
/// the source registration this relay itself hosts; a remote scope names the
/// origin relay's registration as this relay's route table observed it.
#[derive(Clone, Debug, Hash, Eq, PartialEq)]
enum HubScope {
    Local {
        instance: String,
        route_uid: String,
    },
    Remote {
        relay_id: String,
        route: String,
        registered_at: u64,
    },
}

impl HubScope {
    fn local(route: &RouteEntry) -> Result<Self, C2Error> {
        Ok(Self::Local {
            instance: route.server_instance_id.clone().ok_or_else(|| {
                C2Error::new(
                    ErrorCode::ResourceUnavailable,
                    "local route has no server identity",
                )
            })?,
            route_uid: route.route_uid.clone().ok_or_else(|| {
                C2Error::new(
                    ErrorCode::ResourceUnavailable,
                    "local route has no registration identity",
                )
            })?,
        })
    }

    fn remote(entry: &RouteEntry) -> Self {
        Self::Remote {
            relay_id: entry.relay_id.clone(),
            route: entry.name.clone(),
            registered_at: entry.registered_at.to_bits(),
        }
    }
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct HubKey {
    scope: HubScope,
    topic: String,
}

#[derive(Default)]
pub(crate) struct TopicHubTable {
    hubs: Mutex<HashMap<HubKey, Weak<Hub>>>,
    budget_changed: Arc<Notify>,
    file_segments: Arc<AtomicUsize>,
    latest_budgets: Arc<LatestBudgets>,
}

#[derive(Default)]
struct LatestBudgets {
    totals: Mutex<(u64, u64)>,
    codec_bytes: AtomicU64,
}

/// Topic codec reservations can live for the entire subscription. Track them
/// separately from transient frame memory so frame admission never waits for
/// capacity that the same active topic needs in order to make progress.
pub(super) struct TopicCodecHold {
    ledger: Arc<LatestBudgets>,
    changed: Arc<Notify>,
    bytes: u64,
}

#[derive(Clone)]
pub(crate) struct TopicCodecTracker {
    ledger: Arc<LatestBudgets>,
    changed: Arc<Notify>,
}

impl TopicCodecTracker {
    pub(super) fn track(&self, bytes: u64) -> Option<Arc<TopicCodecHold>> {
        self.ledger
            .codec_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes)
            })
            .ok()?;
        self.changed.notify_waiters();
        self.changed.notify_one();
        Some(Arc::new(TopicCodecHold {
            ledger: self.ledger.clone(),
            changed: self.changed.clone(),
            bytes,
        }))
    }
}

impl TopicCodecHold {
    fn new(hub: &Hub, bytes: u64) -> Option<Arc<Self>> {
        hub.codec_tracker().track(bytes)
    }
}

impl Drop for TopicCodecHold {
    fn drop(&mut self) {
        self.ledger
            .codec_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        self.changed.notify_waiters();
        self.changed.notify_one();
    }
}
impl TopicHubTable {
    #[cfg(test)]
    pub(super) fn test_origin_stream_control(
        &self,
        token: &str,
    ) -> Option<Arc<ResponseStreamControl>> {
        let hubs: Vec<_> = self
            .hubs
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for hub in hubs {
            let state = hub.inner.lock();
            if let Some(origin) = state.origin_subscribers.get(token)
                && let Some(subscriber) = state.subscribers.get(&origin.id).and_then(Weak::upgrade)
            {
                return subscriber.stream_control.clone();
            }
        }
        None
    }
    pub(crate) fn cancel_sources_for_shutdown(&self) {
        let hubs: Vec<_> = self
            .hubs
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for hub in hubs {
            let (cancel, wait) = {
                let state = hub.inner.lock();
                (state.source_cancel.clone(), state.upstream_wait.clone())
            };
            // Hubs whose upstream is still opening have no source handle yet;
            // the wait token is what unblocks their driver.
            wait.cancel();
            if let Some(cancel) = cancel {
                cancel.cancel(CancelCause::Lifecycle);
            }
        }
    }

    /// Evict one stalled TCP reader that holds old topic memory, searching
    /// the requesting hub first and then every other hub sharing this relay's
    /// budget domain. Without the cross-hub pass, a reader that stopped
    /// reading one topic could starve every other topic's frame reception
    /// forever.
    fn evict_stalled_across(
        &self,
        current: &Arc<Hub>,
        shutdown: &tokio_util::sync::CancellationToken,
    ) -> bool {
        if current.evict_stalled(shutdown) {
            return true;
        }
        let hubs: Vec<_> = self
            .hubs
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for hub in hubs {
            if Arc::ptr_eq(&hub, current) {
                continue;
            }
            if hub.evict_stalled(shutdown) {
                return true;
            }
        }
        false
    }

    /// Pin the hub and its specific origin-only subscriber for a confirmation.
    pub(crate) fn confirmation(
        &self,
        instance: &str,
        route_uid: &str,
        topic: &str,
        token: &str,
    ) -> Option<TopicConfirmation> {
        let hub = self
            .hubs
            .lock()
            .get(&HubKey {
                scope: HubScope::Local {
                    instance: instance.to_string(),
                    route_uid: route_uid.to_string(),
                },
                topic: topic.to_string(),
            })?
            .upgrade()?;
        let id = hub.inner.lock().origin_subscribers.get(token)?.id;
        Some(TopicConfirmation {
            hub,
            token: token.into(),
            id,
        })
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn blocked_subscribers(&self) -> usize {
        self.hubs
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .map(|hub| {
                hub.inner
                    .lock()
                    .subscribers
                    .values()
                    .filter_map(Weak::upgrade)
                    .filter(|subscriber| {
                        subscriber
                            .stream_control
                            .as_ref()
                            .is_some_and(|conn| conn.is_blocked())
                    })
                    .count()
            })
            .sum()
    }

    async fn join(&self, key: HubKey, subscriber: Arc<Subscriber>) -> (Arc<Hub>, bool, JoinGuard) {
        loop {
            let waiting = {
                let mut hubs = self.hubs.lock();
                let waiting = if let Some(hub) = hubs.get(&key).and_then(Weak::upgrade) {
                    let mut state = hub.inner.lock();
                    if !state.closing && !state.opening_abandoned && state.terminal.is_none() {
                        state.joiners += 1;
                        drop(state);
                        return (
                            hub.clone(),
                            false,
                            JoinGuard {
                                hub: Some(hub),
                                subscriber,
                            },
                        );
                    }
                    if !state.opening_abandoned && state.terminal.is_none() {
                        let notified = hub.changed.clone().notified_owned();
                        Some(Box::pin(notified))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(mut notified) = waiting {
                    notified.as_mut().enable();
                    Some(notified)
                } else {
                    let hub = Arc::new(Hub {
                        key: key.clone(),
                        inner: Mutex::new(HubState {
                            joiners: 1,
                            ..Default::default()
                        }),
                        changed: Arc::new(Notify::new()),
                        budget_changed: self.budget_changed.clone(),
                        file_segments: self.file_segments.clone(),
                        latest_budgets: self.latest_budgets.clone(),
                    });
                    hubs.insert(key, Arc::downgrade(&hub));
                    return (
                        hub.clone(),
                        true,
                        JoinGuard {
                            hub: Some(hub),
                            subscriber,
                        },
                    );
                }
            };
            if let Some(waiting) = waiting {
                waiting.await;
            }
        }
    }

    fn remove(&self, hub: &Arc<Hub>) {
        let mut hubs = self.hubs.lock();
        if hubs
            .get(&hub.key)
            .and_then(Weak::upgrade)
            .is_some_and(|current| Arc::ptr_eq(&current, hub))
        {
            hubs.remove(&hub.key);
        }
    }
}

struct HubFrame {
    seq: u64,
    total: u64,
    chunks: Vec<Bytes>,
    memory_bytes: u64,
    file_bytes: u64,
    _metadata: Arc<c2_mem::MemoryReservation>,
}

struct LatestFrame {
    frame: Arc<HubFrame>,
    budgets: Arc<LatestBudgets>,
}
impl LatestFrame {
    fn new(frame: HubFrame, budgets: Arc<LatestBudgets>) -> Self {
        {
            let mut totals = budgets.totals.lock();
            totals.0 += frame.memory_bytes;
            totals.1 += frame.file_bytes;
        }
        Self {
            frame: Arc::new(frame),
            budgets,
        }
    }
}
impl std::ops::Deref for LatestFrame {
    type Target = HubFrame;
    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}
impl Drop for LatestFrame {
    fn drop(&mut self) {
        let mut totals = self.budgets.totals.lock();
        totals.0 -= self.frame.memory_bytes;
        totals.1 -= self.frame.file_bytes;
    }
}
#[derive(Default)]
struct HubState {
    joiners: usize,
    next_subscriber: u64,
    source: Option<HubSource>,
    opening_abandoned: bool,
    source_cancel: Option<HubCancel>,
    /// Cancelled as soon as this hub stops needing an upstream that may still
    /// be opening: relay shutdown, the last downstream leaving, or a terminal
    /// outcome. The driver's opening waits select on it so a stalled source
    /// cannot hold the shutdown or the slot hostage.
    upstream_wait: tokio_util::sync::CancellationToken,
    history: VecDeque<LatestFrame>,
    latest: Option<LatestFrame>,
    latest_eligible: HashSet<u64>,
    incoming: Option<(u64, HashSet<u64>)>,
    subscribers: HashMap<u64, Weak<Subscriber>>,
    origin_subscribers: HashMap<String, OriginSubscriber>,
    retired: Vec<Weak<Subscriber>>,
    terminal: Option<C2Error>,
    closing: bool,
    close_cause: Option<CancelCause>,
    /// Whether the subscriber holding the final slot gave up delivery.
    last_abandoned: bool,
    /// Set once `run_source` finished the real upstream cleanup. Distinct
    /// from `terminal`: a confirm refusal may make the hub terminal for
    /// downstream readers long before the old upstream has drained, and the
    /// last admission slot must stay held until that drain completes.
    upstream_done: bool,
    last_hold: Option<Arc<Subscriber>>,
}

/// The head-sequence authority of one hub: the IPC subscription's SYNC
/// acknowledgement when this relay is the source, or the merged cross-relay
/// confirmation when the source registration lives on an origin relay.
#[derive(Clone)]
enum HubSynchronizer {
    Ipc(IpcTopicSynchronizer),
    Remote(Arc<RemoteConfirm>),
}

#[derive(Clone)]
struct HubSource {
    synchronizer: HubSynchronizer,
    requires_admission: bool,
}

impl HubSource {
    async fn confirm(&self, metadata: &CallMetadata, deadline: Instant) -> Result<u64, C2Error> {
        match &self.synchronizer {
            HubSynchronizer::Ipc(sync) => {
                let confirmation = async {
                    if self.requires_admission {
                        sync.admit_subscriber(metadata, None).await
                    } else {
                        sync.sync_head_seq().await
                    }
                };
                tokio::time::timeout_at(deadline.into(), confirmation)
                    .await
                    .map_err(|_| confirmation_timeout())?
                    .map_err(upstream_error)
            }
            HubSynchronizer::Remote(confirm) if self.requires_admission => {
                confirm.admit_subscriber(metadata, deadline).await
            }
            HubSynchronizer::Remote(confirm) => confirm.head_seq(deadline).await,
        }
    }
}

struct LeaderOpened {
    head_seq: u64,
    requires_admission: bool,
}

type LeaderResult = oneshot::Sender<Result<LeaderOpened, C2Error>>;

enum JoinedSource {
    Ready(HubSource),
    RetryJoin,
}

struct OriginSubscriber {
    id: u64,
    control: Arc<StreamCancellation>,
}

pub(crate) struct TopicConfirmation {
    hub: Arc<Hub>,
    token: String,
    id: u64,
}

impl TopicConfirmation {
    fn source(&self) -> Option<HubSource> {
        let state = self.hub.inner.lock();
        let origin = state.origin_subscribers.get(&self.token)?;
        let subscriber = state.subscribers.get(&self.id)?.upgrade()?;
        if origin.id != self.id
            || origin.control.cause().is_some()
            || origin.control.is_consumer_requested()
            || subscriber.detached.load(Ordering::Acquire)
            || state.closing
            || state.terminal.is_some()
        {
            return None;
        }
        state.source.clone()
    }

    pub(crate) fn is_live(&self) -> bool {
        self.source().is_some()
    }

    pub(crate) async fn confirm(
        &self,
        metadata: &CallMetadata,
        deadline: Instant,
    ) -> Result<u64, C2Error> {
        self.source()
            .ok_or_else(closed_confirmation)?
            .confirm(metadata, deadline)
            .await
    }
}

pub(crate) fn closed_confirmation() -> C2Error {
    C2Error::new(
        ErrorCode::ResourceClosed,
        "source topic subscription is no longer active",
    )
}

pub(crate) fn confirmation_deadline(timeout: Duration) -> Result<Instant, C2Error> {
    c2_config::deadline_after(Instant::now(), timeout).map_err(|error| {
        C2Error::new(
            ErrorCode::ResourceUnavailable,
            format!("topic confirmation deadline failed: {error}"),
        )
    })
}

pub(crate) fn confirmation_timeout() -> C2Error {
    C2Error::new(
        ErrorCode::ResourceUnavailable,
        "topic confirmation timed out",
    )
}

/// Cancellation of one hub's upstream. Either transport can abandon delivery
/// with Consumer after it has sent Lifecycle.
#[derive(Clone)]
enum HubCancel {
    Ipc(c2_ipc::IpcForwardCancellation),
    Http(Arc<super::topic_remote::HttpUpstreamCancel>),
}

impl HubCancel {
    fn cancel(&self, cause: CancelCause) {
        match self {
            Self::Ipc(cancel) => {
                let _ = cancel.cancel(cause);
            }
            Self::Http(cancel) => cancel.cancel(cause),
        }
    }
}

/// One hub upstream, normalized over the IPC subscription this relay hosts
/// and the single cross-relay HTTP subscription toward the origin relay.
enum TopicSource {
    Ipc(IpcForwardTopic),
    Http(HttpTopicUpstream),
}

impl TopicSource {
    async fn next_record(&mut self) -> Result<HubUpstreamRecord, C2Error> {
        match self {
            Self::Ipc(source) => match source.next_record().await {
                Ok(c2_ipc::ForwardTopicRecord::ItemBegin { seq, total_bytes }) => {
                    Ok(HubUpstreamRecord::ItemBegin { seq, total_bytes })
                }
                Ok(c2_ipc::ForwardTopicRecord::CallEnd(terminal)) => Ok(HubUpstreamRecord::End {
                    error: terminal.error,
                }),
                Err(error) => Err(upstream_error(error)),
            },
            Self::Http(source) => source.next_record().await,
        }
    }

    async fn read_chunk(
        &mut self,
        slice: c2_mem::WindowSlice,
        max_bytes: usize,
    ) -> Result<Option<c2_mem::WindowChunk>, C2Error> {
        match self {
            Self::Ipc(source) => source
                .read_chunk(slice, max_bytes)
                .await
                .map_err(upstream_error),
            Self::Http(source) => source.read_chunk(slice, max_bytes).await.map(Some),
        }
    }

    fn cancellation(&self) -> HubCancel {
        match self {
            Self::Ipc(source) => HubCancel::Ipc(source.cancellation()),
            Self::Http(source) => HubCancel::Http(source.cancel_handle()),
        }
    }

    async fn completion(&mut self) -> Result<Option<C2Error>, C2Error> {
        match self {
            Self::Ipc(source) => {
                source
                    .completion()
                    .await
                    .map_err(upstream_error)
                    .map(|terminal| {
                        Some(
                            terminal
                                .error
                                .unwrap_or_else(|| {
                                    C2Error::new(
                                        ErrorCode::ProtocolViolation,
                                        "subscription ended without an error",
                                    )
                                })
                                .clone(),
                        )
                    })
            }
            Self::Http(source) => source.completion().await,
        }
    }
}
impl HubState {
    fn prune_history(&mut self) {
        // A joining subscriber may already have a confirmed source sequence
        // while its SYNC acknowledgement is still travelling back to it.
        if self.joiners != 0 {
            return;
        }
        let first_needed = self
            .subscribers
            .values()
            .filter_map(Weak::upgrade)
            .filter(|subscriber| {
                !subscriber.detached.load(Ordering::Acquire)
                    && !subscriber.sequence_exhausted.load(Ordering::Acquire)
            })
            .map(|subscriber| subscriber.next_seq.load(Ordering::Acquire))
            .min();
        while self
            .history
            .front()
            .is_some_and(|frame| first_needed.is_none_or(|seq| frame.seq < seq))
        {
            self.history.pop_front();
        }
    }
}
struct Hub {
    key: HubKey,
    inner: Mutex<HubState>,
    changed: Arc<Notify>,
    budget_changed: Arc<Notify>,
    file_segments: Arc<AtomicUsize>,
    latest_budgets: Arc<LatestBudgets>,
}
struct JoinGuard {
    hub: Option<Arc<Hub>>,
    subscriber: Arc<Subscriber>,
}
impl Drop for JoinGuard {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.take() {
            let mut state = hub.inner.lock();
            state.joiners -= 1;
            state.prune_history();
            if state.joiners == 0 && state.subscribers.is_empty() && !state.upstream_done {
                // Even a hub already made terminal by a confirm refusal holds
                // its last slot until the upstream drain completes.
                state.closing = true;
                state.last_hold = Some(self.subscriber.clone());
                state.upstream_wait.cancel();
            }
            drop(state);
            hub.changed.notify_waiters();
        }
    }
}
struct Subscriber {
    _permit: OperationPermit,
    _tracked: TaskTrackerToken,
    stream_control: Option<Arc<ResponseStreamControl>>,
    origin_token: OnceLock<String>,
    detached: AtomicBool,
    selected: AtomicBool,
    frame_started: AtomicBool,
    evicted: AtomicBool,
    unsent: Mutex<VecDeque<Bytes>>,
    next_seq: AtomicU64,
    sequence_exhausted: AtomicBool,
    inflight_chunks: AtomicUsize,
    changed: Notify,
}
impl Hub {
    fn fail(&self, error: C2Error) {
        let mut state = self.inner.lock();
        if state.terminal.is_none() {
            state.terminal = Some(error);
        }
        state.closing = true;
        state.history.clear();
        if state.latest_eligible.is_empty() {
            state.latest.take();
        }
        state.upstream_wait.cancel();
        drop(state);
        self.changed.notify_waiters();
    }
    /// Complete the upstream cleanup: release the last held admission slot
    /// and mark the upstream drained so no later leave can re-hold it.
    fn finish_upstream(&self) {
        let mut state = self.inner.lock();
        state.last_hold.take();
        state.upstream_done = true;
        drop(state);
        self.changed.notify_waiters();
    }
    fn detach(&self, id: u64, subscriber: &Arc<Subscriber>) {
        self.detach_for(id, subscriber, CancelCause::Consumer, true);
    }

    fn detach_for(
        &self,
        id: u64,
        subscriber: &Arc<Subscriber>,
        cause: CancelCause,
        abandoned: bool,
    ) {
        let mut state = self.inner.lock();
        if subscriber.detached.swap(true, Ordering::AcqRel) {
            // A Lifecycle detach can still be waiting for its terminal. Only
            // the subscriber whose departure stopped the source may abandon it.
            if abandoned
                && !state.last_abandoned
                && state
                    .last_hold
                    .as_ref()
                    .is_some_and(|last| Arc::ptr_eq(last, subscriber))
            {
                state.last_abandoned = true;
                if let Some(cancel) = &state.source_cancel {
                    cancel.cancel(CancelCause::Consumer);
                }
                drop(state);
                self.changed.notify_waiters();
            }
            return;
        }
        state.subscribers.remove(&id);
        if let Some(token) = subscriber.origin_token.get() {
            state.origin_subscribers.remove(token);
        }
        state.retired.retain(|old| old.strong_count() != 0);
        state.retired.push(Arc::downgrade(subscriber));
        state.latest_eligible.remove(&id);
        if let Some((_, eligible)) = &mut state.incoming {
            eligible.remove(&id);
        }
        state.prune_history();
        if state.terminal.is_some() && state.latest_eligible.is_empty() {
            state.latest.take();
        }
        let last = state.subscribers.is_empty() && state.joiners == 0 && !state.upstream_done;
        if last {
            // Hold the last subscriber (and its admission slot) until the
            // upstream drain finishes, even when a confirm refusal already
            // made the hub terminal for downstream readers.
            state.closing = true;
            state.close_cause = Some(cause);
            state.last_abandoned = abandoned;
            state.last_hold = Some(subscriber.clone());
            state.history.clear();
            state.latest.take();
            if let Some(cancel) = &state.source_cancel {
                // Publish the two intents in order before another observer
                // can act on this hub's closing state.
                if cause == CancelCause::Lifecycle {
                    cancel.cancel(cause);
                }
                if abandoned {
                    cancel.cancel(CancelCause::Consumer);
                }
            }
            state.upstream_wait.cancel();
        }
        drop(state);
        self.changed.notify_waiters();
    }
    async fn source(&self) -> Result<JoinedSource, C2Error> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.inner.lock();
                if let Some(error) = &state.terminal {
                    return Err(error.clone());
                }
                if let Some(source) = &state.source {
                    return Ok(JoinedSource::Ready(source.clone()));
                }
                if state.opening_abandoned {
                    return Ok(JoinedSource::RetryJoin);
                }
            }
            notified.await;
        }
    }
    fn set_source(
        &self,
        source: HubSource,
        cancel: HubCancel,
        shutdown: &tokio_util::sync::CancellationToken,
    ) {
        let mut state = self.inner.lock();
        state.source = Some(source);
        state.source_cancel = Some(cancel.clone());
        drop(state);
        if shutdown.is_cancelled() {
            cancel.cancel(CancelCause::Lifecycle);
        }
        self.changed.notify_waiters();
    }
    fn begin_frame(&self, seq: u64) {
        let mut state = self.inner.lock();
        let eligible = state
            .subscribers
            .iter()
            .filter_map(|(&id, weak)| {
                let sub = weak.upgrade()?;
                (!sub.detached.load(Ordering::Acquire)
                    && !sub.selected.load(Ordering::Acquire)
                    && !sub.sequence_exhausted.load(Ordering::Acquire)
                    && sub.next_seq.load(Ordering::Acquire) <= seq)
                    .then_some(id)
            })
            .collect();
        state.incoming = Some((seq, eligible));
    }
    fn stop_cause(&self) -> Option<CancelCause> {
        let state = self.inner.lock();
        state
            .closing
            .then(|| state.close_cause.unwrap_or(CancelCause::Consumer))
    }
    fn consumer_stopped(&self) -> bool {
        let state = self.inner.lock();
        state.last_abandoned || (state.closing && state.close_cause != Some(CancelCause::Lifecycle))
    }
    fn codec_tracker(&self) -> TopicCodecTracker {
        TopicCodecTracker {
            ledger: self.latest_budgets.clone(),
            changed: self.budget_changed.clone(),
        }
    }
    fn evict_history(&self) -> bool {
        let old = {
            let mut state = self.inner.lock();
            state.history.pop_front().or_else(|| {
                state.latest_eligible.clear();
                state.latest.take()
            })
        };
        let had_old = old.is_some();
        if had_old {
            drop(old);
            self.changed.notify_waiters();
        }
        had_old
    }
    fn evict_stalled(&self, shutdown: &tokio_util::sync::CancellationToken) -> bool {
        let state = self.inner.lock();
        let blocked = state.subscribers.iter().find_map(|(&id, weak)| {
            let sub = weak.upgrade()?;
            let blocked = sub
                .stream_control
                .as_ref()
                .is_some_and(|conn| conn.is_blocked());
            (blocked
                && !sub.evicted.load(Ordering::Acquire)
                && (sub.frame_started.load(Ordering::Acquire)
                    || sub.inflight_chunks.load(Ordering::Acquire) != 0))
                .then_some((id, sub))
        });
        let retired = state.retired.iter().filter_map(Weak::upgrade).find(|sub| {
            !sub.evicted.load(Ordering::Acquire)
                && (sub.frame_started.load(Ordering::Acquire)
                    || sub.inflight_chunks.load(Ordering::Acquire) != 0)
                && sub
                    .stream_control
                    .as_ref()
                    .is_some_and(|conn| conn.is_blocked())
        });
        drop(state);
        if let Some((id, sub)) = blocked {
            let Some(stream_control) = &sub.stream_control else {
                return false;
            };
            if shutdown.is_cancelled()
                || !stream_control.is_blocked()
                || (!sub.frame_started.load(Ordering::Acquire)
                    && sub.inflight_chunks.load(Ordering::Acquire) == 0)
                || sub.evicted.swap(true, Ordering::AcqRel)
            {
                return false;
            }
            stream_control.abort();
            sub.unsent.lock().clear();
            self.detach(id, &sub);
            sub.changed.notify_waiters();
            self.changed.notify_waiters();
            true
        } else if let Some(sub) = retired {
            let Some(stream_control) = &sub.stream_control else {
                return false;
            };
            if shutdown.is_cancelled()
                || !stream_control.is_blocked()
                || (!sub.frame_started.load(Ordering::Acquire)
                    && sub.inflight_chunks.load(Ordering::Acquire) == 0)
                || sub.evicted.swap(true, Ordering::AcqRel)
            {
                return false;
            }
            stream_control.abort();
            sub.unsent.lock().clear();
            sub.changed.notify_waiters();
            self.changed.notify_waiters();
            true
        } else {
            false
        }
    }
}

fn cancellation(cause: &str) -> C2Error {
    C2Error::new(
        ErrorCode::CallCancelled,
        format!("subscription cancelled: {cause}"),
    )
    .with_details(BTreeMap::from([("cause".into(), cause.into())]))
}
fn capacity(message: impl Into<String>) -> C2Error {
    C2Error::new(ErrorCode::CallCapacityExceeded, message)
}
fn upstream_error(error: c2_ipc::IpcCallError) -> C2Error {
    let phase = match error.phase() {
        c2_ipc::TransportPhase::PreDispatch => "pre_dispatch",
        c2_ipc::TransportPhase::DispatchUncertain => "dispatch_uncertain",
    };
    let transport_error = |code, message| {
        C2Error::new(code, message)
            .with_details(BTreeMap::from([("dispatch_phase".into(), phase.into())]))
    };
    match error.into_source() {
        c2_ipc::IpcError::CallRejected(error) | c2_ipc::IpcError::LocalCallRejected(error) => error,
        c2_ipc::IpcError::CrmError(bytes) => C2Error::from_wire_bytes(&bytes)
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                transport_error(ErrorCode::ProtocolViolation, "invalid upstream C2E1".into())
            }),
        error => transport_error(ErrorCode::ResourceUnavailable, error.to_string()),
    }
}

/// Attach after caller has resolved the route and acquired its source endpoint.
///
/// `origin_only` marks the single-hop relay-to-relay upstream: only that
/// requester learns the registration fingerprint to confirm against later.
/// Ordinary clients — on the source relay or on an anchor — never see it.
pub(crate) async fn subscribe(
    state: Arc<RelayState>,
    route: RouteEntry,
    topic: String,
    options: WireSubscribeOptions,
    metadata: CallMetadata,
    lease: UpstreamLease,
    binding: RouteBinding,
    permit: OperationPermit,
    tracked: TaskTrackerToken,
    stream_control: Option<Arc<ResponseStreamControl>>,
    origin_only: bool,
    compress: bool,
) -> Result<Response, C2Error> {
    let key = HubKey {
        scope: HubScope::local(&route)?,
        topic: topic.clone(),
    };
    let registration_header = origin_only.then(|| {
        super::topic_remote::registration_fingerprint(
            route.server_instance_id.as_deref().unwrap_or_default(),
            route.route_uid.as_deref().unwrap_or_default(),
        )
    });
    let driver_state = state.clone();
    let lease = Arc::new(lease);
    attach(
        state,
        key,
        options,
        metadata,
        permit,
        tracked,
        stream_control,
        registration_header,
        compress,
        move |hub, metadata, leader_result| {
            drive(
                driver_state.clone(),
                hub,
                route.clone(),
                topic.clone(),
                lease.clone(),
                binding.clone(),
                metadata,
                leader_result,
            )
        },
    )
    .await
}

/// Attach for a route this relay only knows through its mesh view: join the
/// remote hub for the origin relay's registration and let its single
/// cross-relay upstream feed every downstream subscriber.
pub(crate) async fn subscribe_remote(
    state: Arc<RelayState>,
    entry: RouteEntry,
    expected: c2_contract::ExpectedRouteContract,
    topic: String,
    options: WireSubscribeOptions,
    metadata: CallMetadata,
    permit: OperationPermit,
    tracked: TaskTrackerToken,
    stream_control: Option<Arc<ResponseStreamControl>>,
) -> Result<Response, C2Error> {
    let key = HubKey {
        scope: HubScope::remote(&entry),
        topic: topic.clone(),
    };
    let driver_state = state.clone();
    attach(
        state,
        key,
        options,
        metadata,
        permit,
        tracked,
        stream_control,
        None,
        false,
        move |hub, metadata, leader_result| {
            drive_remote(
                driver_state.clone(),
                hub,
                entry.clone(),
                expected.clone(),
                topic.clone(),
                metadata,
                leader_result,
            )
        },
    )
    .await
}

/// The subscriber half shared by the local and remote hubs: join (or found)
/// the hub, confirm the source head for this subscriber's start point, then
/// stream READY, items and one terminal record to one downstream reader.
async fn attach<F, Fut>(
    state: Arc<RelayState>,
    key: HubKey,
    options: WireSubscribeOptions,
    metadata: CallMetadata,
    permit: OperationPermit,
    tracked: TaskTrackerToken,
    stream_control: Option<Arc<ResponseStreamControl>>,
    registration_header: Option<String>,
    compress: bool,
    launch: F,
) -> Result<Response, C2Error>
where
    F: Fn(Arc<Hub>, CallMetadata, LeaderResult) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let subscriber = Arc::new(Subscriber {
        _permit: permit,
        _tracked: tracked,
        stream_control,
        origin_token: OnceLock::new(),
        detached: AtomicBool::new(false),
        selected: AtomicBool::new(false),
        frame_started: AtomicBool::new(false),
        evicted: AtomicBool::new(false),
        unsent: Mutex::new(VecDeque::new()),
        next_seq: AtomicU64::new(0),
        sequence_exhausted: AtomicBool::new(false),
        inflight_chunks: AtomicUsize::new(0),
        changed: Notify::new(),
    });
    let shutdown = state.forwarding.shutdown_token();
    let (hub, guard, opened) = loop {
        let (hub, leader, guard) = state.topics.join(key.clone(), subscriber.clone()).await;
        if leader {
            let (tx, rx) = oneshot::channel();
            state
                .forwarding
                .spawn_driver(launch(hub.clone(), metadata.clone(), tx));
            let opened = rx.await.map_err(|_| {
                C2Error::new(ErrorCode::ResourceUnavailable, "topic source driver ended")
            })??;
            break (hub, guard, opened);
        }
        let source = match hub.source().await? {
            JoinedSource::Ready(source) => source,
            JoinedSource::RetryJoin => {
                drop(guard);
                continue;
            }
        };
        let deadline = confirmation_deadline(state.config().control_timeout)?;
        let confirmation = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Err(cancellation("relay_shutdown")),
            result = source.confirm(&metadata, deadline) => result,
        };
        match confirmation {
            Ok(head_seq) => {
                let opened = LeaderOpened {
                    head_seq,
                    requires_admission: source.requires_admission,
                };
                break (hub, guard, opened);
            }
            Err(error) => {
                if isolates_hub(&error) {
                    hub.fail(error.clone());
                }
                return Err(error);
            }
        }
    };
    let head = opened.head_seq;
    let start_seq = match options.start {
        WireTopicStart::Latest => head.max(1),
        WireTopicStart::Next => head
            .checked_add(1)
            .ok_or_else(|| capacity("topic sequence space exhausted"))?,
    };
    let (token, control) = state
        .forwarding
        .register_stream()
        .map_err(|e| C2Error::new(ErrorCode::ResourceUnavailable, e.to_string()))?;
    let id = {
        let mut inner = hub.inner.lock();
        if let Some(error) = &inner.terminal {
            state.forwarding.remove_stream(&token);
            return Err(error.clone());
        }
        if inner.closing || shutdown.is_cancelled() {
            state.forwarding.remove_stream(&token);
            return Err(cancellation("relay_shutdown"));
        }
        let Some(next_id) = inner.next_subscriber.checked_add(1) else {
            state.forwarding.remove_stream(&token);
            return Err(capacity("subscriber identifiers exhausted"));
        };
        inner.next_subscriber = next_id;
        let id = inner.next_subscriber;
        subscriber.next_seq.store(start_seq, Ordering::Release);
        inner.subscribers.insert(id, Arc::downgrade(&subscriber));
        if registration_header.is_some() {
            subscriber
                .origin_token
                .set(token.clone())
                .expect("subscriber origin token assigned once");
            inner.origin_subscribers.insert(
                token.clone(),
                OriginSubscriber {
                    id,
                    control: control.clone(),
                },
            );
        }
        if let Some((seq, eligible)) = &mut inner.incoming {
            if start_seq <= *seq {
                eligible.insert(id);
            }
        }
        id
    };
    drop(guard);
    let monitor_hub = hub.clone();
    let monitor_sub = subscriber.clone();
    let monitor_control = control.clone();
    let monitor_state = state.clone();
    let monitor_token = token.clone();
    let done = tokio_util::sync::CancellationToken::new();
    let monitor_done = done.clone();
    state.forwarding.spawn_driver(async move {
        let mut body_done = false;
        let mut cancellation_seen = false;
        let mut consumer_seen = false;
        loop {
            if body_done && monitor_sub.inflight_chunks.load(Ordering::Acquire) == 0 { break; }
            if let Some(stream_control) = &monitor_sub.stream_control {
                tokio::select! {
                    cause = monitor_control.requested(), if !cancellation_seen => {
                        cancellation_seen = true;
                        consumer_seen = cause == CancelCause::Consumer || monitor_control.is_consumer_requested();
                        if consumer_seen { monitor_hub.detach_for(id, &monitor_sub, cause, true); }
                        else { monitor_hub.changed.notify_waiters(); }
                    },
                    _ = monitor_control.wait_consumer_requested(), if cancellation_seen && !consumer_seen => {
                        consumer_seen = true;
                        monitor_hub.detach_for(id, &monitor_sub, CancelCause::Lifecycle, true);
                    },
                    _ = monitor_done.cancelled(), if !body_done => body_done = true,
                    _ = stream_control.changed.notified() => monitor_hub.changed.notify_waiters(),
                    _ = monitor_sub.changed.notified() => {},
                }
            } else {
                tokio::select! {
                    cause = monitor_control.requested(), if !cancellation_seen => {
                        cancellation_seen = true;
                        consumer_seen = cause == CancelCause::Consumer || monitor_control.is_consumer_requested();
                        if consumer_seen { monitor_hub.detach_for(id, &monitor_sub, cause, true); }
                        else { monitor_hub.changed.notify_waiters(); }
                    },
                    _ = monitor_control.wait_consumer_requested(), if cancellation_seen && !consumer_seen => {
                        consumer_seen = true;
                        monitor_hub.detach_for(id, &monitor_sub, CancelCause::Lifecycle, true);
                    },
                    _ = monitor_done.cancelled(), if !body_done => body_done = true,
                    _ = monitor_sub.changed.notified() => {},
                }
            }
        }
        monitor_state.forwarding.remove_stream(&monitor_token);
    });
    let encoder = compress
        .then(|| {
            let mut guard = compression::reserve_encoder(state.forwarding.budget())?;
            let bytes = guard.bytes();
            let (encoder, window) = compression::encoder_parts(&mut guard).ok()?;
            let hold = TopicCodecHold::new(&hub, bytes)?;
            Some((encoder, window, hold))
        })
        .flatten();
    let compressed = encoder.is_some();
    let body_state = BodyState {
        hub,
        subscriber,
        control,
        shutdown,
        done,
        id,
        next_seq: start_seq,
        lag: options.on_lag,
        phase: BodyPhase::Ready,
        pending: None,
        front_offset: 0,
        complete: 0,
        pending_terminal: None,
        budget: state.forwarding.budget().clone(),
        selection_charge: None,
        staging: None,
        compressed,
        codec_hold: encoder.as_ref().map(|(_, _, hold)| hold.clone()),
    };
    let body = if let Some((encoder, window, _hold)) = encoder {
        Body::from_stream(futures::stream::unfold(
            TopicEncodedBody::new(body_state, encoder, window),
            |mut body| async move { body.next().await.map(|result| (result, body)) },
        ))
    } else {
        Body::from_stream(futures::stream::unfold(body_state, |mut body| async move {
            let result = body.next().await;
            result.map(|result| (result, body))
        }))
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    if compressed {
        response.headers_mut().insert(
            header::CONTENT_ENCODING,
            header::HeaderValue::from_static(compression::ZSTD_ENCODING),
        );
        response.headers_mut().insert(
            header::VARY,
            header::HeaderValue::from_static("Accept-Encoding"),
        );
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(topic_wire::MEDIA_TYPE),
    );
    response.headers_mut().insert(
        TOPIC_ADMISSION_REQUIRED_HEADER,
        header::HeaderValue::from_static(if opened.requires_admission { "1" } else { "0" }),
    );
    response
        .headers_mut()
        .insert(TOPIC_HEAD_SEQ_HEADER, header::HeaderValue::from(head));
    if let Ok(value) = header::HeaderValue::from_str(&token) {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static("x-c2-call-token"),
            value,
        );
    }
    if let Some(registration) = registration_header
        && let Ok(value) = header::HeaderValue::from_str(&registration)
    {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(super::topic_remote::REGISTRATION_HEADER),
            value,
        );
    }
    Ok(response)
}

struct BodyState {
    hub: Arc<Hub>,
    subscriber: Arc<Subscriber>,
    control: Arc<StreamCancellation>,
    shutdown: tokio_util::sync::CancellationToken,
    done: tokio_util::sync::CancellationToken,
    id: u64,
    next_seq: u64,
    lag: WireLagPolicy,
    phase: BodyPhase,
    pending: Option<Bytes>,
    front_offset: usize,
    complete: u64,
    pending_terminal: Option<C2Error>,
    budget: DomainBudget,
    selection_charge: Option<Arc<c2_mem::MemoryReservation>>,
    staging: Option<Arc<c2_mem::ReusableWindow>>,
    compressed: bool,
    codec_hold: Option<Arc<TopicCodecHold>>,
}

/// The compressed subscriber owns no reader task. It advances the hub only
/// while Hyper pulls, and charges the in-flight marker to encoded bytes.
/// `encoder` and `window` are declared before `source` so their memory
/// reservations drop before `source.codec_hold` notifies `budget_changed`.
struct TopicEncodedBody {
    encoder: BudgetedZstdEncoder,
    window: c2_mem::ReusableWindow,
    source: BodyState,
    input: Bytes,
    item_remaining: u64,
    expect_data: Option<u64>,
    data: bool,
    flush_after_input: bool,
    finish_after_input: bool,
    flushing: bool,
    finishing: bool,
    ended: bool,
    #[cfg(test)]
    domain_id: u64,
}

impl TopicEncodedBody {
    fn new(
        source: BodyState,
        encoder: BudgetedZstdEncoder,
        window: c2_mem::ReusableWindow,
    ) -> Self {
        #[cfg(test)]
        let domain_id = source.budget.domain_id();
        #[cfg(test)]
        compression::observe(domain_id, compression::Flow::Topic, 1, 0, 0);
        Self {
            source,
            encoder,
            window,
            input: Bytes::new(),
            item_remaining: 0,
            expect_data: None,
            data: false,
            flush_after_input: false,
            finish_after_input: false,
            flushing: false,
            finishing: false,
            ended: false,
            #[cfg(test)]
            domain_id,
        }
    }

    fn record_input(&mut self) -> std::io::Result<()> {
        if let Some(length) = self.expect_data.take() {
            if self.input.len() as u64 != length || length > self.item_remaining {
                return Err(std::io::Error::other("invalid topic item fragment"));
            }
            self.item_remaining -= length;
            self.data = true;
            self.flush_after_input = self.item_remaining == 0;
            return Ok(());
        }
        if self.input.len() < topic_wire::RECORD_HEADER_LEN {
            return Err(std::io::Error::other("invalid topic record"));
        }
        let header = self.input[..topic_wire::RECORD_HEADER_LEN]
            .try_into()
            .unwrap();
        let (kind, length) = topic_wire::decode_header(header).map_err(std::io::Error::other)?;
        match kind {
            RecordKind::Ready => {
                self.data = false;
                self.flush_after_input = true;
            }
            RecordKind::ItemBegin => {
                if self.input.len() != topic_wire::RECORD_HEADER_LEN + 16 {
                    return Err(std::io::Error::other("invalid topic item begin"));
                }
                self.item_remaining = u64::from_le_bytes(self.input[17..25].try_into().unwrap());
                self.data = true;
                self.flush_after_input = self.item_remaining == 0;
            }
            RecordKind::ItemData => {
                if self.input.len() != topic_wire::RECORD_HEADER_LEN {
                    return Err(std::io::Error::other("invalid topic data header"));
                }
                self.data = true;
                self.expect_data = Some(length);
            }
            RecordKind::Terminal => {
                self.data = false;
                self.finish_after_input = true;
            }
        }
        Ok(())
    }

    async fn wait_for_output(&self) -> std::io::Result<()> {
        loop {
            let changed = self.source.subscriber.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.source.subscriber.evicted.load(Ordering::Acquire) {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            if self
                .source
                .subscriber
                .inflight_chunks
                .load(Ordering::Acquire)
                == 0
            {
                return Ok(());
            }
            changed.await;
        }
    }

    async fn next(&mut self) -> Option<Result<Bytes, std::io::Error>> {
        if self.ended {
            return None;
        }
        match self.try_next().await {
            Ok(Some(bytes)) => Some(Ok(bytes)),
            Ok(None) => None,
            Err(error) => {
                self.ended = true;
                Some(Err(error))
            }
        }
    }

    async fn try_next(&mut self) -> std::io::Result<Option<Bytes>> {
        loop {
            self.wait_for_output().await?;
            if self.input.is_empty() && !self.flushing && !self.finishing {
                self.input = Bytes::new();
                self.input = self
                    .source
                    .next()
                    .await
                    .ok_or_else(|| std::io::Error::other("topic ended without terminal"))??;
                self.record_input()?;
            }
            let width = self.window.capacity();
            let slice = self
                .window
                .reserve(width)
                .await
                .map_err(std::io::Error::other)?;
            let mut output = Vec::new();
            output
                .try_reserve_exact(width as usize)
                .map_err(std::io::Error::other)?;
            if output.capacity() as u64 > slice.bytes() {
                return Err(std::io::Error::other(
                    "topic zstd output exceeds its window",
                ));
            }
            output.resize(width as usize, 0);
            let written = if self.flushing {
                let (written, remaining) = self.encoder.flush(&mut output)?;
                self.flushing = remaining != 0;
                written
            } else if self.finishing {
                let (written, remaining) = self.encoder.finish(&mut output)?;
                self.ended = remaining == 0;
                written
            } else {
                let result = self.encoder.run(&self.input, &mut output)?;
                #[cfg(test)]
                compression::observe(
                    self.domain_id,
                    compression::Flow::Topic,
                    0,
                    result.bytes_read as u64,
                    0,
                );
                if result.bytes_written == output.len() {
                    self.flushing = true;
                }
                self.input.advance(result.bytes_read);
                if self.input.is_empty() {
                    self.input = Bytes::new();
                    self.flushing |= std::mem::take(&mut self.flush_after_input);
                    self.finishing = std::mem::take(&mut self.finish_after_input);
                }
                if result.bytes_read == 0 && result.bytes_written == 0 {
                    return Err(std::io::Error::other("topic zstd encoder made no progress"));
                }
                result.bytes_written
            };
            if written != 0 {
                #[cfg(test)]
                compression::observe(
                    self.domain_id,
                    compression::Flow::Topic,
                    0,
                    0,
                    written as u64,
                );
                output.truncate(written);
                return Ok(Some(self.source.held_encoded(
                    Bytes::from_owner(slice.into_buffer(output)),
                    self.data,
                )));
            }
            if self.ended {
                return Ok(None);
            }
        }
    }
}
enum BodyPhase {
    Ready,
    Selecting,
    Sending,
    Ended,
}
struct OwnedBytes {
    bytes: Bytes,
    subscriber: Arc<Subscriber>,
    data: bool,
    _metadata: Option<Arc<c2_mem::MemoryReservation>>,
    _codec_hold: Option<Arc<TopicCodecHold>>,
}
impl AsRef<[u8]> for OwnedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl Drop for OwnedBytes {
    fn drop(&mut self) {
        if self.data
            && self
                .subscriber
                .inflight_chunks
                .fetch_sub(1, Ordering::AcqRel)
                == 1
        {
            self.subscriber.changed.notify_waiters();
            self.subscriber.changed.notify_one();
        }
    }
}
impl Drop for BodyState {
    fn drop(&mut self) {
        self.subscriber.selected.store(false, Ordering::Release);
        self.subscriber
            .frame_started
            .store(false, Ordering::Release);
        self.subscriber.unsent.lock().clear();
        self.detach(!matches!(self.phase, BodyPhase::Ended));
        self.done.cancel();
    }
}
impl BodyState {
    fn detach(&self, abandoned: bool) {
        let cause = self.control.cause().unwrap_or_else(|| {
            if self.shutdown.is_cancelled() {
                CancelCause::Lifecycle
            } else {
                CancelCause::Consumer
            }
        });
        self.hub
            .detach_for(self.id, &self.subscriber, cause, abandoned);
    }

    fn held(&self, bytes: Bytes, data: bool) -> Bytes {
        if self.compressed {
            return bytes;
        }
        self.held_encoded(bytes, data)
    }

    fn held_encoded(&self, bytes: Bytes, data: bool) -> Bytes {
        if data {
            self.subscriber
                .inflight_chunks
                .fetch_add(1, Ordering::AcqRel);
        }
        Bytes::from_owner(OwnedBytes {
            bytes,
            subscriber: self.subscriber.clone(),
            data,
            _metadata: self.selection_charge.clone(),
            _codec_hold: self.codec_hold.clone(),
        })
    }
    async fn next(&mut self) -> Option<Result<Bytes, std::io::Error>> {
        if let Some(bytes) = self.pending.take() {
            return Some(Ok(self.held(bytes, true)));
        }
        loop {
            match self.phase {
                BodyPhase::Ready => {
                    self.phase = BodyPhase::Selecting;
                    return Some(Ok(self.held(
                        Bytes::from(topic_wire::ready(self.next_seq).unwrap()),
                        false,
                    )));
                }
                BodyPhase::Sending => {
                    if self.subscriber.evicted.load(Ordering::Acquire) {
                        self.selection_charge.take();
                        self.staging.take();
                        self.subscriber.selected.store(false, Ordering::Release);
                        self.subscriber
                            .frame_started
                            .store(false, Ordering::Release);
                        self.detach(true);
                        self.phase = BodyPhase::Ended;
                        return Some(Err(std::io::ErrorKind::ConnectionAborted.into()));
                    }
                    // Retain at most one independently charged transport
                    // fragment per subscriber. If the peer stops reading,
                    // the shared source segment can then be released after
                    // its unstarted fragments have been discarded.
                    {
                        let changed = self.subscriber.changed.notified();
                        tokio::pin!(changed);
                        changed.as_mut().enable();
                        if self.subscriber.inflight_chunks.load(Ordering::Acquire) != 0 {
                            changed.await;
                            continue;
                        }
                    }
                    let next_chunk = self.subscriber.unsent.lock().front().cloned();
                    if let Some(front) = next_chunk {
                        let width = if self.compressed {
                            usize::try_from(c2_config::CHUNK_SIZE).unwrap_or(usize::MAX)
                        } else {
                            usize::try_from(
                                self.staging
                                    .as_ref()
                                    .expect("nonempty frame window")
                                    .capacity(),
                            )
                            .unwrap_or(usize::MAX)
                        };
                        let length = (front.len() - self.front_offset).min(width);
                        let bytes = if self.compressed {
                            front.slice(self.front_offset..self.front_offset + length)
                        } else {
                            let window = self
                                .staging
                                .as_ref()
                                .expect("nonempty frame window")
                                .clone();
                            let slice = match window.reserve(length as u64).await {
                                Ok(slice) => slice,
                                Err(error) => return self.abort_incomplete(error.to_string()),
                            };
                            let mut bytes = Vec::new();
                            if bytes.try_reserve_exact(length).is_err()
                                || bytes.capacity() as u64 > slice.bytes()
                            {
                                return self.abort_incomplete("topic transport allocation failed");
                            }
                            bytes.extend_from_slice(
                                &front[self.front_offset..self.front_offset + length],
                            );
                            Bytes::from_owner(slice.into_buffer(bytes))
                        };
                        {
                            let mut unsent = self.subscriber.unsent.lock();
                            if self.subscriber.evicted.load(Ordering::Acquire) {
                                drop(unsent);
                                return self.abort_incomplete("topic response stream was evicted");
                            }
                            self.front_offset += length;
                            if self.front_offset == front.len() {
                                unsent.pop_front();
                                self.front_offset = 0;
                            }
                        }
                        let length = bytes.len() as u64;
                        self.pending = Some(bytes);
                        return Some(Ok(self.held(
                            Bytes::copy_from_slice(&topic_wire::header(
                                RecordKind::ItemData,
                                length,
                            )),
                            false,
                        )));
                    }
                    if self.subscriber.evicted.load(Ordering::Acquire) {
                        continue;
                    }
                    self.complete += 1;
                    self.selection_charge.take();
                    self.staging.take();
                    self.subscriber.selected.store(false, Ordering::Release);
                    self.subscriber
                        .frame_started
                        .store(false, Ordering::Release);
                    self.phase = BodyPhase::Selecting;
                }
                BodyPhase::Ended => return None,
                BodyPhase::Selecting => {
                    let notified = self.hub.changed.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let abandoned = self.control.is_consumer_requested();
                    let lifecycle = self.control.cause() == Some(CancelCause::Lifecycle);
                    let cancelled = abandoned || (lifecycle && !self.shutdown.is_cancelled());
                    if cancelled {
                        self.detach(abandoned);
                    }
                    enum Selection {
                        Frame(Arc<HubFrame>),
                        End(C2Error),
                        Wait,
                    }
                    let selection = {
                        let mut state = self.hub.inner.lock();
                        let now_abandoned = self.control.is_consumer_requested();
                        let now_lifecycle = self.control.cause() == Some(CancelCause::Lifecycle);
                        let now_cancelled =
                            now_abandoned || (now_lifecycle && !self.shutdown.is_cancelled());
                        if (now_abandoned && !abandoned)
                            || (now_lifecycle && !lifecycle)
                            || (now_cancelled && !cancelled)
                        {
                            drop(state);
                            continue;
                        }
                        if let Some(error) = &self.pending_terminal {
                            let last_is_pending = state
                                .last_hold
                                .as_ref()
                                .is_some_and(|last| Arc::ptr_eq(last, &self.subscriber));
                            if last_is_pending && state.terminal.is_none() {
                                Selection::Wait
                            } else {
                                Selection::End(error.clone())
                            }
                        } else if cancelled {
                            let last_is_pending = state
                                .last_hold
                                .as_ref()
                                .is_some_and(|last| Arc::ptr_eq(last, &self.subscriber));
                            if last_is_pending && state.terminal.is_none() {
                                Selection::Wait
                            } else {
                                Selection::End(cancellation(if lifecycle {
                                    "relay_shutdown"
                                } else {
                                    "consumer_cancelled"
                                }))
                            }
                        } else if self.control.cause() == Some(CancelCause::Lifecycle)
                            && !state.latest_eligible.contains(&self.id)
                        {
                            if state.terminal.is_none() {
                                Selection::Wait
                            } else {
                                Selection::End(cancellation("relay_shutdown"))
                            }
                        } else if state.terminal.is_some()
                            && !state.latest_eligible.contains(&self.id)
                        {
                            Selection::End(state.terminal.as_ref().unwrap().clone())
                        } else if self.subscriber.sequence_exhausted.load(Ordering::Acquire) {
                            Selection::Wait
                        } else if let Some(latest) = &state.latest {
                            // Keep the next expected frame while it remains in
                            // the relay's budgeted history. Once it has been
                            // evicted, Skip resumes at the newest frame.
                            let frame = if state.terminal.is_none()
                                && self.control.cause() != Some(CancelCause::Lifecycle)
                            {
                                state
                                    .history
                                    .iter()
                                    .find(|frame| frame.seq == self.next_seq)
                                    .unwrap_or(latest)
                            } else {
                                latest
                            };
                            if frame.seq < self.next_seq {
                                Selection::Wait
                            } else if frame.seq > self.next_seq && self.lag == WireLagPolicy::Error
                            {
                                let first_available = state
                                    .history
                                    .iter()
                                    .find(|frame| frame.seq > self.next_seq)
                                    .map_or(latest.seq, |frame| frame.seq);
                                Selection::End(
                                    C2Error::new(
                                        ErrorCode::SubscriptionLagged,
                                        "topic subscription lagged",
                                    )
                                    .with_details(
                                        BTreeMap::from([
                                            ("topic".into(), self.hub.key.topic.clone()),
                                            ("expected_seq".into(), self.next_seq.to_string()),
                                            (
                                                "available_first_seq".into(),
                                                first_available.to_string(),
                                            ),
                                            ("available_last_seq".into(), latest.seq.to_string()),
                                            (
                                                "dropped".into(),
                                                (first_available - self.next_seq).to_string(),
                                            ),
                                        ]),
                                    ),
                                )
                            } else {
                                let frame = Arc::clone(&frame.frame);
                                state.latest_eligible.remove(&self.id);
                                self.subscriber.selected.store(true, Ordering::Release);
                                self.subscriber
                                    .next_seq
                                    .store(frame.seq.saturating_add(1), Ordering::Release);
                                self.subscriber
                                    .sequence_exhausted
                                    .store(frame.seq == u64::MAX, Ordering::Release);
                                state.prune_history();
                                Selection::Frame(frame)
                            }
                        } else {
                            Selection::Wait
                        }
                    };
                    match selection {
                        Selection::Frame(frame) => {
                            let bytes_per_chunk = 2 * std::mem::size_of::<Bytes>()
                                + 2 * (std::mem::size_of::<OwnedBytes>()
                                    + 2 * std::mem::size_of::<usize>());
                            let Some(metadata_bytes) = frame
                                .chunks
                                .len()
                                .checked_mul(bytes_per_chunk)
                                .and_then(|n| u64::try_from(n).ok())
                            else {
                                self.subscriber.selected.store(false, Ordering::Release);
                                self.pending_terminal =
                                    Some(capacity("topic subscriber metadata size overflow"));
                                self.detach(true);
                                continue;
                            };
                            let reservation = match self.budget.try_reserve_memory(metadata_bytes) {
                                Ok(reservation) => reservation,
                                Err(error) => {
                                    self.subscriber.selected.store(false, Ordering::Release);
                                    self.pending_terminal = Some(capacity(error.to_string()));
                                    self.detach(true);
                                    continue;
                                }
                            };
                            self.selection_charge = Some(Arc::new(reservation));
                            if frame.total != 0 && !self.compressed {
                                let memory = self.budget.snapshot().memory;
                                let available = memory.limit_bytes - memory.used_bytes;
                                let max_width = c2_config::REMOTE_PAYLOAD_CHUNK_SIZE
                                    .min(c2_config::CHUNK_SIZE)
                                    .max(1);
                                let fair_share = if available <= 4096 {
                                    available
                                } else {
                                    (available / 2).max(4096)
                                };
                                let width = frame.total.min(max_width).min(fair_share);
                                let reservation = if width == 0 {
                                    None
                                } else {
                                    self.budget.try_reserve_memory(width).ok()
                                };
                                let Some(reservation) = reservation else {
                                    self.selection_charge.take();
                                    self.subscriber.selected.store(false, Ordering::Release);
                                    self.pending_terminal =
                                        Some(capacity("no memory for a topic transport fragment"));
                                    self.detach(true);
                                    continue;
                                };
                                self.staging = Some(Arc::new(reservation.into_reusable_window()));
                            }
                            self.next_seq = frame.seq.saturating_add(1);
                            {
                                let mut unsent = self.subscriber.unsent.lock();
                                if !self.subscriber.evicted.load(Ordering::Acquire) {
                                    *unsent = frame.chunks.iter().cloned().collect();
                                }
                            }
                            if self.subscriber.evicted.load(Ordering::Acquire) {
                                self.selection_charge.take();
                                self.staging.take();
                                self.subscriber.selected.store(false, Ordering::Release);
                                self.pending_terminal = Some(capacity(
                                    "stalled topic subscriber exceeded relay capacity",
                                ));
                                continue;
                            }
                            self.subscriber.selected.store(true, Ordering::Release);
                            self.phase = BodyPhase::Sending;
                            self.subscriber.frame_started.store(true, Ordering::Release);
                            return Some(Ok(self.held(
                                Bytes::from(
                                    topic_wire::item_begin(frame.seq, frame.total).unwrap(),
                                ),
                                false,
                            )));
                        }
                        Selection::End(error) => {
                            self.detach(false);
                            let wait_for_source = {
                                let state = self.hub.inner.lock();
                                state.terminal.is_none()
                                    && state
                                        .last_hold
                                        .as_ref()
                                        .is_some_and(|last| Arc::ptr_eq(last, &self.subscriber))
                            };
                            if wait_for_source {
                                self.pending_terminal = Some(error);
                                continue;
                            }
                            self.phase = BodyPhase::Ended;
                            let terminal = Terminal {
                                status: Status::Failed,
                                complete_items: self.complete,
                                error,
                            };
                            return Some(Ok(
                                self.held(Bytes::from(topic_wire::terminal(&terminal)), false)
                            ));
                        }
                        Selection::Wait => {
                            if self.control.cause().is_some() {
                                notified.await;
                            } else {
                                tokio::select! { _ = notified => {}, _ = self.control.requested() => {} }
                            }
                        }
                    }
                }
            }
        }
    }

    fn abort_incomplete(
        &mut self,
        message: impl Into<String>,
    ) -> Option<Result<Bytes, std::io::Error>> {
        if let Some(stream_control) = &self.subscriber.stream_control {
            stream_control.abort();
        }
        self.subscriber.unsent.lock().clear();
        self.selection_charge.take();
        self.staging.take();
        self.subscriber.selected.store(false, Ordering::Release);
        self.subscriber
            .frame_started
            .store(false, Ordering::Release);
        self.detach(true);
        self.phase = BodyPhase::Ended;
        Some(Err(std::io::Error::other(message.into())))
    }
}

struct Segment {
    storage: Option<SegmentStorage>,
    changed: Arc<Notify>,
    file_segments: Arc<AtomicUsize>,
    file: bool,
    _metadata: Arc<c2_mem::MemoryReservation>,
}
enum SegmentStorage {
    Memory(c2_mem::WindowChunk),
    File {
        mapping: c2_mem::spill::SpillMapping,
        _reservation: c2_mem::FileSpillReservation,
    },
}
impl AsRef<[u8]> for Segment {
    fn as_ref(&self) -> &[u8] {
        match self.storage.as_ref().expect("live topic segment") {
            SegmentStorage::Memory(chunk) => chunk.as_ref(),
            SegmentStorage::File { mapping, .. } => &mapping[..],
        }
    }
}
impl Drop for Segment {
    fn drop(&mut self) {
        drop(self.storage.take());
        if self.file {
            self.file_segments.fetch_sub(1, Ordering::AcqRel);
        }
        self.changed.notify_waiters();
    }
}

async fn wait_stop(hub: &Hub, shutdown: &tokio_util::sync::CancellationToken) -> CancelCause {
    loop {
        let notified = hub.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if shutdown.is_cancelled() {
            return CancelCause::Lifecycle;
        }
        if let Some(cause) = hub.stop_cause() {
            return cause;
        }
        tokio::select! { _ = notified => {}, _ = shutdown.cancelled() => return CancelCause::Lifecycle }
    }
}

async fn wait_consumer_stop(hub: &Hub) -> CancelCause {
    loop {
        let notified = hub.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if hub.consumer_stopped() {
            return CancelCause::Consumer;
        }
        notified.await;
    }
}

async fn wait_source_stop(
    hub: &Hub,
    shutdown: &tokio_util::sync::CancellationToken,
    lifecycle: bool,
) -> CancelCause {
    if lifecycle {
        wait_consumer_stop(hub).await
    } else {
        wait_stop(hub, shutdown).await
    }
}

async fn wait_open_cancel(
    upstream_wait: &tokio_util::sync::CancellationToken,
    shutdown: &tokio_util::sync::CancellationToken,
) -> CancelCause {
    // A subscription can be admitted before close and create its hub after
    // the shutdown scan. Check the relay-wide token even for those hubs.
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => CancelCause::Lifecycle,
        _ = upstream_wait.cancelled() => CancelCause::Consumer,
    }
}

async fn drive(
    relay: Arc<RelayState>,
    hub: Arc<Hub>,
    route: RouteEntry,
    topic_name: String,
    lease: Arc<UpstreamLease>,
    binding: RouteBinding,
    metadata: CallMetadata,
    leader_result: LeaderResult,
) {
    let shutdown = relay.forwarding.shutdown_token();
    let upstream_wait = hub.inner.lock().upstream_wait.clone();
    let client = lease.client();
    let options = WireSubscribeOptions {
        start: WireTopicStart::Latest,
        on_lag: WireLagPolicy::Skip,
    };
    let source = match tokio::select! {
        biased;
        cause = wait_open_cancel(&upstream_wait, &shutdown) => {
            finish_failed_open(&relay.topics, &hub, leader_result, cancelled_open(cause));
            return;
        },
        source = client.forward_subscribe_bound(&binding, &topic_name, options, &metadata) => source,
    } {
        Ok(source) => source,
        Err(error) => {
            finish_failed_open(&relay.topics, &hub, leader_result, upstream_error(error));
            return;
        }
    };
    // OPEN follows a name rather than carrying a UID. Attest that the accepted
    // subscription belongs to the registration that keys this hub.
    let attestation_expected = c2_contract::ExpectedRouteContract {
        route_name: route.name.clone(),
        crm_ns: route.crm_ns.clone(),
        crm_name: route.crm_name.clone(),
        crm_ver: route.crm_ver.clone(),
        abi_hash: route.abi_hash.clone(),
        signature_hash: route.signature_hash.clone(),
    };
    let attestation = tokio::select! {
        biased;
        cause = wait_open_cancel(&upstream_wait, &shutdown) => {
            let _ = source.cancellation().cancel(cause);
            let _ = source.completion().await;
            finish_failed_open(&relay.topics, &hub, leader_result, cancelled_open(cause));
            return;
        },
        attestation = client.attest_route_for_registration(&attestation_expected) => attestation,
    };
    let valid = attestation
        .as_ref()
        .is_ok_and(|attested| Some(attested.route_uid.as_str()) == route.route_uid.as_deref())
        && relay
            .local_route(&route.name)
            .is_some_and(|current| local_route_matches(&current, &route));
    if !valid {
        let _ = source.cancellation().cancel(CancelCause::Consumer);
        let _ = source.completion().await;
        let error = C2Error::new(
            ErrorCode::ResourceUnavailable,
            "route registration changed while opening subscription",
        );
        finish_failed_open(&relay.topics, &hub, leader_result, error);
        return;
    }
    let opened = LeaderOpened {
        head_seq: source.head_seq(),
        requires_admission: source.requires_admission(),
    };
    hub.set_source(
        HubSource {
            synchronizer: HubSynchronizer::Ipc(source.synchronizer()),
            requires_admission: opened.requires_admission,
        },
        HubCancel::Ipc(source.cancellation()),
        &shutdown,
    );
    let _ = leader_result.send(Ok(opened));
    run_source(relay, hub, TopicSource::Ipc(source)).await;
    drop(lease);
}

/// Release the old hub before notifying its waiters to join again. Only its
/// creator receives a private refusal from the attempted OPEN.
fn finish_failed_open(
    topics: &TopicHubTable,
    hub: &Arc<Hub>,
    leader_result: LeaderResult,
    error: C2Error,
) {
    if matches!(
        error.code,
        ErrorCode::AdmissionDenied | ErrorCode::CallCapacityExceeded
    ) || (error.code == ErrorCode::ProtocolViolation
        && error
            .details
            .get("stage")
            .is_some_and(|stage| stage == "call_metadata_validation"))
    {
        let mut state = hub.inner.lock();
        state.opening_abandoned = true;
        state.closing = true;
        state.upstream_done = true;
        state.last_hold.take();
        drop(state);
    } else {
        hub.fail(error.clone());
        hub.finish_upstream();
    }
    topics.remove(hub);
    hub.changed.notify_waiters();
    let _ = leader_result.send(Err(error));
}

fn cancelled_open(cause: CancelCause) -> C2Error {
    cancellation(match cause {
        CancelCause::Lifecycle => "relay_shutdown",
        CancelCause::Consumer => "consumer_cancelled",
    })
}

/// Open the single cross-relay upstream for a hub whose route this relay knows
/// only through its mesh view. The origin relay attests the registration it
/// actually serves; this relay confirms its table still describes the same
/// peer registration before publishing the source.
async fn drive_remote(
    relay: Arc<RelayState>,
    hub: Arc<Hub>,
    entry: RouteEntry,
    expected: c2_contract::ExpectedRouteContract,
    topic_name: String,
    metadata: CallMetadata,
    leader_result: LeaderResult,
) {
    let shutdown = relay.forwarding.shutdown_token();
    let upstream_wait = hub.inner.lock().upstream_wait.clone();
    let client = relay.peer_client().clone();
    let codec_tracker = hub.codec_tracker();
    let opened = match tokio::select! {
        biased;
        cause = wait_open_cancel(&upstream_wait, &shutdown) => {
            finish_failed_open(&relay.topics, &hub, leader_result, cancelled_open(cause));
            return;
        },
        opened = open_remote_upstream(
            client.clone(),
            &entry.address,
            &expected,
            &topic_name,
            &metadata,
            relay.forwarding.budget(),
            entry.max_payload_size,
            Some(codec_tracker),
        ) => opened,
    } {
        Ok(opened) => opened,
        Err(error) => {
            finish_failed_open(&relay.topics, &hub, leader_result, error);
            return;
        }
    };
    let mut source = opened.source;
    if !relay.peer_entry_matches(&entry) {
        source.cancel_handle().cancel(CancelCause::Consumer);
        let _ = source.completion().await;
        let error = C2Error::new(
            ErrorCode::ResourceUnavailable,
            "route registration changed while opening subscription",
        );
        finish_failed_open(&relay.topics, &hub, leader_result, error);
        return;
    }
    let confirm = Arc::new(RemoteConfirm::new(
        client,
        &entry.address,
        &expected,
        &topic_name,
        &opened.registration,
        &opened.token,
        relay.config().control_timeout,
    ));
    hub.set_source(
        HubSource {
            synchronizer: HubSynchronizer::Remote(confirm),
            requires_admission: opened.requires_admission,
        },
        HubCancel::Http(source.cancel_handle()),
        &shutdown,
    );
    let _ = leader_result.send(Ok(LeaderOpened {
        head_seq: opened.head_seq,
        requires_admission: opened.requires_admission,
    }));
    run_source(relay, hub, TopicSource::Http(source)).await;
}

/// The shared upstream loop of one hub: copy each frame into the relay's
/// single budgeted copy, publish it to every downstream cursor, and end the
/// hub with the real terminal outcome once the upstream finishes.
async fn run_source(relay: Arc<RelayState>, hub: Arc<Hub>, mut source: TopicSource) {
    let shutdown = relay.forwarding.shutdown_token();
    let mut cancelled = None;
    let mut pending_error = None;
    loop {
        let record = tokio::select! {
            result = source.next_record() => result,
            cause = wait_source_stop(&hub, &shutdown, cancelled == Some(CancelCause::Lifecycle)) => {
                source.cancellation().cancel(cause);
                cancelled = Some(cause);
                if cause == CancelCause::Consumer { break; }
                continue;
            }
        };
        match record {
            Ok(HubUpstreamRecord::ItemBegin { seq, total_bytes }) => {
                hub.begin_frame(seq);
                #[cfg(feature = "test-support")]
                {
                    let pause = relay.topic_pause.lock().take();
                    if let Some((entered, release)) = pause {
                        let _ = entered.send(());
                        let _ = release.await;
                    }
                }
                match receive_frame(
                    relay.forwarding.budget(),
                    &relay.topics,
                    &hub,
                    &shutdown,
                    &mut source,
                    seq,
                    total_bytes,
                )
                .await
                {
                    Ok(Some(frame)) => {
                        let mut inner = hub.inner.lock();
                        if !inner.closing {
                            if let Some(previous) = inner.latest.take() {
                                inner.history.push_back(previous);
                            }
                            inner.latest =
                                Some(LatestFrame::new(frame, hub.latest_budgets.clone()));
                            inner.latest_eligible = inner
                                .incoming
                                .take()
                                .map_or_else(HashSet::new, |(_, ids)| ids);
                            inner.prune_history();
                        }
                        drop(inner);
                        hub.changed.notify_waiters();
                    }
                    Ok(None) => {
                        // receive_frame already cancelled the interrupted copy.
                        cancelled = Some(CancelCause::Consumer);
                        break;
                    }
                    Err(error) => {
                        pending_error = Some(error);
                        source.cancellation().cancel(CancelCause::Consumer);
                        break;
                    }
                }
            }
            Ok(HubUpstreamRecord::End { error }) => {
                pending_error = Some(error.unwrap_or_else(|| {
                    C2Error::new(
                        ErrorCode::ProtocolViolation,
                        "subscription ended without an error",
                    )
                }));
                cancelled = Some(CancelCause::Consumer);
                break;
            }
            Err(error) => {
                pending_error = Some(error);
                break;
            }
        }
    }
    if cancelled.is_none() {
        source.cancellation().cancel(CancelCause::Consumer);
    }
    let terminal = source.completion().await;
    let outcome = if shutdown.is_cancelled() {
        cancellation("relay_shutdown")
    } else if let Some(error) = pending_error {
        error
    } else if cancelled == Some(CancelCause::Consumer) {
        match terminal {
            Ok(Some(error)) => error,
            Ok(None) => cancellation("consumer_cancelled"),
            Err(error) => error,
        }
    } else {
        match terminal {
            Ok(Some(error)) => error,
            Ok(None) => C2Error::new(
                ErrorCode::ProtocolViolation,
                "subscription ended without an error",
            ),
            Err(error) => error,
        }
    };
    hub.fail(outcome);
    hub.finish_upstream();
    relay.topics.remove(&hub);
}

/// Compute one concrete memory/file layout for a frame of `total` bytes within
/// `(available_memory, available_file)`. Reused for both live allocation and
/// steady-state feasibility so a frame never waits on memory that cannot even
/// cover its own file-spill staging window and chunk metadata.
fn plan_frame_storage(
    total: u64,
    available_memory: u64,
    available_file: u64,
) -> Result<Option<(u64, u64, u64, bool)>, C2Error> {
    // Empty frames still retain a frame and history entry, so their
    // metadata must consume the same bounded relay memory domain.
    let direct_width = total.min(c2_config::CHUNK_SIZE).max(1);
    let direct_metadata = frame_metadata_bytes(total, direct_width)?;
    if total
        .checked_add(direct_metadata)
        .is_some_and(|charge| charge <= available_memory)
    {
        return Ok(Some((total, direct_width, direct_metadata, false)));
    }
    if available_memory == 0 {
        return Ok(None);
    }
    let width = c2_config::CHUNK_SIZE.min(total).min(available_memory / 2);
    if width == 0 {
        return Ok(None);
    }
    let metadata = frame_metadata_bytes(total, width)?;
    Ok(width.checked_add(metadata).and_then(|overhead| {
        let direct = available_memory.checked_sub(overhead)?;
        let file_bytes = total.saturating_sub(direct);
        (file_bytes <= available_file).then_some((direct, width, metadata, true))
    }))
}

async fn receive_frame(
    budget: &DomainBudget,
    topics: &TopicHubTable,
    hub: &Arc<Hub>,
    shutdown: &tokio_util::sync::CancellationToken,
    source: &mut TopicSource,
    seq: u64,
    total: u64,
) -> Result<Option<HubFrame>, C2Error> {
    let limits = budget.snapshot();
    let max_memory = limits.memory.limit_bytes;
    let max_file = limits.file_spill.limit_bytes;
    if max_memory == 0 {
        return Err(capacity("relay has no memory for a topic copy window"));
    }
    if plan_frame_storage(total, max_memory, max_file)?.is_none() {
        return Err(capacity(
            "topic frame exceeds relay memory and file spill budgets",
        ));
    }
    let mut lifecycle = false;
    let (memory_data, width, metadata_bytes, file_backed, mut memory, mut file_reservations) = loop {
        let snapshot = budget.snapshot();
        let available_memory = snapshot.memory.limit_bytes - snapshot.memory.used_bytes;
        let available_file = snapshot.file_spill.limit_bytes - snapshot.file_spill.used_bytes;
        if total > available_memory && hub.evict_history() {
            continue;
        }
        let plan = plan_frame_storage(total, available_memory, available_file)?;
        if let Some((memory_data, width, metadata_bytes, file_backed)) = plan {
            let memory_charge = memory_data
                .checked_add(metadata_bytes)
                .and_then(|charge| charge.checked_add(if file_backed { width } else { 0 }))
                .ok_or_else(|| capacity("topic frame memory size overflow"))?;
            if let Ok(memory) = budget.try_reserve_memory(memory_charge) {
                let mut files = VecDeque::new();
                let mut file_remaining = total - memory_data;
                let mut reserved = true;
                while file_remaining != 0 {
                    let n = file_remaining.min(width);
                    match budget.try_reserve_file_spill(n) {
                        Ok(value) => files.push_back(value),
                        Err(_) => {
                            reserved = false;
                            break;
                        }
                    }
                    file_remaining -= n;
                }
                if reserved {
                    break (
                        memory_data,
                        width,
                        metadata_bytes,
                        file_backed,
                        memory,
                        files,
                    );
                }
                drop(files);
                drop(memory);
            }
        }
        let notified = hub.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let budget_notified = hub.budget_changed.notified();
        tokio::pin!(budget_notified);
        budget_notified.as_mut().enable();
        if hub.evict_history() {
            continue;
        }
        if shutdown.is_cancelled() {
            // No downstream has begun this source frame. Do not wait for an
            // un-evicted stopped reader to release its earlier frame before
            // cancelling the shared upstream and letting the Host drain.
            let cancellation = source.cancellation();
            cancellation.cancel(CancelCause::Lifecycle);
            cancellation.cancel(CancelCause::Consumer);
            return Ok(None);
        }
        if topics.evict_stalled_across(hub, shutdown) {
            tokio::task::yield_now().await;
            continue;
        }
        // Other live topics retain their latest frame until they advance, and
        // live topic codecs retain their workspace until the subscription ends.
        // If those retained backings leave no valid layout even after every
        // transient allocation drains, waiting cannot make progress.
        let minimum_metadata =
            frame_metadata_bytes(total, total.min(c2_config::CHUNK_SIZE).max(1))?;
        let (retained_memory, retained_file) = *hub.latest_budgets.totals.lock();
        let codec_memory = hub.latest_budgets.codec_bytes.load(Ordering::Acquire);
        let usable_memory = max_memory
            .saturating_sub(retained_memory)
            .saturating_sub(codec_memory);
        let usable_file = max_file.saturating_sub(retained_file);
        if plan_frame_storage(total, usable_memory, usable_file)?.is_none() {
            return Err(capacity("other active topics retain the relay budget"));
        }
        let minimum_memory = if available_file == 0 {
            total.saturating_add(minimum_metadata)
        } else {
            total
                .saturating_sub(available_file)
                .saturating_add(1)
                .saturating_add(minimum_metadata)
                .min(total.saturating_add(minimum_metadata))
        };
        // The lower bound above does not include the actual chunk geometry.
        // Once that geometry has failed, reserving an already available lower
        // bound would wake immediately and spin without changing the plan.
        let desired_memory = minimum_memory.max(available_memory.saturating_add(1));
        if desired_memory > max_memory && hub.file_segments.load(Ordering::Acquire) == 0 {
            return Err(capacity("relay file spill budget is unavailable"));
        }
        tokio::select! {
            result = budget.reserve_memory(desired_memory), if desired_memory <= max_memory => {
                drop(result.map_err(|e| capacity(e.to_string()))?);
            },
            _ = notified => {},
            _ = budget_notified => {},
            cause = wait_source_stop(hub, shutdown, lifecycle) => {
                let cancel = source.cancellation();
                cancel.cancel(cause);
                // No window is available and no subscriber has selected this copy.
                cancel.cancel(CancelCause::Consumer);
                return Ok(None);
            },
        }
    };
    let metadata = Arc::new(
        memory
            .split_off(metadata_bytes)
            .map_err(|e| capacity(e.to_string()))?,
    );
    let staging = if file_backed {
        Some(
            memory
                .split_off(width)
                .map_err(|e| capacity(e.to_string()))?
                .into_reusable_window(),
        )
    } else {
        None
    };
    let mut remaining = total;
    let mut memory_remaining = memory_data;
    let mut chunks = Vec::new();
    while remaining != 0 {
        let n = if memory_remaining != 0 {
            remaining.min(memory_remaining).min(width)
        } else {
            remaining.min(width)
        };
        let file = memory_remaining == 0;
        let window = if file {
            staging
                .as_ref()
                .expect("file staging window")
                .reserve(n)
                .await
                .map_err(|e| capacity(e.to_string()))?
        } else {
            let reserve = memory.split_off(n).map_err(|e| capacity(e.to_string()))?;
            reserve
                .into_reusable_window()
                .reserve(n)
                .await
                .map_err(|e| capacity(e.to_string()))?
        };
        let cancellation = source.cancellation();
        let read = source.read_chunk(window, n as usize);
        tokio::pin!(read);
        let chunk = loop {
            tokio::select! {
                result = &mut read => break match result {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => return Err(C2Error::new(ErrorCode::ResourceUnavailable, "upstream ended during topic frame")),
                    Err(error) => return Err(error),
                },
                cause = wait_source_stop(hub, shutdown, lifecycle) => {
                    cancellation.cancel(cause);
                    if cause == CancelCause::Lifecycle {
                        lifecycle = true;
                    } else { return Ok(None); }
                },
            }
        };
        let got = chunk.as_ref().len() as u64;
        if got != n {
            return Err(C2Error::new(
                ErrorCode::ProtocolViolation,
                "short topic copy window",
            ));
        }
        let storage = if file {
            let (mut mapping, _) =
                c2_mem::create_file_spill(n as usize, &c2_config::default_spill_dir())
                    .map_err(|e| capacity(e.to_string()))?;
            mapping[..].copy_from_slice(chunk.as_ref());
            drop(chunk);
            SegmentStorage::File {
                mapping,
                _reservation: file_reservations
                    .pop_front()
                    .expect("reserved file segment"),
            }
        } else {
            memory_remaining -= n;
            SegmentStorage::Memory(chunk)
        };
        if file {
            hub.file_segments.fetch_add(1, Ordering::AcqRel);
        }
        chunks.push(Bytes::from_owner(Segment {
            storage: Some(storage),
            changed: hub.budget_changed.clone(),
            file_segments: hub.file_segments.clone(),
            file,
            _metadata: metadata.clone(),
        }));
        remaining -= n;
    }
    Ok(Some(HubFrame {
        seq,
        total,
        chunks,
        memory_bytes: memory_data + metadata_bytes,
        file_bytes: total - memory_data,
        _metadata: metadata,
    }))
}

fn frame_metadata_bytes(total: u64, width: u64) -> Result<u64, C2Error> {
    let count = total
        .div_ceil(width)
        .checked_add(1)
        .ok_or_else(|| capacity("topic chunk count overflow"))?;
    let per_chunk = std::mem::size_of::<Segment>()
        + std::mem::size_of::<Bytes>()
        + std::mem::size_of::<c2_mem::FileSpillReservation>()
        + 4 * std::mem::size_of::<usize>();
    count
        .checked_mul(per_chunk as u64)
        .and_then(|n| n.checked_add(std::mem::size_of::<HubFrame>() as u64))
        .ok_or_else(|| capacity("topic frame metadata size overflow"))
}

#[cfg(test)]
mod tests {
    use super::super::forwarding::ForwardingDomain;
    use super::super::test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH, test_state_for_client};
    use super::super::types::{Locality, PeerAddress};
    use super::*;
    use c2_contract::ExpectedRouteContract;
    use futures::StreamExt;
    use std::net::SocketAddr;
    use std::time::Duration;

    fn remote_test_route(address: SocketAddr) -> (RouteEntry, ExpectedRouteContract) {
        let expected = ExpectedRouteContract {
            route_name: "grid".into(),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
        };
        let route = RouteEntry {
            name: expected.route_name.clone(),
            relay_id: "origin".into(),
            address: PeerAddress::http(format!("http://{address}")),
            server_id: None,
            server_instance_id: None,
            ipc_address: None,
            crm_ns: expected.crm_ns.clone(),
            crm_name: expected.crm_name.clone(),
            crm_ver: expected.crm_ver.clone(),
            abi_hash: expected.abi_hash.clone(),
            signature_hash: expected.signature_hash.clone(),
            max_payload_size: 1024,
            route_uid: None,
            locality: Locality::Peer,
            registered_at: 1.0,
        };
        (route, expected)
    }

    async fn remote_test_subscription(
        state: Arc<RelayState>,
        route: RouteEntry,
        expected: ExpectedRouteContract,
        admitted: (OperationPermit, TaskTrackerToken),
    ) -> Result<Response, C2Error> {
        subscribe_remote(
            state,
            route,
            expected,
            "state".into(),
            WireSubscribeOptions {
                start: WireTopicStart::Latest,
                on_lag: WireLagPolicy::Skip,
            },
            CallMetadata::default(),
            admitted.0,
            admitted.1,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn shutdown_drains_a_remote_subscription_admitted_before_its_hub_exists() {
        // The origin accepts the TCP handshake but withholds all HTTP response bytes.
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (route, expected) = remote_test_route(origin.local_addr().unwrap());
        let state = test_state_for_client();
        let admitted = state.forwarding.admit_subscription().unwrap();
        state.forwarding.close();
        state.topics.cancel_sources_for_shutdown();

        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                remote_test_subscription(state.clone(), route, expected, admitted),
                state.forwarding.drain(),
            )
        })
        .await
        .expect("shutdown must drain a hub missed by the cancellation scan");
        let error = result.expect_err("the subscription must observe relay shutdown");
        assert_eq!(error.code, ErrorCode::CallCancelled);
        assert_eq!(error.details["cause"], "relay_shutdown");
        assert!(state.topics.hubs.lock().is_empty());
        assert_eq!(state.forwarding.snapshot().used_operations, 0);
    }

    #[tokio::test]
    async fn only_the_last_topic_subscriber_can_abandon_a_lifecycle_cancelled_source() {
        use axum::extract::{Path, RawQuery};
        use axum::routing::{delete, post};

        const UPSTREAM_TOKEN: &str = "0123456789abcdef0123456789abcdef";
        const WAIT: Duration = Duration::from_secs(2);
        for drop_body in [false, true] {
            let host = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (route, expected) = remote_test_route(host.local_addr().unwrap());
            let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let finish = Arc::new(Notify::new());
            let acknowledge_lifecycle = Arc::new(Notify::new());
            let origin = axum::Router::new()
                .route(
                    c2_http::TOPIC_SUBSCRIBE_PATH,
                    post({
                        let finish = finish.clone();
                        move || async {
                            let terminal = futures::stream::once(async move {
                                finish.notified().await;
                                let mut bytes = topic_wire::ready(1).unwrap();
                                bytes.extend(topic_wire::terminal(&Terminal {
                                    status: Status::Failed,
                                    complete_items: 0,
                                    error: cancellation("relay_shutdown"),
                                }));
                                Ok::<_, std::io::Error>(Bytes::from(bytes))
                            });
                            Response::builder()
                                .header(header::CONTENT_TYPE, topic_wire::MEDIA_TYPE)
                                .header("x-c2-call-token", UPSTREAM_TOKEN)
                                .header(
                                    super::super::topic_remote::REGISTRATION_HEADER,
                                    "a".repeat(64),
                                )
                                .header(TOPIC_ADMISSION_REQUIRED_HEADER, "0")
                                .header(TOPIC_HEAD_SEQ_HEADER, "0")
                                .body(Body::from_stream(terminal))
                                .unwrap()
                        }
                    }),
                )
                .route(
                    c2_http::TOPIC_CONFIRM_PATH,
                    post(|| async { r#"{"head_seq":0}"# }),
                )
                .route(
                    "/_calls/{token}",
                    delete({
                        let acknowledge_lifecycle = acknowledge_lifecycle.clone();
                        let lifecycle_attempted = Arc::new(AtomicBool::new(false));
                        move |Path(token): Path<String>, RawQuery(query): RawQuery| async move {
                            let query = query.unwrap();
                            let lifecycle = query == "cause=lifecycle";
                            sent.send((token, query)).unwrap();
                            if lifecycle {
                                if !lifecycle_attempted.swap(true, Ordering::AcqRel) {
                                    return StatusCode::SERVICE_UNAVAILABLE;
                                }
                                acknowledge_lifecycle.notified().await;
                            }
                            StatusCode::NO_CONTENT
                        }
                    }),
                );
            let origin_task = tokio::spawn(async move { axum::serve(host, origin).await.unwrap() });
            let state = test_state_for_client();
            state.with_route_table_mut(|table| assert!(table.register_route(route.clone())));
            let subscribe = || {
                remote_test_subscription(
                    state.clone(),
                    route.clone(),
                    expected.clone(),
                    state.forwarding.admit_subscription().unwrap(),
                )
            };
            let first = tokio::time::timeout(WAIT, subscribe())
                .await
                .unwrap()
                .unwrap();
            let last = tokio::time::timeout(WAIT, subscribe())
                .await
                .unwrap()
                .unwrap();
            let first_token = first.headers()["x-c2-call-token"]
                .to_str()
                .unwrap()
                .to_owned();
            let last_token = last.headers()["x-c2-call-token"]
                .to_str()
                .unwrap()
                .to_owned();
            let mut last = last.into_body().into_data_stream();

            assert!(
                state
                    .forwarding
                    .cancel_stream(&first_token, CancelCause::Lifecycle)
            );
            drop(first);
            let hub = state
                .topics
                .hubs
                .lock()
                .values()
                .next()
                .unwrap()
                .upgrade()
                .unwrap();
            assert_eq!(hub.stop_cause(), None);
            let source_cancel = hub.inner.lock().source_cancel.clone().unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );
            let ready = tokio::time::timeout(WAIT, last.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(ready.as_ref(), topic_wire::ready(1).unwrap());
            drop(ready);

            assert!(
                state
                    .forwarding
                    .cancel_stream(&last_token, CancelCause::Lifecycle)
            );
            assert!(futures::poll!(last.next()).is_pending());
            assert_eq!(
                tokio::time::timeout(WAIT, requests.recv()).await.unwrap(),
                Some((UPSTREAM_TOKEN.into(), "cause=lifecycle".into()))
            );
            source_cancel.cancel(CancelCause::Lifecycle);
            let mut last = Some(last);
            if drop_body {
                drop(last.take());
            } else {
                assert!(
                    state
                        .forwarding
                        .cancel_stream(&last_token, CancelCause::Consumer)
                );
            }
            assert_eq!(
                tokio::time::timeout(WAIT, requests.recv()).await.unwrap(),
                Some((UPSTREAM_TOKEN.into(), "cause=lifecycle".into())),
                "a transient control failure must retry the first cause on the pinned source",
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );
            acknowledge_lifecycle.notify_one();
            assert_eq!(
                tokio::time::timeout(WAIT, requests.recv()).await.unwrap(),
                Some((UPSTREAM_TOKEN.into(), "cause=consumer".into()))
            );
            source_cancel.cancel(CancelCause::Consumer);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );
            finish.notify_one();
            if let Some(mut last) = last {
                let terminal = tokio::time::timeout(WAIT, last.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let terminal =
                    topic_wire::decode_terminal(&terminal[topic_wire::RECORD_HEADER_LEN..])
                        .unwrap();
                assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
                assert_eq!(terminal.error.details["cause"], "relay_shutdown");
            }
            state.forwarding.close();
            tokio::time::timeout(WAIT, state.forwarding.drain())
                .await
                .unwrap();
            origin_task.abort();
        }
    }

    fn body(hub: Arc<Hub>, domain: &ForwardingDomain, id: u64, lag: WireLagPolicy) -> BodyState {
        let (permit, tracked) = domain.admit_subscription().unwrap();
        let (_, control) = domain.register_stream().unwrap();
        let subscriber = Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: None,
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(1),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        hub.inner
            .lock()
            .subscribers
            .insert(id, Arc::downgrade(&subscriber));
        BodyState {
            hub,
            subscriber,
            control,
            shutdown: domain.shutdown_token(),
            done: tokio_util::sync::CancellationToken::new(),
            id,
            next_seq: 1,
            lag,
            phase: BodyPhase::Ready,
            pending: None,
            front_offset: 0,
            complete: 0,
            pending_terminal: None,
            budget: domain.budget().clone(),
            selection_charge: None,
            staging: None,
            compressed: false,
            codec_hold: None,
        }
    }

    #[tokio::test]
    async fn lifecycle_cancel_ends_only_the_selected_topic_subscriber() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut leaving = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        let mut sibling = body(hub.clone(), &domain, 2, WireLagPolicy::Skip);
        hub.inner.lock().latest = Some(LatestFrame::new(
            HubFrame {
                seq: 1,
                total: 3,
                chunks: vec![Bytes::from_static(b"abc")],
                memory_bytes: 0,
                file_bytes: 0,
                _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
            },
            hub.latest_budgets.clone(),
        ));
        let _ready = leaving.next().await.unwrap().unwrap();
        let _begin = leaving.next().await.unwrap().unwrap();
        leaving.control.cancel(CancelCause::Lifecycle);
        let _data_header = leaving.next().await.unwrap().unwrap();
        assert_eq!(leaving.next().await.unwrap().unwrap(), "abc");
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), leaving.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let terminal =
            topic_wire::decode_terminal(&terminal[topic_wire::RECORD_HEADER_LEN..]).unwrap();
        assert_eq!(terminal.complete_items, 1);
        assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
        assert_eq!(terminal.error.details["cause"], "relay_shutdown");
        assert_eq!(hub.stop_cause(), None);
        let _ready = sibling.next().await.unwrap().unwrap();
        let _begin = sibling.next().await.unwrap().unwrap();
        let _data_header = sibling.next().await.unwrap().unwrap();
        assert_eq!(sibling.next().await.unwrap().unwrap(), "abc");
    }

    #[tokio::test]
    async fn skip_and_error_subscribers_have_independent_cursors() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut fast = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        let mut slow = body(hub.clone(), &domain, 2, WireLagPolicy::Error);
        {
            let frame = |seq| {
                LatestFrame::new(
                    HubFrame {
                        seq,
                        total: 3,
                        chunks: vec![Bytes::from_static(b"abc")],
                        memory_bytes: 0,
                        file_bytes: 0,
                        _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
                    },
                    hub.latest_budgets.clone(),
                )
            };
            let mut state = hub.inner.lock();
            state.history.push_back(frame(2));
            state.latest = Some(frame(3));
        }
        let _ = fast.next().await.unwrap().unwrap();
        let _ = slow.next().await.unwrap().unwrap();
        let begin = fast.next().await.unwrap().unwrap();
        let (kind, _) = topic_wire::decode_header(begin[..9].try_into().unwrap()).unwrap();
        assert_eq!(kind, RecordKind::ItemBegin);
        assert_eq!(u64::from_le_bytes(begin[9..17].try_into().unwrap()), 3);
        let end = slow.next().await.unwrap().unwrap();
        let terminal = topic_wire::decode_terminal(&end[9..]).unwrap();
        assert_eq!(terminal.error.code, ErrorCode::SubscriptionLagged);
        assert_eq!(
            terminal.error.details.get("dropped").map(String::as_str),
            Some("1")
        );
        assert_eq!(terminal.error.details["available_first_seq"], "2");
        assert_eq!(terminal.error.details["available_last_seq"], "3");
        let data_header = fast.next().await.unwrap().unwrap();
        assert_eq!(
            topic_wire::decode_header(data_header[..9].try_into().unwrap()).unwrap(),
            (RecordKind::ItemData, 3)
        );
        assert_eq!(
            fast.next().await.unwrap().unwrap(),
            Bytes::from_static(b"abc")
        );
        assert_eq!(hub.inner.lock().subscribers.len(), 1);
    }

    #[tokio::test]
    async fn subscriber_receives_retained_history_before_latest() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let frame = |seq, bytes| {
            LatestFrame::new(
                HubFrame {
                    seq,
                    total: 1,
                    chunks: vec![Bytes::from_static(bytes)],
                    memory_bytes: 0,
                    file_bytes: 0,
                    _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
                },
                hub.latest_budgets.clone(),
            )
        };
        {
            let mut state = hub.inner.lock();
            state.joiners = 1;
            state.history.push_back(frame(1, b"a"));
            state.latest = Some(frame(2, b"b"));
            state.prune_history();
            assert_eq!(state.history.len(), 1);
        }
        let mut subscriber = body(hub.clone(), &domain, 1, WireLagPolicy::Error);
        {
            let mut state = hub.inner.lock();
            state.joiners = 0;
            state.prune_history();
        }
        let _ready = subscriber.next().await.unwrap().unwrap();
        let first = subscriber.next().await.unwrap().unwrap();
        assert_eq!(u64::from_le_bytes(first[9..17].try_into().unwrap()), 1);
        let _data_header = subscriber.next().await.unwrap().unwrap();
        assert_eq!(
            subscriber.next().await.unwrap().unwrap(),
            Bytes::from_static(b"a")
        );
        let second = subscriber.next().await.unwrap().unwrap();
        assert_eq!(u64::from_le_bytes(second[9..17].try_into().unwrap()), 2);
        assert!(hub.inner.lock().history.is_empty());
    }

    #[tokio::test]
    async fn selected_frame_keeps_its_send_window_when_other_work_exhausts_memory() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: 4096,
            ..Default::default()
        }));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut subscriber = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        hub.inner.lock().latest = Some(LatestFrame::new(
            HubFrame {
                seq: 1,
                total: 3,
                chunks: vec![Bytes::from_static(b"abc")],
                memory_bytes: 0,
                file_bytes: 0,
                _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
            },
            hub.latest_budgets.clone(),
        ));
        let _ready = subscriber.next().await.unwrap().unwrap();
        let begin = subscriber.next().await.unwrap().unwrap();
        assert_eq!(
            topic_wire::decode_header(begin[..9].try_into().unwrap())
                .unwrap()
                .0,
            RecordKind::ItemBegin
        );
        let snapshot = domain.budget().snapshot();
        let _other = domain
            .budget()
            .try_reserve_memory(snapshot.memory.limit_bytes - snapshot.memory.used_bytes)
            .unwrap();
        let header = subscriber.next().await.unwrap().unwrap();
        assert_eq!(
            topic_wire::decode_header(header[..9].try_into().unwrap()).unwrap(),
            (RecordKind::ItemData, 3)
        );
        assert_eq!(
            subscriber.next().await.unwrap().unwrap(),
            Bytes::from_static(b"abc")
        );
    }

    #[tokio::test]
    async fn large_frame_uses_chunk_sized_transport_window_when_budget_allows() {
        let chunk_size = usize::try_from(
            c2_config::REMOTE_PAYLOAD_CHUNK_SIZE
                .min(c2_config::CHUNK_SIZE)
                .max(1),
        )
        .unwrap();
        let domain = ForwardingDomain::new(DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: (chunk_size as u64) * 16,
            ..Default::default()
        }));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut subscriber = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        let chunk = Bytes::from(vec![0x5a; chunk_size]);
        hub.inner.lock().latest = Some(LatestFrame::new(
            HubFrame {
                seq: 1,
                total: (chunk_size * 2) as u64,
                chunks: vec![chunk.clone(), chunk],
                memory_bytes: 0,
                file_bytes: 0,
                _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
            },
            hub.latest_budgets.clone(),
        ));
        let _ready = subscriber.next().await.unwrap().unwrap();
        let _begin = subscriber.next().await.unwrap().unwrap();
        for _ in 0..2 {
            let header = subscriber.next().await.unwrap().unwrap();
            assert_eq!(
                topic_wire::decode_header(header[..9].try_into().unwrap()).unwrap(),
                (RecordKind::ItemData, chunk_size as u64)
            );
            let data = subscriber.next().await.unwrap().unwrap();
            assert_eq!(data.len(), chunk_size);
        }
    }

    #[tokio::test]
    async fn capacity_refusal_before_item_begin_is_a_canonical_terminal() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: 4096,
            ..Default::default()
        }));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut subscriber = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        let _other_subscriber = body(hub.clone(), &domain, 2, WireLagPolicy::Skip);
        hub.inner.lock().latest = Some(LatestFrame::new(
            HubFrame {
                seq: 1,
                total: 3,
                chunks: vec![Bytes::from_static(b"abc")],
                memory_bytes: 0,
                file_bytes: 0,
                _metadata: Arc::new(domain.budget().try_reserve_memory(0).unwrap()),
            },
            hub.latest_budgets.clone(),
        ));
        let _ready = subscriber.next().await.unwrap().unwrap();
        let memory = domain.budget().snapshot().memory;
        let _other_work = domain
            .budget()
            .try_reserve_memory(memory.limit_bytes - memory.used_bytes)
            .unwrap();
        let bytes = subscriber.next().await.unwrap().unwrap();
        assert_eq!(
            topic_wire::decode_header(bytes[..9].try_into().unwrap())
                .unwrap()
                .0,
            RecordKind::Terminal
        );
        let terminal = topic_wire::decode_terminal(&bytes[9..]).unwrap();
        assert_eq!(terminal.complete_items, 0);
        assert_eq!(terminal.error.code, ErrorCode::CallCapacityExceeded);
    }

    #[tokio::test]
    async fn last_slot_stays_reserved_until_old_upstream_finishes() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(&c2_config::DomainLimits {
            max_outstanding_calls: 1,
            ..Default::default()
        }));
        let table = TopicHubTable::default();
        let (permit, tracked) = domain.admit_subscription().unwrap();
        let subscriber = Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: None,
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(1),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        let key = HubKey {
            scope: HubScope::Local {
                instance: "i".into(),
                route_uid: "r".into(),
            },
            topic: "state".into(),
        };
        let (old, leader, guard) = table.join(key, subscriber.clone()).await;
        assert!(leader);
        drop(guard);
        drop(subscriber);
        assert!(
            domain.admit_subscription().is_err(),
            "the original slot belongs to upstream cleanup"
        );
        old.fail(cancellation("consumer_cancelled"));
        old.finish_upstream();
        let (_permit, _tracked) = domain.admit_subscription().unwrap();
    }

    #[tokio::test]
    async fn an_isolated_hub_holds_its_last_slot_until_the_upstream_drains() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(&c2_config::DomainLimits {
            max_outstanding_calls: 1,
            ..Default::default()
        }));
        let table = TopicHubTable::default();
        let (permit, tracked) = domain.admit_subscription().unwrap();
        let subscriber = Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: None,
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(1),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        let key = HubKey {
            scope: HubScope::Local {
                instance: "i".into(),
                route_uid: "r".into(),
            },
            topic: "state".into(),
        };
        let (hub, _, guard) = table.join(key, subscriber.clone()).await;
        // A confirm refusal isolates the hub for downstream readers while its
        // old HTTP upstream is still draining: terminal, but not drained.
        hub.fail(C2Error::new(ErrorCode::ResourceNotFound, "route gone"));
        drop(guard);
        drop(subscriber);
        assert!(
            domain.admit_subscription().is_err(),
            "the last slot belongs to the draining upstream"
        );
        // `run_source` completes the upstream cleanup and releases the slot.
        hub.finish_upstream();
        let (_permit, _tracked) = domain.admit_subscription().unwrap();
    }

    #[tokio::test]
    async fn shutdown_and_last_leave_cancel_the_upstream_wait_token() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let table = TopicHubTable::default();
        let make_subscriber = || {
            let (permit, tracked) = domain.admit_subscription().unwrap();
            Arc::new(Subscriber {
                _permit: permit,
                _tracked: tracked,
                stream_control: None,
                origin_token: OnceLock::new(),
                detached: AtomicBool::new(false),
                selected: AtomicBool::new(false),
                frame_started: AtomicBool::new(false),
                evicted: AtomicBool::new(false),
                unsent: Mutex::new(VecDeque::new()),
                next_seq: AtomicU64::new(1),
                sequence_exhausted: AtomicBool::new(false),
                inflight_chunks: AtomicUsize::new(0),
                changed: Notify::new(),
            })
        };
        // The last downstream leaves while the driver is still opening.
        let (first, _, guard) = table
            .join(
                HubKey {
                    scope: HubScope::Local {
                        instance: "i".into(),
                        route_uid: "a".into(),
                    },
                    topic: "state".into(),
                },
                make_subscriber(),
            )
            .await;
        let wait = first.inner.lock().upstream_wait.clone();
        assert!(!wait.is_cancelled());
        drop(guard);
        assert!(
            wait.is_cancelled(),
            "the last downstream leaving must unblock the opening wait"
        );
        // Relay shutdown reaches even hubs with no source handle yet.
        let (second, _, guard) = table
            .join(
                HubKey {
                    scope: HubScope::Local {
                        instance: "i".into(),
                        route_uid: "b".into(),
                    },
                    topic: "state".into(),
                },
                make_subscriber(),
            )
            .await;
        let wait = second.inner.lock().upstream_wait.clone();
        assert!(!wait.is_cancelled());
        table.cancel_sources_for_shutdown();
        assert!(
            wait.is_cancelled(),
            "shutdown must cancel an opening upstream's wait"
        );
        drop(guard);
    }

    #[tokio::test]
    async fn a_stalled_reader_on_one_topic_frees_memory_for_another() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let table = TopicHubTable::default();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let (permit, tracked) = domain.admit_subscription().unwrap();
        let stalled_control = Arc::<ResponseStreamControl>::default();
        let stalled = Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: Some(stalled_control.clone()),
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(1),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        let (topic_x, _, guard_x) = table
            .join(
                HubKey {
                    scope: HubScope::Local {
                        instance: "i".into(),
                        route_uid: "x".into(),
                    },
                    topic: "state".into(),
                },
                stalled.clone(),
            )
            .await;
        drop(guard_x);
        let (permit, tracked) = domain.admit_subscription().unwrap();
        let healthy = Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: None,
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(1),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        let (topic_y, _, guard_y) = table
            .join(
                HubKey {
                    scope: HubScope::Local {
                        instance: "i".into(),
                        route_uid: "y".into(),
                    },
                    topic: "state".into(),
                },
                healthy.clone(),
            )
            .await;
        drop(guard_y);
        // Topic X's reader stopped reading mid-frame and holds old memory;
        // topic Y's own hub has nothing evictable.
        stalled.frame_started.store(true, Ordering::Release);
        stalled_control.set_blocked(true);
        {
            let id = 1;
            topic_x
                .inner
                .lock()
                .subscribers
                .insert(id, Arc::downgrade(&stalled));
        }
        assert!(
            table.evict_stalled_across(&topic_y, &shutdown),
            "a stalled reader on another topic must be evictable"
        );
        assert!(stalled.evicted.load(Ordering::Acquire));
        assert!(stalled.detached.load(Ordering::Acquire));
        assert!(topic_x.inner.lock().subscribers.is_empty());
        // The healthy topic's reader stays untouched.
        assert!(!healthy.evicted.load(Ordering::Acquire));
    }

    fn joining_subscriber(domain: &ForwardingDomain) -> Arc<Subscriber> {
        let (permit, tracked) = domain.admit_subscription().unwrap();
        Arc::new(Subscriber {
            _permit: permit,
            _tracked: tracked,
            stream_control: None,
            origin_token: OnceLock::new(),
            detached: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            frame_started: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
            unsent: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(0),
            sequence_exhausted: AtomicBool::new(false),
            inflight_chunks: AtomicUsize::new(0),
            changed: Notify::new(),
        })
    }

    #[tokio::test]
    async fn private_topic_open_refusals_wake_an_already_joined_follower() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let key = HubKey {
            scope: HubScope::Local {
                instance: "i".into(),
                route_uid: "r".into(),
            },
            topic: "state".into(),
        };
        for error in [
            C2Error::new(ErrorCode::AdmissionDenied, "denied"),
            C2Error::new(ErrorCode::CallCapacityExceeded, "admission full"),
            C2Error::new(ErrorCode::ProtocolViolation, "invalid metadata").with_details(
                BTreeMap::from([("stage".into(), "call_metadata_validation".into())]),
            ),
        ] {
            let table = TopicHubTable::default();
            let (hub, leader, guard) = table.join(key.clone(), joining_subscriber(&domain)).await;
            assert!(leader);
            let waiter = joining_subscriber(&domain);
            let (waiting_hub, leader, waiter_guard) = table.join(key.clone(), waiter.clone()).await;
            assert!(!leader);
            assert!(Arc::ptr_eq(&hub, &waiting_hub));

            let pending = waiting_hub.source();
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());
            let (tx, rx) = oneshot::channel();
            let code = error.code;
            finish_failed_open(&table, &hub, tx, error);
            assert!(matches!(rx.await.unwrap(), Err(error) if error.code == code));
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(5), pending).await,
                Ok(Ok(JoinedSource::RetryJoin))
            ));
            drop(waiter_guard);
            drop(guard);
            assert_eq!(domain.snapshot().used_operations, 1);

            let (new, leader, _guard) = table.join(key.clone(), waiter).await;
            assert!(leader);
            assert!(!Arc::ptr_eq(&hub, &new));
            assert_eq!(domain.snapshot().used_operations, 1);
        }
    }

    #[tokio::test]
    async fn closing_hub_does_not_overlap_a_new_upstream() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let table = Arc::new(TopicHubTable::default());
        let key = HubKey {
            scope: HubScope::Local {
                instance: "i".into(),
                route_uid: "r".into(),
            },
            topic: "state".into(),
        };
        let (old, _, guard) = table.join(key.clone(), joining_subscriber(&domain)).await;
        drop(guard);
        let subscriber = joining_subscriber(&domain);
        let next = {
            let table = table.clone();
            let key = key.clone();
            tokio::spawn(async move { table.join(key, subscriber).await })
        };
        tokio::task::yield_now().await;
        assert!(!next.is_finished());
        old.fail(cancellation("consumer_cancelled"));
        old.finish_upstream();
        let (new, leader, guard) = next.await.unwrap();
        assert!(leader);
        assert!(!Arc::ptr_eq(&old, &new));
        // A delayed terminal from the old instance must not change the new one.
        old.fail(cancellation("host_shutdown"));
        table.remove(&old);
        assert!(new.inner.lock().terminal.is_none());
        assert!(Weak::ptr_eq(
            table.hubs.lock().get(&new.key).unwrap(),
            &Arc::downgrade(&new),
        ));
        table.remove(&new);
        assert!(table.hubs.lock().is_empty());
        drop(guard);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selecting_rechecks_consumer_cancellation_after_acquiring_hub_lock() {
        let domain = ForwardingDomain::new(DomainBudget::from_limits(
            &c2_config::DomainLimits::default(),
        ));
        let hub = Arc::new(Hub {
            key: HubKey {
                scope: HubScope::Local {
                    instance: "i".into(),
                    route_uid: "r".into(),
                },
                topic: "state".into(),
            },
            inner: Mutex::new(HubState::default()),
            changed: Arc::new(Notify::new()),
            budget_changed: Arc::new(Notify::new()),
            file_segments: Arc::new(AtomicUsize::new(0)),
            latest_budgets: Arc::new(LatestBudgets::default()),
        });
        let mut sub = body(hub.clone(), &domain, 1, WireLagPolicy::Skip);
        let control = sub.control.clone();
        let _ready = sub.next().await.unwrap().unwrap();

        // Hold hub.inner so sub.next() passes its pre-lock cancellation check
        // with cancelled == false and blocks on acquiring hub.inner.
        let next = {
            let mut guard = hub.inner.lock();
            let next = tokio::spawn(async move { sub.next().await });
            std::thread::sleep(Duration::from_millis(20));
            control.cancel(CancelCause::Consumer);
            guard.terminal = Some(C2Error::new(
                ErrorCode::ProtocolViolation,
                "synthetic hub terminal",
            ));
            next
        };

        let bytes = tokio::time::timeout(Duration::from_secs(2), next)
            .await
            .expect("subscriber did not finish")
            .unwrap()
            .unwrap()
            .unwrap();
        let terminal =
            topic_wire::decode_terminal(&bytes[topic_wire::RECORD_HEADER_LEN..]).unwrap();
        assert_eq!(terminal.status, Status::Failed);
        assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
        assert_eq!(terminal.error.details["cause"], "consumer_cancelled");
    }

    #[tokio::test]
    async fn remote_consumer_cancel_drain_records_consumer_cancelled_not_protocol_violation() {
        use axum::routing::{delete, post};

        const UPSTREAM_TOKEN: &str = "0123456789abcdef0123456789abcdef";
        const WAIT: Duration = Duration::from_secs(2);
        let host = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (route, expected) = remote_test_route(host.local_addr().unwrap());
        let finish = Arc::new(Notify::new());
        let origin = axum::Router::new()
            .route(
                c2_http::TOPIC_SUBSCRIBE_PATH,
                post({
                    let finish = finish.clone();
                    move || async {
                        let stream = futures::stream::once(async move {
                            finish.notified().await;
                            let mut bytes = topic_wire::ready(1).unwrap();
                            bytes.extend(topic_wire::terminal(&Terminal {
                                status: Status::Failed,
                                complete_items: 0,
                                error: cancellation("consumer_cancelled"),
                            }));
                            Ok::<_, std::io::Error>(Bytes::from(bytes))
                        });
                        Response::builder()
                            .header(header::CONTENT_TYPE, topic_wire::MEDIA_TYPE)
                            .header("x-c2-call-token", UPSTREAM_TOKEN)
                            .header(
                                super::super::topic_remote::REGISTRATION_HEADER,
                                "a".repeat(64),
                            )
                            .header(TOPIC_ADMISSION_REQUIRED_HEADER, "0")
                            .header(TOPIC_HEAD_SEQ_HEADER, "0")
                            .body(Body::from_stream(stream))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/_calls/{token}",
                delete({
                    let finish = finish.clone();
                    move || {
                        let finish = finish.clone();
                        async move {
                            finish.notify_waiters();
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let origin_task = tokio::spawn(async move { axum::serve(host, origin).await.unwrap() });
        let state = test_state_for_client();
        state.with_route_table_mut(|table| assert!(table.register_route(route.clone())));
        let sub = tokio::time::timeout(
            WAIT,
            remote_test_subscription(
                state.clone(),
                route,
                expected,
                state.forwarding.admit_subscription().unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let token = sub.headers()["x-c2-call-token"]
            .to_str()
            .unwrap()
            .to_owned();
        let hub = state
            .topics
            .hubs
            .lock()
            .values()
            .next()
            .unwrap()
            .upgrade()
            .unwrap();
        let mut body = sub.into_body().into_data_stream();
        let ready = tokio::time::timeout(WAIT, body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(ready.as_ref(), topic_wire::ready(1).unwrap());

        assert!(
            state
                .forwarding
                .cancel_stream(&token, CancelCause::Consumer)
        );
        let bytes = tokio::time::timeout(WAIT, body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let terminal =
            topic_wire::decode_terminal(&bytes[topic_wire::RECORD_HEADER_LEN..]).unwrap();
        assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
        assert_eq!(terminal.error.details["cause"], "consumer_cancelled");

        tokio::time::timeout(WAIT, async {
            loop {
                let notified = hub.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if hub.inner.lock().upstream_done {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("remote hub did not finish upstream drain");
        let hub_terminal = hub
            .inner
            .lock()
            .terminal
            .clone()
            .expect("hub terminal recorded");
        assert_eq!(hub_terminal.code, ErrorCode::CallCancelled);
        assert_eq!(hub_terminal.details["cause"], "consumer_cancelled");

        origin_task.abort();
    }

    #[test]
    fn plan_frame_storage_rejects_infeasible_file_spill_and_empty_frame() {
        // When remaining memory cannot even hold file-spill staging + metadata,
        // planning must report None instead of letting receive_frame wait forever.
        assert!(
            plan_frame_storage(64 * 1024, 1024, 8 * 1024 * 1024)
                .unwrap()
                .is_none()
        );
        assert!(plan_frame_storage(0, 1, 8 * 1024 * 1024).unwrap().is_none());
        assert!(plan_frame_storage(0, 4096, 0).unwrap().is_some());
        let spilled = plan_frame_storage(1024 * 1024, 256 * 1024, 1024 * 1024)
            .unwrap()
            .expect("sufficient staging + file budget must plan");
        assert!(spilled.3, "expected file-backed plan");
    }
}
