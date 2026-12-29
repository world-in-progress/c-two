//! Single-hop forwarding to the relay that owns a route.

use std::{convert::Infallible, io, sync::Arc, time::Duration};

use axum::{
    body::{Body, BodyDataStream, Bytes, to_bytes},
    response::{IntoResponse, Response},
};
use bytes::Buf;
use c2_config::CallMetadata;
use c2_contract::ExpectedRouteContract;
use c2_error::{C2Error, ErrorCode};
use c2_mem::{DomainBudget, MemoryReservation, OperationPermit, ReusableWindow};
use c2_wire::rpc::{CancelCause, WireCallOutcome};
use futures::StreamExt;
use http::{HeaderMap, Method, Request, StatusCode, header};
use tokio::sync::oneshot;
use tokio_util::{sync::CancellationToken, task::task_tracker::TaskTrackerToken};

use c2_http::{
    OUTCOME_PATH,
    http_wire::{MAX_CONTROL_ERROR_BYTES, single_header},
    outcome_wire::{CALL_ID_HEADER, MAX_OUTCOME_JSON_BYTES, OutcomeJson},
    send_budget::{SendBufferPlan, SendBuffers, reserve_send_buffers},
    stream_wire::{self, HttpStreamRecordKind, HttpStreamStatus},
};

use super::{
    compression::{self, ContentCoding, DECODED_LENGTH_HEADER, MIN_COMPRESS_BYTES},
    forwarding::StreamCancellation,
    iroh_transport::MeshLane,
    peer_client::{PEER_MAINTENANCE_TIMEOUT, PeerHttpClient, PeerRequestError},
    router::{
        content_length_from_headers, control_error_response, forwarding_capacity_response,
        next_body_chunk, phased_resource_unavailable_response, read_unknown_length_body,
        relay_shutdown_refusal, request_body_timeout_response,
    },
    state::RelayState,
    topic_remote::valid_token,
    types::{PeerAddress, RouteEntry},
};

pub(super) const ORIGIN_ONLY_HEADER: &str = "x-c2-relay-origin-only";
const CALL_TOKEN_HEADER: &str = "x-c2-call-token";
const COPY_CAP: u64 = if c2_config::REMOTE_PAYLOAD_CHUNK_SIZE < c2_config::CHUNK_SIZE {
    c2_config::REMOTE_PAYLOAD_CHUNK_SIZE
} else {
    c2_config::CHUNK_SIZE
};
const CONTRACT_HEADERS: [&str; 5] = [
    "x-c2-expected-crm-ns",
    "x-c2-expected-crm-name",
    "x-c2-expected-crm-ver",
    "x-c2-expected-abi-hash",
    "x-c2-expected-signature-hash",
];

pub(super) fn origin_request(
    method: Method,
    path: &str,
    query: &[(&str, &str)],
) -> http::request::Builder {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    Request::builder()
        .method(method)
        .uri(format!("{path}?{query}"))
        .header(ORIGIN_ONLY_HEADER, "1")
}

pub(super) fn contract_headers(
    mut request: http::request::Builder,
    expected: &ExpectedRouteContract,
    metadata: &CallMetadata,
) -> http::request::Builder {
    let values = [
        expected.crm_ns(),
        expected.crm_name(),
        expected.crm_ver(),
        expected.abi_hash(),
        expected.signature_hash(),
    ];
    for (name, value) in CONTRACT_HEADERS.into_iter().zip(values) {
        request = request.header(name, value);
    }
    for (key, value) in metadata.iter() {
        request = request.header(format!("x-c2-meta-{key}"), value);
    }
    request
}

fn forward_headers(
    mut request: http::request::Builder,
    headers: &HeaderMap,
) -> http::request::Builder {
    for (name, value) in headers {
        if matches!(name.as_str(), "accept" | "content-type" | CALL_ID_HEADER)
            || CONTRACT_HEADERS.contains(&name.as_str())
            || name.as_str().starts_with("x-c2-meta-")
        {
            request = request.header(name, value);
        }
    }
    request
}

