//! The I/O drivers of one physical client connection. ConnectionCore alone
//! owns publication, release ordering and the normal close decision.

use crate::client::{IpcCallControl, IpcError, PendingMap, ServerPoolState};
use c2_local::{
    AbortHandle, ConnectionEndReason, ConnectionPublisher, LocalReadHalf, LocalWriteHalf,
    RemoteReadGuard,
};
use c2_mem::{MemPool, MemoryReservation};
use c2_wire::{
    chunk::ChunkRegistry,
    connection::{
        ConnectionCore, ConnectionError, ConnectionSide, ControlFrame, WriteBatch, WriteRequest,
    },
    flags::FLAG_SIGNAL,
    frame::encode_frame,
    msg_type::DISCONNECT_BYTES,
    rpc::{WireAdmitTopicResult, WireQueryCallResult},
};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};

type Receipt = oneshot::Sender<Result<(), IpcError>>;
pub(crate) enum ControlResponse {
    QueryCall(WireQueryCallResult),
    AdmitTopic(WireAdmitTopicResult),
}

type ControlReply = oneshot::Sender<Result<ControlResponse, IpcError>>;

/// Publication and cancellation linearize at the writer's first I/O attempt.
/// After that point cancellation removes only the caller's response waiter.
#[derive(Default)]
pub(crate) struct SendState {
    started: bool,
    cancelled: bool,
    request_id: Option<u64>,
    upload_failed: bool,
}
impl SendState {
    pub(crate) fn request_id(&self) -> Option<u64> {
        self.request_id
    }
    pub fn started(&self) -> bool {
        self.started
    }
    pub(crate) fn fail_upload(&mut self) {
        self.upload_failed = true;
    }
    pub fn cancel(&mut self) -> bool {
        self.cancelled = true;
        !self.started || self.upload_failed
    }
}

struct Submission {
    bytes: Vec<u8>,
    // The queue and writer own the actual frame even when its submit waiter
    // ends before publication. Keep its payload charge with those bytes.
    payload_owner: Option<Arc<MemoryReservation>>,
    request: Arc<Mutex<Option<WriteRequest>>>,
    state: Arc<Mutex<SendState>>,
    policy: Option<IpcCallControl>,
    reply: Option<Receipt>,
    control_reply: Option<ControlReply>,
}

#[derive(Clone, Copy)]
enum End {
    Explicit(ConnectionEndReason, &'static str),
    Io(&'static str, io::ErrorKind, Option<i32>, bool),
}

/// The sole source for the eventual public terminal record, including failed
/// handshakes. It is intentionally independent of c2-local's fallback record.
pub(crate) struct EndState {
    pub publisher: ConnectionPublisher,
    first: Mutex<Option<End>>,
}
impl EndState {
    pub fn new(publisher: ConnectionPublisher) -> Arc<Self> {
        Arc::new(Self {
            publisher,
            first: Mutex::new(None),
        })
    }
    pub fn record(&self, reason: ConnectionEndReason, operation: &'static str) {
        self.first
            .lock()
            .get_or_insert(End::Explicit(reason, operation));
    }
    pub fn record_io(&self, operation: &'static str, error: &io::Error, read: bool) {
        self.first.lock().get_or_insert(End::Io(
            operation,
            error.kind(),
            error.raw_os_error(),
            read,
        ));
    }
    pub fn publish(&self) {
        let first = *self.first.lock();
        match first {
            Some(End::Explicit(reason, operation)) => {
                self.publisher.close(reason, operation, None);
            }
            Some(End::Io(operation, kind, os, read)) => {
                let error = os
                    .map(io::Error::from_raw_os_error)
                    .unwrap_or_else(|| io::Error::from(kind));
                if read {
                    self.publisher.close_read_error(operation, &error);
                } else {
                    self.publisher.close_io(operation, &error);
                }
            }
            None => {
                self.publisher
                    .close(ConnectionEndReason::LocalClose, "stream_retired", None);
            }
        }
    }
}

/// I/O drivers and real remote-read intervals share this owner. Business
/// references and CloseRecord metadata never keep a native stream alive.
pub(crate) struct PhysicalRetirement {
    guard: Option<RemoteReadGuard>,
    pub end: Arc<EndState>,
    peer: Mutex<Option<Arc<RwLock<ServerPoolState>>>>,
}
impl PhysicalRetirement {
    pub fn new(guard: RemoteReadGuard, end: Arc<EndState>) -> Arc<Self> {
        Arc::new(Self {
            guard: Some(guard),
            end,
            peer: Mutex::new(None),
        })
    }
    pub fn set_peer(&self, peer: Arc<RwLock<ServerPoolState>>) {
        *self.peer.lock() = Some(peer);
    }
}
impl Drop for PhysicalRetirement {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        // Both I/O drivers and every admitted remote read have ended. Cache
        // metadata retained by an evicted client must not retain OS mappings.
        if let Some(peer) = self.peer.get_mut().take() {
            peer.write().cache.take();
        }
        drop(self.guard.take());
        self.end.publish();
    }
}

pub(crate) struct ReadDriver {
    pub stream: Option<LocalReadHalf>,
    pub retirement: Arc<PhysicalRetirement>,
}
impl Drop for ReadDriver {
    fn drop(&mut self) {
        drop(self.stream.take());
    }
}

struct WriteDriver {
    stream: Option<LocalWriteHalf>,
    _retirement: Arc<PhysicalRetirement>,
    stop_gc: watch::Sender<bool>,
    disconnect: Arc<Mutex<Disconnect>>,
    disconnect_bytes: Option<Vec<u8>>,
}
impl Drop for WriteDriver {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        // Cancel an unsubmitted control reservation when the driver ends.
        *self.disconnect.lock() = Disconnect::Finished;
        self.stop_gc.send_replace(true);
        drop(self.stream.take());
    }
}

