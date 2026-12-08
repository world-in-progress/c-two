//! The one writer for a physical server IPC stream.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use c2_local::LocalWriteHalf;
use c2_wire::connection::{ConnectionError, WriteBatch, WriteRequest};
use std::time::Duration;
use parking_lot::Mutex;
use tokio::io::AsyncWrite;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::connection::{Connection, PhysicalRetirement, WriteGuard};
use crate::dispatcher::PreparedShmResponse;

#[derive(Debug)]
struct UnpublishedSharedLoan(Option<c2_mem::SharedShmLoan>);

impl UnpublishedSharedLoan {
    fn new(loan: c2_mem::SharedShmLoan) -> Self {
        Self(Some(loan))
    }

    fn as_ref(&self) -> &c2_mem::SharedShmLoan {
        self.0.as_ref().expect("live unpublished shared loan")
    }

    fn into_inner(mut self) -> c2_mem::SharedShmLoan {
        self.0.take().expect("live unpublished shared loan")
    }
}

impl Drop for UnpublishedSharedLoan {
    fn drop(&mut self) {
        // Never entered ConnectionCore::prepare_shared_loan, so never exposed
        // to any peer. Settle immediately to release its host reference.
        if let Some(loan) = self.0.take() {
            loan.settle();
        }
    }
}

#[derive(Debug)]
enum WriteReturn {
    None,
    Prepared(PreparedShmResponse),
    SharedLoan(UnpublishedSharedLoan),
}

struct WriteWaiter {
    sender: oneshot::Sender<io::Result<WriteReturn>>,
    wait_for_flush: bool,
}

type WriteReceipt = Option<WriteWaiter>;

const QUEUE_CAPACITY: usize = 64;

struct WriterDriver {
    stream: Option<LocalWriteHalf>,
    retirement: Option<Arc<PhysicalRetirement>>,
}

impl Drop for WriterDriver {
    fn drop(&mut self) {
        // Cancellation can drop the task at any await point. The OS writer
        // reference must go before this driver's retirement reference.
        drop(self.stream.take());
        drop(self.retirement.take());
    }
}

struct Submission {
    bytes: Vec<u8>,
    request: WriteRequest,
    reply: WriteReceipt,
    prepared: Option<(u64, PreparedShmResponse, PreparedRecordKind)>,
    shared_item: Option<(u64, UnpublishedSharedLoan, SharedRecordKind)>,
    item: Option<ItemFrame>,
    // Nonblocking replies retain drain ownership after their dispatcher returns.
    _flight: WriteGuard,
    pending: Option<OwnedSemaphorePermit>,
}

struct ItemFrame {
    request_id: u64,
    bytes: Vec<u8>,
    _reservation: Option<c2_mem::MemoryReservation>,
}

#[derive(Clone, Copy)]
enum PreparedRecordKind {
    UnaryEnd,
    ItemData,
}

#[derive(Clone, Copy)]
enum SharedRecordKind {
    ItemData,
    UnaryCallEnd,
}

/// Submit complete frames to the connection's sole write task. Dropping a
/// caller's reply receiver never cancels a frame already started by the task.
pub(crate) struct ConnectionWriter {
    queue: mpsc::Sender<Submission>,
    controls: mpsc::UnboundedSender<Submission>,
    /// This physical connection's own bounded control-reply slots. A peer
    /// that stops reading exhausts only its own connection; every other
    /// connection keeps its independent budget.
    control_budget: Arc<Semaphore>,
    /// One pending overflow reply per connection. The reader applies
    /// backpressure if the peer keeps writing without reading replies.
    control_overflow: Arc<Semaphore>,
    /// Synchronizes the brief handoff between a non-blocking `poll_write`
    /// handing a control reply's final bytes to the OS and releasing its
    /// pending budget slot. Never held across `.await`.
    write_handoff: Arc<Mutex<()>>,
    pub(crate) conn: Arc<Connection>,
}

/// Receive-loop replies reserve their pending slot before any async work.
/// The bounded control backlog is independent of business queue occupancy.
pub(crate) struct QueuedReplyPermit {
    queue: mpsc::UnboundedSender<Submission>,
    pending: OwnedSemaphorePermit,
    request: WriteRequest,
    flight: WriteGuard,
}

impl QueuedReplyPermit {
    pub(crate) fn send(self, bytes: Vec<u8>) {
        let _ = self.try_send(bytes);
    }

    fn try_send(self, bytes: Vec<u8>) -> io::Result<()> {
        self.queue
            .send(Submission {
                bytes,
                request: self.request,
                reply: None,
                prepared: None,
                shared_item: None,
                item: None,
                _flight: self.flight,
                pending: Some(self.pending),
            })
            .map_err(|_| broken_pipe())
    }
}