fn response_headers(response: &HeaderMap) -> HeaderMap {
    [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CACHE_CONTROL,
    ]
    .into_iter()
    .filter_map(|name| response.get(&name).cloned().map(|value| (name, value)))
    .collect()
}

pub(super) fn peer_error(error: PeerRequestError) -> C2Error {
    let phase = if error.is_pre_dispatch() {
        "pre_dispatch"
    } else {
        "dispatch_uncertain"
    };
    C2Error::new(ErrorCode::ResourceUnavailable, error.to_string())
        .with_details([("dispatch_phase".into(), phase.into())].into())
}

fn forwarding_error(route: &str, error: PeerRequestError) -> Response {
    let error = peer_error(error);
    phased_resource_unavailable_response(route, error.message, &error.details["dispatch_phase"])
}

pub(super) async fn read_control_body(response: Response, limit: usize) -> io::Result<Bytes> {
    let declared = content_length_from_headers(response.headers()).map_err(io::Error::other)?;
    if declared.is_some_and(|len| len > limit as u64) {
        return Err(io::Error::other(
            "relay control response exceeds its size limit",
        ));
    }
    let bytes = to_bytes(response.into_body(), limit)
        .await
        .map_err(io::Error::other)?;
    if declared.is_some_and(|len| len != bytes.len() as u64) {
        return Err(io::Error::other(
            "relay control response length does not match Content-Length",
        ));
    }
    Ok(bytes)
}

#[derive(Clone, Copy)]
pub(super) enum Control {
    Probe,
    Outcome,
}

pub(super) async fn forward_control(
    state: &RelayState,
    route: &RouteEntry,
    headers: &HeaderMap,
    control: Control,
) -> Response {
    let path = match control {
        Control::Probe => "/_probe",
        Control::Outcome => OUTCOME_PATH,
    };
    let request = forward_headers(
        origin_request(Method::GET, path, &[("route", &route.name)]),
        headers,
    )
    .body(Body::empty())
    .expect("validated relay control request");
    // The handler owns this future. Dropping an HTTP stream while this is
    // dialing or reading a probe drops the peer request as well.
    let mut dispatched = false;
    let reply = tokio::time::timeout(state.config().control_timeout, async {
        let request = state
            .peer_client()
            .prepare(MeshLane::Control, &route.address, request)
            .await?;
        dispatched = true;
        let response = request.dispatch().await?;
        let status = response.status();
        let headers = response_headers(response.headers());
        let limit = match (control, status) {
            (Control::Probe, StatusCode::OK) => 0,
            (Control::Outcome, StatusCode::OK) => MAX_OUTCOME_JSON_BYTES,
            _ => MAX_CONTROL_ERROR_BYTES,
        };
        let body = read_control_body(response, limit)
            .await
            .map_err(PeerRequestError::after_dispatch)?;
        if matches!((control, status), (Control::Outcome, StatusCode::OK)) {
            let outcome: OutcomeJson<'_> =
                serde_json::from_slice(&body).map_err(PeerRequestError::after_dispatch)?;
            WireCallOutcome::try_from(outcome).map_err(PeerRequestError::after_dispatch)?;
        } else if !status.is_success() {
            let error = C2Error::from_wire_bytes(&body)
                .ok()
                .flatten()
                .or_else(|| C2Error::from_json_bytes(&body).ok());
            if error.is_none() {
                return Err(PeerRequestError::after_dispatch(
                    "origin returned an invalid relay control error",
                ));
            }
        }
        let mut response = (status, Body::from(body)).into_response();
        *response.headers_mut() = headers;
        Ok(response)
    })
    .await;
    match reply {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => forwarding_error(&route.name, error),
        Err(_) => {
            let message = "origin relay control request timed out";
            let error = if dispatched {
                PeerRequestError::after_dispatch(message)
            } else {
                PeerRequestError::before_dispatch(message)
            };
            forwarding_error(&route.name, error)
        }
    }
}

