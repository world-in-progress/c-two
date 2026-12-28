//! One original HTTP server-stream response and its independent cancellation record.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use c2_mem::{BudgetedBuffer, DomainBudget, MemoryReservation};
use reqwest::StatusCode;
use tokio::sync::{Notify, mpsc, watch};

use super::HttpError;
use crate::stream_wire::{self, HttpStreamRecordKind, HttpStreamStatus, HttpStreamTerminal};

#[derive(Default)]
struct CancellationState {
    requested: AtomicBool,
    changed: Notify,
}

/// A cancellation request can precede the POST response headers. The DELETE
/// is sent when the call token becomes available and never ends the POST read.
#[derive(Clone, Default)]
pub struct HttpStreamCancellation(Arc<CancellationState>);

impl HttpStreamCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if c2_config::is_forked_child() {
            return;
        }
        if !self.0.requested.swap(true, Ordering::AcqRel) {
            self.0.changed.notify_waiters();
        }
    }

    pub(super) fn requested(&self) -> bool {
        self.0.requested.load(Ordering::Acquire)
    }

    pub(super) async fn wait(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.requested() {
                return;
            }
            changed.await;
        }
    }
}

#[derive(Clone)]
enum ObservedOutcome {
    Terminal(HttpStreamTerminal),
    Failure(c2_error::C2Error),
    Transport(String),
}

impl ObservedOutcome {
    fn completion(self) -> Result<HttpStreamTerminal, HttpError> {
        match self {
            Self::Terminal(terminal) => Ok(terminal),
            Self::Failure(error) => Err(HttpError::LocalCallRejected(error)),
            Self::Transport(error) => Err(HttpError::Transport(error)),
        }
    }

    fn receive(self) -> Result<(), HttpError> {
        match self {
            Self::Terminal(HttpStreamTerminal {
                status: HttpStreamStatus::Success,
                ..
            }) => Ok(()),
            Self::Terminal(terminal) => Err(HttpError::LocalCallRejected(
                terminal.error.expect("error CALL_END"),
            )),
            Self::Failure(error) => Err(HttpError::LocalCallRejected(error)),
            Self::Transport(error) => Err(HttpError::Transport(error)),
        }
    }
}

/// The actor owns the POST body and operation permit through the real terminal.
/// One delivered item and one actor-authorized item can coexist.
pub struct HttpResponseStream {
    items: mpsc::Receiver<BudgetedBuffer>,
    outcome: watch::Receiver<Option<ObservedOutcome>>,
    local_error: watch::Receiver<Option<c2_error::C2Error>>,
    cancellation: HttpStreamCancellation,
}

impl HttpResponseStream {
    /// Decode an accepted HTTP stream response and drive its receive actor.
    pub fn start(
        response: reqwest::Response,
        client: reqwest::Client,
        base_url: String,
        token: String,
        budget: DomainBudget,
        max_item_size: u64,
        completion_owner: Box<dyn Send>,
        cancellation: HttpStreamCancellation,
    ) -> Self {
        let (items_tx, items) = mpsc::channel(1);
        let (outcome_tx, outcome) = watch::channel(None);
        let (local_error_tx, local_error) = watch::channel(None);
        spawn_cancel_delete(
            client,
            base_url,
            token,
            cancellation.clone(),
            outcome.clone(),
        );
        let actor_cancel = cancellation.clone();
        tokio::spawn(async move {
            let result = drive(
                response,
                budget,
                max_item_size,
                items_tx,
                local_error_tx,
                actor_cancel,
            )
            .await;
            // The operation slot is no longer occupied when close observes the
            // original terminal, matching IPC's publication order.
            drop(completion_owner);
            let _ = outcome_tx.send(Some(result));
        });
        Self {
            items,
            outcome,
            local_error,
            cancellation,
        }
    }

