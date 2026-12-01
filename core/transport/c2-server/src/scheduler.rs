use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Notify;

use crate::admission::{AdmissionGate, AdmissionState};

/// Method access level (from CRM contract `@cc.read` / `@cc.write`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLevel {
    Read,
    Write,
}

/// Concurrency mode for a CRM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcurrencyMode {
    /// No locking — all methods run concurrently.
    Parallel,
    /// Single-threaded — one method at a time.
    Exclusive,
    /// Reader-writer lock — reads concurrent, writes exclusive.
    ReadParallel,
}

impl ConcurrencyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::Exclusive => "exclusive",
            Self::ReadParallel => "read_parallel",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SchedulerLimits {
    pub max_pending: Option<NonZeroUsize>,
    pub max_workers: Option<NonZeroUsize>,
}

impl SchedulerLimits {
    pub fn try_from_usize(
        max_pending: Option<usize>,
        max_workers: Option<usize>,
    ) -> Result<Self, String> {
        let max_pending = max_pending
            .map(|value| {
                NonZeroUsize::new(value).ok_or_else(|| "max_pending must be at least 1".to_string())
            })
            .transpose()?;
        let max_workers = max_workers
            .map(|value| {
                NonZeroUsize::new(value).ok_or_else(|| "max_workers must be at least 1".to_string())
            })
            .transpose()?;
        Ok(Self {
            max_pending,
            max_workers,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SchedulerSnapshot {
    pub mode: ConcurrencyMode,
    pub max_pending: Option<usize>,
    pub max_workers: Option<usize>,
    pub pending: usize,
    pub active_workers: usize,
    pub closed: bool,
    pub is_unconstrained: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulerAcquireError {
    Closed,
    Unavailable,
    Capacity { field: &'static str, limit: usize },
}

impl std::fmt::Display for SchedulerAcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(f, "route closed"),
            Self::Unavailable => write!(f, "host admission unavailable"),
            Self::Capacity { field, limit } => {
                write!(f, "route concurrency capacity exceeded: {field}={limit}")
            }
        }
    }
}

impl std::error::Error for SchedulerAcquireError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldAccess {
    Parallel,
    Read,
    Write,
}

#[derive(Debug, Default)]
struct SchedulerState {
    route_admission: RouteAdmissionState,
    pending: usize,
    active_workers: usize,
    active_readers: usize,
    writer_active: bool,
    next_ticket: u64,
    queue: VecDeque<QueuedPermit>,
    local_streams: Vec<Weak<LocalStreamCancellationInner>>,
}

impl SchedulerState {
    fn enqueue(&mut self, access: HeldAccess) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.queue.push_back(QueuedPermit { ticket, access });
        ticket
    }
}

/// The first cancellation source wins. Host lifecycle cancellation still
/// delivers an item produced by the current step before cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCancelCause {
    Consumer,
    Shutdown,
    Unregister,
    RelayShutdown,
}

impl StreamCancelCause {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Consumer => "server stream cancelled by consumer",
            Self::Shutdown => "server stream cancelled by Runtime shutdown",
            Self::Unregister => "server stream cancelled by route unregister",
            Self::RelayShutdown => "server stream cancelled by relay shutdown",
        }
    }
}

struct LocalStreamCancellationInner {
    state: Mutex<LocalStreamCancellationState>,
    changed: Notify,
}

#[derive(Default)]
struct LocalStreamCancellationState {
    cause: Option<StreamCancelCause>,
    consumer_abandoned: bool,
    terminal_decided: bool,
}

/// Cancellation shared by a local object stream and its original route.
#[derive(Clone)]
pub struct LocalStreamCancellation(Arc<LocalStreamCancellationInner>);

impl LocalStreamCancellation {
    fn new() -> Self {
        Self(Arc::new(LocalStreamCancellationInner {
            state: Mutex::new(LocalStreamCancellationState::default()),
            changed: Notify::new(),
        }))
    }

    pub fn cancel_consumer(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.consumer_abandoned = true;
        if state.cause.is_none() && !state.terminal_decided {
            state.cause = Some(StreamCancelCause::Consumer);
        }
        self.0.changed.notify_waiters();
    }

    fn cancel(&self, cause: StreamCancelCause) {
        let mut state = self.0.state.lock().unwrap();
        if state.cause.is_none() && !state.terminal_decided {
            state.cause = Some(cause);
            self.0.changed.notify_waiters();
        }
    }

    pub fn cause(&self) -> Option<StreamCancelCause> {
        self.0.state.lock().unwrap().cause
    }

    pub fn consumer_abandoned(&self) -> bool {
        self.0.state.lock().unwrap().consumer_abandoned
    }

    /// Serializes callback entry with cancellation, without retaining the
    /// lock while user code runs.
    pub fn start_step(&self) -> bool {
        self.0.state.lock().unwrap().cause.is_none()
    }

    /// Freeze the natural terminal decision immediately after the last step.
    pub fn decide_terminal(&self) -> Option<StreamCancelCause> {
        let mut state = self.0.state.lock().unwrap();
        state.terminal_decided = true;
        state.cause
    }

    pub async fn cancelled(&self) -> StreamCancelCause {
        loop {
            let notified = self.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(cause) = self.cause() {
                return cause;
            }
            notified.await;
        }
    }