// Drop the GC task's storage before its retirement fence, including if the
// executor drops the task without polling it. Physical close then also proves
// that maintenance no longer retains idle backing.
struct GcDriver {
    pool: Arc<RwLock<MemPool>>,
    peer: Arc<RwLock<ServerPoolState>>,
    registry: Arc<ChunkRegistry<()>>,
    _retirement: Arc<PhysicalRetirement>,
}

enum Disconnect {
    NotRequested,
    Pending(ControlFrame),
    Finished,
}

pub(crate) struct ClientConnection {
    pub core: ConnectionCore,
    pub wake: Arc<Notify>,
    pub publisher: ConnectionPublisher,
    end: Arc<EndState>,
    pending: Arc<Mutex<PendingMap>>,
    /// Independent control request table, keyed by the request ID on this
    /// physical connection. Late replies after local timeout are discarded.
    control_requests: Mutex<HashMap<u64, ControlReply>>,
    pub(crate) server_has_admission_hook: bool,
    pub(crate) sequence: std::sync::atomic::AtomicU64,
    stream_control_cursor: std::sync::atomic::AtomicU64,
    queue: mpsc::Sender<Submission>,
    abort: AbortHandle,
    read_stopped: AtomicBool,
    deactivated: watch::Sender<bool>,
    gc_stop: watch::Sender<bool>,
    disconnect: Arc<Mutex<Disconnect>>,
    runtime: tokio::runtime::Handle,
    write_timeout: Duration,
    #[cfg(any(test, feature = "test-support"))]
    pub pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    #[cfg(any(test, feature = "test-support"))]
    pub prefix_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}
enum StreamControl {
    Complete(Arc<crate::client::stream::StreamReceive>),
    Forward(Arc<crate::client::forward::ForwardReceive>),
    Subscribe(Arc<crate::client::subscribe::SubscribeReceive>),
}

impl StreamControl {
    fn has_control(&self) -> bool {
        match self {
            Self::Complete(s) => s.has_control(),
            Self::Forward(s) => s.has_control(),
            Self::Subscribe(s) => s.has_control(),
        }
    }
    fn take_control(&self) -> Option<Vec<u8>> {
        match self {
            Self::Complete(s) => s.take_control(),
            Self::Forward(s) => s.take_control(),
            Self::Subscribe(s) => s.take_control(),
        }
    }
    fn transport_failed(&self, error: IpcError) {
        match self {
            Self::Complete(s) => s.transport_failed(error),
            Self::Forward(s) => s.transport_failed(error),
            Self::Subscribe(s) => s.transport_failed(error),
        }
    }
}

