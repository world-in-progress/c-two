//! One HTTP topic response and its independently cancellable receive actor.
use bytes::{Buf, Bytes};
use c2_error::{C2Error, ErrorCode};
use c2_mem::{BudgetedBuffer, DomainBudget, MemoryReservation};
use c2_wire::rpc::WireLagPolicy;
use tokio::sync::{mpsc, oneshot, watch};

use super::{HttpError, HttpStreamCancellation};
use crate::topic_wire::{self, RecordKind, Status, Terminal};

pub struct HttpTopicDelivery {
    pub bytes: BudgetedBuffer,
    pub seq: u64,
    pub dropped: u64,
}

#[derive(Clone)]
enum Outcome {
    Terminal(Terminal),
    Failure(C2Error),
    Transport(String),
}
impl Outcome {
    fn completion(self) -> Result<Terminal, HttpError> {
        match self {
            Self::Terminal(value) => Ok(value),
            Self::Failure(error) => Err(HttpError::LocalCallRejected(error)),
            Self::Transport(error) => Err(HttpError::Transport(error)),
        }
    }
    fn receive(self) -> Result<HttpTopicDelivery, HttpError> {
        match self {
            Self::Terminal(value) => Err(HttpError::LocalCallRejected(value.error)),
            Self::Failure(error) => Err(HttpError::LocalCallRejected(error)),
            Self::Transport(error) => Err(HttpError::Transport(error)),
        }
    }
}

pub struct HttpTopicSubscription {
    items: mpsc::Receiver<HttpTopicDelivery>,
    outcome: watch::Receiver<Option<Outcome>>,
    local_error: watch::Receiver<Option<C2Error>>,
    cancellation: HttpStreamCancellation,
    start_seq: u64,
}

impl HttpTopicSubscription {
    /// Decode an accepted HTTP topic response and drive its receive actor.
    pub async fn start(
        response: reqwest::Response,
        client: reqwest::Client,
        base_url: String,
        token: String,
        budget: DomainBudget,
        lag: WireLagPolicy,
        completion_owner: Box<dyn Send>,
        cancellation: HttpStreamCancellation,
    ) -> Result<Self, HttpError> {
        let (items_tx, items) = mpsc::channel(1);
        let (outcome_tx, outcome) = watch::channel(None);
        let (local_tx, local_error) = watch::channel(None);
        let (ready_tx, ready_rx) = oneshot::channel();
        super::stream::spawn_cancel_delete(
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
                lag,
                items_tx,
                local_tx,
                actor_cancel,
                ready_tx,
            )
            .await;
            drop(completion_owner);
            let _ = outcome_tx.send(Some(result));
        });
        let mut sub = Self {
            items,
            outcome,
            local_error,
            cancellation,
            start_seq: 0,
        };
        match ready_rx.await {
            Ok(Ok(start_seq)) => {
                sub.start_seq = start_seq;
                Ok(sub)
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(HttpError::Transport("HTTP topic ended before READY".into())),
        }
    }

    pub fn start_seq(&self) -> u64 {
        self.start_seq
    }
    pub fn cancel(&self) {
        if c2_config::is_forked_child() {
            return;
        }
        self.cancellation.cancel();
    }

    pub async fn recv(&mut self) -> Result<HttpTopicDelivery, HttpError> {
        loop {
            if let Ok(item) = self.items.try_recv() {
                return Ok(item);
            }
            let outcome = self.outcome.borrow().clone();
            let local = self.local_error.borrow().clone();
            if outcome.is_some() || local.is_some() {
                if let Ok(item) = self.items.try_recv() {
                    return Ok(item);
                }
            }
            if let Some(error) = local {
                return Err(HttpError::LocalCallRejected(error));
            }
            if let Some(outcome) = outcome {
                return outcome.receive();
            }
            tokio::select! {
                item = self.items.recv() => if let Some(item) = item { return Ok(item); },
                _ = self.outcome.changed() => {},
                _ = self.local_error.changed() => {},
            }
        }
    }

    pub async fn completion_after_cancel(&mut self) -> Result<Terminal, HttpError> {
        loop {
            while self.items.try_recv().is_ok() {}
            if let Some(outcome) = self.outcome.borrow().clone() {
                return outcome.completion();
            }
            tokio::select! {
                item = self.items.recv() => { drop(item); },
                changed = self.outcome.changed() => if changed.is_err() { return Err(HttpError::Transport("HTTP topic actor ended without terminal".into())); },
            }
        }
    }

    pub fn try_completion(&self) -> Option<Result<Terminal, HttpError>> {
        self.outcome.borrow().clone().map(Outcome::completion)
    }
}
impl Drop for HttpTopicSubscription {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Reader {
    response: reqwest::Response,
    pending: Bytes,
}
impl Reader {
    async fn read(&mut self, dst: &mut [u8]) -> Result<(), String> {
        let mut at = 0;
        while at < dst.len() {
            if self.pending.is_empty() {
                self.pending = self
                    .response
                    .chunk()
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "HTTP topic ended before terminal".to_string())?;
                if self.pending.is_empty() {
                    continue;
                }
            }
            let n = (dst.len() - at).min(self.pending.len());
            dst[at..at + n].copy_from_slice(&self.pending[..n]);
            self.pending.advance(n);
            at += n;
        }
        Ok(())
    }
    async fn discard(&mut self, mut len: usize) -> Result<(), String> {
        let mut scratch = [0; 4096];
        while len > 0 {
            let n = len.min(scratch.len());
            self.read(&mut scratch[..n]).await?;
            len -= n;
        }
        Ok(())
    }
}