impl ConnectionWriter {
    #[cfg(test)]
    pub(crate) fn spawn_test_stream<W: AsyncWrite + Unpin + Send + 'static>(
        stream: W,
        conn: Arc<Connection>,
    ) -> (Arc<Self>, JoinHandle<()>) {
        Self::spawn_test_stream_with_capacity(stream, conn, 1024)
    }

    #[cfg(test)]
    fn spawn_test_stream_with_capacity<W: AsyncWrite + Unpin + Send + 'static>(
        mut stream: W,
        conn: Arc<Connection>,
        control_reply_capacity: usize,
    ) -> (Arc<Self>, JoinHandle<()>) {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (controls, control_receiver) = mpsc::unbounded_channel();
        let write_handoff = Arc::new(Mutex::new(()));
        let writer = Arc::new(Self {
            queue,
            controls,
            control_budget: Arc::new(Semaphore::new(control_reply_capacity)),
            control_overflow: Arc::new(Semaphore::new(1)),
            write_handoff: Arc::clone(&write_handoff),
            conn: conn.clone(),
        });
        let task = tokio::spawn(async move {
            run(
                &mut stream,
                conn,
                receiver,
                control_receiver,
                Duration::from_secs(30),
                write_handoff,
            )
            .await;
        });
        (writer, task)
    }

    pub(crate) fn spawn(
        write_half: LocalWriteHalf,
        conn: Arc<Connection>,
        write_timeout: Duration,
        control_reply_capacity: usize,
    ) -> (Arc<Self>, JoinHandle<()>) {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (controls, control_receiver) = mpsc::unbounded_channel();
        let write_handoff = Arc::new(Mutex::new(()));
        let writer = Arc::new(Self {
            queue,
            controls,
            // One bounded control budget per physical connection: exhaustion
            // ends only this connection with `reply_pending_capacity`.
            control_budget: Arc::new(Semaphore::new(control_reply_capacity)),
            control_overflow: Arc::new(Semaphore::new(1)),
            write_handoff: Arc::clone(&write_handoff),
            conn: conn.clone(),
        });
        // Keep the physical retirement owner until the write half has gone.
        // Standalone writer tests construct connections without an accepted
        // stream guard, so only live server connections have one.
        let retirement = conn
            .has_remote_read_guard()
            .then(|| conn.remote_read_guard());
        let mut driver = WriterDriver {
            stream: Some(write_half),
            retirement,
        };
        let task = tokio::spawn(async move {
            run(
                driver.stream.as_mut().unwrap(),
                conn,
                receiver,
                control_receiver,
                write_timeout,
                write_handoff,
            )
            .await;
        });
        (writer, task)
    }

    pub(crate) async fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        self.submit(bytes.to_vec(), None, None, false, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn write_call_end(&self, bytes: &[u8]) -> io::Result<()> {
        self.submit(bytes.to_vec(), None, None, true, None)
            .await
            .map(|_| ())
    }

    /// Submit one inline reply as its fixed head plus payload parts. The
    /// writer builds the frame once; callers never allocate an intermediate
    /// whole-frame buffer for the data.
    pub(crate) async fn write_call_end_parts(&self, head: &[u8], body: &[u8]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(head.len() + body.len());
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(body);
        self.submit(bytes, None, None, true, None).await.map(|_| ())
    }

    pub(crate) async fn write_item(
        &self,
        request_id: u64,
        bytes: Vec<u8>,
        reservation: Option<c2_mem::MemoryReservation>,
    ) -> io::Result<()> {
        if request_id == 0 || bytes.is_empty() || bytes.len() > u32::MAX as usize - 13 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ITEM_DATA frame",
            ));
        }
        self.submit(
            Vec::new(),
            None,
            None,
            true,
            Some(ItemFrame {
                request_id,
                bytes,
                _reservation: reservation,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Keep the local response owner until the sole writer can publish it.
    /// Deactivation returns the unpublished owner to the caller for an owned
    /// inline/chunked reply; no accepted outcome is lost to that race.
    pub(crate) async fn write_prepared(
        &self,
        request_id: u64,
        prepared: PreparedShmResponse,
    ) -> io::Result<Option<PreparedShmResponse>> {
        match self
            .submit(
                Vec::new(),
                Some((request_id, prepared, PreparedRecordKind::UnaryEnd)),
                None,
                true,
                None,
            )
            .await?
        {
            WriteReturn::None => Ok(None),
            WriteReturn::Prepared(prepared) => Ok(Some(prepared)),
            WriteReturn::SharedLoan(_) => unreachable!("prepared unary write"),
        }
    }

    pub(crate) async fn write_item_prepared(
        &self,
        request_id: u64,
        prepared: PreparedShmResponse,
    ) -> io::Result<Option<PreparedShmResponse>> {
        match self
            .submit(
                Vec::new(),
                Some((request_id, prepared, PreparedRecordKind::ItemData)),
                None,
                true,
                None,
            )
            .await?
        {
            WriteReturn::None => Ok(None),
            WriteReturn::Prepared(prepared) => Ok(Some(prepared)),
            WriteReturn::SharedLoan(_) => unreachable!("prepared item write"),
        }
    }

    /// Publish one 1-to-N `SharedShmLoan` as an `ITEM_DATA` SHM descriptor.
    /// Returns `Ok(Some(loan))` if the connection deactivated before publication
    /// so the caller can settle the unused loan and fall back to inline chunks.
    pub(crate) async fn write_item_shared_shm(
        &self,
        request_id: u64,
        loan: c2_mem::SharedShmLoan,
    ) -> io::Result<Option<c2_mem::SharedShmLoan>> {
        match self
            .submit(
                Vec::new(),
                None,
                Some((
                    request_id,
                    UnpublishedSharedLoan::new(loan),
                    SharedRecordKind::ItemData,
                )),
                true,
                None,
            )
            .await?
        {
            WriteReturn::None => Ok(None),
            WriteReturn::SharedLoan(loan) => Ok(Some(loan.into_inner())),
            WriteReturn::Prepared(_) => unreachable!("shared SHM item write"),
        }
    }

    /// Publish one 1-to-N `SharedShmLoan` as a unary `CALL_END` SHM
    /// descriptor (ADR 0006 keyed-outcome delivery). Each waiting connection
    /// mints its own independent loan from the shared sealed block; returns
    /// `Ok(Some(loan))` when the connection deactivated before publication
    /// so the caller settles the unused loan and falls back to chunks.
    pub(crate) async fn write_call_end_shared_shm(
        &self,
        request_id: u64,
        loan: c2_mem::SharedShmLoan,
    ) -> io::Result<Option<c2_mem::SharedShmLoan>> {
        match self
            .submit(
                Vec::new(),
                None,
                Some((
                    request_id,
                    UnpublishedSharedLoan::new(loan),
                    SharedRecordKind::UnaryCallEnd,
                )),
                true,
                None,
            )
            .await?
        {
            WriteReturn::None => Ok(None),
            WriteReturn::SharedLoan(loan) => Ok(Some(loan.into_inner())),
            WriteReturn::Prepared(_) => unreachable!("shared SHM CALL_END write"),
        }
    }

    async fn submit(
        &self,
        bytes: Vec<u8>,
        prepared: Option<(u64, PreparedShmResponse, PreparedRecordKind)>,
        shared_item: Option<(u64, UnpublishedSharedLoan, SharedRecordKind)>,
        call_record: bool,
        item: Option<ItemFrame>,
    ) -> io::Result<WriteReturn> {
        let (reply, receipt) = oneshot::channel();
        // Every queued response retains write access through deactivation;
        // only publication of a new SHM loan requires business admission.
        let request = if call_record {
            WriteRequest::CallEnd {
                frame: self.conn.core.prepare_call_record().map_err(core_error)?,
                loans: Vec::new(),
            }
        } else {
            WriteRequest::Control(self.conn.core.prepare_control_frame().map_err(core_error)?)
        };
        self.queue
            .send(Submission {
                bytes,
                request,
                prepared,
                shared_item,
                item,
                reply: Some(WriteWaiter {
                    sender: reply,
                    // A call's next chunk, item count and terminal depend on
                    // this frame's real result. A write deadline only seals
                    // new admission; it cannot finish an accepted operation.
                    wait_for_flush: call_record,
                }),
                _flight: WriteGuard::new(&self.conn),
                pending: None,
            })
            .await
            .map_err(|_| broken_pipe())?;
        receipt.await.map_err(|_| broken_pipe())?
    }

    /// Acquire a non-blocking control/query slot, synchronizing once with an
    /// active final `poll_write` handoff on the cold path before reporting
    /// saturation. Never waits for a blocked OS write or flush.
    pub(crate) fn try_acquire_after_handoff(
        &self,
        budget: &Arc<Semaphore>,
    ) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        budget.clone().try_acquire_owned().or_else(|error| match error {
            TryAcquireError::NoPermits => {
                drop(self.write_handoff.lock());
                budget.clone().try_acquire_owned()
            }
            TryAcquireError::Closed => Err(error),
        })
    }

    /// The receive loop only enqueues; it never waits for a blocked OS write.
    pub(crate) fn reserve_control(&self) -> io::Result<QueuedReplyPermit> {
        let control = self.conn.core.prepare_control_frame().map_err(core_error)?;
        self.reserve_reply(WriteRequest::Control(control), true)
    }

    fn reserve_reply(
        &self,
        request: WriteRequest,
        deactivate_on_full: bool,
    ) -> io::Result<QueuedReplyPermit> {
        let pending = self
            .try_acquire_after_handoff(&self.control_budget)
            .map_err(|_| {
                // This is the configured pending budget, not the writer's
                // implementation queue. Preserve accepted calls and keep
                // reading releases after sealing further admission.
                if deactivate_on_full {
                    self.conn.end(
                        c2_local::ConnectionEndReason::LocalClose,
                        "reply_pending_capacity",
                    );
                }
                io::Error::new(io::ErrorKind::OutOfMemory, "pending reply budget exhausted")
            })?;
        Ok(QueuedReplyPermit {
            queue: self.controls.clone(),
            pending,
            request,
            flight: WriteGuard::new(&self.conn),
        })
    }

    pub(crate) fn queue_call_end(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.queue_call_record(bytes, true)
    }

    pub(crate) fn queue_sync_ack(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.queue_call_record(bytes, false)
    }

    fn queue_call_record(&self, bytes: Vec<u8>, deactivate_on_full: bool) -> io::Result<()> {
        let frame = self.conn.core.prepare_call_record().map_err(core_error)?;
        self.reserve_reply(
            WriteRequest::CallEnd {
                frame,
                loans: Vec::new(),
            },
            deactivate_on_full,
        )?
        .try_send(bytes)
    }

    pub(crate) fn queue_control(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.reserve_control()?.send(bytes);
        Ok(())
    }

    pub(crate) fn queue_query_reply(
        &self,
        bytes: Vec<u8>,
        pending: OwnedSemaphorePermit,
    ) -> io::Result<()> {
        let control = self.conn.core.prepare_control_frame().map_err(core_error)?;
        QueuedReplyPermit {
            queue: self.controls.clone(),
            pending,
            request: WriteRequest::Control(control),
            flight: WriteGuard::new(&self.conn),
        }
        .try_send(bytes)
    }

    pub(crate) async fn queue_query_overflow(&self, bytes: Vec<u8>) -> io::Result<()> {
        let pending = self.acquire_overflow().await?;
        self.queue_query_reply(bytes, pending)
    }

    /// Semantically invalid metadata is a call-specific error. Even a full
    /// control queue must not deactivate the connection on this path.
    pub(crate) async fn queue_recoverable_refusal(&self, bytes: Vec<u8>) -> io::Result<()> {
        let pending = match self.try_acquire_after_handoff(&self.control_budget) {
            Ok(permit) => permit,
            Err(_) => self.acquire_overflow().await?,
        };
        let frame = self.conn.core.prepare_call_record().map_err(core_error)?;
        QueuedReplyPermit {
            queue: self.controls.clone(),
            pending,
            request: WriteRequest::CallEnd {
                frame,
                loans: Vec::new(),
            },
            flight: WriteGuard::new(&self.conn),
        }
        .try_send(bytes)
    }

    async fn acquire_overflow(&self) -> io::Result<OwnedSemaphorePermit> {
        tokio::select! {
            permit = self.control_overflow.clone().acquire_owned() => {
                permit.map_err(|_| broken_pipe())
            }
            _ = self.controls.closed() => Err(broken_pipe()),
        }
    }
}

async fn run<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: Arc<Connection>,
    mut receiver: mpsc::Receiver<Submission>,
    mut controls: mpsc::UnboundedReceiver<Submission>,
    write_timeout: Duration,
    write_handoff: Arc<Mutex<()>>,
) {
    let mut queue_closed = false;
    let mut controls_closed = false;
    // Fair alternation between control replies and business frames: after a
    // control reply, one pending business frame goes first, so a
    // high-frequency query stream cannot starve CALL_END delivery.
    let mut prefer_business = false;
    loop {
        if conn.reading_stopped() || conn.write_peer_closed() {
            break;
        }
        let mut served = false;
        if prefer_business && !queue_closed {
            match receiver.try_recv() {
                Ok(submission) => {
                    process_submission(stream, &conn, submission, write_timeout, &write_handoff)
                        .await;
                    prefer_business = false;
                    served = true;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => queue_closed = true,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        if !served && !controls_closed {
            match controls.try_recv() {
                Ok(submission) => {
                    process_submission(stream, &conn, submission, write_timeout, &write_handoff)
                        .await;
                    prefer_business = true;
                    served = true;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => controls_closed = true,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        if !served && !queue_closed {
            match receiver.try_recv() {
                Ok(submission) => {
                    process_submission(stream, &conn, submission, write_timeout, &write_handoff)
                        .await;
                    prefer_business = false;
                    served = true;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => queue_closed = true,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        if served {
            continue;
        }
        // A completed remote read wakes this task even when no RPC is queued.
        if conn.handshake_done() {
            match conn.core.begin_write(WriteRequest::Releases) {
                Ok(Some(batch)) => {
                    if write_batch(stream, &conn, batch, None, write_timeout, None)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(ConnectionError::Closed | ConnectionError::PeerEnded) => {}
                Err(error) => {
                    conn.end(
                        c2_local::ConnectionEndReason::ProtocolError,
                        "release_writer",
                    );
                    tracing::warn!(%error, "release writer stopped");
                    break;
                }
            }
        }
        if conn.try_close() {
            break;
        }
        tokio::select! {
            biased;
            _ = conn.writer_wake.notified() => {}
            next = controls.recv(), if !controls_closed => {
                match next {
                    Some(submission) => {
                        process_submission(
                            stream,
                            &conn,
                            submission,
                            write_timeout,
                            &write_handoff,
                        )
                        .await;
                        prefer_business = true;
                    }
                    None => controls_closed = true,
                }
            }
            next = receiver.recv(), if !queue_closed => {
                match next {
                    Some(submission) => {
                        process_submission(
                            stream,
                            &conn,
                            submission,
                            write_timeout,
                            &write_handoff,
                        )
                        .await;
                        prefer_business = false;
                    }
                    None => queue_closed = true,
                }
            }
        }
    }
}

async fn process_submission<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    mut submission: Submission,
    write_timeout: Duration,
    write_handoff: &Mutex<()>,
) {
    if submission
        .reply
        .as_ref()
        .is_some_and(|waiter| waiter.sender.is_closed())
    {
        // A waiter cancelled before publication. Dropping the original loan
        // token releases its unpublished allocation through ConnectionCore.
        return;
    }
    let result = if let Some((request_id, prepared, kind)) = submission.prepared.take() {
        match prepare_response_write(conn, request_id, prepared, kind) {
            Ok(PreparedResponseWrite::Owned(prepared)) => Ok(WriteReturn::Prepared(prepared)),
            Ok(PreparedResponseWrite::Published(batch)) => {
                drive_write(stream, conn, batch, &mut submission.reply, write_timeout, None)
                    .await
                    .map(|_| WriteReturn::None)
            }
            Err(error) => Err(error),
        }
    } else if let Some((request_id, loan, kind)) = submission.shared_item.take() {
        match prepare_shared_item_write(conn, request_id, loan, kind) {
            Ok(SharedItemWrite::Owned(loan)) => Ok(WriteReturn::SharedLoan(loan)),
            Ok(SharedItemWrite::Published(batch)) => {
                drive_write(stream, conn, batch, &mut submission.reply, write_timeout, None)
                    .await
                    .map(|_| WriteReturn::None)
            }
            Err(error) => Err(error),
        }
    } else if let Some(item) = submission.item.take() {
        match conn.core.begin_write(submission.request) {
            Ok(Some(batch)) => write_item_batch(
                stream,
                conn,
                batch,
                item,
                &mut submission.reply,
                write_timeout,
            )
            .await
            .map(|_| WriteReturn::None),
            Ok(None) => unreachable!("queued ITEM_DATA supplies a frame"),
            Err(error) => Err(core_error(error)),
        }
    } else {
        match conn.core.begin_write(submission.request) {
            Ok(Some(batch)) => write_batch(
                stream,
                conn,
                batch,
                Some((&mut submission.bytes, &mut submission.reply)),
                write_timeout,
                Some((&mut submission.pending, write_handoff)),
            )
            .await
            .map(|_| WriteReturn::None),
            Ok(None) => unreachable!("queued submission always supplies a frame"),
            Err(error) => Err(core_error(error)),
        }
    };
    if let Err(error) = &result
        && error.kind() == io::ErrorKind::OutOfMemory
    {
        // prepare_response_write has already dropped publication_gate. Do
        // not re-enter it from its fallible assembly/publication section.
        conn.end(
            c2_local::ConnectionEndReason::LocalClose,
            "write_batch_capacity",
        );
    }
    if let Some(reply) = submission.reply.take() {
        let _ = reply.sender.send(result);
    }
}

struct PendingWrite {
    batch: WriteBatch,
    bytes: Vec<u8>,
    boundaries: Vec<usize>,
}

enum PreparedResponseWrite {
    Owned(PreparedShmResponse),
    Published(PendingWrite),
}

enum SharedItemWrite {
    Owned(UnpublishedSharedLoan),
    Published(PendingWrite),
}

fn assemble_write(
    _conn: &Connection,
    batch: WriteBatch,
    mut frame: Option<&mut Vec<u8>>,
) -> io::Result<PendingWrite> {
    #[cfg(test)]
    if _conn
        .fail_next_write_allocation
        .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "injected write buffer allocation failure",
        ));
    }
    let prefix = batch.release_bytes();
    // An owned submission with no release prefix becomes the transport write
    // buffer directly: one allocation per inline reply frame, no second copy.
    let (bytes, has_frame) = if prefix.is_empty() {
        let owned = frame.take();
        let has_frame = owned.is_some();
        (owned.map_or_else(Vec::new, std::mem::take), has_frame)
    } else {
        let has_frame = frame.is_some();
        let frame_bytes = frame.map_or(&[][..], |frame| frame.as_slice());
        let total_len = prefix.len().checked_add(frame_bytes.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::OutOfMemory, "write batch size overflow")
        })?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(total_len)
            .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        bytes.extend_from_slice(prefix);
        bytes.extend_from_slice(frame_bytes);
        (bytes, has_frame)
    };
    let mut boundaries = Vec::new();
    boundaries
        .try_reserve_exact(batch.frame_count())
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
    let mut offset = 0;
    while offset < prefix.len() {
        let total = u32::from_le_bytes(
            prefix[offset..offset + 4]
                .try_into()
                .expect("release prefix header"),
        ) as usize;
        let end = offset + 4 + total;
        boundaries.push(end);
        offset = end;
    }
    if has_frame {
        boundaries.push(bytes.len());
    }
    Ok(PendingWrite {
        batch,
        bytes,
        boundaries,
    })
}

fn prepare_response_write(
    conn: &Connection,
    request_id: u64,
    prepared: PreparedShmResponse,
    kind: PreparedRecordKind,
) -> io::Result<PreparedResponseWrite> {
    use c2_wire::buddy::BuddyPayload;
    use c2_wire::rpc::{CallMode, CallStatus, ValuePart, ValueStorage, encode_call_end_frame};
    let _publication = conn.publication_gate.lock();
    if conn.core.is_deactivated() {
        return Ok(PreparedResponseWrite::Owned(prepared));
    }
    let allocation = prepared.shm_allocation().expect("prepared SHM owner");
    let data_size = prepared.data_size();
    let loan = prepared.into_loan(&conn.core).map_err(core_error)?;
    let descriptor = BuddyPayload {
        seg_idx: allocation.seg_idx as u16,
        generation: allocation.generation,
        offset: allocation.offset,
        data_size,
        is_dedicated: allocation.is_dedicated,
        loan_id: loan.id(),
    };
    let mut frame = match kind {
        PreparedRecordKind::UnaryEnd => encode_call_end_frame(
            request_id,
            CallMode::Unary,
            CallStatus::Success,
            0,
            ValuePart::whole(ValueStorage::Shm(descriptor)),
        ),
        PreparedRecordKind::ItemData => {
            c2_wire::rpc::encode_item_data_frame(request_id, ValueStorage::Shm(descriptor))
        }
    }
    .map_err(|error| io::Error::other(error.to_string()))?;
    let frame_permit = conn.core.prepare_call_record().map_err(core_error)?;
    let batch = conn
        .core
        .begin_write(WriteRequest::CallEnd {
            frame: frame_permit,
            loans: vec![loan],
        })
        .map_err(core_error)?
        .expect("response frame");
    let mut write = assemble_write(conn, batch, Some(&mut frame))?;
    write.batch.begin_io().map_err(core_error)?;
    Ok(PreparedResponseWrite::Published(write))
}

fn prepare_shared_item_write(
    conn: &Connection,
    request_id: u64,
    loan: UnpublishedSharedLoan,
    kind: SharedRecordKind,
) -> io::Result<SharedItemWrite> {
    use c2_wire::buddy::BuddyPayload;
    use c2_wire::rpc::ValueStorage;

    let _publication = conn.publication_gate.lock();
    if conn.core.is_deactivated() {
        return Ok(SharedItemWrite::Owned(loan));
    }
    let allocation = loan.as_ref().allocation();
    let data_size = u32::try_from(loan.as_ref().len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shared SHM length > u32"))?;
    let prepared = conn
        .core
        .prepare_shared_loan(loan.into_inner())
        .map_err(core_error)?;
    let descriptor = BuddyPayload {
        seg_idx: allocation.seg_idx as u16,
        generation: allocation.generation,
        offset: allocation.offset,
        data_size,
        is_dedicated: allocation.is_dedicated,
        loan_id: prepared.id(),
    };
    let mut frame = match kind {
        SharedRecordKind::ItemData => {
            c2_wire::rpc::encode_item_data_frame(request_id, ValueStorage::Shm(descriptor))
        }
        SharedRecordKind::UnaryCallEnd => c2_wire::rpc::encode_call_end_frame(
            request_id,
            c2_wire::rpc::CallMode::Unary,
            c2_wire::rpc::CallStatus::Success,
            0,
            c2_wire::rpc::ValuePart::whole(ValueStorage::Shm(descriptor)),
        ),
    }
    .map_err(|error| io::Error::other(error.to_string()))?;
    let frame_permit = conn.core.prepare_call_record().map_err(core_error)?;
    let batch = conn
        .core
        .begin_write(WriteRequest::CallEnd {
            frame: frame_permit,
            loans: vec![prepared],
        })
        .map_err(core_error)?
        .expect("shared SHM item frame");
    let mut write = assemble_write(conn, batch, Some(&mut frame))?;
    write.batch.begin_io().map_err(core_error)?;
    Ok(SharedItemWrite::Published(write))
}

/// Write one ITEM_DATA frame without another payload copy. The single
/// WriteBatch covers releases, fixed header and payload through the flush.
async fn write_item_batch<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    mut batch: WriteBatch,
    item: ItemFrame,
    receipt: &mut WriteReceipt,
    write_timeout: Duration,
) -> io::Result<()> {
    use c2_wire::flags::{FLAG_RESPONSE, FLAG_RPC_RECORD};
    use c2_wire::rpc::RpcRecordKind;

    let mut prefix = Vec::new();
    prefix
        .try_reserve_exact(batch.release_bytes().len())
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
    prefix.extend_from_slice(batch.release_bytes());
    let mut header = [0u8; 17];
    let total_len = 13 + item.bytes.len() as u32;
    header[..4].copy_from_slice(&total_len.to_le_bytes());
    header[4..12].copy_from_slice(&item.request_id.to_le_bytes());
    header[12..16].copy_from_slice(&(FLAG_RPC_RECORD | FLAG_RESPONSE).to_le_bytes());
    header[16] = RpcRecordKind::ItemData as u8;
    batch.begin_io().map_err(core_error)?;
    let deadline = tokio::time::Instant::now() + write_timeout;
    let mut timed_out = false;
    let result = async {
        let mut offset = 0;
        while offset < prefix.len() {
            let body_len =
                u32::from_le_bytes(prefix[offset..offset + 4].try_into().unwrap()) as usize;
            let end = offset + 4 + body_len;
            write_segment(
                stream,
                conn,
                &prefix[offset..end],
                receipt,
                deadline,
                &mut timed_out,
            )
            .await?;
            batch.frame_completed();
            offset = end;
        }
        write_segment(stream, conn, &header, receipt, deadline, &mut timed_out).await?;
        write_segment(stream, conn, &item.bytes, receipt, deadline, &mut timed_out).await?;
        batch.frame_completed();
        flush_deadlined(stream, conn, receipt, deadline, timed_out).await
    }
    .await;
    match result {
        Ok(()) => {
            batch.flush_completed();
            Ok(())
        }
        Err(error) => {
            conn.end_write("item_data_write", &error);
            batch.write_failed();
            Err(error)
        }
    }
}

type PendingHandoff<'a> = (&'a mut Option<OwnedSemaphorePermit>, &'a Mutex<()>);

fn poll_write_once<W: AsyncWrite + Unpin>(
    stream: &mut W,
    cx: &mut std::task::Context<'_>,
    bytes: &[u8],
    pending_handoff: &mut Option<PendingHandoff<'_>>,
) -> Poll<io::Result<usize>> {
    let guard = pending_handoff
        .as_ref()
        .filter(|(slot, _)| slot.is_some())
        .map(|(_, lock)| lock.lock());
    let poll = Pin::new(stream).poll_write(cx, bytes);
    if let Poll::Ready(Ok(count)) = &poll
        && *count > 0
        && *count >= bytes.len()
        && let Some((slot, _)) = pending_handoff.as_mut()
    {
        // All bytes of this reply have been handed to the OS. Release the
        // control-budget slot before unlocking `write_handoff` so a peer that
        // reacts immediately to these bytes cannot race ahead of slot release.
        drop(slot.take());
    }
    drop(guard);
    poll
}

/// One deadline-bounded write attempt. The first poll is nonblocking: a ready
/// kernel socket completes without registering any timer, and only a real
/// `Pending` (kernel send backpressure) races the remaining write against the
/// absolute deadline. A deadline pass reports the timeout once and keeps
/// draining the already-started frame; it never cancels it.
async fn write_deadlined<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    receipt: &mut WriteReceipt,
    bytes: &[u8],
    deadline: tokio::time::Instant,
    timed_out: &mut bool,
    mut pending_handoff: Option<PendingHandoff<'_>>,
) -> io::Result<usize> {
    let immediate = std::future::poll_fn(|cx| {
        Poll::Ready(match poll_write_once(stream, cx, bytes, &mut pending_handoff) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        })
    })
    .await;
    match immediate {
        Some(result) => result,
        None => {
            let mut write = Box::pin(std::future::poll_fn(|cx| {
                poll_write_once(stream, cx, bytes, &mut pending_handoff)
            }));
            if *timed_out {
                write.await
            } else {
                tokio::select! {
                    result = &mut write => result,
                    _ = tokio::time::sleep_until(deadline) => {
                        report_timeout(conn, receipt, "write_timeout");
                        *timed_out = true;
                        write.await
                    }
                }
            }
        }
    }
}

/// The flush half of the same lazy-deadline contract as [`write_deadlined`].
async fn flush_deadlined<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    receipt: &mut WriteReceipt,
    deadline: tokio::time::Instant,
    timed_out: bool,
) -> io::Result<()> {
    let immediate = std::future::poll_fn(|cx| {
        Poll::Ready(match Pin::new(&mut *stream).poll_flush(cx) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        })
    })
    .await;
    match immediate {
        Some(result) => result,
        None => {
            let mut flush = Box::pin(std::future::poll_fn(|cx| {
                Pin::new(&mut *stream).poll_flush(cx)
            }));
            if timed_out {
                flush.await
            } else {
                tokio::select! {
                    result = &mut flush => result,
                    _ = tokio::time::sleep_until(deadline) => {
                        report_timeout(conn, receipt, "flush_timeout");
                        flush.await
                    }
                }
            }
        }
    }
}