    pub async fn abandoned(&self) {
        loop {
            let notified = self.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.consumer_abandoned() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RouteAdmissionState {
    CommittedPending,
    #[default]
    Opened,
    Closed,
}

struct SchedulerInner {
    mode: ConcurrencyMode,
    access_map: HashMap<u16, AccessLevel>,
    limits: SchedulerLimits,
    state: Mutex<SchedulerState>,
    admission: Arc<AdmissionGate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueuedPermit {
    ticket: u64,
    access: HeldAccess,
}

/// Per-CRM scheduler controlling method execution concurrency.
///
/// This is the Rust-owned route concurrency authority. Clones share the same
/// state and can be projected into language SDKs for direct same-process calls.
#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<SchedulerInner>,
}

#[derive(Clone)]
pub struct RouteConcurrencyHandle {
    scheduler: Scheduler,
}

/// One local stream retains its first admission across yielded items. Only
/// each resource step and cleanup occupy a route execution permit.
pub struct LocalStreamCall {
    first: Option<SchedulerPendingPermit>,
    slot: SchedulerCallSlot,
    cancellation: LocalStreamCancellation,
}

pub struct SchedulerGuard {
    inner: Arc<SchedulerInner>,
    access: HeldAccess,
    admission_generation: u64,
    committed: bool,
    slot: Option<SchedulerCallSlot>,
    continuation: bool,
}

pub(crate) struct SchedulerPendingPermit {
    inner: Arc<SchedulerInner>,
    access: HeldAccess,
    ticket: Option<u64>,
    admission_generation: u64,
    completed: bool,
    slot: Option<SchedulerCallSlot>,
    continuation: bool,
}

/// A stream's counted call slot. Every step ticket and guard retains this
/// owner, so dropping the driver cannot refund capacity during resource code.
#[derive(Clone)]
pub(crate) struct SchedulerCallSlot(Arc<CallSlotInner>);

struct CallSlotInner {
    inner: Arc<SchedulerInner>,
    access: HeldAccess,
    admission_generation: u64,
    entered_resource: AtomicBool,
}

impl Drop for CallSlotInner {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        state.pending -= 1;
        self.inner.notify_all();
    }
}

impl SchedulerCallSlot {
    pub(crate) fn mark_resource_entry(&self) {
        self.0.entered_resource.store(true, Ordering::Release);
    }

    pub(crate) fn reserve_step(&self) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        if !self.0.entered_resource.load(Ordering::Acquire) {
            return Err(SchedulerAcquireError::Closed);
        }
        let admission = self.0.inner.admission.lock();
        admission.check_continuation(self.0.admission_generation)?;
        let mut state = self.0.inner.state.lock().unwrap();
        let ticket = Some(state.enqueue(self.0.access));
        Ok(SchedulerPendingPermit {
            inner: Arc::clone(&self.0.inner),
            access: self.0.access,
            ticket,
            admission_generation: self.0.admission_generation,
            completed: false,
            slot: Some(self.clone()),
            continuation: true,
        })
    }
}

impl std::fmt::Debug for SchedulerPendingPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulerPendingPermit")
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SchedulerGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulerGuard")
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

impl SchedulerInner {
    fn notify_all(&self) {
        self.admission.notify.notify_waiters();
    }

    fn check_accepted_admission(
        &self,
        admission: &AdmissionState,
        state: &SchedulerState,
        generation: u64,
    ) -> Result<(), SchedulerAcquireError> {
        if state.route_admission != RouteAdmissionState::Opened {
            return Err(SchedulerAcquireError::Closed);
        }
        admission.check_accepted(generation)
    }

    fn worker_slots_available(&self, state: &SchedulerState) -> usize {
        self.limits.max_workers.map_or(usize::MAX, |limit| {
            limit.get().saturating_sub(state.active_workers)
        })
    }

    fn remove_queued(&self, state: &mut SchedulerState, ticket: u64) {
        if let Some(pos) = state.queue.iter().position(|entry| entry.ticket == ticket) {
            state.queue.remove(pos);
        }
    }

    fn can_activate(
        &self,
        state: &SchedulerState,
        ticket: u64,
        access: HeldAccess,
        continuation: bool,
    ) -> bool {
        if state.route_admission != RouteAdmissionState::Opened && !continuation {
            return false;
        }
        let worker_slots = self.worker_slots_available(state);
        if worker_slots == 0 {
            return false;
        }

        match access {
            HeldAccess::Parallel => state
                .queue
                .iter()
                .position(|entry| entry.ticket == ticket)
                .is_some_and(|pos| pos < worker_slots),
            HeldAccess::Read => {
                if state.writer_active {
                    return false;
                }
                for (earlier_readers, entry) in state.queue.iter().enumerate() {
                    if entry.ticket == ticket {
                        return earlier_readers < worker_slots;
                    }
                    if entry.access == HeldAccess::Write {
                        return false;
                    }
                }
                false
            }
            HeldAccess::Write => {
                state
                    .queue
                    .front()
                    .is_some_and(|entry| entry.ticket == ticket)
                    && !state.writer_active
                    && state.active_readers == 0
            }
        }
    }
}

impl Scheduler {
    #[cfg(test)]
    pub(crate) fn new(mode: ConcurrencyMode, access_map: HashMap<u16, AccessLevel>) -> Self {
        Self::with_limits(mode, access_map, SchedulerLimits::default())
    }

    #[cfg(test)]
    pub fn with_limits(
        mode: ConcurrencyMode,
        access_map: HashMap<u16, AccessLevel>,
        limits: SchedulerLimits,
    ) -> Self {
        Self::with_admission(mode, access_map, limits, Arc::new(AdmissionGate::new()))
    }

    pub(crate) fn with_admission(
        mode: ConcurrencyMode,
        access_map: HashMap<u16, AccessLevel>,
        limits: SchedulerLimits,
        admission: Arc<AdmissionGate>,
    ) -> Self {
        Self {
            inner: Arc::new(SchedulerInner {
                mode,
                access_map,
                limits,
                state: Mutex::new(SchedulerState::default()),
                admission,
            }),
        }
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        let admission = self.inner.admission.lock();
        let state = self.inner.state.lock().unwrap();
        SchedulerSnapshot {
            mode: self.inner.mode,
            max_pending: self.inner.limits.max_pending.map(NonZeroUsize::get),
            max_workers: self.inner.limits.max_workers.map(NonZeroUsize::get),
            pending: state.pending,
            active_workers: state.active_workers,
            closed: state.route_admission != RouteAdmissionState::Opened || admission.is_closed(),
            is_unconstrained: self.is_unconstrained_with_state(&admission, &state),
        }
    }

    pub fn access_map_snapshot(&self) -> HashMap<u16, AccessLevel> {
        self.inner.access_map.clone()
    }

    pub fn is_unconstrained(&self) -> bool {
        self.snapshot().is_unconstrained
    }