impl ClientConnection {
    fn take_stream_control(&self) -> Option<Submission> {
        // Each active call owns one coalesced control slot. The reader only
        // updates that slot; it never queues an unbounded task or waits here.
        let cursor = self.stream_control_cursor.load(Ordering::Relaxed);
        let next = self
            .pending
            .lock()
            .active
            .iter()
            .filter_map(|(&id, call)| {
                let stream = call
                    .stream
                    .as_ref()
                    .map(|stream| StreamControl::Complete(stream.clone()))
                    .or_else(|| {
                        call.forward
                            .as_ref()
                            .map(|forward| StreamControl::Forward(forward.clone()))
                    })
                    .or_else(|| {
                        call.subscription
                            .as_ref()
                            .map(|sub| StreamControl::Subscribe(sub.clone()))
                    })?;
                stream
                    .has_control()
                    .then(|| ((id <= cursor, id), stream, call.state.clone()))
            })
            .min_by_key(|entry| entry.0);
        if let Some(((_, id), stream, state)) = next {
            self.stream_control_cursor.store(id, Ordering::Relaxed);
            if let Some(bytes) = stream.take_control() {
                let frame = match self.core.prepare_call_record() {
                    Ok(frame) => frame,
                    Err(error) => {
                        stream.transport_failed(core_error(error));
                        return None;
                    }
                };
                return Some(Submission {
                    bytes,
                    payload_owner: None,
                    request: Arc::new(Mutex::new(Some(WriteRequest::CallContinuation(frame)))),
                    state,
                    policy: None,
                    reply: None,
                    control_reply: None,
                });
            }
        }
        None
    }
    pub fn spawn(
        stream: LocalWriteHalf,
        pending: Arc<Mutex<PendingMap>>,
        abort: AbortHandle,
        retirement: Arc<PhysicalRetirement>,
        server_has_admission_hook: bool,
        write_timeout: Duration,
    ) -> Arc<Self> {
        let wake = Arc::new(Notify::new());
        let notify = wake.clone();
        let core = ConnectionCore::new(ConnectionSide::Client, move || {
            notify.notify_waiters();
            notify.notify_one();
        });
        core.finish_handshake().expect("a fresh connection core");
        let (queue, receiver) = mpsc::channel(64);
        let disconnect = Arc::new(Mutex::new(Disconnect::NotRequested));
        let conn = Arc::new(Self {
            core,
            wake,
            publisher: retirement.end.publisher.clone(),
            end: retirement.end.clone(),
            pending,
            control_requests: Mutex::new(HashMap::new()),
            server_has_admission_hook,
            sequence: std::sync::atomic::AtomicU64::new(0),
            stream_control_cursor: std::sync::atomic::AtomicU64::new(0),
            queue,
            abort,
            read_stopped: AtomicBool::new(false),
            deactivated: watch::channel(false).0,
            gc_stop: watch::channel(false).0,
            disconnect: disconnect.clone(),
            runtime: tokio::runtime::Handle::current(),
            write_timeout,
            #[cfg(any(test, feature = "test-support"))]
            pause: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            prefix_pause: Mutex::new(None),
        });
        let driver = WriteDriver {
            stream: Some(stream),
            _retirement: retirement,
            stop_gc: conn.gc_stop.clone(),
            disconnect,
            disconnect_bytes: Some(encode_frame(0, FLAG_SIGNAL, &DISCONNECT_BYTES)),
        };
        tokio::spawn(run(driver, conn.clone(), receiver));
        conn
    }
    pub(crate) fn complete_control_request(
        &self,
        rid: u64,
        result: Result<ControlResponse, IpcError>,
    ) {
        let sender = self.control_requests.lock().remove(&rid);
        if let Some(sender) = sender {
            let _ = sender.send(result);
            self.wake.notify_one();
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_control_requests_for_test(&self) -> usize {
        self.control_requests.lock().len()
    }

    fn fail_control_requests(&self) {
        let control_requests = std::mem::take(&mut *self.control_requests.lock());
        for (_, sender) in control_requests {
            let _ = sender.send(Err(IpcError::Closed));
        }
    }

    fn stop_admission(&self) {
        drop(self.core.deactivate());
        // A queued future need not be polled again to stop retaining a pending
        // entry. Sent waiters remain until their own reply or a framing failure.
        let mut pending = self.pending.lock();
        let unpublished = std::mem::take(&mut pending.queued);
        drop(pending);
        for entry in unpublished {
            entry.complete(Err(IpcError::Closed));
        }
        self.deactivated.send_replace(true);
    }
    /// Stop admission and abort local I/O when no business calls are pending.
    ///
    /// Used by isolated read-only control/attestation clients so a peer that
    /// accepts a `RouteList` or `RouteLookup` and never replies cannot pin the
    /// connection open forever. Business calls and SHM loans are never abandoned.
    pub fn abort_control_only(&self) -> bool {
        self.end
            .record(ConnectionEndReason::LocalClose, "client_abort_control_only");
        self.stop_admission();
        let controls = {
            let mut pending = self.pending.lock();
            if pending
                .active
                .values()
                .any(|entry| !matches!(entry.kind, crate::client::PendingKind::Control))
            {
                return false;
            }
            std::mem::take(&mut pending.active)
        };
        *self.disconnect.lock() = Disconnect::Finished;
        for (_, entry) in controls {
            entry.complete(Err(IpcError::Closed));
        }
        self.fail_control_requests();
        let closed = self.core.try_close();
        if closed {
            self.abort.abort();
        }
        self.wake.notify_waiters();
        self.wake.notify_one();
        closed
    }

    /// Stop admission and drain sent calls and loans before physical close.
    pub fn deactivate(&self) {
        {
            let mut disconnect = self.disconnect.lock();
            // Reserve before deactivation so the writer cannot seal B=L=0 in
            // between. Only the already-deactivated driver can submit it.
            let control = if matches!(*disconnect, Disconnect::NotRequested) {
                self.core.prepare_control_frame().ok()
            } else {
                None
            };
            self.end
                .record(ConnectionEndReason::LocalClose, "client_deactivate");
            self.stop_admission();
            if matches!(*disconnect, Disconnect::NotRequested) {
                *disconnect = control.map_or(Disconnect::Finished, Disconnect::Pending);
            }
        }
        self.wake.notify_waiters();
        self.wake.notify_one();
    }
    fn take_disconnect(&self) -> Option<ControlFrame> {
        // DISCONNECT stops the peer's admission too. Send it only after every
        // dispatched request (including its continuation frames) has replied.
        if !self.pending.lock().is_empty() || !self.control_requests.lock().is_empty() {
            return None;
        }
        let mut disconnect = self.disconnect.lock();
        match std::mem::replace(&mut *disconnect, Disconnect::Finished) {
            Disconnect::Pending(control) => Some(control),
            previous => {
                *disconnect = previous;
                None
            }
        }
    }
    pub fn end(&self, reason: ConnectionEndReason, operation: &'static str) {
        self.end.record(reason, operation);
        self.stop_admission();
    }
    pub fn end_io(&self, operation: &'static str, error: &io::Error, read: bool) {
        self.end.record_io(operation, error, read);
        self.stop_admission();
    }
    /// Readable framing preserves every other call's outcome, including while
    /// admission is stopped for a release violation or local bookkeeping error.
    pub fn response_failed(&self, rid: u64, error: IpcError) {
        let stream = self
            .pending
            .lock()
            .get(&rid)
            .and_then(|entry| entry.stream.clone());
        if let Some(stream) = stream {
            stream.fail_response(error);
            self.wake.notify_one();
            return;
        }
        let forward = self
            .pending
            .lock()
            .get(&rid)
            .and_then(|entry| entry.forward.clone());
        if let Some(forward) = forward {
            forward.fail_response(error);
            self.wake.notify_one();
            return;
        }
        let subscription = self
            .pending
            .lock()
            .get(&rid)
            .and_then(|entry| entry.subscription.clone());
        if let Some(subscription) = subscription {
            subscription.fail_response(error);
            self.wake.notify_one();
            return;
        }
        self.terminal_response_failed(rid, error);
    }

    /// An invalid but fully framed terminal record ends this call's local
    /// observation. Waiting for another CALL_END would retain it forever.
    pub(crate) fn terminal_response_failed(&self, rid: u64, error: IpcError) {
        let target = self.pending.lock().remove(&rid);
        if let Some(entry) = target {
            entry.complete(Err(error.response_failure()));
        }
        self.wake.notify_one();
    }
    pub fn framing_failed(&self, operation: &'static str) {
        self.end(ConnectionEndReason::ProtocolError, operation);
        self.fail_pending();
    }
    fn fail_pending(&self) {
        let pending = std::mem::take(&mut *self.pending.lock());
        for entry in pending.active.into_values().chain(pending.queued) {
            entry.complete(Err(IpcError::Closed));
        }
        self.fail_control_requests();
    }
    pub fn read_stopped(&self, peer_end: bool) {
        if peer_end {
            drop(self.core.peer_end());
        }
        self.fail_pending();
        self.read_stopped.store(true, Ordering::Release);
        // This only cancels local I/O. PhysicalRetirement still keeps the
        // actual stream alive until the last remote read ends; L is untouched.
        self.abort.abort();
        self.wake.notify_waiters();
        self.wake.notify_one();
    }
    fn close_ready(&self) -> bool {
        // ConnectionCore accounts for loans and real remote reads; the client
        // also has sent calls whose replies still have trustworthy framing.
        if !self.pending.lock().is_empty() || !self.control_requests.lock().is_empty() {
            return false;
        }
        if !self.core.try_close() {
            return false;
        }
        self.abort.abort();
        true
    }
    pub fn spawn_send<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(future)
    }

    #[cfg(test)]
    pub fn queue_capacity_for_test(&self) -> usize {
        self.queue.capacity()
    }

    pub fn start_gc(
        &self,
        pool: Arc<RwLock<MemPool>>,
        peer: Arc<RwLock<ServerPoolState>>,
        registry: Arc<ChunkRegistry<()>>,
        retirement: Arc<PhysicalRetirement>,
        decay_seconds: f64,
    ) {
        let mut stop = self.gc_stop.subscribe();
        let period = registry
            .config()
            .gc_interval
            .min(Duration::from_secs_f64(decay_seconds))
            .max(Duration::from_millis(5));
        let driver = GcDriver {
            pool,
            peer,
            registry,
            _retirement: retirement,
        };
        tokio::spawn(async move {
            let driver = driver;
            let mut tick = tokio::time::interval(period);
            tick.tick().await;
            loop {
                if *stop.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    changed = stop.changed() => { if changed.is_err() || *stop.borrow() { break; } }
                    _ = tick.tick() => {
                        if let Some(mut pool) = driver.pool.try_write() { pool.gc_buddy(); }
                        if let Some(mut pool) = driver.registry.pool().try_write() { pool.gc_buddy(); }
                        if let Some(peer) = driver.peer.try_read() {
                            if let Some(cache) = &peer.cache { cache.gc_idle(); }
                        }
                    }
                }
            }
        });
    }
    pub async fn submit(
        self: &Arc<Self>,
        bytes: Vec<u8>,
        request: WriteRequest,
        state: Arc<Mutex<SendState>>,
        policy: Option<IpcCallControl>,
    ) -> Result<(), IpcError> {
        self.submit_frame(bytes, request, state, policy, None, None)
            .await
    }