pub(super) async fn cancel_peer_call(
    client: &PeerHttpClient,
    address: &PeerAddress,
    token: &str,
    cause: CancelCause,
) -> bool {
    let cause = match cause {
        CancelCause::Consumer => "consumer",
        CancelCause::Lifecycle => "lifecycle",
    };
    let request = origin_request(
        Method::DELETE,
        &format!("/_calls/{token}"),
        &[("cause", cause)],
    )
    .header(header::CONTENT_LENGTH, "0")
    .body(Body::empty())
    .expect("a validated relay token and cause form a cancellation request");
    tokio::time::timeout(PEER_MAINTENANCE_TIMEOUT, async {
        let response = client
            .send(MeshLane::Control, address, request)
            .await
            .ok()?;
        // An empty 404 from the source means the token has already retired.
        // The original response still determines how the stream ended.
        if !matches!(
            response.status(),
            StatusCode::NO_CONTENT | StatusCode::NOT_FOUND
        ) {
            return None;
        }
        read_control_body(response, 0).await.ok()
    })
    .await
    .is_ok_and(|result| result.is_some())
}

pub(super) async fn retry_peer_cancellation(
    client: &PeerHttpClient,
    address: &PeerAddress,
    token: &str,
    cause: CancelCause,
) {
    const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
    let mut retry_delay = Duration::from_millis(100);
    while !cancel_peer_call(client, address, token, cause).await {
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
    }
}

pub(super) struct Call<'a> {
    pub route: RouteEntry,
    pub path: &'static str,
    pub method: &'a str,
    pub headers: &'a HeaderMap,
    pub content_length: Option<u64>,
    pub body: Body,
    pub stream: bool,
}

struct Upload {
    body: Body,
    length: u64,
    download: MemoryReservation,
}

impl Upload {
    async fn prepare(
        call: &mut Call<'_>,
        budget: &DomainBudget,
        cancelled: &CancellationToken,
        idle_timeout: Duration,
    ) -> Result<Option<Self>, Response> {
        let body = std::mem::take(&mut call.body);
        let (length, body, download) = if let Some(length) = call.content_length {
            let body = if length == 0 {
                let empty = tokio::time::timeout(idle_timeout, to_bytes(body, 0))
                    .await
                    .map_err(|_| request_body_timeout_response(&call.route.name))?;
                if empty.is_err() {
                    return Err(control_error_response(
                        StatusCode::BAD_REQUEST,
                        C2Error::new(
                            ErrorCode::ProtocolViolation,
                            "request body exceeds Content-Length",
                        )
                        .with_details([("dispatch_phase".into(), "pre_dispatch".into())].into()),
                    ));
                }
                Body::empty()
            } else {
                body
            };
            let limit = budget.snapshot().memory.limit_bytes;
            let plan = SendBufferPlan::streaming(limit, length.min(COPY_CAP), COPY_CAP).map_err(
                |error| forwarding_capacity_response(&call.route.name, error.to_string()),
            )?;
            let SendBuffers {
                input,
                upload,
                download,
            } = reserve_send_buffers(budget, plan, None)
                .await
                .map_err(|error| {
                    forwarding_capacity_response(&call.route.name, error.to_string())
                })?;
            drop(input);
            let body = if length == 0 {
                drop(upload);
                body
            } else {
                windowed_body(
                    body,
                    Some(length),
                    upload.into_reusable_window(),
                    None,
                    Some(idle_timeout),
                )
            };
            (length, body, download)
        } else {
            let Some(prepared) = read_unknown_length_body(
                &call.route.name,
                body,
                call.route.max_payload_size,
                budget,
                cancelled,
                COPY_CAP,
                idle_timeout,
            )
            .await
            .map_err(IntoResponse::into_response)?
            else {
                return Ok(None);
            };
            let length = prepared.payload.len() as u64;
            let body = if length == 0 {
                Body::empty()
            } else {
                Body::from_stream(futures::stream::iter(
                    prepared
                        .payload
                        .into_segments()
                        .into_iter()
                        .map(|part| Ok::<_, Infallible>(Bytes::from_owner(part))),
                ))
            };
            (length, body, prepared.download)
        };
        Ok(Some(Self {
            body,
            length,
            download,
        }))
    }
}