async fn write_segment<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    bytes: &[u8],
    receipt: &mut WriteReceipt,
    deadline: tokio::time::Instant,
    timed_out: &mut bool,
) -> io::Result<()> {
    let mut written = 0;
    while written < bytes.len() {
        let count = write_deadlined(
            stream,
            conn,
            receipt,
            &bytes[written..],
            deadline,
            timed_out,
            None,
        )
        .await?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "connection write returned zero",
            ));
        }
        written += count;
    }
    Ok(())
}

async fn write_batch<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    batch: WriteBatch,
    mut frame: Option<(&mut Vec<u8>, &mut WriteReceipt)>,
    write_timeout: Duration,
    pending_handoff: Option<PendingHandoff<'_>>,
) -> io::Result<()> {
    let mut write = assemble_write(conn, batch, frame.as_mut().map(|(bytes, _)| &mut **bytes))
        .inspect_err(|_| {
            conn.end(
                c2_local::ConnectionEndReason::LocalClose,
                "write_batch_capacity",
            );
        })?;
    write.batch.begin_io().map_err(core_error)?;
    let mut no_reply = None;
    let receipt = frame
        .as_mut()
        .map(|(_, receipt)| &mut **receipt)
        .unwrap_or(&mut no_reply);
    drive_write(stream, conn, write, receipt, write_timeout, pending_handoff).await
}

