//! Cross-relay topic upstream and source confirmation.
//!
//! An anchor relay whose route table holds a peer registration opens exactly
//! one HTTP topic subscription toward the source relay. The request carries
//! the single-hop loop-prevention header `x-c2-relay-origin-only: 1`; a relay
//! receiving that header admits only its own local routes and never forwards
//! again. Each confirmation binds to the origin-only subscriber's token.
//! Compatible late joiners share a confirmation when the Host has no
//! admission hook, otherwise each joiner confirms with its own metadata.

use axum::body::{Body, BodyDataStream};
use bytes::{Buf, Bytes};
use c2_config::CallMetadata;
use c2_contract::ExpectedRouteContract;
use c2_error::{C2Error, ErrorCode};
use c2_mem::{DomainBudget, WindowChunk, WindowSlice};
use c2_wire::rpc::CancelCause;
use futures::StreamExt;
use http::{Method, StatusCode, header};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use c2_http::http_wire::{MAX_CONTROL_ERROR_BYTES, single_header, topic_open_headers};
use c2_http::topic_wire::{self, RecordKind};
use c2_http::{TOPIC_CONFIRM_PATH, TOPIC_SUBSCRIBE_PATH, decode_control_error};

use super::{
    compression::{self, ContentCoding},
    iroh_transport::MeshLane,
    peer_client::PeerHttpClient,
    peer_forward::{
        contract_headers, origin_request, peer_error, read_control_body, retry_peer_cancellation,
    },
    topic_hub::{TopicCodecHold, TopicCodecTracker, confirmation_deadline, confirmation_timeout},
    types::PeerAddress,
};

pub(crate) const REGISTRATION_HEADER: &str = "x-c2-topic-registration";
pub(crate) const EXPECTED_REGISTRATION_HEADER: &str = "x-c2-expected-registration";
pub(crate) const UPSTREAM_TOKEN_HEADER: &str = "x-c2-topic-upstream-token";

