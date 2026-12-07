//! Relay-owned bounded forwarding transactions. HTTP handlers own only waiters.
//!
//! The tracker and admission lock fence shutdown against task publication. The
//! operation permit remains with the actual task until upstream completion,
//! including when its HTTP waiter has disappeared. Payload reservations belong
//! to the actual request and response storage, not the operation permit.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::task::{Context, Poll};

use c2_mem::{DomainBudget, OperationPermit, RetentionError, RetentionSnapshot};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(crate) struct ForwardingDomain {
    budget: DomainBudget,
    tasks: TaskTracker,
    admission: Mutex<()>,
    streams: Mutex<HashMap<String, Arc<StreamCancellation>>>,
    shutdown: CancellationToken,
    #[cfg(test)]
    detached_waiters: Arc<AtomicU64>,
    #[cfg(test)]
    source_faults: [AtomicU64; 3],
}

#[derive(Debug)]
pub(crate) struct ForwardingWaiter<T> {
    result: oneshot::Receiver<T>,
    cancelled: CancellationToken,
    completed: bool,
    #[cfg(test)]
    detached_waiters: Arc<AtomicU64>,
}

impl<T> Future for ForwardingWaiter<T> {
    type Output = Result<T, oneshot::error::RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.result).poll(cx);
        if result.is_ready() {
            this.completed = true;
        }
        result
    }
}

impl<T> Drop for ForwardingWaiter<T> {
    fn drop(&mut self) {
        if !self.completed {
            self.cancelled.cancel();
        }
        #[cfg(test)]
        if !self.completed {
            self.detached_waiters.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// One coalesced intent per call. The first cause keeps its meaning while a
/// subsequent consumer cancel still sets the consumer-requested bit atomically.
pub(crate) struct StreamCancellation {
    // 0 = none, 1 = consumer, 2 = lifecycle, 3 = lifecycle + consumer requested.
    state: AtomicU8,
    changed: Notify,
}

impl StreamCancellation {
    const NONE: u8 = 0;
    const CONSUMER: u8 = 1;
    const LIFECYCLE: u8 = 2;
    const LIFECYCLE_AND_CONSUMER: u8 = 3;

    fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::NONE),
            changed: Notify::new(),
        }
    }

    pub(crate) fn cancel(&self, cause: c2_wire::rpc::CancelCause) {
        let updated = self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| match cause {
                c2_wire::rpc::CancelCause::Consumer => match current {
                    Self::NONE => Some(Self::CONSUMER),
                    Self::LIFECYCLE => Some(Self::LIFECYCLE_AND_CONSUMER),
                    _ => None,
                },
                c2_wire::rpc::CancelCause::Lifecycle => match current {
                    Self::NONE => Some(Self::LIFECYCLE),
                    _ => None,
                },
            })
            .is_ok();
        if updated {
            self.changed.notify_waiters();
        }
    }

    pub(crate) fn cause(&self) -> Option<c2_wire::rpc::CancelCause> {
        match self.state.load(Ordering::Acquire) {
            Self::CONSUMER => Some(c2_wire::rpc::CancelCause::Consumer),
            Self::LIFECYCLE | Self::LIFECYCLE_AND_CONSUMER => {
                Some(c2_wire::rpc::CancelCause::Lifecycle)
            }
            _ => None,
        }
    }

    pub(crate) async fn requested(&self) -> c2_wire::rpc::CancelCause {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(cause) = self.cause() {
                return cause;
            }
            changed.await;
        }
    }

    pub(crate) fn is_consumer_requested(&self) -> bool {
        matches!(
            self.state.load(Ordering::Acquire),
            Self::CONSUMER | Self::LIFECYCLE_AND_CONSUMER
        )
    }

    pub(crate) async fn wait_consumer_requested(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_consumer_requested() {
                return;
            }
            changed.await;
        }
    }
}