    fn is_unconstrained_with_state(
        &self,
        admission: &AdmissionState,
        state: &SchedulerState,
    ) -> bool {
        !admission.is_closed()
            && self.inner.mode == ConcurrencyMode::Parallel
            && self.inner.limits.max_pending.is_none()
            && self.inner.limits.max_workers.is_none()
            && state.route_admission == RouteAdmissionState::Opened
    }

    pub fn close(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.route_admission = RouteAdmissionState::Closed;
        self.inner.notify_all();
    }

    /// Called by the same route lifecycle transition that cancels IPC calls.
    /// Dead local handles are pruned without owning their resource callbacks.
    pub(crate) fn cancel_local_streams(&self, cause: StreamCancelCause) {
        let mut state = self.inner.state.lock().unwrap();
        Self::cancel_local_streams_locked(&mut state, cause);
    }

    pub(crate) fn close_and_cancel_local_streams(&self, cause: StreamCancelCause) {
        let mut state = self.inner.state.lock().unwrap();
        state.route_admission = RouteAdmissionState::Closed;
        Self::cancel_local_streams_locked(&mut state, cause);
        self.inner.notify_all();
    }

    fn cancel_local_streams_locked(state: &mut SchedulerState, cause: StreamCancelCause) {
        state
            .local_streams
            .retain(|stream| stream.strong_count() > 0);
        for stream in state.local_streams.iter().filter_map(Weak::upgrade) {
            LocalStreamCancellation(stream).cancel(cause);
        }
    }

    pub(crate) async fn wait_drained_async(&self) {
        loop {
            let notified = self.inner.admission.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_drained() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn belongs_to(&self, admission: &Arc<AdmissionGate>) -> bool {
        Arc::ptr_eq(&self.inner.admission, admission)
    }

    pub(crate) fn route_admission_state(&self) -> RouteAdmissionState {
        self.inner.state.lock().unwrap().route_admission
    }

    fn is_drained(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        state.pending == 0 && state.active_workers == 0
    }

    pub(crate) fn commit_awaiting_admission(&self) -> bool {
        let mut state = self.inner.state.lock().unwrap();
        if state.route_admission == RouteAdmissionState::Opened {
            state.route_admission = RouteAdmissionState::CommittedPending;
            self.inner.notify_all();
            true
        } else {
            false
        }
    }

    pub(crate) fn open_admission_for_registration(&self) -> bool {
        let mut state = self.inner.state.lock().unwrap();
        if state.route_admission == RouteAdmissionState::CommittedPending {
            state.route_admission = RouteAdmissionState::Opened;
            self.inner.notify_all();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn try_acquire(
        &self,
        method_idx: u16,
    ) -> Result<SchedulerGuard, SchedulerAcquireError> {
        self.reserve_pending(method_idx)?.try_activate()
    }

    pub fn blocking_acquire(
        &self,
        method_idx: u16,
    ) -> Result<SchedulerGuard, SchedulerAcquireError> {
        self.reserve_pending(method_idx)?.blocking_activate()
    }

    /// Acquire server-wide capacity for a call already admitted by a route.
    pub(crate) async fn async_acquire_accepted(
        &self,
        method_idx: u16,
        generation: u64,
    ) -> Result<SchedulerGuard, SchedulerAcquireError> {
        self.reserve_pending_in_generation(method_idx, generation)?
            .async_activate()
            .await
    }

    /// A later stream step uses a route-owned call slot as proof of its
    /// original Host admission; this scheduler charges only this step's work.
    pub(crate) async fn async_acquire_continuation(
        &self,
        method_idx: u16,
        slot: &SchedulerCallSlot,
    ) -> Result<SchedulerGuard, SchedulerAcquireError> {
        if !Arc::ptr_eq(&self.inner.admission, &slot.0.inner.admission)
            || !slot.0.entered_resource.load(Ordering::Acquire)
        {
            return Err(SchedulerAcquireError::Unavailable);
        }
        let pending = {
            let access = self.held_access(method_idx);
            let admission = self.inner.admission.lock();
            admission.check_continuation(slot.0.admission_generation)?;
            let mut state = self.inner.state.lock().unwrap();
            state.pending += 1;
            let ticket = Some(state.enqueue(access));
            SchedulerPendingPermit {
                inner: Arc::clone(&self.inner),
                access,
                ticket,
                admission_generation: slot.0.admission_generation,
                completed: false,
                slot: None,
                continuation: true,
            }
        };
        pending.async_activate().await
    }

    pub(crate) fn reserve_pending(
        &self,
        method_idx: u16,
    ) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        self.reserve_pending_with_generation(method_idx, None, None, true)
    }

    pub(crate) fn reserve_pending_in_generation(
        &self,
        method_idx: u16,
        generation: u64,
    ) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        self.reserve_pending_with_generation(method_idx, Some(generation), None, true)
    }

    /// Count incomplete input against route capacity without taking a FIFO position.
    pub(crate) fn reserve_pending_deferred_in_generation(
        &self,
        method_idx: u16,
        generation: u64,
    ) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        self.reserve_pending_with_generation(method_idx, Some(generation), None, false)
    }

    fn reserve_local_stream(
        &self,
        method_idx: u16,
        cancellation: &LocalStreamCancellation,
    ) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        self.reserve_pending_with_generation(method_idx, None, Some(cancellation), true)
    }

    fn reserve_pending_with_generation(
        &self,
        method_idx: u16,
        generation: Option<u64>,
        local_cancellation: Option<&LocalStreamCancellation>,
        enqueue: bool,
    ) -> Result<SchedulerPendingPermit, SchedulerAcquireError> {
        let access = self.held_access(method_idx);
        let admission = self.inner.admission.lock();
        let mut state = self.inner.state.lock().unwrap();
        if let Some(generation) = generation {
            self.inner
                .check_accepted_admission(&admission, &state, generation)?;
        } else {
            if state.route_admission != RouteAdmissionState::Opened {
                return Err(SchedulerAcquireError::Closed);
            }
            admission.check(admission.generation)?;
        }
        if let Some(limit) = self.inner.limits.max_pending
            && state.pending >= limit.get()
        {
            return Err(SchedulerAcquireError::Capacity {
                field: "max_pending",
                limit: limit.get(),
            });
        }

        state.pending += 1;
        if let Some(cancellation) = local_cancellation {
            state
                .local_streams
                .retain(|stream| stream.strong_count() > 0);
            state.local_streams.push(Arc::downgrade(&cancellation.0));
        }
        let ticket = enqueue.then(|| state.enqueue(access));

        Ok(SchedulerPendingPermit {
            inner: Arc::clone(&self.inner),
            access,
            ticket,
            admission_generation: admission.generation,
            completed: false,
            slot: None,
            continuation: false,
        })
    }