fn peer_call_shutdown_refusal(call: &Call<'_>) -> Response {
    if call.stream {
        return relay_shutdown_refusal(&call.route.name);
    }
    control_error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        C2Error::new(
            ErrorCode::CallCancelled,
            "relay shut down before forwarding the call",
        )
        .with_details([("dispatch_phase".into(), "pre_dispatch".into())].into()),
    )
}

pub(super) async fn forward_call(
    state: Arc<RelayState>,
    mut call: Call<'_>,
    permit: OperationPermit,
    cancelled: CancellationToken,
) -> Response {
    let shutdown = state.forwarding.shutdown_token();
    let upload = tokio::select! {
        biased;
        _ = cancelled.cancelled() => return StatusCode::NO_CONTENT.into_response(),
        _ = shutdown.cancelled() => return peer_call_shutdown_refusal(&call),
        result = Upload::prepare(&mut call, state.forwarding.budget(), &cancelled, state.config().request_body_idle_timeout) => result,
    };
    let Upload {
        body,
        length,
        download,
    } = match upload {
        Ok(Some(upload)) => upload,
        Ok(None) => return StatusCode::NO_CONTENT.into_response(),
        Err(response) => return response,
    };
    let stream = if call.stream {
        match StreamRegistration::new(state.clone()) {
            Ok(stream) => Some(stream),
            Err(error) => {
                return phased_resource_unavailable_response(
                    &call.route.name,
                    format!("cannot create relay call cancellation token: {error}"),
                    "pre_dispatch",
                );
            }
        }
    } else {
        None
    };
    let client = state.peer_client().clone();
    let mesh = client.uses_iroh(&call.route.address);
    let mut request = forward_headers(
        origin_request(
            Method::POST,
            call.path,
            &[("route", &call.route.name), ("method", call.method)],
        ),
        call.headers,
    );
    let body = if mesh && call.path != c2_http::RECOVER_PATH && length >= MIN_COMPRESS_BYTES {
        if let Some(guard) = compression::reserve_encoder(state.forwarding.budget()) {
            request = request
                .header(header::CONTENT_ENCODING, compression::ZSTD_ENCODING)
                .header(DECODED_LENGTH_HEADER, length);
            match compression::encode_body(body, guard, compression::Flow::Upload) {
                Ok(body) => body,
                Err(error) => {
                    return forwarding_capacity_response(&call.route.name, error.to_string());
                }
            }
        } else {
            request = request.header(header::CONTENT_LENGTH, length);
            body
        }
    } else {
        request = request.header(header::CONTENT_LENGTH, length);
        body
    };
    let mut decode_guard = mesh
        .then(|| compression::reserve_decoder(state.forwarding.budget()))
        .flatten();
    if decode_guard.is_some() {
        request = request.header(header::ACCEPT_ENCODING, compression::ZSTD_ENCODING);
    }
    let request = request
        .body(body)
        .expect("validated relay forwarding request");
    let prepared = tokio::select! {
        biased;
        _ = cancelled.cancelled() => return StatusCode::NO_CONTENT.into_response(),
        _ = shutdown.cancelled() => return peer_call_shutdown_refusal(&call),
        result = client.prepare(MeshLane::Data, &call.route.address, request) => result,
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return forwarding_error(&call.route.name, error),
    };
    if cancelled.is_cancelled() {
        return StatusCode::NO_CONTENT.into_response();
    }
    if shutdown.is_cancelled() {
        return peer_call_shutdown_refusal(&call);
    }
    // Submission is synchronous. From this point the driver waits for the
    // original reply, even if its downstream waiter has disappeared.
    let response = prepared.dispatch();
    let response = {
        tokio::pin!(response);
        if let Some(stream) = &stream {
            // Wait for the origin token once dispatch starts. Shutdown records
            // Lifecycle on the same control even before the headers arrive.
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => {
                    stream.control.cancel(CancelCause::Consumer);
                    response.await
                }
                result = &mut response => result,
            }
        } else {
            response.await
        }
    };
    let mut response = match response {
        Ok(response) => response,
        Err(error) => return forwarding_error(&call.route.name, error),
    };
    let mut compressed_stream = false;
    let coding = match compression::parse_content_encoding(response.headers()) {
        Ok(coding) => coding,
        Err(error) => {
            return phased_resource_unavailable_response(
                &call.route.name,
                error,
                "dispatch_uncertain",
            );
        }
    };
    match coding {
        ContentCoding::Identity => drop(decode_guard.take()),
        ContentCoding::Zstd => {
            let Some(guard) = decode_guard.take().filter(|_| mesh) else {
                return phased_resource_unavailable_response(
                    &call.route.name,
                    "origin sent unsolicited zstd",
                    "dispatch_uncertain",
                );
            };
            if response.status() != StatusCode::OK {
                return phased_resource_unavailable_response(
                    &call.route.name,
                    "origin compressed an error response",
                    "dispatch_uncertain",
                );
            }
            let expected = match compression::parse_decoded_length(response.headers()) {
                Ok(length) => length,
                Err(error) => {
                    return phased_resource_unavailable_response(
                        &call.route.name,
                        error.to_string(),
                        "dispatch_uncertain",
                    );
                }
            };
            if !call.stream && !expected.is_some_and(|length| length <= call.route.max_payload_size)
            {
                return phased_resource_unavailable_response(
                    &call.route.name,
                    "invalid decoded response length",
                    "dispatch_uncertain",
                );
            }
            if call.stream && expected.is_some() {
                return phased_resource_unavailable_response(
                    &call.route.name,
                    "unexpected decoded stream length",
                    "dispatch_uncertain",
                );
            }
            let (mut parts, body) = response.into_parts();
            parts.headers.remove(header::CONTENT_ENCODING);
            parts.headers.remove(DECODED_LENGTH_HEADER);
            parts.headers.remove(header::CONTENT_LENGTH);
            if let Some(length) = expected {
                parts.headers.insert(
                    header::CONTENT_LENGTH,
                    header::HeaderValue::from_str(&length.to_string()).expect("length header"),
                );
            }
            let body = match compression::decode_body(body, guard, expected, None) {
                Ok(body) => body,
                Err(error) => {
                    return phased_resource_unavailable_response(
                        &call.route.name,
                        error.to_string(),
                        "dispatch_uncertain",
                    );
                }
            };
            let body = if !call.stream && expected == Some(0) {
                match super::router::drain_empty_body(body).await {
                    Ok(()) => Body::empty(),
                    Err(error) => {
                        return phased_resource_unavailable_response(
                            &call.route.name,
                            error.to_string(),
                            "dispatch_uncertain",
                        );
                    }
                }
            } else {
                body
            };
            response = Response::from_parts(parts, body);
            compressed_stream = call.stream;
        }
    }
    let hold = Arc::new(ForwardHold {
        _permit: permit,
        _tracked: state.forwarding.track_body(),
    });
    let download = download.into_reusable_window();
    if let Some(stream) = stream
        && response.status() == StatusCode::OK
    {
        return stream_response(
            client,
            call.route,
            stream,
            response,
            download,
            hold,
            compressed_stream,
        );
    }
    let status = response.status();
    let length = match content_length_from_headers(response.headers()) {
        Ok(length) => length,
        Err(error) => {
            return phased_resource_unavailable_response(
                &call.route.name,
                error,
                "dispatch_uncertain",
            );
        }
    };
    let headers = response_headers(response.headers());
    let body = windowed_body(response.into_body(), length, download, Some(hold), None);
    let mut response = (status, body).into_response();
    *response.headers_mut() = headers;
    response
}