    pub async fn recv(&mut self) -> Result<Option<BudgetedBuffer>, HttpError> {
        let mut local_error_open = true;
        loop {
            if let Ok(item) = self.items.try_recv() {
                return Ok(Some(item));
            }
            if let Some(result) = self.receive_after_empty() {
                return result;
            }
            tokio::select! {
                item = self.items.recv() => match item {
                    Some(item) => return Ok(Some(item)),
                    None => {
                        if self.outcome.changed().await.is_err() {
                            return Err(HttpError::Transport("HTTP stream actor ended without an outcome".into()));
                        }
                    }
                },
                changed = self.local_error.changed(), if local_error_open => {
                    local_error_open = changed.is_ok();
                },
                changed = self.outcome.changed() => {
                    if changed.is_err() {
                        return Err(HttpError::Transport("HTTP stream actor ended without an outcome".into()));
                    }
                },
            }
        }
    }

    fn receive_after_empty(&mut self) -> Option<Result<Option<BudgetedBuffer>, HttpError>> {
        let local_error = self.local_error.borrow().clone();
        let outcome = self.outcome.borrow().clone();
        if local_error.is_some() || outcome.is_some() {
            // Publication follows all complete item sends. Recheck after
            // observing it: a final send can follow the caller's empty read.
            if let Ok(item) = self.items.try_recv() {
                return Some(Ok(Some(item)));
            }
        }
        if let Some(error) = local_error {
            return Some(Err(HttpError::LocalCallRejected(error)));
        }
        outcome.map(|outcome| {
            outcome.receive()?;
            Ok(None)
        })
    }

    pub fn cancel(&self) {
        if c2_config::is_forked_child() {
            return;
        }
        self.cancellation.cancel();
    }

    pub async fn completion(&self) -> Result<HttpStreamTerminal, HttpError> {
        let mut outcome = self.outcome.clone();
        loop {
            if let Some(value) = outcome.borrow().clone() {
                return value.completion();
            }
            if outcome.changed().await.is_err() {
                return Err(HttpError::Transport(
                    "HTTP stream actor ended without a terminal".into(),
                ));
            }
        }
    }

    /// Close drains the original response after cancellation. Undelivered items
    /// are discarded while delivered holds keep their own local owners.
    #[doc(hidden)]
    pub async fn completion_after_cancel(&mut self) -> Result<HttpStreamTerminal, HttpError> {
        let mut outcome = self.outcome.clone();
        loop {
            while self.items.try_recv().is_ok() {}
            if let Some(value) = outcome.borrow().clone() {
                while self.items.try_recv().is_ok() {}
                return value.completion();
            }
            tokio::select! {
                item = self.items.recv() => match item {
                    Some(item) => drop(item),
                    None => {
                        if outcome.changed().await.is_err() {
                            return Err(HttpError::Transport("HTTP stream actor ended without a terminal".into()));
                        }
                    }
                },
                changed = outcome.changed() => {
                    if changed.is_err() {
                        return Err(HttpError::Transport("HTTP stream actor ended without a terminal".into()));
                    }
                },
            }
        }
    }

    #[doc(hidden)]
    pub fn discard_buffered(&mut self) {
        while self.items.try_recv().is_ok() {}
    }

    pub fn try_completion(&self) -> Option<Result<HttpStreamTerminal, HttpError>> {
        self.outcome
            .borrow()
            .clone()
            .map(ObservedOutcome::completion)
    }
}

impl Drop for HttpResponseStream {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct BodyReader {
    response: reqwest::Response,
    pending: Bytes,
}

impl BodyReader {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            pending: Bytes::new(),
        }
    }

    async fn read_exact(&mut self, target: &mut [u8]) -> Result<bool, String> {
        let mut copied = 0;
        while copied < target.len() {
            if self.pending.is_empty() {
                self.pending = match self.response.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => return Ok(false),
                    Err(error) => return Err(format!("HTTP stream body read failed: {error}")),
                };
                if self.pending.is_empty() {
                    continue;
                }
            }
            let take = (target.len() - copied).min(self.pending.len());
            target[copied..copied + take].copy_from_slice(&self.pending[..take]);
            self.pending.advance(take);
            copied += take;
        }
        Ok(true)
    }
}