impl ForwardingDomain {
    /// The relay's one shared role domain: its operation slots bound
    /// forwarding admission and its memory budget backs HTTP request/response
    /// buffers and every data-plane upstream IPC pool.
    pub(crate) fn new(budget: DomainBudget) -> Self {
        Self {
            budget,
            tasks: TaskTracker::new(),
            admission: Mutex::new(()),
            streams: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            #[cfg(test)]
            detached_waiters: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            source_faults: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// No queue for operation slots: reject before publishing a native task.
    pub(crate) fn spawn<T, F, Fut>(&self, work: F) -> Result<ForwardingWaiter<T>, RetentionError>
    where
        T: Send + 'static,
        F: FnOnce(OperationPermit, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
    {
        let _admission = self.admission.lock();
        let permit = self.budget.reserve_operation()?;
        let (tx, rx) = oneshot::channel();
        let cancelled = CancellationToken::new();
        let task_cancelled = cancelled.clone();
        self.tasks.spawn(async move {
            let result = work(permit, task_cancelled).await;
            // A disconnected waiter drops the response here, invoking its
            // normal carrier/bytes owner release; it never aborts upstream.
            let _ = tx.send(result);
        });
        Ok(ForwardingWaiter {
            result: rx,
            cancelled,
            completed: false,
            #[cfg(test)]
            detached_waiters: self.detached_waiters.clone(),
        })
    }

    /// Admit a downstream subscription and fence it against shutdown in the
    /// same critical section used by other forwarding tasks.
    pub(crate) fn admit_subscription(
        &self,
    ) -> Result<
        (
            OperationPermit,
            tokio_util::task::task_tracker::TaskTrackerToken,
        ),
        RetentionError,
    > {
        let _admission = self.admission.lock();
        let permit = self.budget.reserve_subscription_operation()?;
        Ok((permit, self.tasks.token()))
    }

    pub(crate) fn close(&self) {
        let _admission = self.admission.lock();
        self.budget.close_operations();
        self.shutdown.cancel();
        for stream in self.streams.lock().values() {
            stream.cancel(c2_wire::rpc::CancelCause::Lifecycle);
        }
        self.tasks.close();
    }

    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) fn register_stream(
        &self,
    ) -> Result<(String, Arc<StreamCancellation>), getrandom::Error> {
        let _admission = self.admission.lock();
        let control = Arc::new(StreamCancellation::new());
        if self.budget.snapshot().operations.closed {
            control.cancel(c2_wire::rpc::CancelCause::Lifecycle);
        }
        let mut streams = self.streams.lock();
        loop {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes)?;
            let token = bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            if let std::collections::hash_map::Entry::Vacant(entry) = streams.entry(token.clone()) {
                entry.insert(control.clone());
                return Ok((token, control));
            }
        }
    }

    pub(crate) fn cancel_stream(&self, token: &str, cause: c2_wire::rpc::CancelCause) -> bool {
        let control = self.streams.lock().get(token).cloned();
        if let Some(control) = control {
            control.cancel(cause);
            true
        } else {
            false
        }
    }

    pub(crate) fn remove_stream(&self, token: &str) {
        self.streams.lock().remove(token);
    }

    pub(crate) fn spawn_driver(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(work);
    }

    pub(crate) fn track_body(&self) -> tokio_util::task::task_tracker::TaskTrackerToken {
        self.tasks.token()
    }

    /// Must be called after close; permanent upstream work remains outstanding.
    /// This observes forwarding tasks and response bodies. Relay shutdown
    /// separately drains the bounded native-client lifecycle and physical
    /// backing owners, including request-only pending cleanup.
    pub(crate) async fn drain(&self) {
        self.tasks.wait().await;
    }

    pub(crate) fn snapshot(&self) -> RetentionSnapshot {
        self.budget.snapshot().operations
    }

    /// The relay's single shared role domain.
    pub(crate) fn budget(&self) -> &DomainBudget {
        &self.budget
    }

    #[cfg(test)]
    pub(crate) fn record_source_fault(&self, unknown_length: bool) {
        self.source_faults[usize::from(unknown_length)].fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn source_faults(&self, unknown_length: bool) -> u64 {
        self.source_faults[usize::from(unknown_length)].load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn record_published_source_fault(&self) {
        self.source_faults[2].fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn published_source_faults(&self) -> u64 {
        self.source_faults[2].load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn detached_waiters(&self) -> u64 {
        self.detached_waiters.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c2_config::DomainLimits;
    use c2_mem::{DomainBudget, RetentionRejectReason};
    use std::sync::Arc;
    use std::time::Duration;

    fn domain(memory: u64, operations: u64) -> ForwardingDomain {
        ForwardingDomain::new(DomainBudget::from_limits(&DomainLimits {
            memory_budget_bytes: memory,
            file_spill_budget_bytes: 0,
            max_outstanding_calls: operations,
        }))
    }

    #[tokio::test]
    async fn completed_header_waiter_does_not_cancel_response_ownership() {
        let domain = domain(64, u64::MAX);
        let waiter = domain
            .spawn(|_, cancelled| async move { cancelled })
            .unwrap();
        let cancellation = waiter.await.unwrap();
        assert!(!cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn call_tokens_expire_with_the_original_record_and_shutdown_keeps_cause() {
        let domain = domain(64, u64::MAX);
        let (first, first_control) = domain.register_stream().unwrap();
        let (second, second_control) = domain.register_stream().unwrap();
        assert_eq!(first.len(), 32);
        assert_ne!(first, second);
        assert!(!domain.cancel_stream("not-a-call", c2_wire::rpc::CancelCause::Consumer));
        assert!(domain.cancel_stream(&first, c2_wire::rpc::CancelCause::Consumer));
        assert_eq!(
            first_control.requested().await,
            c2_wire::rpc::CancelCause::Consumer
        );
        domain.close();
        assert_eq!(
            second_control.requested().await,
            c2_wire::rpc::CancelCause::Lifecycle
        );
        assert_eq!(
            first_control.cause(),
            Some(c2_wire::rpc::CancelCause::Consumer)
        );
        domain.remove_stream(&first);
        assert!(!domain.cancel_stream(&first, c2_wire::rpc::CancelCause::Consumer));
        domain.remove_stream(&second);
        domain.drain().await;
    }

    #[tokio::test]
    async fn detached_waiter_keeps_permit_and_drain_observes_actual_task() {
        let domain = Arc::new(domain(32, 1));
        let (release, wait) = oneshot::channel();
        let result = domain
            .spawn(|permit, _| async move {
                wait.await.unwrap();
                drop(permit);
            })
            .unwrap();
        drop(result);
        assert_eq!(domain.snapshot().used_operations, 1);
        assert_eq!(
            domain.spawn(|_, _| async {}).unwrap_err().reason,
            RetentionRejectReason::LimitReached
        );
        domain.close();
        assert_eq!(
            domain.spawn(|_, _| async {}).unwrap_err().reason,
            RetentionRejectReason::Closed
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), domain.drain())
                .await
                .is_err()
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), domain.drain())
            .await
            .unwrap();
        assert_eq!(domain.snapshot().used_operations, 0);
        assert_eq!(domain.budget().snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn zero_memory_budget_still_admits_an_operation_slot() {
        let domain = domain(0, 2);
        let waiter = domain.spawn(|_, _| async {}).unwrap();
        waiter.await.unwrap();
        assert!(matches!(
            domain.budget().reserve_memory(1).await,
            Err(c2_mem::PayloadBufferError::TooLarge { .. })
        ));
        domain.close();
        domain.drain().await;
        assert_eq!(domain.snapshot().used_operations, 0);
        assert_eq!(domain.budget().snapshot().memory.used_bytes, 0);
    }

    #[test]
    fn stream_cancellation_publishes_first_cause_and_consumer_flag_atomically() {
        let consumer_first = StreamCancellation::new();
        assert_eq!(consumer_first.cause(), None);
        assert!(!consumer_first.is_consumer_requested());
        consumer_first.cancel(c2_wire::rpc::CancelCause::Consumer);
        assert_eq!(
            consumer_first.cause(),
            Some(c2_wire::rpc::CancelCause::Consumer)
        );
        assert!(consumer_first.is_consumer_requested());
        consumer_first.cancel(c2_wire::rpc::CancelCause::Lifecycle);
        assert_eq!(
            consumer_first.cause(),
            Some(c2_wire::rpc::CancelCause::Consumer)
        );
        assert!(consumer_first.is_consumer_requested());

        let lifecycle_first = StreamCancellation::new();
        lifecycle_first.cancel(c2_wire::rpc::CancelCause::Lifecycle);
        assert_eq!(
            lifecycle_first.cause(),
            Some(c2_wire::rpc::CancelCause::Lifecycle)
        );
        assert!(!lifecycle_first.is_consumer_requested());
        lifecycle_first.cancel(c2_wire::rpc::CancelCause::Consumer);
        assert_eq!(
            lifecycle_first.cause(),
            Some(c2_wire::rpc::CancelCause::Lifecycle)
        );
        assert!(lifecycle_first.is_consumer_requested());
    }
}