fn protocol(message: impl Into<String>) -> C2Error {
    C2Error::new(ErrorCode::ProtocolViolation, message).with_details(
        std::collections::BTreeMap::from([
            ("transport".into(), "http".into()),
            ("transport_phase".into(), "dispatch_uncertain".into()),
            ("dispatch_phase".into(), "dispatch_uncertain".into()),
        ]),
    )
}

struct Active<'a> {
    seq: u64,
    dropped: u64,
    total: usize,
    received: usize,
    bytes: Vec<u8>,
    reservation: Option<MemoryReservation>,
    slot: Option<mpsc::Permit<'a, HttpTopicDelivery>>,
}

async fn drive(
    response: reqwest::Response,
    budget: DomainBudget,
    lag: WireLagPolicy,
    items: mpsc::Sender<HttpTopicDelivery>,
    local_error: watch::Sender<Option<C2Error>>,
    cancellation: HttpStreamCancellation,
    ready_tx: oneshot::Sender<Result<u64, HttpError>>,
) -> Outcome {
    let mut ready = Some(ready_tx);
    let result = drive_records(
        Reader {
            response,
            pending: Bytes::new(),
        },
        &budget,
        lag,
        &items,
        &local_error,
        &cancellation,
        &mut ready,
    )
    .await;
    if let Some(ready) = ready {
        let error = match &result {
            Outcome::Terminal(t) => {
                let mut error = t.error.clone();
                if t.status == Status::NotExecuted {
                    error
                        .details
                        .insert("transport_phase".into(), "pre_dispatch".into());
                    error
                        .details
                        .insert("dispatch_phase".into(), "pre_dispatch".into());
                }
                HttpError::LocalCallRejected(error)
            }
            Outcome::Failure(e) => HttpError::LocalCallRejected(e.clone()),
            Outcome::Transport(e) => HttpError::Transport(e.clone()),
        };
        let _ = ready.send(Err(error));
    }
    result
}