struct ForwardHold {
    _permit: OperationPermit,
    _tracked: TaskTrackerToken,
}

struct ForwardChunk<T> {
    chunk: T,
    _hold: Option<Arc<ForwardHold>>,
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for ForwardChunk<T> {
    fn as_ref(&self) -> &[u8] {
        self.chunk.as_ref()
    }
}

#[derive(Debug)]
struct Reader {
    body: BodyDataStream,
    pending: Bytes,
}

impl Reader {
    fn new(body: Body) -> Self {
        Self {
            body: body.into_data_stream(),
            pending: Bytes::new(),
        }
    }

    async fn fill(&mut self, idle_timeout: Option<Duration>) -> io::Result<bool> {
        if self.pending.is_empty() {
            self.pending = Bytes::new();
            let Some(chunk) = next_body_chunk(&mut self.body, idle_timeout).await? else {
                return Ok(false);
            };
            self.pending = chunk;
        }
        Ok(true)
    }

    async fn read_exact(&mut self, mut output: &mut [u8]) -> io::Result<()> {
        while !output.is_empty() {
            if !self.fill(None).await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "origin ended within an HTTP stream record",
                ));
            }
            let (prefix, remainder) = output.split_at_mut(output.len().min(self.pending.len()));
            prefix.copy_from_slice(&self.pending[..prefix.len()]);
            self.pending.advance(prefix.len());
            output = remainder;
        }
        Ok(())
    }
}