    fn held_access(&self, method_idx: u16) -> HeldAccess {
        match self.inner.mode {
            ConcurrencyMode::Parallel => HeldAccess::Parallel,
            ConcurrencyMode::Exclusive => HeldAccess::Write,
            ConcurrencyMode::ReadParallel => match self
                .inner
                .access_map
                .get(&method_idx)
                .copied()
                .unwrap_or(AccessLevel::Write)
            {
                AccessLevel::Read => HeldAccess::Read,
                AccessLevel::Write => HeldAccess::Write,
            },
        }
    }

    /// Execute a CRM method under the appropriate concurrency guard.
    ///
    /// `f` runs inside `spawn_blocking`; language-runtime entry happens there.
    /// The guard is acquired and held in the blocking task until `f` returns.
    #[cfg(test)]
    async fn execute<F, R>(&self, method_idx: u16, f: F) -> Result<R, SchedulerAcquireError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let sched = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = sched.blocking_acquire(method_idx)?;
            guard.commit()?;
            Ok(f())
        })
        .await
        .expect("scheduler task panicked")
    }
}

impl RouteConcurrencyHandle {
    pub(crate) fn new(scheduler: Scheduler) -> Self {
        Self { scheduler }
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        self.scheduler.snapshot()
    }

    pub fn blocking_acquire(
        &self,
        method_idx: u16,
    ) -> Result<SchedulerGuard, SchedulerAcquireError> {
        self.scheduler.blocking_acquire(method_idx)
    }

    pub fn is_unconstrained(&self) -> bool {
        self.scheduler.is_unconstrained()
    }

    /// Reserve the original counted call slot and publish its cancellation
    /// handle atomically with route admission.
    #[doc(hidden)]
    pub fn begin_local_stream_call(
        &self,
        method_idx: u16,
    ) -> Result<LocalStreamCall, SchedulerAcquireError> {
        let cancellation = LocalStreamCancellation::new();
        let mut first = self
            .scheduler
            .reserve_local_stream(method_idx, &cancellation)?;
        let slot = first.retain_call_slot();
        Ok(LocalStreamCall {
            first: Some(first),
            slot,
            cancellation,
        })
    }
}

impl LocalStreamCall {
    pub fn cancellation(&self) -> LocalStreamCancellation {
        self.cancellation.clone()
    }

    /// First admission can be interrupted before resource entry.
    pub async fn first_step(&mut self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        let pending = self.first.take().expect("first stream step is unique");
        tokio::select! {
            result = pending.async_activate() => result,
            _ = self.cancellation.cancelled() => Err(SchedulerAcquireError::Closed),
        }
    }

    pub fn mark_resource_entry(&self) {
        self.slot.mark_resource_entry();
    }

    /// A continuation enters at the route queue tail and is interruptible
    /// until the resource callback starts.
    pub async fn next_step(&self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        let pending = self.slot.reserve_step()?;
        tokio::select! {
            result = pending.async_activate() => result,
            _ = self.cancellation.cancelled() => Err(SchedulerAcquireError::Closed),
        }
    }

    /// Cleanup uses the same call slot, independent of demand or cancellation.
    pub async fn cleanup_step(&self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        self.slot.reserve_step()?.async_activate().await
    }
}

impl SchedulerPendingPermit {
    pub(crate) fn retain_call_slot(&mut self) -> SchedulerCallSlot {
        assert!(self.slot.is_none() && !self.continuation);
        let slot = SchedulerCallSlot(Arc::new(CallSlotInner {
            inner: Arc::clone(&self.inner),
            access: self.access,
            admission_generation: self.admission_generation,
            entered_resource: AtomicBool::new(false),
        }));
        self.slot = Some(slot.clone());
        slot
    }

    #[cfg(test)]
    pub(crate) fn try_activate(mut self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        if let Some(guard) = self.activate_ready()? {
            return Ok(guard);
        }
        let state = self.inner.state.lock().unwrap();
        let field = if self.inner.worker_slots_available(&state) > 0 {
            "mode"
        } else {
            "max_workers"
        };
        Err(SchedulerAcquireError::Capacity {
            field,
            limit: self.inner.limits.max_workers.map_or(1, NonZeroUsize::get),
        })
    }

    pub(crate) fn blocking_activate(self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        futures_executor::block_on(self.async_activate())
    }

    pub(crate) async fn async_activate(mut self) -> Result<SchedulerGuard, SchedulerAcquireError> {
        let inner = Arc::clone(&self.inner);
        loop {
            let notified = inner.admission.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(guard) = self.activate_ready()? {
                return Ok(guard);
            }
            notified.await;
        }
    }

    fn activate_ready(&mut self) -> Result<Option<SchedulerGuard>, SchedulerAcquireError> {
        let admission = self.inner.admission.lock();
        let mut state = self.inner.state.lock().unwrap();
        if self.continuation {
            admission.check_continuation(self.admission_generation)?;
        } else {
            self.inner
                .check_accepted_admission(&admission, &state, self.admission_generation)?;
        }
        let ticket = *self
            .ticket
            .get_or_insert_with(|| state.enqueue(self.access));
        if !self
            .inner
            .can_activate(&state, ticket, self.access, self.continuation)
        {
            return Ok(None);
        }
        self.inner.remove_queued(&mut state, ticket);
        match self.access {
            HeldAccess::Parallel => {}
            HeldAccess::Read => state.active_readers += 1,
            HeldAccess::Write => state.writer_active = true,
        }
        state.active_workers += 1;
        self.completed = true;
        Ok(Some(SchedulerGuard {
            inner: Arc::clone(&self.inner),
            access: self.access,
            admission_generation: self.admission_generation,
            committed: false,
            slot: self.slot.clone(),
            continuation: self.continuation,
        }))
    }
}