pub(crate) fn valid_token(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn transport(message: impl Into<String>) -> C2Error {
    C2Error::new(ErrorCode::ResourceUnavailable, message)
}

fn protocol(message: impl Into<String>) -> C2Error {
    C2Error::new(ErrorCode::ProtocolViolation, message).with_details(BTreeMap::from([(
        "dispatch_phase".into(),
        "dispatch_uncertain".into(),
    )]))
}

/// Whether a confirmation refusal proves the confirmed registration no longer
/// serves the route, so the requesting hub must be isolated immediately.
pub(crate) fn isolates_hub(error: &C2Error) -> bool {
    matches!(
        error.code,
        ErrorCode::ResourceNotFound
            | ErrorCode::ResourceClosed
            | ErrorCode::ContractMismatch
            | ErrorCode::CallCancelled
    )
}

/// Deterministic opaque fingerprint of one source registration. The same Host
/// process re-registering a route keeps its server instance but issues a new
/// route UID, so the identity a relay confirms against covers both. Raw
/// identities never travel in HTTP headers; only this SHA-256 hex does.
pub(crate) fn registration_fingerprint(server_instance_id: &str, route_uid: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for field in [server_instance_id, route_uid] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Cancellation of one pinned cross-relay topic upstream. A later Consumer
/// request can abandon delivery without replacing the first cause.
pub(crate) struct HttpUpstreamCancel {
    client: Arc<PeerHttpClient>,
    address: PeerAddress,
    token: String,
    handle: tokio::runtime::Handle,
    dispatched: Mutex<CancelDispatch>,
    finished: CancellationToken,
}

enum CancelDispatch {
    Pending,
    Lifecycle(JoinHandle<()>),
    Consumer,
}

impl HttpUpstreamCancel {
    pub(crate) fn cancel(&self, cause: CancelCause) {
        let mut dispatched = self.dispatched.lock();
        match cause {
            CancelCause::Lifecycle if matches!(*dispatched, CancelDispatch::Pending) => {
                *dispatched = CancelDispatch::Lifecycle(self.send(cause, None));
            }
            CancelCause::Consumer if !matches!(*dispatched, CancelDispatch::Consumer) => {
                let previous = match std::mem::replace(&mut *dispatched, CancelDispatch::Consumer) {
                    CancelDispatch::Lifecycle(request) => Some(request),
                    _ => None,
                };
                drop(self.send(cause, previous));
            }
            _ => {}
        }
    }

    fn send(&self, cause: CancelCause, previous: Option<JoinHandle<()>>) -> JoinHandle<()> {
        let client = self.client.clone();
        let address = self.address.clone();
        let token = self.token.clone();
        let finished = self.finished.clone();
        self.handle.spawn(async move {
            let send = async {
                // Submit Lifecycle successfully before sending Consumer so the
                // source observes the first cause even across HTTP connections.
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                retry_peer_cancellation(&client, &address, &token, cause).await;
            };
            tokio::select! {
                biased;
                _ = finished.cancelled() => {},
                _ = send => {},
            }
        })
    }
}

/// One topic response from the source relay, parsed as the same record stream
/// an HTTP client consumes. Payload bytes are pulled through caller-charged
/// windows exactly like the IPC upstream.
/// `response` is declared before `_codec_hold` so the decoder's memory
/// reservation drops before `TopicCodecHold` notifies `budget_changed`.
pub(crate) struct HttpTopicUpstream {
    response: BodyDataStream,
    pending: Bytes,
    record_remaining: usize,
    item_remaining: u64,
    ready: Option<u64>,
    terminal: Option<C2Error>,
    cancel: Arc<HttpUpstreamCancel>,
    /// Partial-read progress for the record `next_record` is currently inside.
    /// The relay shutdown select drops `next_record` futures between reads;
    /// keeping the already-copied bytes here lets a resumed read continue at
    /// the exact byte it stopped on instead of misaligning the stream.
    partial: Option<PartialRecord>,
    header: [u8; topic_wire::RECORD_HEADER_LEN],
    small: [u8; 16],
    compressed: bool,
    max_payload_size: u64,
    _codec_hold: Option<Arc<TopicCodecHold>>,
}

impl Drop for HttpTopicUpstream {
    fn drop(&mut self) {
        self.cancel.finished.cancel();
    }
}

/// The resumable stages of one upstream record: the fixed-length header
/// itself, or the body of one of the records that carries one.
enum PartialRecord {
    Header { filled: usize },
    Ready { filled: usize },
    ItemBegin { filled: usize },
    Terminal { filled: usize, bytes: Vec<u8> },
}

impl HttpTopicUpstream {
    pub(crate) fn cancel_handle(&self) -> Arc<HttpUpstreamCancel> {
        self.cancel.clone()
    }

    fn abort_body(&mut self) {
        self.pending = Bytes::new();
        self.response = Body::empty().into_data_stream();
        self._codec_hold = None;
        self.cancel.cancel(CancelCause::Consumer);
    }

    /// Copy bytes into `dst` starting at `*filled`, advancing `filled` as
    /// each byte arrives so a dropped future resumes with the copied prefix
    /// intact. `Ok(false)` reports a clean end of stream while nothing of
    /// this read unit has arrived yet; an end inside a partially filled unit
    /// is an error. Free of `&mut self` so `next_record` can resume partial
    /// reads kept in this struct's own fields.
    async fn read_unit(
        response: &mut BodyDataStream,
        pending: &mut Bytes,
        dst: &mut [u8],
        filled: &mut usize,
    ) -> Result<bool, C2Error> {
        while *filled < dst.len() {
            if pending.is_empty() {
                *pending = Bytes::new();
                match response
                    .next()
                    .await
                    .transpose()
                    .map_err(|error| transport(format!("topic upstream read failed: {error}")))?
                {
                    Some(chunk) if chunk.is_empty() => continue,
                    Some(chunk) => *pending = chunk,
                    None => {
                        if *filled == 0 {
                            return Ok(false);
                        }
                        return Err(transport("topic upstream ended inside a record"));
                    }
                }
            }
            let n = (dst.len() - *filled).min(pending.len());
            dst[*filled..*filled + n].copy_from_slice(&pending[..n]);
            pending.advance(n);
            *filled += n;
        }
        Ok(true)
    }

    /// Exact read of one record body or data slice. A clean end of stream
    /// here means the response truncated inside the record; the zeros already
    /// sitting in `dst` must never be delivered as payload.
    async fn read_exact_bytes(&mut self, dst: &mut [u8]) -> Result<(), C2Error> {
        let mut filled = 0;
        if !Self::read_unit(&mut self.response, &mut self.pending, dst, &mut filled).await? {
            return Err(transport("topic upstream ended inside a record"));
        }
        Ok(())
    }

    /// Resume one partially delivered record body in place. A clean end of
    /// stream inside a body is never accepted: its header was consumed, so
    /// the stream truncated inside the record.
    async fn read_body(
        response: &mut BodyDataStream,
        pending: &mut Bytes,
        dst: &mut [u8],
        filled: &mut usize,
    ) -> Result<(), C2Error> {
        if !Self::read_unit(response, pending, dst, filled).await? {
            return Err(transport("topic upstream ended inside a record"));
        }
        Ok(())
    }

    pub(crate) async fn next_record(&mut self) -> Result<HubUpstreamRecord, C2Error> {
        loop {
            if self.partial.is_none() {
                self.partial = Some(PartialRecord::Header { filled: 0 });
            }
            match self.partial.as_mut().expect("a partial record") {
                PartialRecord::Header { filled } => {
                    // `read_unit` reports a clean end of stream only while
                    // nothing of this header has arrived, which is exactly a
                    // record boundary; anywhere else EOF is an error.
                    if !Self::read_unit(
                        &mut self.response,
                        &mut self.pending,
                        &mut self.header,
                        filled,
                    )
                    .await?
                    {
                        return Err(transport("topic upstream ended before its terminal"));
                    }
                }
                PartialRecord::Ready { filled } => {
                    Self::read_body(
                        &mut self.response,
                        &mut self.pending,
                        &mut self.small[..8],
                        filled,
                    )
                    .await?;
                }
                PartialRecord::ItemBegin { filled } => {
                    Self::read_body(
                        &mut self.response,
                        &mut self.pending,
                        &mut self.small[..16],
                        filled,
                    )
                    .await?;
                }
                PartialRecord::Terminal { filled, bytes } => {
                    Self::read_body(&mut self.response, &mut self.pending, bytes, filled).await?;
                    if self.compressed {
                        if !self.pending.is_empty() {
                            self.abort_body();
                            return Err(protocol("bytes after topic terminal"));
                        }
                        self.pending = Bytes::new();
                        while let Some(chunk) = self.response.next().await {
                            match chunk {
                                Ok(bytes) if bytes.is_empty() => continue,
                                Ok(_) => {
                                    self.abort_body();
                                    return Err(protocol("bytes after topic terminal"));
                                }
                                Err(error) => {
                                    self.abort_body();
                                    return Err(protocol(format!(
                                        "invalid compressed topic end: {error}"
                                    )));
                                }
                            }
                        }
                    }
                }
            }
            match self.partial.take().expect("a completed record") {
                PartialRecord::Header { .. } => {
                    let (kind, len) = match topic_wire::decode_header(self.header) {
                        Ok(header) => header,
                        Err(error) => {
                            self.abort_body();
                            return Err(protocol(error));
                        }
                    };
                    self.partial = Some(match kind {
                        RecordKind::Ready => PartialRecord::Ready { filled: 0 },
                        RecordKind::ItemBegin => {
                            if self.ready.is_none()
                                || self.record_remaining != 0
                                || self.item_remaining != 0
                            {
                                self.abort_body();
                                return Err(protocol("upstream ITEM_BEGIN outside an item"));
                            }
                            PartialRecord::ItemBegin { filled: 0 }
                        }
                        RecordKind::ItemData => {
                            self.abort_body();
                            return Err(protocol("upstream ITEM_DATA outside an item"));
                        }
                        RecordKind::Terminal => {
                            if self.record_remaining != 0 || self.item_remaining != 0 {
                                self.abort_body();
                                return Err(protocol("upstream TERMINAL inside an item"));
                            }
                            let Ok(length) = usize::try_from(len) else {
                                self.abort_body();
                                return Err(protocol("terminal too large"));
                            };
                            PartialRecord::Terminal {
                                filled: 0,
                                bytes: vec![0; length],
                            }
                        }
                    });
                }
                PartialRecord::Ready { .. } => {
                    let start = u64::from_le_bytes(self.small[..8].try_into().unwrap());
                    if self.ready.replace(start).is_some() || start == 0 {
                        self.abort_body();
                        return Err(protocol("invalid upstream READY"));
                    }
                    self.partial = Some(PartialRecord::Header { filled: 0 });
                }
                PartialRecord::ItemBegin { .. } => {
                    let seq = u64::from_le_bytes(self.small[..8].try_into().unwrap());
                    let total = u64::from_le_bytes(self.small[8..].try_into().unwrap());
                    if seq == 0 {
                        self.abort_body();
                        return Err(protocol("upstream item without a sequence"));
                    }
                    if total > self.max_payload_size {
                        // The upstream has violated its advertised route bound.
                        // Drop its HTTP response immediately, so completion
                        // cannot drain an unbounded compressed item.
                        self.abort_body();
                        return Err(protocol("topic upstream item exceeds route payload limit"));
                    }
                    self.item_remaining = total;
                    return Ok(HubUpstreamRecord::ItemBegin {
                        seq,
                        total_bytes: total,
                    });
                }
                PartialRecord::Terminal { bytes, .. } => {
                    let terminal = match topic_wire::decode_terminal(&bytes) {
                        Ok(terminal) => terminal,
                        Err(error) => {
                            self.abort_body();
                            return Err(protocol(error));
                        }
                    };
                    let mut error = terminal.error;
                    if terminal.status == topic_wire::Status::NotExecuted {
                        error
                            .details
                            .insert("transport_phase".into(), "pre_dispatch".into());
                        error
                            .details
                            .insert("dispatch_phase".into(), "pre_dispatch".into());
                    }
                    self.terminal = Some(error.clone());
                    return Ok(HubUpstreamRecord::End { error: Some(error) });
                }
            }
        }
    }

    pub(crate) async fn read_chunk(
        &mut self,
        slice: WindowSlice,
        max_bytes: usize,
    ) -> Result<WindowChunk, C2Error> {
        if max_bytes as u64 > self.item_remaining {
            self.abort_body();
            return Err(protocol("topic upstream read exceeds item length"));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(max_bytes)
            .map_err(|_| transport("topic upstream copy allocation failed"))?;
        if bytes.capacity() as u64 > slice.bytes() {
            return Err(transport("topic upstream copy exceeds its window"));
        }
        bytes.resize(max_bytes, 0);
        let mut filled = 0;
        while filled < max_bytes {
            if self.record_remaining == 0 {
                let mut header = [0; topic_wire::RECORD_HEADER_LEN];
                self.read_exact_bytes(&mut header).await?;
                let (kind, len) = match topic_wire::decode_header(header) {
                    Ok(header) => header,
                    Err(error) => {
                        self.abort_body();
                        return Err(protocol(error));
                    }
                };
                if kind != RecordKind::ItemData {
                    self.abort_body();
                    return Err(protocol("topic upstream data interrupted"));
                }
                if len > self.item_remaining {
                    self.abort_body();
                    return Err(protocol("topic upstream data record exceeds item length"));
                }
                self.record_remaining = match usize::try_from(len) {
                    Ok(len) => len,
                    Err(_) => {
                        self.abort_body();
                        return Err(protocol("data record too large"));
                    }
                };
            }
            let take = (max_bytes - filled).min(self.record_remaining);
            self.read_exact_bytes(&mut bytes[filled..filled + take])
                .await?;
            self.record_remaining -= take;
            self.item_remaining -= take as u64;
            filled += take;
        }
        Ok(slice.into_buffer(bytes))
    }

    /// Drain any remaining HTTP body chunks after the hub stops reading.
    /// When the caller broke out of `next_record`/`read_chunk` on consumer
    /// cancellation before decoding a wire terminal, returns `Ok(None)`.
    pub(crate) async fn completion(&mut self) -> Result<Option<C2Error>, C2Error> {
        self.pending = Bytes::new();
        while let Some(chunk) = self
            .response
            .next()
            .await
            .transpose()
            .map_err(|error| transport(format!("topic upstream read failed: {error}")))?
        {
            drop(chunk);
        }
        Ok(self.terminal.clone())
    }
}

/// Records from either upstream kind, normalized for the hub driver.
#[derive(Debug)]
pub(crate) enum HubUpstreamRecord {
    ItemBegin { seq: u64, total_bytes: u64 },
    End { error: Option<C2Error> },
}

pub(crate) struct OpenedRemoteUpstream {
    pub(crate) source: HttpTopicUpstream,
    pub(crate) registration: String,
    pub(crate) token: String,
    pub(crate) requires_admission: bool,
    pub(crate) head_seq: u64,
}

/// Open the single cross-relay upstream subscription toward the source relay.
/// The request always carries the one-hop loop-prevention header; the source
/// relays only local routes for it and never forwards again.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_remote_upstream(
    client: Arc<PeerHttpClient>,
    address: &PeerAddress,
    expected: &ExpectedRouteContract,
    topic_name: &str,
    metadata: &CallMetadata,
    budget: &DomainBudget,
    max_payload_size: u64,
    codec_tracker: Option<TopicCodecTracker>,
) -> Result<OpenedRemoteUpstream, C2Error> {
    let mut decode_guard = client
        .uses_iroh(address)
        .then(|| compression::reserve_decoder(budget))
        .flatten()
        .map(|guard| {
            let hold = codec_tracker
                .as_ref()
                .and_then(|tracker| tracker.track(guard.bytes()));
            (guard, hold)
        });
    let mut request = contract_headers(
        origin_request(
            Method::POST,
            TOPIC_SUBSCRIBE_PATH,
            &[("route", &expected.route_name), ("topic", topic_name)],
        )
        .header(header::ACCEPT, c2_http::topic_wire::MEDIA_TYPE)
        .header("x-c2-topic-start", "latest")
        .header("x-c2-topic-on-lag", "skip")
        .header(header::CONTENT_LENGTH, "0"),
        expected,
        metadata,
    );
    if decode_guard.is_some() {
        request = request.header(header::ACCEPT_ENCODING, compression::ZSTD_ENCODING);
    }
    let request = request
        .body(Body::empty())
        .map_err(|error| transport(format!("topic upstream request build failed: {error}")))?;
    let response = client
        .send(MeshLane::Data, address, request)
        .await
        .map_err(peer_error)?;
    let coding = compression::parse_content_encoding(response.headers()).map_err(protocol)?;
    if response.status() != StatusCode::OK {
        if coding != ContentCoding::Identity {
            return Err(protocol("topic upstream compressed an error response"));
        }
        return Err(upstream_refusal(response).await);
    }
    if single_header(response.headers(), "content-type") != Some(c2_http::topic_wire::MEDIA_TYPE) {
        return Err(protocol(
            "topic upstream response has an invalid content type",
        ));
    }
    let (requires_admission, head_seq) =
        topic_open_headers(response.headers()).map_err(protocol)?;
    let token = single_header(response.headers(), "x-c2-call-token")
        .filter(|token| valid_token(token))
        .ok_or_else(|| protocol("topic upstream response has an invalid call token"))?
        .to_owned();
    let registration = single_header(response.headers(), REGISTRATION_HEADER)
        .filter(|value| valid_fingerprint(value))
        .ok_or_else(|| protocol("topic upstream response has an invalid registration identity"))?
        .to_owned();
    let (compressed, body, codec_hold) = match coding {
        ContentCoding::Identity => {
            drop(decode_guard.take());
            (false, response.into_body(), None)
        }
        ContentCoding::Zstd => {
            let (guard, hold) = decode_guard
                .take()
                .ok_or_else(|| protocol("unsolicited compressed topic"))?;
            if compression::parse_decoded_length(response.headers())
                .map_err(protocol)?
                .is_some()
            {
                return Err(protocol("unexpected decoded topic length"));
            }
            (
                true,
                compression::decode_body(response.into_body(), guard, None, None)
                    .map_err(|error| protocol(error.to_string()))?,
                hold,
            )
        }
    };
    Ok(OpenedRemoteUpstream {
        source: HttpTopicUpstream {
            response: body.into_data_stream(),
            pending: Bytes::new(),
            record_remaining: 0,
            item_remaining: 0,
            ready: None,
            terminal: None,
            cancel: Arc::new(HttpUpstreamCancel {
                client,
                address: address.clone(),
                token: token.clone(),
                handle: tokio::runtime::Handle::current(),
                dispatched: Mutex::new(CancelDispatch::Pending),
                finished: CancellationToken::new(),
            }),
            partial: None,
            header: [0; topic_wire::RECORD_HEADER_LEN],
            small: [0; 16],
            compressed,
            max_payload_size,
            _codec_hold: codec_hold,
        },
        registration,
        token,
        requires_admission,
        head_seq,
    })
}

/// Read a bounded canonical refusal body from the source relay.
async fn upstream_refusal(response: http::Response<Body>) -> C2Error {
    let status = response.status();
    let body = read_control_body(response, MAX_CONTROL_ERROR_BYTES).await;
    if let Ok(body) = &body
        && let Some(error) = decode_control_error(status.as_u16(), body)
    {
        return error;
    }
    C2Error::new(
        ErrorCode::ResourceUnavailable,
        format!("topic upstream returned an unrecognized refusal with status {status}"),
    )
    .with_details(BTreeMap::from([(
        "dispatch_phase".into(),
        "dispatch_uncertain".into(),
    )]))
}

type ConfirmWaiter = oneshot::Sender<Result<u64, C2Error>>;

/// The merged lightweight confirmation's two batches, mirroring the IPC
/// synchronizer's `sync_pending` / `sync_inflight` split: waiters sealed into
/// `inflight` share the request currently on the wire, while late joiners
/// that arrive during that request queue in `pending` for the next round. A
/// late joiner must never observe a head sequence from a request issued
/// before it arrived.
#[derive(Default)]
struct ConfirmBatches {
    pending: Vec<ConfirmWaiter>,
    inflight: Option<Vec<ConfirmWaiter>>,
}

/// Merged lightweight confirmation toward the source relay. Concurrent late
/// joiners on the same remote hub share one request per causal batch; the
/// leader of a batch immediately starts the next one for everyone that
/// arrived while the previous request was outstanding.
pub(crate) struct RemoteConfirm {
    client: Arc<PeerHttpClient>,
    address: PeerAddress,
    expected: ExpectedRouteContract,
    topic: String,
    registration: String,
    token: String,
    control_timeout: Duration,
    batches: Mutex<ConfirmBatches>,
}

impl RemoteConfirm {
    pub(crate) fn new(
        client: Arc<PeerHttpClient>,
        address: &PeerAddress,
        expected: &ExpectedRouteContract,
        topic_name: &str,
        registration: &str,
        token: &str,
        control_timeout: Duration,
    ) -> Self {
        Self {
            client,
            address: address.clone(),
            expected: expected.clone(),
            registration: registration.to_string(),
            token: token.to_string(),
            topic: topic_name.to_string(),
            control_timeout,
            batches: Mutex::new(ConfirmBatches::default()),
        }
    }

    /// Confirm the source head sequence for this exact registration. The
    /// acknowledgement the source returns is the atomic acceptance moment for
    /// every late joiner sealed into that request's batch; the leader returns
    /// with its own batch's answer while later batches continue in the
    /// background.
    pub(crate) async fn head_seq(
        self: &std::sync::Arc<Self>,
        deadline: Instant,
    ) -> Result<u64, C2Error> {
        enum Join {
            Leader,
            NextBatch(oneshot::Receiver<Result<u64, C2Error>>),
        }
        let joined = {
            let mut batches = self.batches.lock();
            if batches.inflight.is_some() {
                // The current request was issued before this joiner arrived;
                // its head sequence may be older than this joiner, so the
                // joiner waits for the next merged round.
                let (tx, rx) = oneshot::channel();
                batches.pending.push(tx);
                Join::NextBatch(rx)
            } else {
                batches.inflight = Some(Vec::new());
                Join::Leader
            }
        };
        match joined {
            Join::NextBatch(rx) => tokio::time::timeout_at(deadline.into(), rx)
                .await
                .map_err(|_| confirmation_timeout())?
                .map_err(|_| transport("merged topic confirmation leader ended"))?,
            Join::Leader => {
                let guard = ConfirmLead {
                    confirm: self.clone(),
                    active: true,
                };
                let result = self.request(&CallMetadata::default(), Some(deadline)).await;
                if self.deliver(result.clone()) {
                    let confirm = self.clone();
                    tokio::spawn(async move {
                        confirm.drive_sealed_rounds().await;
                    });
                }
                guard.release();
                result
            }
        }
    }

    /// Deliver `result` to the sealed batch and seal the late joiners that
    /// arrived during the request as the next round, reporting whether a next
    /// round was sealed. Never awaits: a leader cancelled mid-request is
    /// cleaned by the guard, and the deliver-seal handoff to the next round
    /// must stay atomic against that cancellation.
    fn deliver(self: &std::sync::Arc<Self>, result: Result<u64, C2Error>) -> bool {
        let mut batches = self.batches.lock();
        for waiter in batches.inflight.take().into_iter().flatten() {
            let _ = waiter.send(result.clone());
        }
        batches.pending.retain(|waiter| !waiter.is_closed());
        (!batches.pending.is_empty())
            .then(|| {
                batches.inflight = Some(std::mem::take(&mut batches.pending));
            })
            .is_some()
    }

    /// Drive the already-sealed rounds: one request per causal batch until no
    /// late joiner remains.
    async fn drive_sealed_rounds(self: std::sync::Arc<Self>) {
        let guard = ConfirmLead {
            confirm: self.clone(),
            active: true,
        };
        while self.deliver(self.request(&CallMetadata::default(), None).await) {}
        guard.release();
    }

    pub(crate) async fn admit_subscriber(
        &self,
        metadata: &CallMetadata,
        deadline: Instant,
    ) -> Result<u64, C2Error> {
        self.request(metadata, Some(deadline)).await
    }

    async fn request(
        &self,
        metadata: &CallMetadata,
        deadline: Option<Instant>,
    ) -> Result<u64, C2Error> {
        let deadline = match deadline {
            Some(deadline) => deadline,
            None => confirmation_deadline(self.control_timeout)?,
        };
        let request = contract_headers(
            origin_request(
                Method::POST,
                TOPIC_CONFIRM_PATH,
                &[("route", &self.expected.route_name), ("topic", &self.topic)],
            )
            .header(header::ACCEPT, "application/json")
            .header(EXPECTED_REGISTRATION_HEADER, &self.registration)
            .header(UPSTREAM_TOKEN_HEADER, &self.token)
            .header(header::CONTENT_LENGTH, "0"),
            &self.expected,
            metadata,
        )
        .body(Body::empty())
        .map_err(|error| transport(format!("topic confirmation build failed: {error}")))?;
        tokio::time::timeout_at(deadline.into(), async {
            let response = self
                .client
                .send(MeshLane::Control, &self.address, request)
                .await
                .map_err(peer_error)?;
            if response.status() != StatusCode::OK {
                return Err(upstream_refusal(response).await);
            }
            let body = read_control_body(response, MAX_CONTROL_ERROR_BYTES)
                .await
                .map_err(|error| {
                    transport(format!("topic confirmation body read failed: {error}"))
                })?;
            #[derive(serde::Deserialize)]
            struct Confirmation {
                head_seq: u64,
            }
            serde_json::from_slice::<Confirmation>(&body)
                .map(|confirmation| confirmation.head_seq)
                .map_err(|_| protocol("topic confirmation has no valid head sequence"))
        })
        .await
        .map_err(|_| confirmation_timeout())?
    }
}

/// Clears the merged batches when a leader cannot finish them, so waiters
/// fail fast instead of blocking a later confirmation. A leader that finishes
/// normally releases the guard first; dropping it then must neither leak the
/// shared `Arc<RemoteConfirm>` (and its client) nor touch the already-drained
/// batches.
struct ConfirmLead {
    confirm: std::sync::Arc<RemoteConfirm>,
    active: bool,
}

impl ConfirmLead {
    fn release(mut self) {
        self.active = false;
    }
}

impl Drop for ConfirmLead {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut batches = self.confirm.batches.lock();
        batches.inflight = None;
        batches.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::RelayConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WAIT: Duration = Duration::from_secs(5);

    fn deadline() -> Instant {
        confirmation_deadline(WAIT).unwrap()
    }

    fn test_budget() -> DomainBudget {
        DomainBudget::from_limits(&c2_config::DomainLimits::default())
    }

    fn peer_client() -> Arc<PeerHttpClient> {
        Arc::new(PeerHttpClient::new(&crate::relay::RelayConfig::default(), None, None).unwrap())
    }

    fn expected_contract() -> c2_contract::ExpectedRouteContract {
        c2_contract::ExpectedRouteContract {
            route_name: "grid".into(),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: "a".repeat(64),
            signature_hash: "b".repeat(64),
        }
    }

    /// Drain one empty-bodied HTTP request up to its header terminator.
    async fn read_request_head(stream: &mut tokio::net::TcpStream) {
        let mut seen = Vec::new();
        let mut scratch = [0u8; 512];
        loop {
            let n = stream.read(&mut scratch).await.unwrap();
            assert!(n > 0, "the client closed before sending its request");
            seen.extend_from_slice(&scratch[..n]);
            if seen.ends_with(b"\r\n\r\n") {
                return;
            }
        }
    }

    /// A hand-written 200 response head that satisfies every check
    /// `open_remote_upstream` performs before parsing the record stream.
    fn topic_response_head() -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {}\r\nx-c2-call-token: \
             0123456789abcdef0123456789abcdef\r\nx-c2-topic-registration: {}\r\nx-c2-topic-admission-required: 0\r\nx-c2-topic-head-seq: 0\r\n\
             connection: close\r\n\r\n",
            c2_http::topic_wire::MEDIA_TYPE,
            "a".repeat(64),
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn remote_topic_open_validates_both_v2_headers() {
        for (from, to, message) in [
            (
                "x-c2-topic-admission-required: 0\r\n",
                "",
                "invalid_topic_admission_required",
            ),
            (
                "x-c2-topic-admission-required: 0",
                "x-c2-topic-admission-required: 2",
                "invalid_topic_admission_required",
            ),
            (
                "x-c2-topic-admission-required: 0",
                "x-c2-topic-admission-required: 0\r\nx-c2-topic-admission-required: 1",
                "invalid_topic_admission_required",
            ),
            ("x-c2-topic-head-seq: 0\r\n", "", "invalid_topic_head_seq"),
            (
                "x-c2-topic-head-seq: 0",
                "x-c2-topic-head-seq: 18446744073709551616",
                "invalid_topic_head_seq",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let response = String::from_utf8(topic_response_head())
                .unwrap()
                .replace(from, to);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request_head(&mut stream).await;
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let error = open_remote_upstream(
                peer_client(),
                &PeerAddress::http(format!("http://{address}")),
                &expected_contract(),
                "state",
                &CallMetadata::default(),
                &test_budget(),
                c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
                None,
            )
            .await
            .err()
            .expect("malformed v2 header must be refused");
            assert_eq!(error.code, ErrorCode::ProtocolViolation);
            assert_eq!(error.message, message);
            assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn bare_topic_404s_cannot_isolate_the_anchor_hub() {
        use axum::http::StatusCode;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = PeerAddress::http(format!("http://{address}"));
        let app = axum::Router::new()
            .route(
                TOPIC_SUBSCRIBE_PATH,
                axum::routing::post(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                TOPIC_CONFIRM_PATH,
                axum::routing::post(|| async { StatusCode::NOT_FOUND }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = peer_client();
        let expected = expected_contract();
        let metadata = CallMetadata::default();
        let open_error = open_remote_upstream(
            client.clone(),
            &base,
            &expected,
            "state",
            &metadata,
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .err()
        .expect("bare 404 must fail");
        let confirm = RemoteConfirm::new(
            client,
            &base,
            &expected,
            "state",
            &"a".repeat(64),
            &"0".repeat(32),
            WAIT,
        );
        let confirm_error = confirm
            .admit_subscriber(&metadata, deadline())
            .await
            .unwrap_err();
        for error in [open_error, confirm_error] {
            assert_eq!(error.code, ErrorCode::ResourceUnavailable);
            assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
            assert!(!isolates_hub(&error));
        }
        server.abort();
    }

    #[tokio::test]
    async fn merged_confirmation_recovers_from_a_dropped_leader() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_first = std::sync::Arc::new(tokio::sync::Notify::new());
        let app = axum::Router::new().route(
            TOPIC_CONFIRM_PATH,
            axum::routing::post({
                let requests = requests.clone();
                let first_started = first_started.clone();
                let release_first = release_first.clone();
                move || {
                    let seen = requests.clone();
                    let started = first_started.clone();
                    let release = release_first.clone();
                    async move {
                        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            started.notify_waiters();
                            release.notified().await;
                        }
                        axum::Json(serde_json::json!({ "head_seq": 7 }))
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let confirm = std::sync::Arc::new(RemoteConfirm::new(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            "instance-1",
            "0123456789abcdef0123456789abcdef",
            WAIT,
        ));
        // A dropped leader (its subscriber vanished) must not wedge the batch.
        let dropped = confirm.clone();
        let started = first_started.notified();
        tokio::pin!(started);
        let leader = tokio::spawn(async move {
            let _ = dropped.head_seq(deadline()).await;
        });
        started.await;
        leader.abort();
        let _ = leader.await;
        release_first.notify_waiters();
        let first = confirm.head_seq(deadline()).await.unwrap();
        let second = confirm.head_seq(deadline()).await.unwrap();
        assert_eq!((first, second), (7, 7));
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "dropped leader plus two sequential confirms"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_late_joiner_never_observes_an_older_inflight_head_seq() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_first = std::sync::Arc::new(tokio::sync::Notify::new());
        let app = axum::Router::new().route(
            TOPIC_CONFIRM_PATH,
            axum::routing::post({
                let requests = requests.clone();
                let first_started = first_started.clone();
                let release_first = release_first.clone();
                move || {
                    let seen = requests.clone();
                    let started = first_started.clone();
                    let release = release_first.clone();
                    async move {
                        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            started.notify_waiters();
                            release.notified().await;
                            // The first request left before the late joiner
                            // arrived: its answer is stale for that joiner.
                            axum::Json(serde_json::json!({ "head_seq": 7 }))
                        } else {
                            axum::Json(serde_json::json!({ "head_seq": 9 }))
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let confirm = std::sync::Arc::new(RemoteConfirm::new(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            "instance-1",
            "0123456789abcdef0123456789abcdef",
            WAIT,
        ));
        let first = confirm.clone();
        let started = first_started.notified();
        tokio::pin!(started);
        let leader = tokio::spawn(async move { first.head_seq(deadline()).await });
        started.await;
        let second = confirm.clone();
        let joiner = tokio::spawn(async move { second.head_seq(deadline()).await });
        // Let the joiner queue into the next batch before the first round ends.
        tokio::task::yield_now().await;
        release_first.notify_waiters();
        assert_eq!(leader.await.unwrap().unwrap(), 7);
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), joiner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            joined, 9,
            "a late joiner must observe a request issued after it arrived"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one request per causal batch"
        );
        server.abort();
    }

    #[tokio::test]
    async fn remote_confirmation_bounds_the_batch_and_each_waiter() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = PeerAddress::http(format!("http://{}", listener.local_addr().unwrap()));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let requests = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            TOPIC_CONFIRM_PATH,
            axum::routing::post({
                let entered = entered.clone();
                let release = release.clone();
                let requests = requests.clone();
                move || async move {
                    match requests.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            entered.notify_one();
                            release.notified().await;
                            Body::from(r#"{"head_seq":7}"#)
                        }
                        1 => Body::from_stream(futures::stream::pending::<
                            Result<Bytes, std::io::Error>,
                        >()),
                        _ => Body::from(r#"{"head_seq":9}"#),
                    }
                }
            }),
        );
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let config = RelayConfig {
            control_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let confirm = Arc::new(RemoteConfirm::new(
            peer_client(),
            &address,
            &expected_contract(),
            "state",
            &"a".repeat(64),
            &"0".repeat(32),
            config.control_timeout,
        ));
        let leader = tokio::spawn({
            let confirm = confirm.clone();
            async move { confirm.head_seq(deadline()).await }
        });
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .unwrap();
        let short = confirmation_deadline(Duration::from_millis(50)).unwrap();
        let error = confirm.head_seq(short).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceUnavailable);
        assert_eq!(error.message, "topic confirmation timed out");

        let pending = confirm.head_seq(deadline());
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        release.notify_one();
        assert_eq!(leader.await.unwrap().unwrap(), 7);
        let error = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .expect("merged round must use the configured relay timeout")
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceUnavailable);
        assert_eq!(error.message, "topic confirmation timed out");
        assert_eq!(confirm.head_seq(deadline()).await.unwrap(), 9);
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn a_completed_leader_releases_its_confirm_arc() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            TOPIC_CONFIRM_PATH,
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "head_seq": 7 })) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let confirm = std::sync::Arc::new(RemoteConfirm::new(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            "instance-1",
            "0123456789abcdef0123456789abcdef",
            WAIT,
        ));
        let weak = std::sync::Arc::downgrade(&confirm);
        assert_eq!(confirm.head_seq(deadline()).await.unwrap(), 7);
        drop(confirm);
        // The finished leader (and any follow-up round driver) must drop
        // their arcs; the shared client must not leak with the hub rotation.
        let mut released = false;
        for _ in 0..1000 {
            if weak.upgrade().is_none() {
                released = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            released,
            "the confirmation leader leaked its Arc<RemoteConfirm>"
        );
        assert_eq!(weak.weak_count(), 0, "no stale leader guards remain");
        server.abort();
    }

    #[tokio::test]
    async fn confirmation_reads_its_control_body_without_the_shared_budget() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            TOPIC_CONFIRM_PATH,
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "head_seq": 7 })) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let budget = c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: 4096,
            ..Default::default()
        });
        // The hub's own latest frame holds the entire shared payload budget,
        // exactly while the first subscriber is still confirming.
        let snapshot = budget.snapshot();
        let _held = budget
            .try_reserve_memory(snapshot.memory.limit_bytes - snapshot.memory.used_bytes)
            .unwrap();
        let confirm = std::sync::Arc::new(RemoteConfirm::new(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            "instance-1",
            "0123456789abcdef0123456789abcdef",
            WAIT,
        ));
        let head = tokio::time::timeout(WAIT, confirm.head_seq(deadline()))
            .await
            .expect("the confirmation must not wait on the shared payload budget")
            .unwrap();
        assert_eq!(head, 7);
        server.abort();
    }

    #[tokio::test]
    async fn truncated_item_data_is_an_error_never_zero_fill() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_head(&mut stream).await;
            // READY(1), ITEM_BEGIN(1, 4), then an ITEM_DATA header promising
            // four bytes of which only two ever arrive.
            let mut body = topic_wire::ready(1).unwrap();
            body.extend_from_slice(&topic_wire::item_begin(1, 4).unwrap());
            body.extend_from_slice(&topic_wire::header(RecordKind::ItemData, 4));
            body.extend_from_slice(b"ab");
            let mut out = topic_response_head();
            out.extend_from_slice(&body);
            stream.write_all(&out).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let opened = open_remote_upstream(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            &CallMetadata::default(),
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .unwrap();
        let mut upstream = opened.source;
        match upstream.next_record().await.unwrap() {
            HubUpstreamRecord::ItemBegin { seq, total_bytes } => {
                assert_eq!((seq, total_bytes), (1, 4))
            }
            record => panic!("expected ITEM_BEGIN, got {record:?}"),
        }
        let budget = c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits::default());
        let window = budget.try_reserve_memory(4).unwrap().into_reusable_window();
        let slice = window.reserve(4).await.unwrap();
        let error = upstream.read_chunk(slice, 4).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceUnavailable);
        assert!(
            error.to_string().contains("inside a record"),
            "truncated data must fail loudly, not deliver zeros: {error}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_terminal_body_is_an_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_head(&mut stream).await;
            // READY(1) then a TERMINAL header whose declared payload stops
            // halfway; the zeros prefilled in the read buffer must not parse.
            let mut body = topic_wire::ready(1).unwrap();
            body.extend_from_slice(&topic_wire::header(RecordKind::Terminal, 20));
            body.extend_from_slice(&[0u8; 10]);
            let mut out = topic_response_head();
            out.extend_from_slice(&body);
            stream.write_all(&out).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let opened = open_remote_upstream(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            &CallMetadata::default(),
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .unwrap();
        let mut upstream = opened.source;
        let error = upstream.next_record().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceUnavailable);
        assert!(
            error.to_string().contains("inside a record"),
            "a truncated terminal must fail loudly: {error}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_next_record_resumes_without_losing_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (partial_sent, partial_seen) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_head(&mut stream).await;
            let item = topic_wire::item_begin(1, 6).unwrap();
            let mut out = topic_response_head();
            out.extend_from_slice(&topic_wire::ready(1).unwrap());
            // The item header plus only its first seven body bytes.
            out.extend_from_slice(&item[..topic_wire::RECORD_HEADER_LEN + 7]);
            stream.write_all(&out).await.unwrap();
            partial_sent.send(()).unwrap();
            release_rx.await.unwrap();
            stream
                .write_all(&item[topic_wire::RECORD_HEADER_LEN + 7..])
                .await
                .unwrap();
        });
        let opened = open_remote_upstream(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            &CallMetadata::default(),
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .unwrap();
        let mut upstream = opened.source;
        partial_seen.await.unwrap();
        // Drop a half-delivered record exactly like the relay shutdown select
        // in `run_source` does, then keep reading on the same upstream.
        let mut resumed = false;
        for _ in 0..1000 {
            {
                let read = upstream.next_record();
                tokio::pin!(read);
                tokio::select! {
                    result = &mut read => panic!("the partial record cannot complete yet: {result:?}"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
                }
            }
            if matches!(
                upstream.partial.as_ref(),
                Some(PartialRecord::ItemBegin { filled: 7 })
            ) {
                resumed = true;
                break;
            }
        }
        assert!(
            resumed,
            "the cancelled read never consumed its partial record bytes"
        );
        release_tx.send(()).unwrap();
        match upstream.next_record().await.unwrap() {
            HubUpstreamRecord::ItemBegin { seq, total_bytes } => {
                assert_eq!((seq, total_bytes), (1, 6))
            }
            record => panic!("expected a clean ITEM_BEGIN after resuming, got {record:?}"),
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn compressed_non_200_error_response_is_rejected_as_protocol_violation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_head(&mut stream).await;
            let body = zstd::stream::encode_all(&b"error"[..], 1).unwrap();
            let head = format!(
                "HTTP/1.1 503 Service Unavailable\r\ncontent-encoding: zstd\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        let error = open_remote_upstream(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            &CallMetadata::default(),
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .err()
        .expect("compressed non-200 response must fail");
        assert_eq!(error.code, ErrorCode::ProtocolViolation);
        assert!(error.message.contains("compressed an error response"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn item_data_exceeding_item_begin_length_is_rejected_and_aborts_body() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request_head(&mut stream).await;
            let mut body = topic_wire::ready(1).unwrap();
            body.extend_from_slice(&topic_wire::item_begin(1, 4).unwrap());
            // Declare 8 bytes of data for a 4-byte item.
            body.extend_from_slice(&topic_wire::header(RecordKind::ItemData, 8));
            body.extend_from_slice(&[1u8; 8]);
            let mut out = topic_response_head();
            out.extend_from_slice(&body);
            let _ = stream.write_all(&out).await;
            // Keep the connection open briefly to ensure completion() returns
            // immediately after abort_body() rather than draining.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });
        let opened = open_remote_upstream(
            peer_client(),
            &PeerAddress::http(format!("http://{address}")),
            &expected_contract(),
            "state",
            &CallMetadata::default(),
            &test_budget(),
            c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            None,
        )
        .await
        .unwrap();
        let mut upstream = opened.source;
        match upstream.next_record().await.unwrap() {
            HubUpstreamRecord::ItemBegin { seq, total_bytes } => {
                assert_eq!((seq, total_bytes), (1, 4));
            }
            other => panic!("expected ITEM_BEGIN, got {other:?}"),
        }
        let budget = c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits::default());
        let window = budget.try_reserve_memory(4).unwrap().into_reusable_window();
        let slice = window.reserve(4).await.unwrap();
        let error = upstream.read_chunk(slice, 4).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ProtocolViolation);
        assert!(error.message.contains("exceeds item length"));
        let completed =
            tokio::time::timeout(std::time::Duration::from_millis(200), upstream.completion())
                .await
                .expect("completion() must not keep draining an aborted topic body");
        assert!(completed.is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn bytes_after_compressed_topic_terminal_abort_body_without_draining() {
        let budget = c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: 32 * 1024 * 1024,
            ..Default::default()
        });
        let mut payload = topic_wire::ready(1).unwrap();
        payload.extend_from_slice(&topic_wire::terminal(&topic_wire::Terminal {
            status: topic_wire::Status::Failed,
            complete_items: 0,
            error: C2Error::new(ErrorCode::ResourceClosed, "ended"),
        }));
        // Flush the zstd block without ending the frame so the sender stays
        // open like a misbehaving peer continuing to stream after Terminal.
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
        std::io::Write::write_all(&mut encoder, &payload).unwrap();
        std::io::Write::flush(&mut encoder).unwrap();
        let chunk1 = std::mem::take(encoder.get_mut());
        std::io::Write::write_all(&mut encoder, b"trailing").unwrap();
        std::io::Write::flush(&mut encoder).unwrap();
        let chunk2 = std::mem::take(encoder.get_mut());
        let (sender, receiver) =
            futures::channel::mpsc::unbounded::<Result<Bytes, std::io::Error>>();
        sender.unbounded_send(Ok(Bytes::from(chunk1))).unwrap();
        sender.unbounded_send(Ok(Bytes::from(chunk2))).unwrap();
        // Deliberately leave `sender` open so an un-aborted body would hang in completion().
        let decoded = compression::decode_body(
            Body::from_stream(receiver),
            compression::reserve_decoder(&budget).unwrap(),
            None,
            None,
        )
        .unwrap();
        let mut upstream = HttpTopicUpstream {
            response: decoded.into_data_stream(),
            pending: Bytes::new(),
            record_remaining: 0,
            item_remaining: 0,
            ready: None,
            terminal: None,
            cancel: Arc::new(HttpUpstreamCancel {
                client: peer_client(),
                address: PeerAddress::http("http://127.0.0.1:1"),
                token: "0".repeat(32),
                handle: tokio::runtime::Handle::current(),
                dispatched: Mutex::new(CancelDispatch::Pending),
                finished: CancellationToken::new(),
            }),
            partial: None,
            header: [0; topic_wire::RECORD_HEADER_LEN],
            small: [0; 16],
            compressed: true,
            max_payload_size: c2_config::DEFAULT_MAX_PAYLOAD_SIZE,
            _codec_hold: None,
        };
        let error = upstream.next_record().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ProtocolViolation);
        assert!(error.message.contains("bytes after topic terminal"));
        let completed =
            tokio::time::timeout(std::time::Duration::from_millis(200), upstream.completion())
                .await
                .expect("completion() must not hang on a trailing-bytes aborted body");
        assert!(completed.is_ok());
        drop(upstream);
        drop(sender);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }
}