fn windowed_body(
    body: Body,
    remaining: Option<u64>,
    window: ReusableWindow,
    hold: Option<Arc<ForwardHold>>,
    idle_timeout: Option<Duration>,
) -> Body {
    Body::from_stream(futures::stream::try_unfold(
        (Reader::new(body), remaining, window, hold),
        move |(mut source, mut remaining, window, hold)| async move {
            if idle_timeout.is_some() && remaining == Some(0) {
                return Ok(None);
            }
            if !source.fill(idle_timeout).await? {
                if remaining.is_some_and(|len| len != 0) {
                    return Err(io::Error::other("relay body ended before Content-Length"));
                }
                return Ok(None);
            }
            if remaining.is_some_and(|len| (source.pending.len() as u64) > len) {
                return Err(io::Error::other("relay body exceeds Content-Length"));
            }
            let size = (source.pending.len() as u64).min(window.capacity());
            let slice = window.reserve(size).await.map_err(io::Error::other)?;
            let chunk = slice.into_buffer(source.pending[..size as usize].to_vec());
            source.pending.advance(size as usize);
            if let Some(remaining) = &mut remaining {
                *remaining -= size;
            }
            let bytes = Bytes::from_owner(ForwardChunk {
                chunk,
                _hold: hold.clone(),
            });
            Ok(Some((bytes, (source, remaining, window, hold))))
        },
    ))
}

struct StreamRegistration {
    state: Arc<RelayState>,
    token: String,
    control: Arc<StreamCancellation>,
}

impl StreamRegistration {
    fn new(state: Arc<RelayState>) -> Result<Self, getrandom::Error> {
        let (token, control) = state.forwarding.register_stream()?;
        Ok(Self {
            state,
            token,
            control,
        })
    }
}

impl Drop for StreamRegistration {
    fn drop(&mut self) {
        self.state.forwarding.remove_stream(&self.token);
    }
}