    pub(crate) async fn submit_owned(
        self: &Arc<Self>,
        bytes: Vec<u8>,
        request: WriteRequest,
        state: Arc<Mutex<SendState>>,
        policy: Option<IpcCallControl>,
        payload_owner: Arc<MemoryReservation>,
    ) -> Result<(), IpcError> {
        self.submit_frame(bytes, request, state, policy, Some(payload_owner), None)
            .await
    }

    pub(crate) async fn control_request(
        self: &Arc<Self>,
        frame: Vec<u8>,
        deadline: Option<std::time::Instant>,
        operation: &'static str,
    ) -> Result<ControlResponse, IpcError> {
        let deadline_error = || {
            IpcError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{operation} timed out"),
            ))
        };
        if deadline.is_some_and(|deadline| deadline <= std::time::Instant::now()) {
            return Err(deadline_error());
        }
        let control = self.core.prepare_control_frame().map_err(core_error)?;
        let (sender, mut receiver) = oneshot::channel();
        let state = Arc::new(Mutex::new(SendState::default()));
        let _waiter = ControlWaiter {
            conn: self,
            state: &state,
        };
        let request = async {
            let write = self.submit_frame(
                frame,
                WriteRequest::Control(control),
                state.clone(),
                None,
                None,
                Some(sender),
            );
            tokio::select! {
                biased;
                // A concrete reply can arrive even while the writer is flushing.
                Ok(result) = &mut receiver => result,
                submitted = write => {
                    submitted?;
                    receiver.await.map_err(|_| IpcError::Closed)?
                }
            }
        };
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), request)
                .await
                .map_err(|_| deadline_error())?,
            None => request.await,
        }
    }

    async fn submit_frame(
        self: &Arc<Self>,
        bytes: Vec<u8>,
        request: WriteRequest,
        state: Arc<Mutex<SendState>>,
        policy: Option<IpcCallControl>,
        payload_owner: Option<Arc<MemoryReservation>>,
        control_reply: Option<ControlReply>,
    ) -> Result<(), IpcError> {
        // Subscribe before waiting for queue capacity. Deactivation must wake
        // unpublished calls even while the writer and all 64 queue slots stall.
        let mut stopped = self.deactivated.subscribe();
        let started = state.lock().started();
        if *stopped.borrow() && !started {
            return Err(IpcError::Closed);
        }
        let request = Arc::new(Mutex::new(Some(request)));
        let mut cancellation = QueuedWrite {
            request: request.clone(),
            finished: false,
        };
        let (reply, mut receipt) = oneshot::channel();
        let permit = tokio::select! {
            biased;
            _ = stopped.changed(), if !started => return Err(IpcError::Closed),
            permit = self.queue.reserve() => permit.map_err(|_| IpcError::Closed)?,
        };
        if *stopped.borrow() && !state.lock().started() {
            return Err(IpcError::Closed);
        }
        permit.send(Submission {
            bytes,
            payload_owner,
            request,
            state: state.clone(),
            policy,
            reply: Some(reply),
            control_reply,
        });
        let is_stopped = *stopped.borrow();
        let result = if is_stopped && !state.lock().started() {
            Err(IpcError::Closed)
        } else {
            tokio::select! {
                biased;
                result = &mut receipt => result.map_err(|_| IpcError::Closed)?,
                _ = stopped.changed(), if !is_stopped => {
                    let started = state.lock().started();
                    if started {
                        receipt.await.map_err(|_| IpcError::Closed)?
                    } else {
                        Err(IpcError::Closed)
                    }
                }
            }
        };
        cancellation.finished = state.lock().started();
        result
    }
}