use bytes::Buf;

struct ReceivingItem<'a> {
    total: usize,
    received: usize,
    bytes: Vec<u8>,
    reservation: Option<MemoryReservation>,
    slot: Option<mpsc::Permit<'a, BudgetedBuffer>>,
    discarding: bool,
}

impl ReceivingItem<'_> {
    fn discard(&mut self) {
        self.slot.take();
        drop(std::mem::take(&mut self.bytes));
        self.reservation.take();
        self.discarding = true;
    }
}

fn protocol_failure(message: impl Into<String>) -> ObservedOutcome {
    ObservedOutcome::Failure(
        c2_error::C2Error::new(c2_error::ErrorCode::ProtocolViolation, message).with_details(
            std::collections::BTreeMap::from([
                ("transport".into(), "http".into()),
                ("transport_phase".into(), "dispatch_uncertain".into()),
                ("dispatch_phase".into(), "dispatch_uncertain".into()),
            ]),
        ),
    )
}

async fn drive(
    response: reqwest::Response,
    budget: DomainBudget,
    max_item_size: u64,
    items: mpsc::Sender<BudgetedBuffer>,
    local_error: watch::Sender<Option<c2_error::C2Error>>,
    cancellation: HttpStreamCancellation,
) -> ObservedOutcome {
    let mut reader = BodyReader::new(response);
    let mut seen_items = 0u64;
    let mut active: Option<ReceivingItem<'_>> = None;
    loop {
        let mut header = [0u8; stream_wire::RECORD_HEADER_LEN];
        match reader.read_exact(&mut header).await {
            Ok(true) => {}
            Ok(false) => {
                return ObservedOutcome::Transport("HTTP stream ended before CALL_END".into());
            }
            Err(error) => return ObservedOutcome::Transport(error),
        }
        let (kind, length) = match stream_wire::decode_header(header) {
            Ok(value) => value,
            Err(error) => return protocol_failure(error.to_string()),
        };
        let Ok(len) = usize::try_from(length) else {
            return protocol_failure("HTTP stream record length overflows usize");
        };
        match kind {
            HttpStreamRecordKind::ItemBegin => {
                if active.is_some() {
                    return protocol_failure("HTTP ITEM_BEGIN interrupted an incomplete item");
                }
                let mut total = [0u8; 8];
                match reader.read_exact(&mut total).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return ObservedOutcome::Transport(
                            "HTTP stream ended in ITEM_BEGIN".into(),
                        );
                    }
                    Err(error) => return ObservedOutcome::Transport(error),
                }
                let total = stream_wire::decode_item_begin(total);
                if total > max_item_size {
                    return protocol_failure(format!(
                        "HTTP item exceeds protocol payload limit: {total}"
                    ));
                }
                let Ok(total) = usize::try_from(total) else {
                    return protocol_failure("HTTP item length overflows usize");
                };
                let slot = if cancellation.requested() {
                    None
                } else {
                    tokio::select! {
                        slot = items.reserve() => slot.ok(),
                        _ = cancellation.wait() => None,
                    }
                };
                if slot.is_none() {
                    cancellation.cancel();
                }
                if total == 0 {
                    seen_items = seen_items.saturating_add(1);
                    if let Some(slot) = slot {
                        slot.send(BudgetedBuffer::new(
                            Vec::new(),
                            budget.try_reserve_memory(0).expect("zero-byte item"),
                        ));
                    }
                    continue;
                }
                let discarding = slot.is_none();
                active = Some(ReceivingItem {
                    total,
                    received: 0,
                    bytes: Vec::new(),
                    reservation: None,
                    slot,
                    discarding,
                });
            }
            HttpStreamRecordKind::ItemData => {
                let Some(item) = active.as_mut() else {
                    return protocol_failure("HTTP ITEM_DATA has no ITEM_BEGIN");
                };
                if len > item.total - item.received {
                    return protocol_failure("HTTP ITEM_DATA exceeds the announced item length");
                }
                if cancellation.requested() {
                    item.discard();
                }
                if !item.discarding && item.reservation.is_none() {
                    // ITEM_BEGIN is fixed metadata. Admit the whole local item
                    // before copying its first data byte; a terminal after the
                    // begin can therefore be observed without waiting on B.
                    let reservation = tokio::select! {
                        reservation = budget.reserve_memory(item.total as u64) => Some(reservation),
                        _ = cancellation.wait() => None,
                    };
                    match reservation {
                        Some(Ok(reservation)) => {
                            if let Err(error) = item.bytes.try_reserve_exact(item.total) {
                                let _ =
                                    local_error.send(Some(local_capacity_error(error.to_string())));
                                cancellation.cancel();
                                item.discard();
                            } else if item.bytes.capacity() as u64 > reservation.bytes() {
                                return protocol_failure(
                                    "HTTP item allocation exceeded its reservation",
                                );
                            } else {
                                item.bytes.resize(item.total, 0);
                                item.reservation = Some(reservation);
                            }
                        }
                        Some(Err(error)) => {
                            let _ = local_error.send(Some(local_capacity_error(error.to_string())));
                            cancellation.cancel();
                            item.discard();
                        }
                        None => item.discard(),
                    }
                }
                if item.discarding {
                    if let Err(error) = discard(&mut reader, len).await {
                        return ObservedOutcome::Transport(error);
                    }
                } else {
                    let end = item.received + len;
                    match reader.read_exact(&mut item.bytes[item.received..end]).await {
                        Ok(true) => {}
                        Ok(false) => {
                            return ObservedOutcome::Transport(
                                "HTTP stream ended mid ITEM_DATA".into(),
                            );
                        }
                        Err(error) => return ObservedOutcome::Transport(error),
                    }
                }
                item.received += len;
                if item.received == item.total {
                    let mut item = active.take().expect("complete active item");
                    seen_items = seen_items.saturating_add(1);
                    if cancellation.requested() {
                        item.discard();
                    }
                    if let Some(slot) = item.slot {
                        slot.send(BudgetedBuffer::new(
                            item.bytes,
                            item.reservation.expect("admitted complete item"),
                        ));
                    }
                }
            }
            HttpStreamRecordKind::CallEnd | HttpStreamRecordKind::Failure => {
                let mut payload = Vec::new();
                if let Err(error) = payload.try_reserve_exact(len) {
                    return ObservedOutcome::Transport(format!(
                        "HTTP terminal allocation failed: {error}"
                    ));
                }
                payload.resize(len, 0);
                match reader.read_exact(&mut payload).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return ObservedOutcome::Transport("HTTP stream ended mid terminal".into());
                    }
                    Err(error) => return ObservedOutcome::Transport(error),
                }
                if kind == HttpStreamRecordKind::Failure {
                    drop(active);
                    return match stream_wire::decode_failure(&payload) {
                        Ok(error) => ObservedOutcome::Failure(error),
                        Err(error) => protocol_failure(error.to_string()),
                    };
                }
                let terminal = match stream_wire::decode_terminal(&payload) {
                    Ok(terminal) => terminal,
                    Err(error) => return protocol_failure(error.to_string()),
                };
                if active.is_some() && terminal.status != HttpStreamStatus::Failed {
                    return protocol_failure(
                        "HTTP CALL_END has an incomplete item without Failed status",
                    );
                }
                // A real failed terminal owns this outcome. The unfinished
                // item is discarded; previously delivered item owners survive.
                drop(active);
                return checked_terminal(terminal, seen_items, cancellation.requested());
            }
        }
    }
}