fn stream_response(
    client: Arc<PeerHttpClient>,
    route: RouteEntry,
    stream: StreamRegistration,
    response: Response,
    download: ReusableWindow,
    hold: Arc<ForwardHold>,
    compressed: bool,
) -> Response {
    let headers = response.headers();
    let token = single_header(headers, CALL_TOKEN_HEADER).filter(|token| valid_token(token));
    let Some(remote_token) =
        token.filter(|_| single_header(headers, "content-type") == Some(stream_wire::MEDIA_TYPE))
    else {
        return phased_resource_unavailable_response(
            &route.name,
            "invalid origin server-stream response headers",
            "dispatch_uncertain",
        );
    };
    let remote_token = remote_token.to_owned();
    let token = stream.token.clone();
    let reader = Reader::new(response.into_body());
    let (abandon, abandoned) = oneshot::channel();
    let finished = CancellationToken::new();
    let state = stream.state.clone();
    let body = StreamBody {
        reader: Some(reader),
        abandon: Some(abandon),
        finished: finished.clone(),
        control: stream.control.clone(),
        window: download,
        hold: hold.clone(),
        pending_data: None,
        item_remaining: 0,
        record_remaining: 0,
        complete_items: 0,
        max_payload_size: route.max_payload_size,
        compressed,
    };
    state.forwarding.spawn_driver(async move {
        let cancellation = async {
            let first = stream.control.requested().await;
            // DELETE is idempotent for this exact peer and token. Keep
            // submitting cancellation if the control lane fails transiently.
            retry_peer_cancellation(&client, &route.address, &remote_token, first).await;
            if first == CancelCause::Lifecycle {
                stream.control.wait_consumer_requested().await;
                retry_peer_cancellation(
                    &client,
                    &route.address,
                    &remote_token,
                    CancelCause::Consumer,
                )
                .await;
            }
        };
        let response_ended = async {
            let drain = async {
                if let Ok(mut reader) = abandoned.await {
                    // Release any buffered decoded slice back to the decoder's
                    // reusable window before pulling the remainder of the body.
                    reader.pending = Bytes::new();
                    // Keep observing the original response independently of
                    // cancellation acknowledgements on the control lane.
                    while let Some(Ok(chunk)) = reader.body.next().await {
                        drop(chunk);
                        tokio::task::yield_now().await;
                    }
                }
            };
            tokio::select! {
                _ = finished.cancelled() => {}
                _ = drain => {}
            }
        };
        tokio::pin!(response_ended);
        tokio::select! {
            _ = &mut response_ended => {}
            _ = cancellation => response_ended.await,
        }
        drop(stream);
        drop(hold);
    });
    let body = Body::from_stream(futures::stream::unfold(body, |mut body| async move {
        if body.finished.is_cancelled() {
            return None;
        }
        let bytes = match body.next().await {
            Ok(bytes) => bytes,
            Err(error) => {
                body.finish();
                let error = C2Error::new(ErrorCode::ResourceUnavailable, error.to_string())
                    .with_details([("dispatch_phase".into(), "dispatch_uncertain".into())].into());
                Bytes::from(
                    stream_wire::encode_failure(&error).expect("bounded relay stream failure"),
                )
            }
        };
        let bytes = Bytes::from_owner(ForwardChunk {
            chunk: bytes,
            _hold: Some(body.hold.clone()),
        });
        Some((Ok::<_, Infallible>(bytes), body))
    }));
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE.as_str(),
                stream_wire::MEDIA_TYPE.to_string(),
            ),
            (CALL_TOKEN_HEADER, token),
        ],
        body,
    )
        .into_response()
}

struct StreamBody {
    reader: Option<Reader>,
    abandon: Option<oneshot::Sender<Reader>>,
    finished: CancellationToken,
    control: Arc<StreamCancellation>,
    window: ReusableWindow,
    hold: Arc<ForwardHold>,
    pending_data: Option<Bytes>,
    item_remaining: u64,
    record_remaining: u64,
    complete_items: u64,
    max_payload_size: u64,
    compressed: bool,
}

impl StreamBody {
    fn finish(&mut self) {
        self.finished.cancel();
        self.reader.take();
    }