impl Drop for SchedulerPendingPermit {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let mut state = inner.state.lock().unwrap();
        if self.slot.is_none() {
            state.pending -= 1;
        }
        if let Some(ticket) = self.ticket {
            inner.remove_queued(&mut state, ticket);
        }
        self.completed = true;
        inner.notify_all();
    }
}

impl SchedulerGuard {
    pub(crate) fn admission_generation(&self) -> u64 {
        self.admission_generation
    }

    /// Commit immediately before the resource callback, after all queue waits.
    /// This serializes with host pause and route close. Once committed, work
    /// retains the original guard/drain accounting even if the host pauses.
    pub fn commit(&mut self) -> Result<(), SchedulerAcquireError> {
        if self.committed {
            return Ok(());
        }
        let admission = self.inner.admission.lock();
        let state = self.inner.state.lock().unwrap();
        if self.continuation {
            admission.check_continuation(self.admission_generation)?;
        } else {
            self.inner
                .check_accepted_admission(&admission, &state, self.admission_generation)?;
        }
        self.committed = true;
        Ok(())
    }

    pub(crate) fn check_admission(&self) -> Result<(), SchedulerAcquireError> {
        let admission = self.inner.admission.lock();
        let state = self.inner.state.lock().unwrap();
        if self.continuation {
            admission.check_continuation(self.admission_generation)
        } else {
            self.inner
                .check_accepted_admission(&admission, &state, self.admission_generation)
        }
    }

    pub(crate) async fn wait_rejected(&self) -> SchedulerAcquireError {
        loop {
            let notified = self.inner.admission.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Err(err) = self.check_admission() {
                return err;
            }
            notified.await;
        }
    }
}

impl Drop for SchedulerGuard {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        if self.slot.is_none() {
            state.pending -= 1;
        }
        state.active_workers -= 1;
        match self.access {
            HeldAccess::Parallel => {}
            HeldAccess::Read => state.active_readers -= 1,
            HeldAccess::Write => state.writer_active = false,
        }
        self.inner.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn empty_map() -> HashMap<u16, AccessLevel> {
        HashMap::new()
    }

    #[test]
    fn incomplete_input_counts_toward_capacity_without_blocking_ready_calls() {
        for mode in [
            ConcurrencyMode::Exclusive,
            ConcurrencyMode::ReadParallel,
            ConcurrencyMode::Parallel,
        ] {
            let admission = Arc::new(AdmissionGate::new());
            let scheduler = Scheduler::with_admission(
                mode,
                HashMap::from([(0, AccessLevel::Write), (1, AccessLevel::Read)]),
                SchedulerLimits::try_from_usize(Some(2), Some(1)).unwrap(),
                Arc::clone(&admission),
            );
            let generation = admission.lock().generation;
            let incomplete = scheduler
                .reserve_pending_deferred_in_generation(0, generation)
                .unwrap();
            let mut ready = scheduler
                .reserve_pending_in_generation(1, generation)
                .unwrap();
            assert_eq!(
                scheduler
                    .reserve_pending_deferred_in_generation(0, generation)
                    .unwrap_err(),
                SchedulerAcquireError::Capacity {
                    field: "max_pending",
                    limit: 2
                },
            );
            let mut guard = ready
                .activate_ready()
                .unwrap()
                .expect("the complete call is ready to execute");
            guard.commit().unwrap();
            drop(guard);

            admission.lock().begin_drain();
            assert_eq!(
                scheduler.reserve_pending(0).unwrap_err(),
                SchedulerAcquireError::Closed
            );
            let mut guard = incomplete.try_activate().unwrap();
            guard.commit().unwrap();
            drop(guard);

            let mut incomplete = scheduler
                .reserve_pending_deferred_in_generation(0, generation)
                .unwrap();
            admission.lock().terminate();
            admission.lock().begin_start();
            assert_eq!(
                incomplete.activate_ready().unwrap_err(),
                SchedulerAcquireError::Unavailable
            );
            drop(incomplete);
            let new_generation = admission.lock().generation;
            let mut incomplete = scheduler
                .reserve_pending_deferred_in_generation(0, new_generation)
                .unwrap();
            scheduler.close();
            assert_eq!(
                incomplete.activate_ready().unwrap_err(),
                SchedulerAcquireError::Closed
            );
            drop(incomplete);
            assert_eq!(scheduler.snapshot().pending, 0);
        }
    }

    #[tokio::test]
    async fn stream_slot_outlives_its_step_and_survives_route_drain() {
        let scheduler = Scheduler::new(ConcurrencyMode::Exclusive, empty_map());
        let mut first = scheduler.reserve_pending(0).unwrap();
        let slot = first.retain_call_slot();
        let mut guard = first.async_activate().await.unwrap();
        guard.commit().unwrap();
        slot.mark_resource_entry();
        drop(slot);
        assert_eq!(scheduler.snapshot().pending, 1);
        drop(guard);
        assert_eq!(scheduler.snapshot().pending, 0);

        let mut first = scheduler.reserve_pending(0).unwrap();
        let slot = first.retain_call_slot();
        let mut guard = first.async_activate().await.unwrap();
        guard.commit().unwrap();
        slot.mark_resource_entry();
        drop(guard);
        assert_eq!(scheduler.snapshot().active_workers, 0);
        assert_eq!(scheduler.snapshot().pending, 1);
        let unary = scheduler
            .reserve_pending(0)
            .unwrap()
            .async_activate()
            .await
            .unwrap();
        drop(unary);
        scheduler.close();
        let mut cleanup = slot.reserve_step().unwrap().async_activate().await.unwrap();
        cleanup.commit().unwrap();
        drop(slot);
        assert_eq!(scheduler.snapshot().pending, 1);
        drop(cleanup);
        assert_eq!(scheduler.snapshot().pending, 0);
    }