fn checked_terminal(
    mut terminal: HttpStreamTerminal,
    seen_items: u64,
    cancelled: bool,
) -> ObservedOutcome {
    if terminal.status == HttpStreamStatus::NotExecuted {
        if seen_items != 0 {
            return ObservedOutcome::Transport("HTTP stream NotExecuted followed an item".into());
        }
        let error = terminal.error.as_mut().expect("checked NotExecuted error");
        error
            .details
            .insert("transport_phase".into(), "pre_dispatch".into());
        error
            .details
            .insert("dispatch_phase".into(), "pre_dispatch".into());
    } else if terminal
        .complete_items
        .is_none_or(|count| count < seen_items || (!cancelled && count != seen_items))
    {
        return ObservedOutcome::Transport(
            "HTTP stream CALL_END complete item count mismatch".into(),
        );
    }
    ObservedOutcome::Terminal(terminal)
}

fn local_capacity_error(message: String) -> c2_error::C2Error {
    c2_error::C2Error::new(c2_error::ErrorCode::CallCapacityExceeded, message).with_details(
        std::collections::BTreeMap::from([
            ("transport".into(), "http".into()),
            ("transport_phase".into(), "dispatch_uncertain".into()),
            ("stage".into(), "payload_buffer_admission".into()),
        ]),
    )
}