async fn drive_write<W: AsyncWrite + Unpin>(
    stream: &mut W,
    conn: &Connection,
    write: PendingWrite,
    receipt: &mut WriteReceipt,
    write_timeout: Duration,
    mut pending_handoff: Option<PendingHandoff<'_>>,
) -> io::Result<()> {
    let PendingWrite {
        mut batch,
        bytes,
        boundaries,
    } = write;
    let deadline = tokio::time::Instant::now() + write_timeout;
    let mut timed_out = false;
    let mut written = 0;
    let mut completed = 0;
    while written < bytes.len() {
        let handoff = pending_handoff
            .as_mut()
            .map(|(slot, lock)| (&mut **slot, *lock));
        let count = match write_deadlined(
            stream,
            conn,
            receipt,
            &bytes[written..],
            deadline,
            &mut timed_out,
            handoff,
        )
        .await
        {
            Ok(0) => {
                let error =
                    io::Error::new(io::ErrorKind::WriteZero, "connection write returned zero");
                conn.end_write("write", &error);
                batch.write_failed();
                return Err(error);
            }
            Ok(count) => count,
            Err(error) => {
                conn.end_write("write", &error);
                batch.write_failed();
                return Err(error);
            }
        };
        written += count;
        while completed < boundaries.len() && boundaries[completed] <= written {
            batch.frame_completed();
            completed += 1;
        }
    }
    match flush_deadlined(stream, conn, receipt, deadline, timed_out).await {
        Ok(()) => {
            batch.flush_completed();
            Ok(())
        }
        Err(error) => {
            conn.end_write("flush", &error);
            batch.write_failed();
            Err(error)
        }
    }
}