async fn drive_records(
    mut reader: Reader,
    budget: &DomainBudget,
    lag: WireLagPolicy,
    items: &mpsc::Sender<HttpTopicDelivery>,
    local_error: &watch::Sender<Option<C2Error>>,
    cancellation: &HttpStreamCancellation,
    ready: &mut Option<oneshot::Sender<Result<u64, HttpError>>>,
) -> Outcome {
    let mut expected = 0u64;
    let mut exhausted = false;
    let mut complete = 0u64;
    let mut active: Option<Active<'_>> = None;
    loop {
        let mut hdr = [0; topic_wire::RECORD_HEADER_LEN];
        if let Err(e) = reader.read(&mut hdr).await {
            return Outcome::Transport(e);
        }
        let (kind, len) = match topic_wire::decode_header(hdr) {
            Ok(x) => x,
            Err(e) => return Outcome::Failure(protocol(e)),
        };
        let Ok(len) = usize::try_from(len) else {
            return Outcome::Failure(protocol("topic record too large"));
        };
        match kind {
            RecordKind::Ready => {
                if expected != 0 {
                    return Outcome::Failure(protocol("duplicate READY"));
                }
                let mut bytes = [0; 8];
                if let Err(e) = reader.read(&mut bytes).await {
                    return Outcome::Transport(e);
                }
                expected = u64::from_le_bytes(bytes);
                if expected == 0 {
                    return Outcome::Failure(protocol("zero READY sequence"));
                }
                if let Some(ready) = ready.take() {
                    if ready.send(Ok(expected)).is_err() {
                        cancellation.cancel();
                    }
                }
            }
            RecordKind::ItemBegin => {
                if expected == 0 || active.is_some() {
                    return Outcome::Failure(protocol("unexpected ITEM_BEGIN"));
                }
                let mut bytes = [0; 16];
                if let Err(e) = reader.read(&mut bytes).await {
                    return Outcome::Transport(e);
                }
                let seq = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                let total = u64::from_le_bytes(bytes[8..].try_into().unwrap());
                if exhausted || seq < expected || (lag == WireLagPolicy::Error && seq != expected) {
                    return Outcome::Failure(protocol("invalid topic sequence"));
                }
                let dropped = seq - expected;
                expected = seq.saturating_add(1);
                exhausted = seq == u64::MAX;
                let Ok(total) = usize::try_from(total) else {
                    return Outcome::Failure(protocol("topic item too large"));
                };
                let slot = if cancellation.requested() {
                    None
                } else {
                    tokio::select! { slot = items.reserve() => slot.ok(), _ = cancellation.wait() => None }
                };
                if slot.is_none() {
                    cancellation.cancel();
                }
                if total == 0 {
                    complete = complete.saturating_add(1);
                    if let Some(slot) = slot {
                        slot.send(HttpTopicDelivery {
                            bytes: BudgetedBuffer::new(
                                Vec::new(),
                                budget.try_reserve_memory(0).unwrap(),
                            ),
                            seq,
                            dropped,
                        });
                    }
                } else {
                    active = Some(Active {
                        seq,
                        dropped,
                        total,
                        received: 0,
                        bytes: Vec::new(),
                        reservation: None,
                        slot,
                    });
                }
            }
            RecordKind::ItemData => {
                let Some(item) = active.as_mut() else {
                    return Outcome::Failure(protocol("ITEM_DATA without ITEM_BEGIN"));
                };
                if len > item.total - item.received {
                    return Outcome::Failure(protocol("ITEM_DATA exceeds announced size"));
                }
                if cancellation.requested() {
                    item.slot.take();
                    drop(std::mem::take(&mut item.bytes));
                    item.reservation.take();
                }
                if item.slot.is_some() && item.reservation.is_none() {
                    let reservation = tokio::select! { result = budget.reserve_memory(item.total as u64) => Some(result), _ = cancellation.wait() => None };
                    match reservation {
                        Some(Ok(reservation)) => {
                            if item.bytes.try_reserve_exact(item.total).is_err()
                                || item.bytes.capacity() as u64 > reservation.bytes()
                            {
                                let _ = local_error.send(Some(C2Error::new(
                                    ErrorCode::CallCapacityExceeded,
                                    "topic receive allocation failed",
                                )));
                                item.slot.take();
                                cancellation.cancel();
                            } else {
                                item.bytes.resize(item.total, 0);
                                item.reservation = Some(reservation);
                            }
                        }
                        Some(Err(e)) => {
                            let _ = local_error.send(Some(C2Error::new(
                                ErrorCode::CallCapacityExceeded,
                                e.to_string(),
                            )));
                            item.slot.take();
                            cancellation.cancel();
                        }
                        None => {
                            item.slot.take();
                        }
                    }
                }
                if item.slot.is_some() {
                    if let Err(e) = reader
                        .read(&mut item.bytes[item.received..item.received + len])
                        .await
                    {
                        return Outcome::Transport(e);
                    }
                } else if let Err(e) = reader.discard(len).await {
                    return Outcome::Transport(e);
                }
                item.received += len;
                if item.received == item.total {
                    let item = active.take().unwrap();
                    complete = complete.saturating_add(1);
                    if let Some(slot) = item.slot {
                        slot.send(HttpTopicDelivery {
                            bytes: BudgetedBuffer::new(item.bytes, item.reservation.unwrap()),
                            seq: item.seq,
                            dropped: item.dropped,
                        });
                    }
                }
            }
            RecordKind::Terminal => {
                let mut bytes = Vec::new();
                if let Err(error) = bytes.try_reserve_exact(len) {
                    return Outcome::Transport(format!(
                        "HTTP topic terminal allocation failed: {error}"
                    ));
                }
                bytes.resize(len, 0);
                if let Err(e) = reader.read(&mut bytes).await {
                    return Outcome::Transport(e);
                }
                let terminal = match topic_wire::decode_terminal(&bytes) {
                    Ok(x) => x,
                    Err(e) => return Outcome::Failure(protocol(e)),
                };
                if (active.is_some() && terminal.status != Status::Failed)
                    || terminal.complete_items < complete
                    || (!cancellation.requested() && terminal.complete_items != complete)
                    || (expected == 0 && terminal.status != Status::NotExecuted)
                    || (expected != 0 && terminal.status == Status::NotExecuted)
                {
                    return Outcome::Failure(protocol("invalid topic terminal ordering or count"));
                }
                return Outcome::Terminal(terminal);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn topic_cancellation_retries_service_unavailable_until_post_ends() {
        use std::time::Duration;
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

        const TOKEN: &str = "fedcba9876543210fedcba9876543210";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (first_delete, first_delete_seen) = oneshot::channel();
        let (acknowledge, acknowledged) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut post, _) = listener.accept().await.unwrap();
            expect_request(&mut post, "POST /topic HTTP/1.1\r\n").await;
            post.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let ready = topic_wire::ready(1).unwrap();
            post.write_all(format!("{:x}\r\n", ready.len()).as_bytes())
                .await
                .unwrap();
            post.write_all(&ready).await.unwrap();
            post.write_all(b"\r\n").await.unwrap();

            let request = format!("DELETE /_calls/{TOKEN} HTTP/1.1\r\n");
            let (mut first, _) = listener.accept().await.unwrap();
            expect_request(&mut first, &request).await;
            first
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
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

            let terminal = topic_wire::terminal(&Terminal {
                status: Status::Failed,
                complete_items: 0,
                error: C2Error::new(ErrorCode::CallCancelled, "topic closed"),
            });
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
                .post(format!("{base_url}/topic"))
                .send()
                .await
                .unwrap();
            let slots = Arc::new(Semaphore::new(1));
            let slot = slots.clone().try_acquire_owned().unwrap();
            let mut sub = HttpTopicSubscription::start(
                response,
                client,
                base_url,
                TOKEN.into(),
                crate::payload::memory_only_budget(8),
                WireLagPolicy::Skip,
                Box::new(slot),
                HttpStreamCancellation::new(),
            )
            .await
            .unwrap();
            assert_eq!(sub.start_seq(), 1);
            sub.cancel();
            first_delete_seen.await.unwrap();
            assert!(sub.try_completion().is_none());
            assert!(slots.try_acquire().is_err());
            acknowledge.send(()).unwrap();
            let outcome = sub.completion_after_cancel().await.unwrap();
            assert_eq!(outcome.status, Status::Failed);
            assert_eq!(outcome.error.code, ErrorCode::CallCancelled);
            assert!(slots.try_acquire().is_ok());
            server.await.unwrap();
        })
        .await
        .expect("idle topic subscription stalled after first DELETE failed");
    }
}