    #[tokio::test]
    async fn terminal_host_close_allows_original_stream_but_new_generation_fences_it() {
        let admission = Arc::new(AdmissionGate::new());
        let route = Scheduler::with_admission(
            ConcurrencyMode::Exclusive,
            empty_map(),
            SchedulerLimits::default(),
            admission.clone(),
        );
        let global = Scheduler::with_admission(
            ConcurrencyMode::Parallel,
            empty_map(),
            SchedulerLimits::default(),
            admission.clone(),
        );
        let mut first = route.reserve_pending(0).unwrap();
        let slot = first.retain_call_slot();
        let mut first_guard = first.async_activate().await.unwrap();
        first_guard.commit().unwrap();
        assert_eq!(
            slot.reserve_step().unwrap_err(),
            SchedulerAcquireError::Closed
        );
        slot.mark_resource_entry();
        drop(first_guard);

        admission.lock().terminate();
        route.close();
        assert_eq!(
            route.reserve_pending(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );
        let mut continuation = slot.reserve_step().unwrap().async_activate().await.unwrap();
        continuation.commit().unwrap();
        let mut global_step = global.async_acquire_continuation(0, &slot).await.unwrap();
        global_step.commit().unwrap();
        drop(global_step);
        drop(continuation);

        let queued = slot.reserve_step().unwrap();
        admission.lock().begin_start();
        admission.notify.notify_waiters();
        assert_eq!(
            queued.async_activate().await.unwrap_err(),
            SchedulerAcquireError::Unavailable
        );
        assert_eq!(
            slot.reserve_step().unwrap_err(),
            SchedulerAcquireError::Unavailable
        );
        assert_eq!(
            global
                .async_acquire_continuation(0, &slot)
                .await
                .unwrap_err(),
            SchedulerAcquireError::Unavailable
        );
        drop(slot);
        assert_eq!(route.snapshot().pending, 0);
    }

    fn read_write_map() -> HashMap<u16, AccessLevel> {
        let mut m = HashMap::new();
        m.insert(0, AccessLevel::Read);
        m.insert(1, AccessLevel::Write);
        m
    }

    #[test]
    fn unconstrained_snapshot_reports_fast_path() {
        let sched = Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits::default(),
        );
        let snap = sched.snapshot();
        assert!(snap.is_unconstrained);
        assert!(!snap.closed);
        assert_eq!(snap.max_pending, None);
        assert_eq!(snap.max_workers, None);
    }