fn report_timeout(conn: &Connection, receipt: &mut WriteReceipt, operation: &'static str) {
    let timeout = io::Error::new(io::ErrorKind::TimedOut, "local write deadline expired");
    conn.end_write(operation, &timeout);
    if receipt
        .as_ref()
        .is_some_and(|waiter| !waiter.wait_for_flush)
    {
        let waiter = receipt.take().expect("timeout waiter");
        let _ = waiter.sender.send(Err(timeout));
    }
}

fn core_error(error: ConnectionError) -> io::Error {
    let kind = match error {
        ConnectionError::Capacity(_) | ConnectionError::LoanIdExhausted => {
            io::ErrorKind::OutOfMemory
        }
        _ => io::ErrorKind::BrokenPipe,
    };
    io::Error::new(kind, error)
}

fn broken_pipe() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "connection writer stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use c2_wire::frame::encode_frame;
    use c2_wire::rpc::{self, CallMode, CallStatus, ValuePart, ValueStorage};
    use std::future::Future;
    use tokio::io::AsyncReadExt;

    struct FirstFlushGate {
        bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        entered: Option<oneshot::Sender<()>>,
        release: oneshot::Receiver<()>,
        first_flush: bool,
        released: bool,
    }

    impl AsyncWrite for FirstFlushGate {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            self.bytes.lock().unwrap().extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            if !self.first_flush {
                self.first_flush = true;
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
            }
            if !self.released {
                match std::pin::Pin::new(&mut self.release).poll(cx) {
                    std::task::Poll::Ready(Ok(())) => self.released = true,
                    std::task::Poll::Ready(Err(_)) => {
                        return std::task::Poll::Ready(Err(io::Error::other("flush gate closed")));
                    }
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                }
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn queued_unary_runs_between_complete_stream_data_frames() {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let sink = FirstFlushGate {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
            first_flush: false,
            released: false,
        };
        let conn = Arc::new(Connection::new(41));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) = ConnectionWriter::spawn_test_stream(sink, conn.clone());
        let unary = rpc::encode_call_end_frame(
            2,
            CallMode::Unary,
            CallStatus::Success,
            0,
            ValuePart::whole(ValueStorage::Inline(b"u")),
        )
        .unwrap();
        let stream = tokio::spawn({
            let writer = writer.clone();
            async move {
                writer.write_item(1, b"a".to_vec(), None).await.unwrap();
                writer.write_item(1, b"b".to_vec(), None).await.unwrap();
            }
        });
        entered_rx.await.unwrap();
        let unary_task = tokio::spawn({
            let writer = writer.clone();
            async move { writer.write_call_end(&unary).await.unwrap() }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while writer.queue.capacity() != QUEUE_CAPACITY - 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        release_tx.send(()).unwrap();
        stream.await.unwrap();
        unary_task.await.unwrap();
        conn.end(c2_local::ConnectionEndReason::LocalClose, "test_done");
        driver.await.unwrap();
        let bytes = bytes.lock().unwrap();
        let mut ids = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let total_len =
                u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            let end = offset + 4 + total_len;
            let (header, _) = c2_wire::frame::decode_frame(&bytes[offset..end]).unwrap();
            ids.push(header.request_id);
            offset = end;
        }
        assert_eq!(ids, [1, 2, 1]);
    }

    #[tokio::test]
    async fn item_frame_survives_caller_cancellation_until_flush() {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let sink = FirstFlushGate {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
            first_flush: false,
            released: false,
        };
        let conn = Arc::new(Connection::new(42));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) = ConnectionWriter::spawn_test_stream(sink, conn.clone());
        let caller = tokio::spawn({
            let writer = writer.clone();
            async move { writer.write_item(1, b"ab".to_vec(), None).await }
        });
        entered_rx.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let mut idle = Box::pin(conn.wait_idle());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(idle.as_mut().poll(&mut context).is_pending());
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .unwrap();
        conn.end(c2_local::ConnectionEndReason::LocalClose, "test_done");
        driver.await.unwrap();
        let encoded = bytes.lock().unwrap();
        let (header, data) = c2_wire::frame::decode_frame(&encoded).unwrap();
        assert!(matches!(
            rpc::decode_rpc_record(&header, data, Some(CallMode::ServerStream)).unwrap(),
            rpc::RpcRecord::ItemData {
                value: ValuePart {
                    storage: ValueStorage::Inline(b"ab"),
                    ..
                }
            }
        ));
    }

    #[tokio::test]
    async fn queued_release_precedes_business_in_one_core_batch() {
        let (server, mut client) = crate::test_support::isolated_pair().await;
        let (_reader, mut write_half) = server.into_split();
        let conn = Connection::new(2);
        conn.set_handshake_done(true).unwrap();
        conn.core
            .admit_remote_loan(17, Box::new(()))
            .unwrap()
            .finish();
        let batch = conn
            .core
            .begin_write(WriteRequest::Business(Vec::new()))
            .unwrap()
            .unwrap();
        let release = batch.release_bytes().to_vec();
        let mut business = encode_frame(7, 0, b"reply");
        let mut expected = release;
        expected.extend_from_slice(&business);
        let mut received = vec![0; expected.len()];
        let mut no_reply = None;
        let (written, read) = tokio::join!(
            write_batch(
                &mut write_half,
                &conn,
                batch,
                Some((&mut business, &mut no_reply)),
                Duration::from_secs(30),
                None,
            ),
            client.read_exact(&mut received),
        );
        written.unwrap();
        read.unwrap();
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn caller_cancellation_keeps_the_queued_stream_write_owned_by_driver() {
        let (server, mut client) = crate::test_support::isolated_pair().await;
        let (reader, write_half) = server.into_split();
        let conn = Arc::new(Connection::new(1));
        let (writer, task) =
            ConnectionWriter::spawn(write_half, conn.clone(), Duration::from_secs(30), 1024);
        let bytes = vec![0x5a; 1024 * 1024];
        let expected_len = bytes.len();
        let caller = tokio::spawn({
            let writer = writer.clone();
            async move { writer.write_all(&bytes).await }
        });
        let mut first = [0u8; 1];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_exact(&mut first),
        )
        .await
        .expect("the stream write must start")
        .unwrap();
        caller.abort();
        let mut received = vec![0; expected_len - 1];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_exact(&mut received),
        )
        .await
        .expect("driver must finish the caller's submitted frame")
        .unwrap();
        assert_eq!(first, [0x5a]);
        assert!(received.iter().all(|byte| *byte == 0x5a));
        conn.end(c2_local::ConnectionEndReason::LocalClose, "test_done");
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("writer must close after deactivation")
            .unwrap();
        drop(reader);
    }
    #[tokio::test(start_paused = true)]
    async fn call_record_timeout_waits_for_its_real_flush() {
        for kind in [
            rpc::RpcRecordKind::ItemBegin,
            rpc::RpcRecordKind::ItemData,
            rpc::RpcRecordKind::CallEnd,
        ] {
            let (entered, waiting) = oneshot::channel();
            let (release, resume) = oneshot::channel();
            let sink = FirstFlushGate {
                bytes: Arc::new(std::sync::Mutex::new(Vec::new())),
                entered: Some(entered),
                release: resume,
                first_flush: false,
                released: false,
            };
            let conn = Arc::new(Connection::new(44));
            conn.set_handshake_done(true).unwrap();
            let (writer, driver) = ConnectionWriter::spawn_test_stream(sink, conn.clone());
            let mut send = Box::pin(async {
                match kind {
                    rpc::RpcRecordKind::ItemData => {
                        writer.write_item(1, b"ab".to_vec(), None).await
                    }
                    rpc::RpcRecordKind::ItemBegin => {
                        writer
                            .write_call_end(&rpc::encode_item_begin_frame(1, 2).unwrap())
                            .await
                    }
                    rpc::RpcRecordKind::CallEnd => {
                        let frame = rpc::encode_call_end_frame(
                            1,
                            CallMode::ServerStream,
                            CallStatus::Success,
                            0,
                            ValuePart::whole(ValueStorage::Inline(&[])),
                        )
                        .unwrap();
                        writer.write_call_end(&frame).await
                    }
                    _ => unreachable!(),
                }
            });
            let waker = std::task::Waker::noop();
            let mut context = std::task::Context::from_waker(waker);
            assert!(send.as_mut().poll(&mut context).is_pending());
            waiting.await.unwrap();
            tokio::time::advance(Duration::from_secs(31)).await;
            while !conn.is_deactivated() {
                tokio::task::yield_now().await;
            }
            assert!(
                send.as_mut().poll(&mut context).is_pending(),
                "{kind:?} cannot advance until its flush completes"
            );
            release.send(()).unwrap();
            send.await.unwrap();
            driver.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_keeps_the_same_batch_through_its_release_prefix_and_flush() {
        let conn = Arc::new(Connection::new(8));
        conn.set_handshake_done(true).unwrap();
        conn.core
            .admit_remote_loan(17, Box::new(()))
            .unwrap()
            .finish();
        let batch = conn
            .core
            .begin_write(WriteRequest::Business(vec![]))
            .unwrap()
            .unwrap();
        let mut business = encode_frame(7, 0, b"reply");
        let expected = [batch.release_bytes(), &business].concat();
        let (mut writer, mut peer) = tokio::io::duplex(4);
        let (reply, receipt) = oneshot::channel();
        let driver = tokio::spawn({
            let conn = conn.clone();
            async move {
                let mut reply = Some(WriteWaiter {
                    sender: reply,
                    wait_for_flush: false,
                });
                write_batch(
                    &mut writer,
                    &conn,
                    batch,
                    Some((&mut business, &mut reply)),
                    Duration::from_millis(45),
                    None,
                )
                .await
            }
        });
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received[..4]).await.unwrap();
        tokio::time::advance(Duration::from_millis(46)).await;
        let timeout = receipt.await.unwrap().unwrap_err();
        assert_eq!(timeout.kind(), io::ErrorKind::TimedOut);
        assert!(conn.core.is_deactivated());
        assert!(!driver.is_finished());
        let control = conn.core.prepare_control_frame().unwrap();
        assert!(matches!(
            conn.core.begin_write(WriteRequest::Control(control)),
            Err(ConnectionError::WriterBusy)
        ));
        assert!(!conn.try_close());
        peer.read_exact(&mut received[4..]).await.unwrap();
        driver.await.unwrap().unwrap();
        assert_eq!(
            received, expected,
            "timeout must not replace, replay, or split the co-submission"
        );
        assert!(conn.try_close());
    }

    #[tokio::test]
    async fn control_slot_releases_after_bytes_written_before_flush() {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let sink = FirstFlushGate {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
            first_flush: false,
            released: false,
        };
        let conn = Arc::new(Connection::new(45));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) =
            ConnectionWriter::spawn_test_stream_with_capacity(sink, conn.clone(), 1);
        let first = encode_frame(1, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r1");
        let second = encode_frame(2, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r2");

        writer.queue_control(first.clone()).unwrap();
        // Reply 1's bytes are already delivered to the OS stream, while flush
        // is still pending (as with Windows Named Pipe overlapped completion).
        entered_rx.await.unwrap();
        assert_eq!(*bytes.lock().unwrap(), first);

        // A strictly sequential client that already read Reply 1 can send
        // Request 2 before flush completes; reserving the sole slot must
        // succeed instead of deactivating the connection.
        writer
            .queue_control(second.clone())
            .expect("second sequential control reply must not fail while first only awaits flush");
        assert!(!conn.is_deactivated());

        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while bytes.lock().unwrap().len() < first.len() + second.len() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*bytes.lock().unwrap(), [first, second].concat());
        conn.end(c2_local::ConnectionEndReason::LocalClose, "test_done");
        driver.await.unwrap();
    }

    #[tokio::test]
    async fn control_flush_pending_still_caps_backlog_at_capacity() {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let sink = FirstFlushGate {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
            first_flush: false,
            released: false,
        };
        let conn = Arc::new(Connection::new(48));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) =
            ConnectionWriter::spawn_test_stream_with_capacity(sink, conn.clone(), 1);
        let first =
            encode_frame(1, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r1");
        let second =
            encode_frame(2, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r2");
        let third =
            encode_frame(3, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r3");

        writer.queue_control(first.clone()).unwrap();
        entered_rx.await.unwrap();
        // While Reply 1 awaits flush, Reply 2 takes the single queued control slot.
        writer.queue_control(second.clone()).unwrap();
        assert!(!conn.is_deactivated());
        // A third control reply exceeds Q_ctrl = 1 and must deactivate the connection.
        let err = writer.queue_control(third).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        assert!(conn.is_deactivated());

        release_tx.send(()).unwrap();
        driver.await.unwrap();
        assert_eq!(*bytes.lock().unwrap(), [first, second].concat());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_slot_waits_for_active_final_write_handoff() {
        struct MidWriteGate {
            bytes: Arc<std::sync::Mutex<Vec<u8>>>,
            exposed: Option<oneshot::Sender<()>>,
            release: Option<std::sync::mpsc::Receiver<()>>,
        }

        impl AsyncWrite for MidWriteGate {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<io::Result<usize>> {
                self.bytes.lock().unwrap().extend_from_slice(buf);
                if let Some(exposed) = self.exposed.take() {
                    let _ = exposed.send(());
                    // Hold inside `poll_write` until the test confirms a
                    // concurrent control reservation has observed `NoPermits`
                    // and is waiting on `write_handoff`.
                    if let Some(release) = self.release.take() {
                        release
                            .recv_timeout(Duration::from_secs(5))
                            .expect("mid-write gate released");
                    }
                }
                std::task::Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (exposed_tx, exposed_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let sink = MidWriteGate {
            bytes: bytes.clone(),
            exposed: Some(exposed_tx),
            release: Some(release_rx),
        };
        let conn = Arc::new(Connection::new(46));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) =
            ConnectionWriter::spawn_test_stream_with_capacity(sink, conn.clone(), 1);
        let first =
            encode_frame(1, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r1");
        let second =
            encode_frame(2, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r2");

        writer.queue_control(first.clone()).unwrap();
        exposed_rx.await.unwrap();
        assert_eq!(writer.control_budget.available_permits(), 0);

        // Spawn the competing sequential reservation on a dedicated OS thread
        // so it blocks on `write_handoff` without occupying the Tokio pool.
        let (observed_empty_tx, observed_empty_rx) = oneshot::channel();
        let (done_tx, mut done_rx) = oneshot::channel();
        let competitor = std::thread::spawn({
            let writer = writer.clone();
            let second = second.clone();
            move || {
                assert!(matches!(
                    writer.control_budget.clone().try_acquire_owned(),
                    Err(TryAcquireError::NoPermits)
                ));
                let _ = observed_empty_tx.send(());
                let result = writer.queue_control(second);
                let _ = done_tx.send(result);
            }
        });
        observed_empty_rx.await.unwrap();
        // Give the competitor thread time to enter `queue_control`: without
        // `write_handoff`, it would fail immediately with `OutOfMemory` here.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            done_rx.try_recv().is_err(),
            "reservation must block on active write_handoff rather than failing early"
        );
        release_tx.send(()).unwrap();
        done_rx
            .await
            .unwrap()
            .expect("second sequential control reply must wait for active final write handoff");
        competitor.join().unwrap();
        assert!(!conn.is_deactivated());

        tokio::time::timeout(Duration::from_secs(5), async {
            while bytes.lock().unwrap().len() < first.len() + second.len() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*bytes.lock().unwrap(), [first, second].concat());
        conn.end(c2_local::ConnectionEndReason::LocalClose, "test_done");
        driver.await.unwrap();
    }

    #[tokio::test]
    async fn blocked_control_write_still_exhausts_budget_and_deactivates() {
        struct BlockedWriteGate {
            bytes: Arc<std::sync::Mutex<Vec<u8>>>,
            entered: Option<oneshot::Sender<()>>,
            release: oneshot::Receiver<()>,
            released: bool,
        }

        impl AsyncWrite for BlockedWriteGate {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<io::Result<usize>> {
                if !self.released {
                    if let Some(entered) = self.entered.take() {
                        // Partial write leaves the frame incomplete, then blocks.
                        let half = (buf.len() / 2).max(1).min(buf.len() - 1);
                        self.bytes.lock().unwrap().extend_from_slice(&buf[..half]);
                        let _ = entered.send(());
                        return std::task::Poll::Ready(Ok(half));
                    }
                    match std::pin::Pin::new(&mut self.release).poll(cx) {
                        std::task::Poll::Ready(Ok(())) => self.released = true,
                        std::task::Poll::Ready(Err(_)) => {
                            return std::task::Poll::Ready(Err(io::Error::other(
                                "write gate closed",
                            )));
                        }
                        std::task::Poll::Pending => return std::task::Poll::Pending,
                    }
                }
                self.bytes.lock().unwrap().extend_from_slice(buf);
                std::task::Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let sink = BlockedWriteGate {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
            released: false,
        };
        let conn = Arc::new(Connection::new(47));
        conn.set_handshake_done(true).unwrap();
        let (writer, driver) =
            ConnectionWriter::spawn_test_stream_with_capacity(sink, conn.clone(), 1);
        let first =
            encode_frame(1, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r1");
        let second =
            encode_frame(2, c2_wire::flags::FLAG_RESPONSE | c2_wire::flags::FLAG_CTRL, b"r2");

        writer.queue_control(first.clone()).unwrap();
        entered_rx.await.unwrap();
        // Reply 1 only wrote a prefix and is blocked on backpressure.
        let err = writer.queue_control(second).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        assert!(conn.is_deactivated());

        release_tx.send(()).unwrap();
        driver.await.unwrap();
        assert_eq!(*bytes.lock().unwrap(), first);
    }
}