struct ControlWaiter<'a> {
    conn: &'a ClientConnection,
    state: &'a Mutex<SendState>,
}

impl Drop for ControlWaiter<'_> {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        let rid = {
            let mut state = self.state.lock();
            state.cancel();
            state.request_id()
        };
        if let Some(rid) = rid {
            self.conn.control_requests.lock().remove(&rid);
            self.conn.wake.notify_one();
        }
    }
}

struct QueuedWrite {
    request: Arc<Mutex<Option<WriteRequest>>>,
    finished: bool,
}
impl Drop for QueuedWrite {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        if !self.finished {
            drop(self.request.lock().take());
        }
    }
}
fn run(
    driver: WriteDriver,
    conn: Arc<ClientConnection>,
    receiver: mpsc::Receiver<Submission>,
) -> impl std::future::Future<Output = ()> + Send {
    // Queued owners and the connection's book go before the retirement fence,
    // even if the writer is cancelled before its first poll.
    struct WriteTask {
        receiver: mpsc::Receiver<Submission>,
        conn: Arc<ClientConnection>,
        driver: WriteDriver,
    }
    let task = WriteTask {
        receiver,
        conn,
        driver,
    };
    async move {
        let mut task = task;
        let conn = &task.conn;
        let receiver = &mut task.receiver;
        let driver = &mut task.driver;
        let stream = driver.stream.as_mut().unwrap();
        loop {
            if conn.close_ready() || conn.read_stopped.load(Ordering::Acquire) {
                break;
            }
            if let Some(submission) = conn.take_stream_control() {
                process(stream, &conn, submission).await;
                continue;
            }
            if let Some(control) = conn.take_disconnect() {
                if let Ok(Some(batch)) = conn.core.begin_write(WriteRequest::Control(control)) {
                    let frame = driver
                        .disconnect_bytes
                        .take()
                        .expect("one DISCONNECT per connection");
                    if let Ok(batch) = prepare(batch, frame, None, &conn) {
                        let _ = write_batch(stream, &conn, batch, &mut None).await;
                    }
                }
                continue;
            }
            if let Ok(submission) = receiver.try_recv() {
                process(stream, &conn, submission).await;
                continue;
            }
            match conn.core.begin_write(WriteRequest::Releases) {
                Ok(Some(batch)) => {
                    match prepare(batch, Vec::new(), None, &conn) {
                        Ok(batch) => {
                            let _ = write_batch(stream, &conn, batch, &mut None).await;
                        }
                        Err(_) => conn.end(ConnectionEndReason::ProtocolError, "release_write"),
                    }
                    continue;
                }
                Ok(None) => {}
                Err(
                    ConnectionError::WriterBroken
                    | ConnectionError::PeerEnded
                    | ConnectionError::Closed,
                ) => {}
                Err(_) => conn.end(ConnectionEndReason::ProtocolError, "release_writer"),
            }
            tokio::select! { biased; _ = conn.wake.notified() => {} Some(submission) = receiver.recv() => process(stream, &conn, submission).await, }
        }
    }
}
async fn process(stream: &mut LocalWriteHalf, conn: &ClientConnection, mut submission: Submission) {
    let prepared = {
        let mut slot = submission.request.lock();
        match slot.take() {
            None => return,
            Some(request) => {
                if submission
                    .reply
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
                {
                    return;
                }
                (|| {
                    let mut state = submission.state.lock();
                    if !state.started && (state.cancelled || conn.core.is_deactivated()) {
                        return Err(IpcError::Closed);
                    }
                    IpcCallControl::begin_dispatch(submission.policy.as_ref())?;
                    let batch = conn
                        .core
                        .begin_write(request)
                        .map_err(core_error)?
                        .expect("one submitted frame");
                    // This unique writer owns the first-submission sequence.
                    // Publish the receiver before any byte can reach the peer.
                    let rid = match state.request_id {
                        Some(rid) => rid,
                        None => {
                            let previous = match conn.sequence.try_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |n| n.checked_add(1),
                            ) {
                                Ok(previous) => previous,
                                Err(_) => {
                                    conn.end(
                                        ConnectionEndReason::ProtocolError,
                                        "request_id_exhausted",
                                    );
                                    return Err(IpcError::Protocol(
                                        "request ID space exhausted".into(),
                                    ));
                                }
                            };
                            let rid = previous + 1;
                            if let Some(sender) = submission.control_reply.take() {
                                let mut control_requests = conn.control_requests.lock();
                                if conn.core.is_deactivated() {
                                    return Err(IpcError::Closed);
                                }
                                control_requests.insert(rid, sender);
                                state.request_id = Some(rid);
                            } else {
                                conn.pending.lock().publish(&submission.state, rid)?;
                                state.request_id = Some(rid);
                                let receiver = conn
                                    .pending
                                    .lock()
                                    .get(&rid)
                                    .and_then(|call| call.stream.clone());
                                if let Some(receiver) = receiver {
                                    receiver.publish(rid)?;
                                }
                                let forward = conn
                                    .pending
                                    .lock()
                                    .get(&rid)
                                    .and_then(|call| call.forward.clone());
                                if let Some(forward) = forward {
                                    forward.publish(rid)?;
                                }
                                let subscription = conn
                                    .pending
                                    .lock()
                                    .get(&rid)
                                    .and_then(|call| call.subscription.clone());
                                if let Some(subscription) = subscription {
                                    subscription.publish(rid)?;
                                }
                            }
                            rid
                        }
                    };
                    submission.bytes[4..12].copy_from_slice(&rid.to_le_bytes());
                    let batch = prepare(
                        batch,
                        submission.bytes,
                        submission.payload_owner.take(),
                        conn,
                    )?;
                    state.started = true;
                    Ok(batch)
                })()
            }
        }
    };
    #[cfg(any(test, feature = "test-support"))]
    if prepared.is_ok() {
        let pause = conn.pause.lock().take();
        if let Some((entered, resume)) = pause {
            let _ = entered.send(());
            let _ = resume.await;
        }
    }
    let result = match prepared {
        Ok(batch) => {
            #[cfg(any(test, feature = "test-support"))]
            let batch = {
                let mut batch = batch;
                batch.prefix_pause = conn.prefix_pause.lock().take();
                batch
            };
            write_batch(stream, conn, batch, &mut submission.reply).await
        }
        Err(error) => {
            drop(submission.payload_owner.take());
            Err(error)
        }
    };
    // Release any remaining payload charge before notifying the submit waiter,
    // so callers observing a completed upload also observe refunded budget.
    drop(submission.payload_owner.take());
    if let Some(reply) = submission.reply {
        let _ = reply.send(result);
    }
}