async fn discard(reader: &mut BodyReader, len: usize) -> Result<(), String> {
    let mut remaining = len;
    let mut scratch = [0u8; 4096];
    while remaining != 0 {
        let chunk = remaining.min(scratch.len());
        match reader.read_exact(&mut scratch[..chunk]).await {
            Ok(true) => remaining -= chunk,
            Ok(false) => return Err("HTTP stream ended mid-item".into()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(super) fn spawn_cancel_delete<T: Send + Sync + 'static>(
    client: reqwest::Client,
    base_url: String,
    token: String,
    cancellation: HttpStreamCancellation,
    mut outcome: watch::Receiver<Option<T>>,
) {
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = outcome.changed() => {},
            _ = async {
                cancellation.wait().await;
                const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
                let mut retry_delay = Duration::from_millis(100);
                let url = format!("{base_url}/_calls/{token}");
                loop {
                    let result = client
                        .delete(&url)
                        .timeout(super::http_client::CONTROL_REQUEST_TIMEOUT)
                        .send()
                        .await;
                    // ACK only submits intent. The POST actor remains authoritative.
                    if result.is_ok_and(|response| {
                        matches!(
                            response.status(),
                            StatusCode::NO_CONTENT | StatusCode::NOT_FOUND
                        )
                    }) {
                        break;
                    }
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                }
            } => {},
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stream_cancellation_retries_service_unavailable_until_post_ends() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, TcpStream};
        use tokio::sync::{Semaphore, oneshot};

        async fn expect_request(socket: &mut TcpStream, request_line: &str) {
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, request_line);
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
        }

        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (first_delete, first_delete_seen) = oneshot::channel();
        let (acknowledge, acknowledged) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut post, _) = listener.accept().await.unwrap();
            expect_request(&mut post, "POST /stream HTTP/1.1\r\n").await;
            post.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let deletes = async {
                let request = format!("DELETE /_calls/{TOKEN} HTTP/1.1\r\n");
                let (mut first, _) = listener.accept().await.unwrap();
                expect_request(&mut first, &request).await;
                first
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                drop(first);
                first_delete.send(()).unwrap();

                let (mut second, _) = listener.accept().await.unwrap();
                expect_request(&mut second, &request).await;
                acknowledged.await.unwrap();
                second
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            };
            tokio::pin!(deletes);
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            let mut item = b"11\r\n".to_vec();
            item.extend_from_slice(&stream_wire::encode_item_begin(0));
            item.extend_from_slice(b"\r\n");
            let mut complete_items = 0;
            loop {
                tokio::select! {
                    () = &mut deletes => break,
                    _ = tick.tick() => {
                        post.write_all(&item).await.unwrap();
                        complete_items += 1;
                    }
                }
            }
            let terminal = stream_wire::encode_terminal(&HttpStreamTerminal {
                status: HttpStreamStatus::Failed,
                complete_items: Some(complete_items),
                error: Some(c2_error::C2Error::new(
                    c2_error::ErrorCode::CallCancelled,
                    "stream closed",
                )),
            })
            .unwrap();
            post.write_all(format!("{:x}\r\n", terminal.len()).as_bytes())
                .await
                .unwrap();
            post.write_all(&terminal).await.unwrap();
            post.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            let client = crate::tls::relay_client_builder(&Default::default())
                .unwrap()
                .build()
                .unwrap();
            let response = client
                .post(format!("{base_url}/stream"))
                .send()
                .await
                .unwrap();
            let slots = Arc::new(Semaphore::new(1));
            let slot = slots.clone().try_acquire_owned().unwrap();
            let mut stream = HttpResponseStream::start(
                response,
                client,
                base_url,
                TOKEN.into(),
                crate::payload::memory_only_budget(8),
                8,
                Box::new(slot),
                HttpStreamCancellation::new(),
            );
            assert!(stream.recv().await.unwrap().is_some());
            stream.cancel();
            first_delete_seen.await.unwrap();
            assert!(stream.try_completion().is_none());
            assert!(slots.try_acquire().is_err());
            acknowledge.send(()).unwrap();
            let outcome = stream.completion_after_cancel().await.unwrap();
            assert_eq!(outcome.status, HttpStreamStatus::Failed);
            assert_eq!(
                outcome.error.unwrap().code,
                c2_error::ErrorCode::CallCancelled
            );
            assert!(slots.try_acquire().is_ok());
            server.await.unwrap();
        })
        .await
        .expect("stream still active after the first DELETE failed");
    }

    #[test]
    fn item_published_after_empty_is_delivered_before_its_terminal() {
        use std::sync::Barrier;
        for status in [HttpStreamStatus::Success, HttpStreamStatus::Failed] {
            let budget = crate::payload::memory_only_budget(8);
            let (items_tx, items) = mpsc::channel(1);
            let (outcome_tx, outcome) = watch::channel(None);
            let (_local_error_tx, local_error) = watch::channel(None);
            let mut stream = HttpResponseStream {
                items,
                outcome,
                local_error,
                cancellation: HttpStreamCancellation::new(),
            };
            let empty = Arc::new(Barrier::new(2));
            let published = Arc::new(Barrier::new(2));
            let worker = std::thread::spawn({
                let empty = empty.clone();
                let published = published.clone();
                let budget = budget.clone();
                move || {
                    empty.wait();
                    items_tx
                        .blocking_send(BudgetedBuffer::new(
                            vec![42; 8],
                            budget.try_reserve_memory(8).unwrap(),
                        ))
                        .unwrap();
                    outcome_tx
                        .send(Some(ObservedOutcome::Terminal(HttpStreamTerminal {
                            status,
                            complete_items: Some(1),
                            error: (status == HttpStreamStatus::Failed).then(|| {
                                c2_error::C2Error::unknown("resource failed after its item")
                            }),
                        })))
                        .unwrap();
                    published.wait();
                }
            });
            assert!(matches!(
                stream.items.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            empty.wait();
            published.wait();
            let result = stream
                .receive_after_empty()
                .expect("item or terminal available");
            let item = match result {
                Ok(Some(item)) => item,
                _ => panic!("queued final item must precede its published terminal"),
            };
            assert_eq!(item.as_ref(), &[42; 8]);
            drop(item);
            let terminal = stream.receive_after_empty().unwrap();
            match status {
                HttpStreamStatus::Success => assert!(matches!(terminal, Ok(None))),
                HttpStreamStatus::Failed => {
                    assert!(matches!(terminal, Err(HttpError::LocalCallRejected(_))))
                }
                _ => unreachable!(),
            }
            worker.join().unwrap();
            assert_eq!(budget.snapshot().memory.used_bytes, 0);
        }
    }
}