    async fn next(&mut self) -> io::Result<Bytes> {
        use HttpStreamRecordKind::*;
        if let Some(data) = self.pending_data.take() {
            return Ok(data);
        }
        let reader = self
            .reader
            .as_mut()
            .expect("active origin stream has a reader");
        if self.record_remaining == 0 {
            let mut header = [0; stream_wire::RECORD_HEADER_LEN];
            reader.read_exact(&mut header).await?;
            let (kind, length) = stream_wire::decode_header(header).map_err(io::Error::other)?;
            match kind {
                ItemBegin => {
                    if self.item_remaining != 0 {
                        return Err(io::Error::other(
                            "origin started a new item before finishing the previous item",
                        ));
                    }
                    let mut payload = [0; 8];
                    reader.read_exact(&mut payload).await?;
                    self.item_remaining = stream_wire::decode_item_begin(payload);
                    if self.item_remaining > self.max_payload_size {
                        return Err(io::Error::other(
                            "origin stream item exceeds route payload limit",
                        ));
                    }
                    if self.item_remaining == 0 {
                        self.complete_items += 1;
                    }
                    return Ok(Bytes::from_owner(stream_wire::encode_item_begin(
                        self.item_remaining,
                    )));
                }
                ItemData => {
                    if length > self.item_remaining {
                        return Err(io::Error::other(
                            "origin item data exceeds its announced length",
                        ));
                    }
                    self.record_remaining = length;
                }
                CallEnd | Failure => {
                    // An origin's terminal uses the IPC inline error bound.
                    // Read it whole so even a mid-terminal transport failure
                    // can be represented by a complete FAILURE downstream.
                    if length > c2_config::MAX_RPC_FRAME_BYTES {
                        return Err(io::Error::other(
                            "origin stream terminal exceeds the IPC frame limit",
                        ));
                    }
                    let mut terminal = header.to_vec();
                    terminal.resize(stream_wire::RECORD_HEADER_LEN + length as usize, 0);
                    let payload = &mut terminal[stream_wire::RECORD_HEADER_LEN..];
                    reader.read_exact(payload).await?;
                    if kind == CallEnd {
                        let terminal =
                            stream_wire::decode_terminal(payload).map_err(io::Error::other)?;
                        if self.item_remaining != 0 && terminal.status != HttpStreamStatus::Failed
                            || terminal.status == HttpStreamStatus::NotExecuted
                                && self.complete_items != 0
                            || terminal.complete_items.is_some_and(|count| {
                                count < self.complete_items
                                    || (!self.control.is_consumer_requested()
                                        && count != self.complete_items)
                            })
                        {
                            return Err(io::Error::other(
                                "origin stream terminal conflicts with forwarded items",
                            ));
                        }
                    } else {
                        stream_wire::decode_failure(payload).map_err(io::Error::other)?;
                    }
                    if self.compressed && reader.fill(None).await? {
                        return Err(io::Error::other("bytes after origin stream terminal"));
                    }
                    self.finish();
                    return Ok(Bytes::from(terminal));
                }
            }
        }
        // Do not emit a DATA header before its corresponding bytes are owned.
        // A lost peer can then end the downstream at a valid record boundary.
        let size = self.record_remaining.min(self.window.capacity());
        let slice = self.window.reserve(size).await.map_err(io::Error::other)?;
        let mut data = vec![0; size as usize];
        reader.read_exact(&mut data).await?;
        self.record_remaining -= size;
        self.item_remaining -= size;
        if self.item_remaining == 0 {
            self.complete_items += 1;
        }
        self.pending_data = Some(Bytes::from_owner(slice.into_buffer(data)));
        Ok(Bytes::from_owner(stream_wire::encode_header(
            ItemData, size,
        )))
    }
}

impl Drop for StreamBody {
    fn drop(&mut self) {
        if !self.finished.is_cancelled() {
            self.control.cancel(CancelCause::Consumer);
            if let (Some(abandon), Some(mut reader)) = (self.abandon.take(), self.reader.take()) {
                reader.pending = Bytes::new();
                let _ = abandon.send(reader);
            }
        }
    }
}

#[cfg(test)]
mod tests;