struct PreparedWrite {
    batch: WriteBatch,
    prefix: Vec<u8>,
    bytes: Vec<u8>,
    payload_owner: Option<Arc<MemoryReservation>>,
    #[cfg(any(test, feature = "test-support"))]
    frame_start: usize,
    #[cfg(any(test, feature = "test-support"))]
    prefix_pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

fn prepare(
    mut batch: WriteBatch,
    frame: Vec<u8>,
    payload_owner: Option<Arc<MemoryReservation>>,
    conn: &ClientConnection,
) -> Result<PreparedWrite, IpcError> {
    let prefix = batch.release_bytes().to_vec();
    #[cfg(any(test, feature = "test-support"))]
    let frame_start = prefix.len();
    prefix.len().checked_add(frame.len()).ok_or_else(|| {
        conn.end(ConnectionEndReason::ProtocolError, "write_capacity");
        IpcError::Protocol("write length overflow".into())
    })?;
    batch.begin_io().map_err(core_error)?;
    Ok(PreparedWrite {
        batch,
        prefix,
        bytes: frame,
        payload_owner,
        #[cfg(any(test, feature = "test-support"))]
        frame_start,
        #[cfg(any(test, feature = "test-support"))]
        prefix_pause: None,
    })
}

async fn write_batch<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &ClientConnection,
    mut write: PreparedWrite,
    receipt: &mut Option<Receipt>,
) -> Result<(), IpcError> {
    let deadline = tokio::time::Instant::now() + conn.write_timeout;
    let mut timed_out = false;
    let mut written = 0;
    let total_len = write.prefix.len() + write.bytes.len();
    let frame_length_at = |offset: usize| -> usize {
        let bytes = if offset < write.prefix.len() {
            &write.prefix[offset..offset + 4]
        } else {
            let offset = offset - write.prefix.len();
            &write.bytes[offset..offset + 4]
        };
        4 + u32::from_le_bytes(bytes.try_into().unwrap()) as usize
    };
    let mut boundary = frame_length_at(0);
    while written < total_len {
        let limit = total_len;
        #[cfg(any(test, feature = "test-support"))]
        let limit = if write.prefix_pause.is_some() {
            write.frame_start + 8
        } else {
            limit
        };
        let chunk = if written < write.prefix.len() {
            &write.prefix[written..limit.min(write.prefix.len())]
        } else {
            &write.bytes[written - write.prefix.len()..limit - write.prefix.len()]
        };
        let mut operation = Box::pin(AsyncWriteExt::write(stream, chunk));
        let result = if timed_out {
            operation.await
        } else {
            tokio::select! {
                result = &mut operation => result,
                _ = tokio::time::sleep_until(deadline) => {
                    timeout(conn, "write_timeout"); timed_out = true; operation.await
                }
            }
        };
        let result = result.and_then(|count| {
            if count == 0 {
                Err(io::Error::from(io::ErrorKind::WriteZero))
            } else {
                Ok(count)
            }
        });
        match result {
            Ok(count) => written += count,
            Err(error) => {
                drop(std::mem::take(&mut write.bytes));
                drop(write.payload_owner.take());
                report_io(conn, receipt, "write", &error);
                write.batch.write_failed();
                return Err(error.into());
            }
        }
        while boundary <= written {
            write.batch.frame_completed();
            if boundary == total_len {
                break;
            }
            boundary += frame_length_at(boundary);
        }
        #[cfg(any(test, feature = "test-support"))]
        if written == write.frame_start + 8 {
            if let Some((entered, resume)) = write.prefix_pause.take() {
                let _ = entered.send(());
                let _ = resume.await;
            }
        }
    }
    let mut operation = Box::pin(AsyncWriteExt::flush(stream));
    let result = if timed_out {
        operation.await
    } else {
        tokio::select! {
            result = &mut operation => result,
            _ = tokio::time::sleep_until(deadline) => { timeout(conn, "flush_timeout"); operation.await }
        }
    };
    match result {
        Ok(()) => {
            write.batch.flush_completed();
            Ok(())
        }
        Err(error) => {
            drop(std::mem::take(&mut write.bytes));
            drop(write.payload_owner.take());
            report_io(conn, receipt, "flush", &error);
            write.batch.write_failed();
            Err(error.into())
        }
    }
}

fn report_io(
    conn: &ClientConnection,
    receipt: &mut Option<Receipt>,
    operation: &'static str,
    error: &io::Error,
) {
    // Publish this submission's original error before waking deactivation
    // waiters; otherwise their Closed projection could win the receipt race.
    if let Some(reply) = receipt.take() {
        let copy = error
            .raw_os_error()
            .map(io::Error::from_raw_os_error)
            .unwrap_or_else(|| io::Error::new(error.kind(), error.to_string()));
        let _ = reply.send(Err(IpcError::Io(copy)));
    }
    conn.end_io(operation, error, false);
}

fn timeout(conn: &ClientConnection, operation: &'static str) {
    let error = io::Error::new(io::ErrorKind::TimedOut, "local write deadline expired");
    // The timeout stops new work; it cannot cancel an already-started write
    // or turn that call's eventual readable reply into an unknown outcome.
    conn.end_io(operation, &error, false);
}

pub(crate) fn core_error(error: ConnectionError) -> IpcError {
    match error {
        ConnectionError::Deactivated
        | ConnectionError::Closed
        | ConnectionError::PeerEnded
        | ConnectionError::WriterBroken => IpcError::Closed,
        error => IpcError::Protocol(error.to_string()),
    }
}