    #[test]
    fn close_rejects_new_acquires_but_keeps_snapshot() {
        let sched = Scheduler::with_limits(
            ConcurrencyMode::Exclusive,
            HashMap::new(),
            SchedulerLimits::default(),
        );
        sched.close();
        let snap = sched.snapshot();
        assert!(snap.closed);
        assert_eq!(
            sched.try_acquire(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );
    }

    #[tokio::test]
    async fn draining_keeps_queued_route_call_and_rejects_new_admission() {
        let admission = Arc::new(AdmissionGate::new());
        let scheduler = Scheduler::with_admission(
            ConcurrencyMode::Exclusive,
            empty_map(),
            SchedulerLimits::default(),
            Arc::clone(&admission),
        );
        let first = scheduler.try_acquire(0).expect("first call enters");
        let generation = admission.lock().generation;
        let queued = scheduler
            .reserve_pending_in_generation(0, generation)
            .expect("second call was admitted before drain");

        admission.lock().begin_drain();
        assert!(scheduler.snapshot().closed);
        assert_eq!(
            scheduler.reserve_pending(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );
        assert!(admission.lock().check_accepted(generation).is_ok());

        drop(first);
        let mut second = queued.async_activate().await.expect("queued call enters");
        second.commit().expect("accepted call commits during drain");
        drop(second);
        scheduler.wait_drained_async().await;
        assert_eq!(scheduler.snapshot().pending, 0);
    }

    #[tokio::test]
    async fn draining_keeps_accepted_call_waiting_for_global_capacity() {
        use tokio::time::{Duration, timeout};

        let admission = Arc::new(AdmissionGate::new());
        let route = Scheduler::with_admission(
            ConcurrencyMode::Parallel,
            empty_map(),
            SchedulerLimits::default(),
            Arc::clone(&admission),
        );
        let global = Scheduler::with_admission(
            ConcurrencyMode::Parallel,
            empty_map(),
            SchedulerLimits {
                max_pending: None,
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
            Arc::clone(&admission),
        );
        let occupied = global.try_acquire(0).expect("global capacity occupied");
        let generation = admission.lock().generation;
        let route_guard = route
            .reserve_pending_in_generation(0, generation)
            .expect("route call admitted")
            .async_activate()
            .await
            .expect("route capacity acquired");

        admission.lock().begin_drain();
        assert_eq!(route_guard.admission_generation(), generation);
        assert_eq!(
            global.reserve_pending(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );
        let mut waiting = tokio::spawn({
            let global = global.clone();
            async move { global.async_acquire_accepted(0, generation).await }
        });
        assert!(
            timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        assert!(route_guard.check_admission().is_ok());

        drop(occupied);
        let global_guard = timeout(Duration::from_secs(1), waiting)
            .await
            .expect("global capacity should release")
            .expect("waiter should not panic")
            .expect("accepted call should acquire global capacity");
        let mut route_guard = route_guard;
        route_guard.commit().expect("route callback may start");
        drop(global_guard);
        drop(route_guard);
        global.wait_drained_async().await;
        route.wait_drained_async().await;
    }

    #[tokio::test]
    async fn terminal_and_new_start_fence_accepted_pending_calls() {
        let admission = Arc::new(AdmissionGate::new());
        let scheduler = Scheduler::with_admission(
            ConcurrencyMode::Parallel,
            empty_map(),
            SchedulerLimits::default(),
            Arc::clone(&admission),
        );
        let generation = admission.lock().generation;
        let pending = scheduler
            .reserve_pending_in_generation(0, generation)
            .expect("call admitted");
        admission.lock().begin_drain();
        admission.lock().terminate();
        assert_eq!(
            pending.async_activate().await.unwrap_err(),
            SchedulerAcquireError::Closed
        );
        admission.lock().begin_start();
        assert_eq!(
            scheduler
                .reserve_pending_in_generation(0, generation)
                .unwrap_err(),
            SchedulerAcquireError::Unavailable
        );
    }

    #[tokio::test]
    async fn explicit_route_close_still_rejects_pending_call_during_drain() {
        let admission = Arc::new(AdmissionGate::new());
        let scheduler = Scheduler::with_admission(
            ConcurrencyMode::Exclusive,
            empty_map(),
            SchedulerLimits::default(),
            Arc::clone(&admission),
        );
        let first = scheduler.try_acquire(0).expect("first call enters");
        let generation = admission.lock().generation;
        let pending = scheduler
            .reserve_pending_in_generation(0, generation)
            .expect("second call admitted");

        admission.lock().begin_drain();
        scheduler.close();
        drop(first);
        assert_eq!(
            pending.async_activate().await.unwrap_err(),
            SchedulerAcquireError::Closed
        );
        scheduler.wait_drained_async().await;
    }

    #[test]
    fn committed_pending_opens_once_and_terminal_close_cannot_reopen() {
        let sched = Scheduler::new(ConcurrencyMode::Parallel, empty_map());
        assert!(sched.commit_awaiting_admission());
        assert_eq!(
            sched.route_admission_state(),
            RouteAdmissionState::CommittedPending
        );
        assert!(sched.snapshot().closed);
        assert_eq!(
            sched.try_acquire(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );

        assert!(sched.open_admission_for_registration());
        assert_eq!(sched.route_admission_state(), RouteAdmissionState::Opened);
        assert!(!sched.open_admission_for_registration());
        drop(sched.try_acquire(0).unwrap());

        sched.close();
        assert_eq!(sched.route_admission_state(), RouteAdmissionState::Closed);
        assert!(!sched.open_admission_for_registration());
        assert_eq!(sched.route_admission_state(), RouteAdmissionState::Closed);
        assert_eq!(
            sched.try_acquire(0).unwrap_err(),
            SchedulerAcquireError::Closed
        );

        let pending = Scheduler::new(ConcurrencyMode::Parallel, empty_map());
        assert!(pending.commit_awaiting_admission());
        pending.close();
        assert_eq!(pending.route_admission_state(), RouteAdmissionState::Closed);
        assert!(!pending.open_admission_for_registration());
        assert_eq!(pending.route_admission_state(), RouteAdmissionState::Closed);
    }

    #[test]
    fn close_rejects_waiting_acquires_after_wakeup() {
        use std::sync::mpsc;

        let sched = Arc::new(Scheduler::with_limits(
            ConcurrencyMode::Exclusive,
            HashMap::new(),
            SchedulerLimits::default(),
        ));
        let first = sched.try_acquire(0).expect("first acquire should enter");
        let (ready_tx, ready_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();

        let waiter = {
            let s = Arc::clone(&sched);
            std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                let result = s.blocking_acquire(0).map(|_| ());
                result_tx.send(result).unwrap();
            })
        };

        ready_rx.recv().unwrap();
        sched.close();
        drop(first);

        let result = result_rx.recv().unwrap();
        assert_eq!(result.unwrap_err(), SchedulerAcquireError::Closed);
        waiter.join().unwrap();
    }

    #[test]
    fn route_limits_fail_fast_when_capacity_is_exhausted() {
        let sched = Arc::new(Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(1).unwrap()),
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
        ));

        let first = sched.try_acquire(0).expect("first acquire should enter");
        let err = sched.try_acquire(0).unwrap_err();
        assert_eq!(
            err,
            SchedulerAcquireError::Capacity {
                field: "max_pending",
                limit: 1,
            },
        );

        drop(first);
        let second = sched.try_acquire(0).expect("capacity releases on drop");
        drop(second);
        assert_eq!(sched.snapshot().pending, 0);
        assert_eq!(sched.snapshot().active_workers, 0);
    }

    #[test]
    fn pending_reservation_drop_restores_capacity() {
        let sched = Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(1).unwrap()),
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
        );

        let reserved = sched
            .reserve_pending(0)
            .expect("first reservation should succeed");
        assert_eq!(
            sched.reserve_pending(0).unwrap_err(),
            SchedulerAcquireError::Capacity {
                field: "max_pending",
                limit: 1,
            }
        );

        drop(reserved);

        let second = sched
            .reserve_pending(0)
            .expect("reservation capacity should release on drop");
        drop(second);
        assert_eq!(sched.snapshot().pending, 0);
    }

    #[test]
    fn write_pending_reservation_blocks_new_readers_until_released() {
        let sched = Scheduler::with_limits(
            ConcurrencyMode::ReadParallel,
            read_write_map(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(2).unwrap()),
                max_workers: Some(NonZeroUsize::new(2).unwrap()),
            },
        );

        let reserved_write = sched
            .reserve_pending(1)
            .expect("write reservation should succeed");
        assert_eq!(
            sched.try_acquire(0).unwrap_err(),
            SchedulerAcquireError::Capacity {
                field: "mode",
                limit: 2,
            }
        );

        drop(reserved_write);

        let read = sched
            .try_acquire(0)
            .expect("read should acquire once write reservation is gone");
        drop(read);
    }

    #[test]
    fn exclusive_waits_without_consuming_extra_worker_permits() {
        use std::sync::{Barrier, mpsc};
        use std::time::Duration;

        let sched = Arc::new(Scheduler::with_limits(
            ConcurrencyMode::Exclusive,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(2).unwrap()),
                max_workers: Some(NonZeroUsize::new(2).unwrap()),
            },
        ));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();

        let s1 = Arc::clone(&sched);
        let entered1 = Arc::clone(&entered);
        let release1 = Arc::clone(&release);
        let first = std::thread::spawn(move || {
            let _guard = s1.blocking_acquire(0).expect("first enters");
            entered1.wait();
            release1.wait();
        });

        entered.wait();

        let s2 = Arc::clone(&sched);
        let second = std::thread::spawn(move || {
            let _guard = s2.blocking_acquire(0).expect("second waits then enters");
            tx.send(()).unwrap();
        });

        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        release.wait();
        first.join().unwrap();
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        second.join().unwrap();
    }

    #[test]
    fn parallel_blocking_acquire_waits_for_worker_capacity() {
        use std::sync::{Barrier, mpsc};
        use std::time::Duration;

        let sched = Arc::new(Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(2).unwrap()),
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
        ));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();

        let s1 = Arc::clone(&sched);
        let entered1 = Arc::clone(&entered);
        let release1 = Arc::clone(&release);
        let first = std::thread::spawn(move || {
            let _guard = s1.blocking_acquire(0).expect("first enters");
            entered1.wait();
            release1.wait();
        });

        entered.wait();

        let s2 = Arc::clone(&sched);
        let second = std::thread::spawn(move || {
            let _guard = s2.blocking_acquire(0).expect("second waits then enters");
            tx.send(()).unwrap();
        });

        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        release.wait();
        first.join().unwrap();
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        second.join().unwrap();
    }

    #[tokio::test]
    async fn parallel_async_activation_respects_reservation_fifo() {
        use std::num::NonZeroUsize;
        use tokio::time::{Duration, sleep, timeout};

        let sched = Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(3).unwrap()),
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
        );
        let first = sched.try_acquire(0).expect("first enters");
        let earlier = sched
            .reserve_pending(0)
            .expect("earlier reservation succeeds");
        let later = sched
            .reserve_pending(0)
            .expect("later reservation succeeds");
        let later_task = tokio::spawn(async move { later.async_activate().await });

        drop(first);
        sleep(Duration::from_millis(30)).await;
        assert!(
            !later_task.is_finished(),
            "later reservation must not overtake earlier pending permit"
        );

        drop(earlier);
        let later_guard = timeout(Duration::from_secs(1), later_task)
            .await
            .expect("later reservation should proceed after earlier drops")
            .expect("later task should not panic")
            .expect("later should acquire");
        drop(later_guard);
    }

    #[test]
    fn parallel_blocking_activation_respects_reservation_fifo() {
        use std::num::NonZeroUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let sched = Scheduler::with_limits(
            ConcurrencyMode::Parallel,
            HashMap::new(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(3).unwrap()),
                max_workers: Some(NonZeroUsize::new(1).unwrap()),
            },
        );
        let first = sched.try_acquire(0).expect("first enters");
        let earlier = sched
            .reserve_pending(0)
            .expect("earlier reservation succeeds");
        let later = sched
            .reserve_pending(0)
            .expect("later reservation succeeds");
        let (tx, rx) = mpsc::channel();

        let waiter = std::thread::spawn(move || {
            let result = later.blocking_activate();
            tx.send(result.map(|_| ())).unwrap();
        });

        drop(first);
        assert!(
            rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "later blocking reservation must not overtake earlier pending permit"
        );

        drop(earlier);
        rx.recv_timeout(Duration::from_secs(1))
            .expect("later reservation should proceed after earlier drops")
            .expect("later should acquire");
        waiter.join().unwrap();
    }

    #[tokio::test]
    async fn read_parallel_allows_earlier_read_before_later_writer() {
        use std::num::NonZeroUsize;
        use tokio::time::{Duration, timeout};

        let sched = Scheduler::with_limits(
            ConcurrencyMode::ReadParallel,
            read_write_map(),
            SchedulerLimits {
                max_pending: Some(NonZeroUsize::new(2).unwrap()),
                max_workers: Some(NonZeroUsize::new(2).unwrap()),
            },
        );
        let read = sched.reserve_pending(0).expect("read reservation succeeds");
        let write = sched
            .reserve_pending(1)
            .expect("writer reservation succeeds behind read");

        let read_guard = timeout(Duration::from_millis(100), read.async_activate())
            .await
            .expect("earlier read should not wait behind later writer")
            .expect("read should acquire");

        drop(read_guard);
        drop(write);
    }

    #[tokio::test]
    async fn parallel_allows_concurrent_execution() {
        let sched = Arc::new(Scheduler::new(ConcurrencyMode::Parallel, empty_map()));
        let counter = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let mut handles = Vec::new();
        for _ in 0..3 {
            let s = Arc::clone(&sched);
            let c = Arc::clone(&counter);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                s.execute(0, move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    let rt = tokio::runtime::Handle::current();
                    rt.block_on(b.wait());
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn exclusive_serializes_execution() {
        let sched = Arc::new(Scheduler::new(ConcurrencyMode::Exclusive, empty_map()));
        let max_concurrent = Arc::new(AtomicU32::new(0));
        let active = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..5 {
            let s = Arc::clone(&sched);
            let mc = Arc::clone(&max_concurrent);
            let ac = Arc::clone(&active);
            handles.push(tokio::spawn(async move {
                s.execute(0, move || {
                    let cur = ac.fetch_add(1, Ordering::SeqCst) + 1;
                    mc.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    ac.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_parallel_allows_concurrent_reads() {
        let sched = Arc::new(Scheduler::new(
            ConcurrencyMode::ReadParallel,
            read_write_map(),
        ));
        let counter = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let mut handles = Vec::new();
        for _ in 0..3 {
            let s = Arc::clone(&sched);
            let c = Arc::clone(&counter);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                s.execute(0, move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    let rt = tokio::runtime::Handle::current();
                    rt.block_on(b.wait());
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn read_parallel_serializes_writes() {
        let sched = Arc::new(Scheduler::new(
            ConcurrencyMode::ReadParallel,
            read_write_map(),
        ));
        let max_concurrent = Arc::new(AtomicU32::new(0));
        let active = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..5 {
            let s = Arc::clone(&sched);
            let mc = Arc::clone(&max_concurrent);
            let ac = Arc::clone(&active);
            handles.push(tokio::spawn(async move {
                s.execute(1, move || {
                    let cur = ac.fetch_add(1, Ordering::SeqCst) + 1;
                    mc.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    ac.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_method_idx_defaults_to_write() {
        let sched = Arc::new(Scheduler::new(
            ConcurrencyMode::ReadParallel,
            read_write_map(),
        ));
        let max_concurrent = Arc::new(AtomicU32::new(0));
        let active = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..5 {
            let s = Arc::clone(&sched);
            let mc = Arc::clone(&max_concurrent);
            let ac = Arc::clone(&active);
            handles.push(tokio::spawn(async move {
                s.execute(99, move || {
                    let cur = ac.fetch_add(1, Ordering::SeqCst) + 1;
                    mc.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    ac.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    }
}
