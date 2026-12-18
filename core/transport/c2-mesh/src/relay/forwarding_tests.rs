//! Actual HTTP/1 disconnects against Axum and a shared live IPC connection.
//! No cancellation is injected into IPC: a disconnected HTTP waiter must leave
//! the native transaction, request owner and response disposal alive.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::relay::RelayConfig;
use axum::http::StatusCode;
use c2_config::{CallMetadata, DomainLimits, LocalEndpointContext};
use c2_ipc::{IpcClient, RouteBinding};
use c2_mem::DomainBudget;
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, RouteBuildSpec, SchedulerLimits, Server,
    ServerIdentity, ServerIpcConfig,
};
use futures::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use super::router::build_local_router;
use super::state::RelayState;
use super::test_support::{NoopDisseminator, TEST_ABI_HASH, TEST_SIGNATURE_HASH};
use super::types::RouteEntry;

const INPUT_LEN: usize = 8192;
const CHUNKED_INPUT_LEN: usize = c2_config::CHUNK_SIZE as usize + INPUT_LEN;
const FILE_REPLY_LEN: usize = 2 * c2_config::CHUNK_SIZE as usize;
const STEP: Duration = Duration::from_secs(10);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(STEP, future)
        .await
        .expect("real relay forwarding step exceeded 10s")
}

async fn eventually(mut condition: impl FnMut() -> bool) {
    bounded(async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

fn unique_id() -> String {
    format!(
        "rf_{}_{}_{:x}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Carrier {
    Inline,
    Buddy,
    Dedicated,
    File,
    Chunked,
}

fn copy_window(carrier: Carrier) -> u64 {
    if carrier == Carrier::Inline {
        16 * 1024
    } else {
        4096
    }
}

// Leave room for both copy windows and any SHM backing the carrier needs.
fn forwarding_budget(carrier: Carrier, input_len: usize) -> u64 {
    input_len as u64 + 2 * copy_window(carrier)
}

fn concurrent_forwarding_budget(input_len: usize) -> u64 {
    let copy_cap = c2_config::REMOTE_PAYLOAD_CHUNK_SIZE.min(c2_config::CHUNK_SIZE);
    2 * (input_len as u64 + input_len.min(copy_cap as usize) as u64 + copy_cap)
}

// Unknown-length preparation retains received bytes before choosing its windows.
fn fair_share_window(budget: u64, input: u64, retained: u64) -> (u64, u64) {
    let copy_cap = c2_config::REMOTE_PAYLOAD_CHUNK_SIZE.min(c2_config::CHUNK_SIZE);
    let upload_cap = input.min(copy_cap);
    let upload_min = u64::from(upload_cap != 0);
    let avail = budget - retained;
    let max_window = upload_cap.saturating_add(copy_cap).min(avail);
    let window = if avail >= max_window.saturating_mul(2) {
        max_window
    } else {
        (avail / 2).clamp(upload_min + 1, max_window)
    };
    let upload = if upload_min == 0 {
        0
    } else {
        upload_cap
            .min(
                (window / 2)
                    .max(upload_min)
                    .max(window.saturating_sub(copy_cap)),
            )
            .min(window - 1)
    };
    (upload, window - upload)
}

fn initial_forwarding_charge(budget: u64, input: u64) -> u64 {
    let (upload, download) = fair_share_window(budget, input, input);
    input + upload + download
}

fn download_window(carrier: Carrier, input_len: usize) -> u64 {
    fair_share_window(forwarding_budget(carrier, input_len), input_len as u64, 0).1
}

// A domain sized so the derived response pool keeps its buddy tiers (pooled
// SHM replies) or drops below the minimum buddy segment (dedicated replies).
fn server_budget(carrier: Carrier) -> DomainBudget {
    let memory_budget_bytes = match carrier {
        Carrier::Buddy => 1024 * 1024,
        Carrier::Dedicated => 224 * 1024,
        Carrier::File => 64 * 1024,
        Carrier::Chunked => 512 * 1024,
        Carrier::Inline => return DomainBudget::from_limits(&DomainLimits::default()),
    };
    DomainBudget::from_limits(&DomainLimits {
        memory_budget_bytes,
        file_spill_budget_bytes: 0,
        max_outstanding_calls: 64,
    })
}

struct Probe {
    carrier: Carrier,
    input_len: usize,
    calls: [AtomicUsize; 3],
    entered: [Notify; 2],
    release: [parking_lot::Mutex<Option<std::sync::mpsc::Receiver<()>>>; 2],
    response_kind: AtomicUsize,
    response_pool: parking_lot::Mutex<Option<Arc<c2_server::ResponsePool>>>,
}

impl CrmCallback for Probe {
    fn invoke(
        &self,
        _: &str,
        method: u16,
        input: Vec<u8>,
        response_pool: Arc<c2_server::ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        assert_eq!(input, vec![7; self.input_len]);
        self.calls[method as usize].fetch_add(1, Ordering::SeqCst);
        if method < 2 {
            self.entered[method as usize].notify_one();
            if let Some(release) = self.release[method as usize].lock().take() {
                release
                    .recv_timeout(STEP)
                    .map_err(|e| CrmError::InternalError(e.to_string()))?;
            }
        }
        if method != 1 || matches!(self.carrier, Carrier::Inline | Carrier::Chunked) {
            return Ok(ResponseMeta::Inline(vec![method as u8; 32]));
        }
        if self.carrier == Carrier::File {
            return Ok(ResponseMeta::Inline(vec![1; FILE_REPLY_LEN]));
        }
        *self.response_pool.lock() = Some(response_pool.clone());
        let prepared =
            c2_server::response::try_prepare_shm_response(&response_pool, 1, INPUT_LEN, |output| {
                output.fill(1);
                Ok(())
            })
            .map_err(CrmError::InternalError)?
            .expect("selected SHM response carrier must actually allocate");
        self.response_kind.store(
            if prepared.is_dedicated() { 3 } else { 2 },
            Ordering::SeqCst,
        );
        Ok(ResponseMeta::ShmAlloc(prepared))
    }
}

// Test client framing, independent of transport EOF: an early rejection may
// close with unread request bytes. Never accept a reset or EOF before a complete
// bounded response, and never consume EOF after its declared message boundary.
const MAX_REPLY: usize = 64 * 1024;

fn invalid_reply(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

async fn append_reply<R: tokio::io::AsyncRead + Unpin>(
    source: &mut R,
    reply: &mut Vec<u8>,
    count: usize,
) -> std::io::Result<()> {
    let end = reply
        .len()
        .checked_add(count)
        .filter(|end| *end <= MAX_REPLY)
        .ok_or_else(|| invalid_reply("response exceeds test client framing limit"))?;
    while reply.len() < end {
        let mut chunk = [0; 4096];
        let limit = (end - reply.len()).min(chunk.len());
        let size = source.read(&mut chunk[..limit]).await.map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "incomplete response after {} actual bytes: {error}; received={:?}",
                    reply.len(),
                    String::from_utf8_lossy(reply)
                ),
            )
        })?;
        if size == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete HTTP response",
            ));
        }
        reply.extend_from_slice(&chunk[..size]);
    }
    Ok(())
}

async fn reply_line<R: tokio::io::AsyncRead + Unpin>(
    source: &mut R,
    reply: &mut Vec<u8>,
) -> std::io::Result<Vec<u8>> {
    let start = reply.len();
    loop {
        append_reply(source, reply, 1).await?;
        if reply[start..].ends_with(b"\r\n") {
            return Ok(reply[start..reply.len() - 2].to_vec());
        }
        if reply.len() - start > 16 * 1024 {
            return Err(invalid_reply("oversized HTTP line"));
        }
    }
}

fn reply_header(line: &[u8]) -> std::io::Result<(&str, &str)> {
    let line = std::str::from_utf8(line).map_err(|_| invalid_reply("non-ASCII HTTP header"))?;
    let (name, value) = line
        .split_once(':')
        .ok_or_else(|| invalid_reply("malformed HTTP header"))?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        || !value.bytes().all(|b| b == b'\t' || (32..=126).contains(&b))
    {
        return Err(invalid_reply("invalid HTTP header bytes"));
    }
    Ok((name, value.trim()))
}

async fn read_framed_reply<R: tokio::io::AsyncRead + Unpin>(
    source: &mut R,
) -> std::io::Result<Vec<u8>> {
    let mut reply = Vec::new();
    let status = reply_line(source, &mut reply).await?;
    let status = std::str::from_utf8(&status).map_err(|_| invalid_reply("invalid status line"))?;
    let fields: Vec<_> = status.splitn(3, ' ').collect();
    if fields.len() != 3
        || fields[0] != "HTTP/1.1"
        || fields[1].len() != 3
        || !fields[1].bytes().all(|b| b.is_ascii_digit())
        || !(200..600).contains(&fields[1].parse::<u16>().unwrap())
    {
        return Err(invalid_reply("unsupported HTTP response status"));
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        let line = reply_line(source, &mut reply).await?;
        if reply.len() > 16 * 1024 {
            return Err(invalid_reply("oversized response headers"));
        }
        if line.is_empty() {
            break;
        }
        let (name, value) = reply_header(&line)?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid_reply("invalid or duplicate Content-Length"));
            }
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| invalid_reply("Content-Length overflow"))?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(invalid_reply("unsupported or duplicate Transfer-Encoding"));
            }
            chunked = true;
        }
    }
    if chunked && length.is_some() {
        return Err(invalid_reply("ambiguous response framing"));
    }
    if let Some(length) = length {
        append_reply(source, &mut reply, length).await?;
    } else if chunked {
        loop {
            let line = reply_line(source, &mut reply).await?;
            if line.is_empty() || !line.iter().all(u8::is_ascii_hexdigit) {
                return Err(invalid_reply("invalid or unsupported chunk size"));
            }
            let size = usize::from_str_radix(std::str::from_utf8(&line).unwrap(), 16)
                .map_err(|_| invalid_reply("chunk size overflow"))?;
            if size == 0 {
                loop {
                    let trailer = reply_line(source, &mut reply).await?;
                    if trailer.is_empty() {
                        break;
                    }
                    let (name, _) = reply_header(&trailer)?;
                    if name.eq_ignore_ascii_case("content-length")
                        || name.eq_ignore_ascii_case("transfer-encoding")
                    {
                        return Err(invalid_reply("framing header in trailer"));
                    }
                }
                break;
            }
            append_reply(source, &mut reply, size).await?;
            let line = reply_line(source, &mut reply).await?;
            if !line.is_empty() {
                return Err(invalid_reply("missing chunk terminator"));
            }
        }
    } else {
        return Err(invalid_reply("response lacks explicit framing"));
    }
    Ok(reply)
}

fn request_head(socket: std::net::SocketAddr, method: &str, framing: &str) -> String {
    format!(
        "POST /_c2/calls/call?route=grid&method={method} HTTP/1.1\r\nHost: {socket}\r\n{framing}\r\nConnection: close\r\nx-c2-expected-crm-ns: test.echo\r\nx-c2-expected-crm-name: Echo\r\nx-c2-expected-crm-ver: 0.1.0\r\nx-c2-expected-abi-hash: {TEST_ABI_HASH}\r\nx-c2-expected-signature-hash: {TEST_SIGNATURE_HASH}\r\n\r\n"
    )
}

async fn request_capacity_rejection(socket: std::net::SocketAddr, input_len: usize) -> Vec<u8> {
    let mut connection = bounded(tokio::net::TcpStream::connect(socket))
        .await
        .unwrap();
    // Capacity is decided from headers before Body is polled. An eager,
    // separately written upload can race Hyper closing an unread H1 body and
    // lose the response to a TCP reset. Use the real H1 continue handshake:
    // Declare a positive body, then wait for the server's response.
    // This rejection-only helper requires a complete final response; a 100,
    // reset, EOF or timeout remains a failure, never an excuse to retry.
    let head = request_head(
        socket,
        "ping",
        &format!("Content-Length: {input_len}\r\nExpect: 100-continue"),
    );
    bounded(connection.write_all(head.as_bytes()))
        .await
        .unwrap();
    bounded(read_framed_reply(&mut connection)).await.unwrap()
}

// Exercise production header-only capacity rejection through Axum/Hyper over
// real TCP, without an IPC listener. Both operation and byte exhaustion must
// respond before requesting any upload; the disconnect cases below still own
// the real shared IPC, callback counts, carriers and drain/stop proof.
#[tokio::test]
async fn h1_capacity_rejection_precedes_continue_and_upload() {
    capacity_rejection_case(CapacityRequest::Continue).await;
}

#[tokio::test]
async fn capacity_rejection_does_not_poll_body() {
    capacity_rejection_case(CapacityRequest::Direct).await;
}

#[tokio::test]
async fn controlled_eager_http_receives_production_capacity_rejection() {
    capacity_rejection_case(CapacityRequest::ControlledEager).await;
}

#[tokio::test]
async fn eager_capacity_rejection_consumes_declared_body_without_admission() {
    capacity_rejection_case(CapacityRequest::DirectEager).await;
}

#[tokio::test]
async fn capacity_freed_during_rejected_body_cleanup_does_not_readmit() {
    capacity_rejection_case(CapacityRequest::DirectEagerRelease).await;
}

mod early_rejection {
    use super::*;
    use axum::body::{Body, HttpBody};
    use axum::http::Request;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct Case {
        path: &'static str,
        replace: Option<(&'static str, &'static str)>,
        status: u16,
        error: &'static str,
    }

    fn cases() -> Vec<Case> {
        let mut cases = vec![
            Case {
                path: "/_c2/calls/call?route=grid&method=ping",
                replace: Some(("x-c2-expected-crm-ns: test.echo\r\n", "")),
                status: 400,
                error: "InvalidCrmTag",
            },
            Case {
                path: "/_c2/calls/call?route=grid&method=ping",
                replace: Some((TEST_ABI_HASH, "invalid-hash")),
                status: 400,
                error: "InvalidCrmTag",
            },
            Case {
                path: "/_c2/calls/call?route=missing&method=ping",
                replace: None,
                status: 404,
                error: "ResourceNotFound",
            },
            Case {
                path: "/_c2/calls/call?route=grid&method=ping",
                replace: Some((
                    "x-c2-expected-crm-name: Echo",
                    "x-c2-expected-crm-name: Other",
                )),
                status: 409,
                error: "ContractMismatch",
            },
            Case {
                path: "/_c2/calls/call?route=grid&method=ping",
                replace: None,
                status: 413,
                error: "PayloadTooLarge",
            },
        ];
        for path in [
            "/_register",
            "/_unregister",
            "/_admin/unregister",
            "/_peer/announce",
            "/_peer/join",
            "/_peer/heartbeat",
            "/_peer/leave",
            "/_peer/digest",
        ] {
            for replace in [None, Some(("Content-Type: text/plain\r\n", ""))] {
                cases.push(Case {
                    path,
                    replace,
                    status: 415,
                    error: "application/json",
                });
            }
        }
        cases
    }

    // The barrier belongs only to this HTTP test. Preserve Incoming's size hint,
    // trailers and EOF; signal the first attempted poll before allowing it.
    struct PollBarrier {
        body: Body,
        entered: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
        frames: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
    }

    impl HttpBody for PollBarrier {
        type Data = bytes::Bytes;
        type Error = axum::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            if let Some(release) = self.release.as_mut() {
                if Pin::new(release).poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.release = None;
            }
            let result = Pin::new(&mut self.body).poll_frame(cx);
            if let Poll::Ready(Some(Ok(frame))) = &result {
                self.frames.fetch_add(1, Ordering::SeqCst);
                if let Some(data) = frame.data_ref() {
                    self.bytes.fetch_add(data.len(), Ordering::SeqCst);
                }
            }
            result
        }

        fn size_hint(&self) -> http_body::SizeHint {
            self.body.size_hint()
        }
        fn is_end_stream(&self) -> bool {
            self.body.is_end_stream()
        }
    }

    struct Listener {
        state: Arc<RelayState>,
        socket: std::net::SocketAddr,
        entered: oneshot::Receiver<()>,
        release: Option<oneshot::Sender<()>>,
        frames: Arc<AtomicUsize>,
        bytes: Arc<AtomicUsize>,
        stop: oneshot::Sender<()>,
        task: JoinHandle<std::io::Result<()>>,
        _root: tempfile::TempDir,
    }

    impl Listener {
        async fn start() -> Self {
            let root = tempfile::tempdir().unwrap();
            #[cfg(unix)]
            let context = LocalEndpointContext::with_unix_root(root.path()).unwrap();
            #[cfg(windows)]
            let context = LocalEndpointContext::default_for_platform().unwrap();
            let state = Arc::new(RelayState::new_with_context(
                Arc::new(RelayConfig {
                    relay_id: "early-rejection".into(),
                    ..RelayConfig::default()
                }),
                Arc::new(NoopDisseminator),
                context,
            ));
            state.with_route_table_mut(|table| {
                assert!(table.register_route(RouteEntry {
                    name: "grid".into(),
                    relay_id: "early-rejection".into(),
                    address: crate::relay::types::PeerAddress::http("http://127.0.0.1:9"),
                    server_id: Some("never-acquired".into()),
                    server_instance_id: Some("never-acquired-instance".into()),
                    ipc_address: Some("ipc://never-acquired".into()),
                    crm_ns: "test.echo".into(),
                    crm_name: "Echo".into(),
                    crm_ver: "0.1.0".into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    max_payload_size: 3,
                    route_uid: Some("early-route".into()),
                    locality: super::super::types::Locality::Local,
                    registered_at: 1.0,
                }))
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let socket = listener.local_addr().unwrap();
            let (entered_tx, entered) = oneshot::channel();
            let (release, release_rx) = oneshot::channel();
            let barrier = Arc::new(parking_lot::Mutex::new(Some((entered_tx, release_rx))));
            let frames = Arc::new(AtomicUsize::new(0));
            let bytes = Arc::new(AtomicUsize::new(0));
            let counted_frames = frames.clone();
            let counted_bytes = bytes.clone();
            let app = build_local_router(state.clone()).layer(axum::middleware::from_fn(
                move |request: Request<Body>, next: axum::middleware::Next| {
                    let (entered, release) = barrier.lock().take().unwrap();
                    let request = request.map(|body| {
                        Body::new(PollBarrier {
                            body,
                            entered: Some(entered),
                            release: Some(release),
                            frames: counted_frames.clone(),
                            bytes: counted_bytes.clone(),
                        })
                    });
                    async move { next.run(request).await }
                },
            ));
            let (stop, stopped) = oneshot::channel();
            let task = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = stopped.await;
                    })
                    .await
            });
            Self {
                state,
                socket,
                entered,
                release: Some(release),
                frames,
                bytes,
                stop,
                task,
                _root: root,
            }
        }

        fn head(&self, case: &Case, framing: &str) -> String {
            let head = request_head(self.socket, "ping", framing)
                .replacen("/_c2/calls/call?route=grid&method=ping", case.path, 1)
                .replace(
                    "Connection: close",
                    "Connection: close\r\nContent-Type: text/plain",
                );
            match case.replace {
                Some((from, to)) => head.replace(from, to),
                None => head,
            }
        }

        async fn stop(self) {
            self.state.forwarding.close();
            bounded(self.state.forwarding.drain()).await;
            bounded(self.state.clients.shutdown()).await;
            let _ = self.stop.send(());
            bounded(self.task).await.unwrap().unwrap();
        }
    }

    fn assert_reply(case: &Case, reply: &[u8]) {
        assert!(
            reply.starts_with(format!("HTTP/1.1 {} ", case.status).as_bytes()),
            "{}: {}",
            case.path,
            String::from_utf8_lossy(reply)
        );
        assert!(
            reply
                .windows(case.error.len())
                .any(|part| part == case.error.as_bytes()),
            "{}: {}",
            case.path,
            String::from_utf8_lossy(reply)
        );
    }

    #[tokio::test]
    async fn every_early_rejection_drains_declared_body_before_reply_and_clean_eof() {
        for case in cases() {
            let mut server = Listener::start().await;
            let result = AssertUnwindSafe(async {
                let mut stream = bounded(tokio::net::TcpStream::connect(server.socket)).await.unwrap();
                bounded(stream.write_all(server.head(&case, "Content-Length: 4").as_bytes())).await.unwrap();
                bounded(stream.write_all(b"a")).await.unwrap();
                bounded(async {
                    tokio::select! {
                        entered = &mut server.entered => entered.expect("unread request was dropped before cleanup"),
                        reply = read_framed_reply(&mut stream) => panic!("{}: refusal arrived before declared-body cleanup: {reply:?}", case.path),
                    }
                }).await;
                assert_eq!(server.state.forwarding.snapshot().used_operations, 0);
                bounded(stream.write_all(b"bcd")).await.unwrap();
                server.release.take().unwrap().send(()).unwrap();
                let reply = bounded(read_framed_reply(&mut stream)).await.unwrap();
                assert_reply(&case, &reply);
                assert_eq!(server.bytes.load(Ordering::SeqCst), 4);
                assert_eq!(bounded(stream.read(&mut [0])).await.unwrap(), 0, "reset after a refusal is a failure");
                assert_eq!(server.state.forwarding.snapshot().used_operations, 0);
                assert_eq!(server.state.forwarding.budget().clone().snapshot().memory.used_bytes, 0);
            }).catch_unwind().await;
            server.stop().await;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        }
    }

    #[tokio::test]
    async fn every_early_rejection_with_expect_never_polls_incoming_or_sends_continue() {
        for case in cases() {
            let mut server = Listener::start().await;
            let result = AssertUnwindSafe(async {
                let mut stream = bounded(tokio::net::TcpStream::connect(server.socket))
                    .await
                    .unwrap();
                bounded(
                    stream.write_all(
                        server
                            .head(&case, "Content-Length: 4\r\nExpect: 100-continue")
                            .as_bytes(),
                    ),
                )
                .await
                .unwrap();
                let reply = bounded(read_framed_reply(&mut stream)).await.unwrap();
                assert_reply(&case, &reply); // The framing reader rejects every 1xx.
                assert!(matches!(
                    server.entered.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty | oneshot::error::TryRecvError::Closed)
                ));
                assert_eq!(server.frames.load(Ordering::SeqCst), 0);
                assert_eq!(bounded(stream.read(&mut [0])).await.unwrap(), 0);
            })
            .catch_unwind()
            .await;
            server.stop().await;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        }
    }

    #[tokio::test]
    async fn unknown_length_early_rejections_never_poll_incoming() {
        for case in cases().into_iter().filter(|case| case.status != 413) {
            let mut server = Listener::start().await;
            let result = AssertUnwindSafe(async {
                let mut stream = bounded(tokio::net::TcpStream::connect(server.socket))
                    .await
                    .unwrap();
                bounded(
                    stream.write_all(server.head(&case, "Transfer-Encoding: chunked").as_bytes()),
                )
                .await
                .unwrap();
                assert_reply(
                    &case,
                    &bounded(read_framed_reply(&mut stream)).await.unwrap(),
                );
                assert!(matches!(
                    server.entered.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed | oneshot::error::TryRecvError::Empty)
                ));
                assert_eq!(server.frames.load(Ordering::SeqCst), 0);
            })
            .catch_unwind()
            .await;
            server.stop().await;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        }
    }

    #[tokio::test]
    async fn json_rejection_after_reading_does_not_restart_body_cleanup() {
        use tower::ServiceExt;
        let server = Listener::start().await;
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let body = Body::from_stream(futures::stream::poll_fn(move |_| {
            Poll::Ready(match observed.fetch_add(1, Ordering::SeqCst) {
                0 => Some(Ok(bytes::Bytes::from_static(b"{"))),
                1 => Some(Err(std::io::Error::other("actual source failure"))),
                _ => panic!("a partially read failure must not be read again"),
            })
        }));
        let result = AssertUnwindSafe(async {
            let response = build_local_router(server.state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_register")
                        .header("content-type", "application/json")
                        .header("content-length", 4)
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(polls.load(Ordering::SeqCst), 2);
            assert!(
                String::from_utf8(
                    axum::body::to_bytes(response.into_body(), MAX_REPLY)
                        .await
                        .unwrap()
                        .to_vec()
                )
                .unwrap()
                .contains("actual source failure")
            );
        })
        .catch_unwind()
        .await;
        server.stop().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn incomplete_rejected_upload_keeps_original_error_after_drain_deadline() {
        for case in [cases().remove(2), cases().remove(8), cases().remove(9)] {
            let mut server = Listener::start().await;
            let result = AssertUnwindSafe(async {
                let mut stream = bounded(tokio::net::TcpStream::connect(server.socket))
                    .await
                    .unwrap();
                let started = tokio::time::Instant::now();
                bounded(stream.write_all(server.head(&case, "Content-Length: 4").as_bytes()))
                    .await
                    .unwrap();
                bounded(stream.write_all(b"a")).await.unwrap();
                bounded(&mut server.entered).await.unwrap();
                server.release.take().unwrap().send(()).unwrap();
                let reply = bounded(read_framed_reply(&mut stream)).await.unwrap();
                assert_reply(&case, &reply);
                assert!(started.elapsed() >= Duration::from_secs(2));
                assert_eq!(server.bytes.load(Ordering::SeqCst), 1);
            })
            .catch_unwind()
            .await;
            server.stop().await;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CapacityRequest {
    Continue,
    ControlledEager,
    Direct,
    DirectEager,
    DirectEagerRelease,
}

async fn capacity_rejection_case(kind: CapacityRequest) {
    let network = matches!(
        kind,
        CapacityRequest::Continue | CapacityRequest::ControlledEager
    );
    let input_len = if matches!(
        kind,
        CapacityRequest::ControlledEager
            | CapacityRequest::DirectEager
            | CapacityRequest::DirectEagerRelease
    ) {
        4 * 1024 * 1024
    } else {
        INPUT_LEN
    };
    for operations in [1] {
        let listener = if network {
            Some(
                bounded(tokio::net::TcpListener::bind("127.0.0.1:0"))
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let socket = listener
            .as_ref()
            .map(|listener| listener.local_addr().unwrap())
            .unwrap_or_else(|| "127.0.0.1:9".parse().unwrap());
        let state = Arc::new(RelayState::new_with_budget(
            Arc::new(RelayConfig {
                bind: socket.to_string(),
                relay_id: "capacity-http-test".into(),
                ..RelayConfig::default()
            }),
            Arc::new(NoopDisseminator),
            LocalEndpointContext::default_for_platform().unwrap(),
            DomainBudget::from_limits(&DomainLimits {
                memory_budget_bytes: 1,
                file_spill_budget_bytes: 0,
                max_outstanding_calls: operations,
            }),
            c2_config::IDLE_CONNECTION_TIMEOUT,
        ));
        let entry = RouteEntry {
            name: "grid".into(),
            relay_id: state.config().relay_id.clone(),
            address: crate::relay::types::PeerAddress::http(format!("http://{socket}")),
            server_id: Some("capacity-server".into()),
            server_instance_id: Some("capacity-instance".into()),
            ipc_address: Some("ipc://capacity-must-not-dispatch".into()),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: input_len as u64,
            route_uid: Some("capacity-route".into()),
            locality: super::types::Locality::Local,
            registered_at: 1000.0,
        };
        state.with_route_table_mut(|table| assert!(table.register_route(entry.clone())));
        let (release, released) = oneshot::channel();
        let release = Arc::new(parking_lot::Mutex::new(Some(release)));
        let (stop, stopped) = oneshot::channel();
        let resolves = Arc::new(AtomicUsize::new(0));
        let posts = Arc::new(AtomicUsize::new(0));
        let mut app = build_local_router(state.clone());
        if kind == CapacityRequest::ControlledEager {
            let observed = resolves.clone();
            let observed_posts = posts.clone();
            app = app.layer(axum::middleware::from_fn(
                move |request: axum::http::Request<axum::body::Body>,
                      next: axum::middleware::Next| {
                    let observed = observed.clone();
                    let observed_posts = observed_posts.clone();
                    async move {
                        // This capacity fixture has a deliberately unreachable upstream.
                        // Preparing its HTTP client must not exercise that upstream.
                        if request.uri().path() == "/_probe/grid" {
                            return axum::http::Response::builder()
                                .status(200)
                                .body(axum::body::Body::empty())
                                .unwrap();
                        }
                        assert!(!request.headers().contains_key("expect"));
                        assert!(!request.headers().contains_key("connection"));
                        if request.uri().path() == "/_resolve/grid" {
                            observed.fetch_add(1, Ordering::SeqCst);
                        }
                        if request.method() == axum::http::Method::POST
                            && request.uri().path() == c2_http::CALL_PATH
                        {
                            observed_posts.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ));
        }
        let mut http_task = listener.map(|listener| {
            let app = app.clone();
            tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = stopped.await;
                    })
                    .await
            })
        });
        let eager_client = if kind == CapacityRequest::ControlledEager {
            let expected = c2_contract::ExpectedRouteContract {
                route_name: entry.name.clone(),
                crm_ns: entry.crm_ns.clone(),
                crm_name: entry.crm_name.clone(),
                crm_ver: entry.crm_ver.clone(),
                abi_hash: entry.abi_hash.clone(),
                signature_hash: entry.signature_hash.clone(),
            };
            let config = c2_http::client::RelayAwareClientConfig {
                max_attempts: 3,
                ..Default::default()
            };
            let client = c2_http::client::RelayAwareHttpClient::new(
                entry.address.http_url.as_deref().unwrap(),
                expected,
                &Default::default(),
                config,
            )
            .unwrap()
            .with_http_only();
            Some(
                bounded(tokio::task::spawn_blocking(move || {
                    client
                        .resolve_http_target_with_deadline(c2_config::ConnectDeadline::default())
                        .unwrap();
                    client
                }))
                .await
                .unwrap(),
            )
        } else {
            None
        };
        let pending = state
            .forwarding
            .spawn(|permit, _| async move {
                let _ = released.await;
                drop(permit);
            })
            .unwrap();
        let result = AssertUnwindSafe(async {
            let envelope: serde_json::Value = if kind == CapacityRequest::ControlledEager {
                use c2_http::client::{HttpCallControl, HttpError};
                let client = eager_client.as_ref().unwrap();
                let dispatches = Arc::new(AtomicUsize::new(0));
                let observed = dispatches.clone();
                let control = HttpCallControl::new(
                    || Ok(()),
                    move || {
                        observed.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                );
                // Exercise the actual SDK transport: an eager owned body,
                // no Expect or Connection override, and no hidden POST retry.
                // The selected target was acquired before capacity was spent;
                // both calls must use that target.
                let mut envelope = serde_json::Value::Null;
                for calls in 1..=2 {
                    let error = bounded(client.call_controlled_async(
                        "ping",
                        Arc::new(vec![7; input_len]),
                        &control,
                        &CallMetadata::empty(),
                    ))
                    .await
                    .unwrap_err();
                    assert_eq!(dispatches.load(Ordering::SeqCst), calls);
                    assert_eq!(
                        posts.load(Ordering::SeqCst),
                        calls,
                        "the HTTP client must not hide a POST replay"
                    );
                    // The canonical relay refusal proves this call was not dispatched.
                    assert_eq!(error.phase(), c2_http::client::HttpCallPhase::PreDispatch);
                    let HttpError::ResponseError(status, body) = error.source_error() else {
                        panic!("eager SDK call lost the production capacity response: {error:?}");
                    };
                    assert_eq!(*status, 503);
                    envelope = serde_json::from_slice(body.as_ref()).unwrap();
                    assert_eq!(envelope["code"], 717);
                    assert_eq!(envelope["details"]["dispatch_phase"], "pre_dispatch");
                    assert_eq!(
                        state.forwarding.snapshot().rejected_reservations,
                        calls as u64
                    );
                    assert!(state.local_route("grid").is_some());
                    assert_eq!(
                        resolves.load(Ordering::SeqCst),
                        1,
                        "capacity must not invalidate the resolved route"
                    );
                }
                envelope
            } else if network {
                let reply = request_capacity_rejection(socket, input_len).await;
                assert!(
                    reply.starts_with(b"HTTP/1.1 503 "),
                    "{}",
                    String::from_utf8_lossy(&reply)
                );
                let header_end = reply
                    .windows(4)
                    .position(|part| part == b"\r\n\r\n")
                    .unwrap();
                serde_json::from_slice(&reply[header_end + 4..]).unwrap()
            } else {
                use tower::ServiceExt;
                let mut framing = format!("Content-Length: {input_len}");
                if kind == CapacityRequest::Direct {
                    framing.push_str("\r\nExpect: 100-continue");
                }
                let head = request_head(socket, "ping", &framing);
                let mut request = axum::http::Request::builder()
                    .method("POST")
                    .uri("/_c2/calls/call?route=grid&method=ping");
                for line in head
                    .split("\r\n")
                    .skip(1)
                    .take_while(|line| !line.is_empty())
                {
                    let (name, value) = reply_header(line.as_bytes()).unwrap();
                    request = request.header(name, value);
                }
                let frames = Arc::new(AtomicUsize::new(0));
                let eof = Arc::new(AtomicUsize::new(0));
                let eager = matches!(
                    kind,
                    CapacityRequest::DirectEager | CapacityRequest::DirectEagerRelease
                );
                let body = if eager {
                    let frames = frames.clone();
                    let eof = eof.clone();
                    let release = release.clone();
                    let state = state.clone();
                    let bytes = bytes::Bytes::from(vec![7; input_len]);
                    axum::body::Body::from_stream(futures::stream::unfold(
                        (bytes, 0),
                        move |(bytes, offset)| {
                            let frames = frames.clone();
                            let eof = eof.clone();
                            let release = release.clone();
                            let state = state.clone();
                            async move {
                                if offset == 0 && kind == CapacityRequest::DirectEagerRelease {
                                    assert_eq!(
                                        state.forwarding.snapshot().rejected_reservations,
                                        1
                                    );
                                    release.lock().take().unwrap().send(()).unwrap();
                                    eventually(|| state.forwarding.snapshot().used_operations == 0)
                                        .await;
                                }
                                if offset == bytes.len() {
                                    eof.fetch_add(1, Ordering::SeqCst);
                                    return None;
                                }
                                let end = (offset + 64 * 1024).min(bytes.len());
                                frames.fetch_add(1, Ordering::SeqCst);
                                Some((
                                    Ok::<_, std::io::Error>(bytes.slice(offset..end)),
                                    (bytes, end),
                                ))
                            }
                        },
                    ))
                } else {
                    axum::body::Body::from_stream(futures::stream::once(async {
                        panic!("early capacity rejection must not poll the request body");
                        #[allow(unreachable_code)]
                        Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::new())
                    }))
                };
                let response = bounded(app.oneshot(request.body(body).unwrap()))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                if eager {
                    assert_eq!(frames.load(Ordering::SeqCst), input_len / (64 * 1024));
                    assert_eq!(
                        eof.load(Ordering::SeqCst),
                        1,
                        "transport must reach EOF before replying"
                    );
                }
                let body = bounded(axum::body::to_bytes(response.into_body(), MAX_REPLY))
                    .await
                    .unwrap();
                serde_json::from_slice(&body).unwrap()
            };
            assert_eq!(envelope["version"], 1);
            assert_eq!(envelope["code"], 717);
            assert_eq!(envelope["name"], "CallCapacityExceeded");
            assert_eq!(envelope["details"]["dispatch_phase"], "pre_dispatch");
            assert_eq!(
                state.forwarding.snapshot().rejected_reservations,
                if kind == CapacityRequest::ControlledEager {
                    2
                } else {
                    1
                }
            );
            let freed = kind == CapacityRequest::DirectEagerRelease;
            assert_eq!(
                state.forwarding.snapshot().used_operations,
                if freed { 0 } else { 1 }
            );
            assert_eq!(
                state
                    .forwarding
                    .budget()
                    .clone()
                    .snapshot()
                    .memory
                    .used_bytes,
                0
            );
            assert!(state.local_route("grid").is_some());
        })
        .catch_unwind()
        .await;
        // Even assertion failure releases the capacity owner and joins the
        // actual listener. Bound shutdown, aborting/joining on a stuck server.
        if let Some(release) = release.lock().take() {
            let _ = release.send(());
        }
        bounded(pending).await.unwrap();
        state.forwarding.close();
        bounded(state.forwarding.drain()).await;
        let _ = stop.send(());
        if let Some(http_task) = http_task.as_mut() {
            let stopped = tokio::time::timeout(STEP, &mut *http_task).await;
            if stopped.is_err() {
                http_task.abort();
                let _ = http_task.await;
            }
            stopped
                .expect("capacity HTTP listener did not stop")
                .unwrap()
                .unwrap();
        }
        assert_eq!(state.forwarding.snapshot().used_operations, 0);
        assert_eq!(
            state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes,
            0
        );
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

#[tokio::test]
async fn response_reader_requires_complete_bounded_http_framing_before_reset() {
    struct ResetAfter<'a>(&'a [u8]);
    impl tokio::io::AsyncRead for ResetAfter<'_> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()));
            }
            let size = buffer.remaining().min(self.0.len());
            buffer.put_slice(&self.0[..size]);
            self.0 = &self.0[size..];
            std::task::Poll::Ready(Ok(()))
        }
    }
    for complete in [
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\n\r\nabc".as_slice(),
        b"HTTP/1.1 502 Bad Gateway\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            .as_slice(),
    ] {
        assert_eq!(
            read_framed_reply(&mut ResetAfter(complete)).await.unwrap(),
            complete
        );
    }
    for incomplete in [
        b"HTTP/1.1 100 Continue\r\n\r\n".as_slice(),
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\n".as_slice(),
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\n\r\nab".as_slice(),
        b"HTTP/1.1 502 Bad Gateway\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n"
            .as_slice(),
    ] {
        assert!(
            read_framed_reply(&mut ResetAfter(incomplete))
                .await
                .is_err()
        );
        assert!(read_framed_reply(&mut &incomplete[..]).await.is_err());
    }
    for invalid in [
        b"Content-Length: 999999999999999999999999999999".as_slice(),
        b"Content-Length: 65536",
        b"Content-Length: +3",
        b"Content-Length: 3\r\nContent-Length: 3",
        b"Content-Length: 3\r\nTransfer-Encoding: chunked",
        b"Transfer-Encoding: gzip",
        b"Transfer-Encoding: chunked\r\n\r\nX\r\n",
    ] {
        let mut wire = b"HTTP/1.1 502 Bad Gateway\r\n".to_vec();
        wire.extend_from_slice(invalid);
        wire.extend_from_slice(b"\r\n\r\nabc");
        assert!(read_framed_reply(&mut &wire[..]).await.is_err());
    }
}

struct Fixture {
    state: Arc<RelayState>,
    server: Arc<Server>,
    ipc_task: JoinHandle<Result<(), c2_server::server::ServerError>>,
    http_task: JoinHandle<std::io::Result<()>>,
    client_observer: JoinHandle<()>,
    http_stop: oneshot::Sender<()>,
    socket: std::net::SocketAddr,
    client: Arc<IpcClient>,
    binding: RouteBinding,
    entry: RouteEntry,
    probe: Arc<Probe>,
    release: [Option<std::sync::mpsc::Sender<()>>; 2],
}

impl Fixture {
    async fn start(carrier: Carrier, operations: u64, bytes: u64) -> Self {
        Self::start_with_input_len(carrier, operations, bytes, INPUT_LEN).await
    }

    async fn start_with_input_len(
        carrier: Carrier,
        operations: u64,
        bytes: u64,
        input_len: usize,
    ) -> Self {
        Self::start_configured(
            carrier,
            operations,
            bytes,
            input_len,
            Default::default(),
            server_budget(carrier),
        )
        .await
    }

    async fn start_configured(
        carrier: Carrier,
        operations: u64,
        bytes: u64,
        input_len: usize,
        relay_config: RelayConfig,
        host_budget: DomainBudget,
    ) -> Self {
        Self::start_with_mode(
            carrier,
            operations,
            bytes,
            input_len,
            relay_config,
            host_budget,
            ConcurrencyMode::Parallel,
        )
        .await
    }

    async fn start_with_mode(
        carrier: Carrier,
        operations: u64,
        bytes: u64,
        input_len: usize,
        relay_config: RelayConfig,
        host_budget: DomainBudget,
        concurrency_mode: ConcurrencyMode,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = listener.local_addr().unwrap();
        let url = format!("http://{socket}");
        let state = Arc::new(RelayState::new_with_budget(
            Arc::new(RelayConfig {
                relay_id: unique_id(),
                advertise_url: url.clone(),
                ..relay_config
            }),
            Arc::new(NoopDisseminator),
            LocalEndpointContext::default_for_platform().unwrap(),
            DomainBudget::from_limits(&DomainLimits {
                memory_budget_bytes: bytes,
                file_spill_budget_bytes: if carrier == Carrier::File {
                    FILE_REPLY_LEN as u64 + 64
                } else {
                    0
                },
                max_outstanding_calls: operations,
            }),
            // Drive expiry explicitly in tests that evict an idle connection.
            Duration::MAX,
        ));
        let id = unique_id();
        let address = format!("ipc://{id}");
        let mut config = ServerIpcConfig::default();
        config.max_execution_workers = 4;
        config.validate().unwrap();
        let server = Arc::new(
            Server::new_with_identity_endpoint_and_budget(
                LocalEndpointContext::default_for_platform()
                    .unwrap()
                    .endpoint(&address)
                    .unwrap(),
                config,
                ServerIdentity {
                    server_id: id.clone(),
                    server_instance_id: format!("{id}-instance"),
                },
                host_budget,
            )
            .unwrap(),
        );
        let (other_tx, other_rx) = std::sync::mpsc::channel();
        let (target_tx, target_rx) = std::sync::mpsc::channel();
        let probe = Arc::new(Probe {
            carrier,
            input_len,
            calls: std::array::from_fn(|_| AtomicUsize::new(0)),
            entered: std::array::from_fn(|_| Notify::new()),
            release: [
                parking_lot::Mutex::new(Some(other_rx)),
                parking_lot::Mutex::new(Some(target_rx)),
            ],
            response_kind: AtomicUsize::new(0),
            response_pool: parking_lot::Mutex::new(None),
        });
        let built = server
            .build_route(
                RouteBuildSpec {
                    name: "grid".into(),
                    crm_ns: "test.echo".into(),
                    crm_name: "Echo".into(),
                    crm_ver: "0.1.0".into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    method_names: vec!["other".into(), "target".into(), "ping".into()],
                    access_map: HashMap::new(),
                    concurrency_mode,
                    limits: SchedulerLimits::default(),
                },
                probe.clone(),
            )
            .unwrap();
        let reserved = server.reserve_route(built).await.unwrap();
        server.commit_reserved_route(reserved).await.unwrap();
        let running = server.clone();
        let ipc_task = tokio::spawn(async move { running.run().await });
        let clients = state.clients.clone();
        let client_observer = tokio::spawn(async move { clients.run().await });
        let (http_stop, stop) = oneshot::channel();
        let app = build_local_router(state.clone());
        let http_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop.await;
                })
                .await
        });
        let acquired = AssertUnwindSafe(async {
            bounded(server.wait_until_responsive(Duration::from_secs(2))).await.unwrap();
            let http = crate::test_http::client_builder().no_proxy().build().unwrap();
            let registered = bounded(http.post(format!("{url}/_register")).json(&serde_json::json!({"name":"grid", "server_id":id, "server_instance_id":format!("{id}-instance"), "address":address, "max_payload_size":server.config().max_payload_size})).send()).await.unwrap();
            assert_eq!(registered.status(), StatusCode::CREATED);
            bounded(registered.bytes()).await.unwrap();
            let entry = state.local_route("grid").unwrap();
            let (lease, binding, _) = bounded(state.acquire_upstream_for_route(&entry)).await.unwrap_or_else(|_| panic!("real attested pooled IPC acquire failed"));
            let client = lease.client();
            drop(lease);
            (entry, client, binding)
        }).catch_unwind().await;
        let (entry, client, binding) = match acquired {
            Ok(value) => value,
            Err(panic) => {
                let _ = other_tx.send(());
                let _ = target_tx.send(());
                let _ = http_stop.send(());
                state.forwarding.close();
                bounded(state.forwarding.drain()).await;
                bounded(http_task).await.unwrap().unwrap();
                bounded(state.stop_upstream_controls()).await;
                bounded(state.clients.shutdown()).await;
                bounded(client_observer).await.unwrap();
                assert_eq!(state.clients.outstanding(), 0);
                bounded(server.shutdown_and_wait(Duration::from_secs(2)))
                    .await
                    .unwrap();
                bounded(ipc_task).await.unwrap().unwrap();
                std::panic::resume_unwind(panic);
            }
        };
        Self {
            state,
            server,
            ipc_task,
            http_task,
            client_observer,
            http_stop,
            socket,
            client,
            binding,
            entry,
            probe,
            release: [Some(other_tx), Some(target_tx)],
        }
    }

    fn head(&self, method: &str, framing: &str) -> String {
        request_head(self.socket, method, framing)
    }

    async fn request_capacity_rejection(&self, input_len: usize) -> Vec<u8> {
        let reply = request_capacity_rejection(self.socket, input_len).await;
        eprintln!(
            "[relay-forwarding] actual capacity response: {}",
            String::from_utf8_lossy(&reply)
        );
        reply
    }

    fn release(&mut self, index: usize) {
        if let Some(tx) = self.release[index].take() {
            let _ = tx.send(());
        }
    }

    async fn stop(mut self) {
        self.release(0);
        self.release(1);
        self.state.forwarding.close();
        bounded(self.state.forwarding.drain()).await;
        let _ = self.http_stop.send(());
        bounded(self.http_task).await.unwrap().unwrap();
        bounded(self.state.stop_upstream_controls()).await;
        // Mirror the native Relay shutdown authority. Cached and failed
        // candidate clients stay with their bounded observer until close is
        // confirmed; a fixture's manual close must not conceal lost ownership.
        bounded(self.state.clients.shutdown()).await;
        bounded(self.client_observer).await.unwrap();
        assert_eq!(self.state.clients.outstanding(), 0);
        assert!(!self.client.is_connected());
        bounded(self.server.shutdown_and_wait(Duration::from_secs(2)))
            .await
            .unwrap();
        bounded(self.ipc_task).await.unwrap().unwrap();
        assert!(!self.server.is_running());
    }
}

#[derive(Clone, Copy, Debug)]
enum WithdrawalPause {
    BeforeLookup,
    ControlWrite,
    Precheck,
    Recheck,
}

#[derive(Clone, Copy, Debug)]
enum WithdrawalRequest {
    Post,
    Probe,
    Stream,
}

async fn withdrawn_route_during_acquire(request: WithdrawalRequest, pause: WithdrawalPause) {
    const LEN: usize = 32;
    let mut fixture =
        Fixture::start_with_input_len(Carrier::Inline, 2, concurrent_forwarding_budget(LEN), LEN)
            .await;
    let mut resume = None;
    let result = AssertUnwindSafe(async {
        bounded(fixture.state.stop_upstream_controls()).await;
        let socket = fixture.socket;
        let head = fixture.head("other", "Content-Length: 32");
        let inflight = tokio::spawn(async move {
            let mut stream = bounded(tokio::net::TcpStream::connect(socket))
                .await
                .unwrap();
            bounded(stream.write_all(head.as_bytes())).await.unwrap();
            bounded(stream.write_all(&[7; LEN])).await.unwrap();
            bounded(read_framed_reply(&mut stream)).await.unwrap()
        });
        bounded(fixture.probe.entered[0].notified()).await;

        let state = fixture.state.clone();
        let entry = fixture.entry.clone();
        let withdraw = move || {
            let (_, _, client) = state
                .remove_unreachable_local_upstream_if_matches(&entry)
                .expect("withdraw the captured route");
            state
                .clients
                .close(&client.expect("last route retires its cached client"));
        };
        let entered = match pause {
            WithdrawalPause::Precheck => {
                assert_eq!(
                    fixture.server.close_business_admission("maintenance").await,
                    1
                );
                super::router::set_data_plane_after_precheck_hook(
                    &fixture.state,
                    "grid".into(),
                    withdraw,
                );
                None
            }
            WithdrawalPause::BeforeLookup
            | WithdrawalPause::ControlWrite
            | WithdrawalPause::Recheck => {
                let (entered_tx, entered_rx) = oneshot::channel();
                let (resume_tx, resume_rx) = oneshot::channel();
                resume = Some(resume_tx);
                match pause {
                    WithdrawalPause::BeforeLookup => fixture
                        .state
                        .set_acquire_lookup_seam_for_test(entered_tx, resume_rx),
                    WithdrawalPause::ControlWrite => fixture
                        .client
                        .set_write_pause_for_test(Some((entered_tx, resume_rx))),
                    WithdrawalPause::Recheck => fixture
                        .state
                        .set_acquire_recheck_seam_for_test(entered_tx, resume_rx),
                    WithdrawalPause::Precheck => unreachable!(),
                }
                Some((entered_rx, withdraw))
            }
        };
        let head = match request {
            WithdrawalRequest::Probe => fixture.head("target", "Content-Length: 0").replacen(
                "POST /_c2/calls/call?route=grid&method=target",
                "GET /_probe/grid",
                1,
            ),
            WithdrawalRequest::Post => fixture.head("target", "Content-Length: 32"),
            WithdrawalRequest::Stream => fixture.head(
                "target",
                &format!(
                    "Content-Length: 32\r\nAccept: {}",
                    c2_http::stream_wire::MEDIA_TYPE
                ),
            ),
        };
        let refused = tokio::spawn(async move {
            let mut stream = bounded(tokio::net::TcpStream::connect(socket))
                .await
                .unwrap();
            bounded(stream.write_all(head.as_bytes())).await.unwrap();
            if !matches!(request, WithdrawalRequest::Probe) {
                bounded(stream.write_all(&[7; LEN])).await.unwrap();
            }
            bounded(read_framed_reply(&mut stream)).await.unwrap()
        });
        if let Some((entered, withdraw)) = entered {
            bounded(entered).await.unwrap();
            assert_eq!(
                fixture.server.close_business_admission("maintenance").await,
                1
            );
            withdraw();
            resume.take().unwrap().send(()).unwrap();
        }
        let reply = bounded(refused).await.unwrap();
        let (status, name) = if matches!(pause, WithdrawalPause::ControlWrite) {
            // The control was already committed: preserve the owner's reply.
            (b"HTTP/1.1 503 ".as_slice(), "ResourceClosed")
        } else {
            (b"HTTP/1.1 404 ".as_slice(), "ResourceNotFound")
        };
        assert!(
            reply.starts_with(status),
            "{request:?}/{pause:?}: {}",
            String::from_utf8_lossy(&reply)
        );
        let body = reply
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap()
            + 4;
        let error: c2_error::C2ErrorEnvelope = serde_json::from_slice(&reply[body..]).unwrap();
        assert_eq!(error.name, name);
        assert!(
            !inflight.is_finished(),
            "withdrawal must retain the dispatched call"
        );
        assert!(
            fixture
                .client
                .connection_observation()
                .unwrap()
                .snapshot()
                .is_none()
        );
        fixture.release(0);
        let reply = bounded(inflight).await.unwrap();
        assert!(
            reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&reply)
        );
        assert!(reply.ends_with(&[0; LEN]));
        assert_eq!(
            fixture
                .probe
                .calls
                .each_ref()
                .map(|calls| calls.load(Ordering::SeqCst)),
            [1, 0, 0]
        );
    })
    .catch_unwind()
    .await;
    if let Some(resume) = resume {
        let _ = resume.send(());
    }
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawn_route_during_post_acquire_preserves_inflight_reply() {
    for pause in [
        WithdrawalPause::BeforeLookup,
        WithdrawalPause::ControlWrite,
        WithdrawalPause::Precheck,
        WithdrawalPause::Recheck,
    ] {
        withdrawn_route_during_acquire(WithdrawalRequest::Post, pause).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawn_route_during_probe_acquire_preserves_inflight_reply() {
    for pause in [
        WithdrawalPause::BeforeLookup,
        WithdrawalPause::ControlWrite,
        WithdrawalPause::Precheck,
        WithdrawalPause::Recheck,
    ] {
        withdrawn_route_during_acquire(WithdrawalRequest::Probe, pause).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawn_route_during_stream_acquire_preserves_inflight_reply() {
    for pause in [
        WithdrawalPause::BeforeLookup,
        WithdrawalPause::ControlWrite,
        WithdrawalPause::Precheck,
        WithdrawalPause::Recheck,
    ] {
        withdrawn_route_during_acquire(WithdrawalRequest::Stream, pause).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evicted_upstream_preserves_forwarded_reply_and_reconnects_new_request() {
    let mut fixture =
        Fixture::start(Carrier::Inline, 2, concurrent_forwarding_budget(INPUT_LEN)).await;
    let result = AssertUnwindSafe(async {
        let socket = fixture.socket;
        let old_head = fixture.head("target", &format!("Content-Length: {INPUT_LEN}"));
        let old_request = tokio::spawn(async move {
            let mut stream = bounded(tokio::net::TcpStream::connect(socket))
                .await
                .unwrap();
            bounded(stream.write_all(old_head.as_bytes()))
                .await
                .unwrap();
            bounded(stream.write_all(&vec![7; INPUT_LEN]))
                .await
                .unwrap();
            bounded(read_framed_reply(&mut stream)).await.unwrap()
        });
        bounded(fixture.probe.entered[1].notified()).await;
        let evicted = fixture.state.evict_connection("grid").unwrap();
        assert!(Arc::ptr_eq(&evicted, &fixture.client));
        fixture.state.clients.close(&evicted);
        assert!(!fixture.client.is_connected());

        let (replacement_lease, _, _) =
            bounded(fixture.state.acquire_upstream_for_route(&fixture.entry))
                .await
                .unwrap_or_else(|_| panic!("retired route must acquire a fresh upstream"));
        assert!(!Arc::ptr_eq(&replacement_lease.client(), &fixture.client));
        let replacement = replacement_lease.client();
        drop(replacement_lease);
        assert!(replacement.is_connected());

        let mut new_stream = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            new_stream.write_all(
                fixture
                    .head("ping", &format!("Content-Length: {INPUT_LEN}"))
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(new_stream.write_all(&vec![7; INPUT_LEN]))
            .await
            .unwrap();
        let new_reply = bounded(read_framed_reply(&mut new_stream)).await.unwrap();
        assert!(
            new_reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&new_reply)
        );
        assert_eq!(fixture.probe.calls[2].load(Ordering::SeqCst), 1);
        assert!(!old_request.is_finished());

        fixture.release(1);
        let old_reply = bounded(old_request).await.unwrap();
        assert!(
            old_reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&old_reply)
        );
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1);
        eventually(|| {
            fixture
                .client
                .connection_observation()
                .unwrap()
                .snapshot()
                .is_some()
        })
        .await;
    })
    .catch_unwind()
    .await;
    fixture.release(1);
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forced_native_cleanup_preserves_forwarded_http_reply() {
    let mut fixture = Fixture::start(
        Carrier::Inline,
        1,
        forwarding_budget(Carrier::Inline, INPUT_LEN),
    )
    .await;
    let result = AssertUnwindSafe(async {
        let socket = fixture.socket;
        let head = fixture.head("target", &format!("Content-Length: {INPUT_LEN}"));
        let request = tokio::spawn(async move {
            let mut stream = bounded(tokio::net::TcpStream::connect(socket))
                .await
                .unwrap();
            bounded(stream.write_all(head.as_bytes())).await.unwrap();
            bounded(stream.write_all(&vec![7; INPUT_LEN]))
                .await
                .unwrap();
            bounded(read_framed_reply(&mut stream)).await.unwrap()
        });
        bounded(fixture.probe.entered[1].notified()).await;
        fixture.state.forwarding.close();
        bounded(fixture.state.stop_upstream_controls()).await;
        let cleanup = {
            let state = fixture.state.clone();
            tokio::spawn(async move { state.clients.shutdown().await })
        };
        eventually(|| !fixture.client.is_connected()).await;
        assert!(!cleanup.is_finished());
        assert!(!request.is_finished());
        assert!(
            fixture
                .client
                .connection_observation()
                .unwrap()
                .snapshot()
                .is_none()
        );
        fixture.release(1);
        let reply = bounded(request).await.unwrap();
        assert!(
            reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&reply)
        );
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1);
        bounded(cleanup).await.unwrap();
        eventually(|| {
            fixture
                .client
                .connection_observation()
                .unwrap()
                .snapshot()
                .is_some()
        })
        .await;
    })
    .catch_unwind()
    .await;
    fixture.release(1);
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_http_capacity_freed_during_rejected_upload_never_dispatches() {
    let mut fixture = Fixture::start(
        Carrier::Inline,
        1,
        forwarding_budget(Carrier::Inline, INPUT_LEN),
    )
    .await;
    let result = AssertUnwindSafe(async {
        let mut admitted = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            admitted.write_all(
                fixture
                    .head("target", &format!("Content-Length: {INPUT_LEN}"))
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(admitted.write_all(&vec![7; INPUT_LEN]))
            .await
            .unwrap();
        bounded(fixture.probe.entered[1].notified()).await;
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);

        let mut rejected = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            rejected.write_all(
                fixture
                    .head("ping", &format!("Content-Length: {INPUT_LEN}"))
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(rejected.write_all(&[7])).await.unwrap();
        eventually(|| fixture.state.forwarding.snapshot().rejected_reservations == 1).await;
        fixture.release(1);
        let reply = bounded(read_framed_reply(&mut admitted)).await.unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 200 "));
        eventually(|| fixture.state.forwarding.snapshot().used_operations == 0).await;
        assert!(
            !fixture.state.forwarding.snapshot().closed,
            "domain must stay open while B finishes uploading"
        );
        // A delivered reply can precede Hyper dropping its final payload slice.
        eventually(|| {
            fixture
                .state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes
                == 0
        })
        .await;

        bounded(rejected.write_all(&vec![7; INPUT_LEN - 1]))
            .await
            .unwrap();
        let reply = bounded(read_framed_reply(&mut rejected)).await.unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 503 "));
        let end = reply
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&reply[end + 4..]).unwrap();
        assert_eq!(error["code"], 717);
        assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
        assert_eq!(fixture.state.forwarding.snapshot().rejected_reservations, 1);
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 0);
        assert_eq!(
            fixture
                .state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes,
            0
        );
        assert_eq!(
            fixture
                .probe
                .calls
                .each_ref()
                .map(|count| count.load(Ordering::SeqCst)),
            [0, 1, 0]
        );
        assert!(fixture.state.local_route("grid").is_some());
        assert!(fixture.client.is_connected());
        let (lease, _, _) = bounded(fixture.state.acquire_upstream_for_route(&fixture.entry))
            .await
            .unwrap_or_else(|_| panic!("healthy shared IPC must remain available"));
        assert!(Arc::ptr_eq(&lease.client(), &fixture.client));
        drop(lease);
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn disconnected_response_case(carrier: Carrier, operations: u64) {
    let input_len = if carrier == Carrier::Chunked {
        CHUNKED_INPUT_LEN
    } else {
        INPUT_LEN
    };
    let bytes = forwarding_budget(carrier, input_len);
    let download_charge = download_window(carrier, input_len);
    let mut fixture = Fixture::start_with_input_len(carrier, operations, bytes, input_len).await;
    let client = fixture.client.clone();
    let binding = fixture.binding.clone();
    let force_chunk = (carrier == Carrier::Chunked).then(|| {
        fixture
            .state
            .forwarding
            .budget()
            .try_reserve_memory(bytes)
            .unwrap()
    });
    let mut other = tokio::spawn(async move {
        client
            .call_bound_phased(
                &binding,
                "other",
                &vec![7; input_len],
                &CallMetadata::empty(),
            )
            .await
    });
    let mut other_joined = false;
    let result = AssertUnwindSafe(async {
        bounded(fixture.probe.entered[0].notified()).await;
        drop(force_chunk);
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket)).await.unwrap();
        bounded(upload.write_all(fixture.head("target", &format!("Content-Length: {input_len}")).as_bytes())).await.unwrap();
        bounded(upload.write_all(&vec![7; input_len])).await.unwrap();
        bounded(fixture.probe.entered[1].notified()).await;
        let admitted = fixture.state.forwarding.snapshot();
        assert_eq!(admitted.used_operations, 1);
        eventually(|| fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes == download_charge).await;
        let detached = fixture.state.forwarding.detached_waiters();
        drop(upload); // Real HTTP/1 socket disconnection, after complete upload.
        eventually(|| fixture.state.forwarding.detached_waiters() > detached).await;
        assert_eq!((fixture.state.forwarding.snapshot().used_operations, fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes), (1, download_charge));
        assert!(fixture.client.is_connected(), "HTTP waiter drop must preserve original shared IPC incarnation");
        let rejected = fixture.request_capacity_rejection(input_len).await;
        assert!(rejected.starts_with(b"HTTP/1.1 503 "), "capacity rejects before upstream dispatch: {}", String::from_utf8_lossy(&rejected));
        assert!(String::from_utf8_lossy(&rejected).contains("pre_dispatch"));
        assert_eq!(fixture.probe.calls[2].load(Ordering::SeqCst), 0);
        assert!(fixture.state.local_route("grid").is_some(), "capacity or disconnect must not withdraw route");
        assert!(fixture.state.evict_idle(0).iter().all(|(_, client)| client.is_none()), "detached native task must keep upstream lease active");
        fixture.state.forwarding.close();
        assert!(tokio::time::timeout(Duration::from_millis(30), fixture.state.forwarding.drain()).await.is_err(), "closed domain must observe pending native work");
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
        fixture.release(1);
        bounded(fixture.state.forwarding.drain()).await;
        fixture.release(0);
        let other_result = bounded(&mut other).await;
        other_joined = true;
        let other_reply = other_result.unwrap().unwrap();
        assert_eq!(other_reply.into_owned_bytes().unwrap(), vec![0; 32], "already-in-flight other RID must succeed on same IPC client");
        assert!(fixture.client.is_connected());
        let ping = bounded(fixture.client.call_bound_phased(&fixture.binding, "ping", &vec![7; input_len], &CallMetadata::empty())).await.unwrap();
        assert_eq!(ping.into_owned_bytes().unwrap(), vec![2; 32], "same client ping must succeed without reconnect");
        let (lease, _, _) = bounded(fixture.state.acquire_upstream_for_route(&fixture.entry)).await.unwrap_or_else(|_| panic!("same pooled client acquire failed"));
        assert!(Arc::ptr_eq(&lease.client(), &fixture.client), "liveness cannot be masked by reconnecting");
        drop(lease);
        assert_eq!((fixture.state.forwarding.snapshot().used_operations, fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes), (0, 0));
        assert_eq!(fixture.probe.calls.each_ref().map(|c| c.load(Ordering::SeqCst)), [1, 1, 1]);
        if matches!(carrier, Carrier::Buddy | Carrier::Dedicated) {
            assert_eq!(fixture.probe.response_kind.load(Ordering::SeqCst), if carrier == Carrier::Buddy { 2 } else { 3 });
            let pool = fixture.probe.response_pool.lock().as_ref().unwrap().clone();
            eventually(|| pool.read().stats().alloc_count == 0).await;
            if carrier == Carrier::Dedicated {
                eventually(|| fixture.server.domain_snapshot().memory.used_bytes == 0).await;
            }
        }
        let memory = fixture.state.domain_snapshot();
        assert_eq!((memory.memory.used_bytes, memory.file_spill.used_bytes), (0, 0), "late reply carrier must really release before shutdown");
        if carrier == Carrier::File {
            assert_eq!(memory.file_spill.peak_bytes, FILE_REPLY_LEN as u64);
        }
        eprintln!("[relay-forwarding] carrier={carrier:?} limit_operations={operations} detached={} retention={:?} memory={memory:?} callbacks={:?}", fixture.state.forwarding.detached_waiters(), fixture.state.forwarding.snapshot(), fixture.probe.calls.each_ref().map(|c| c.load(Ordering::SeqCst)));
    }).catch_unwind().await;
    // Release all callback barriers and join both actual listeners even when
    // an assertion fails; no unlimited background worker or process survives.
    fixture.release(0);
    fixture.release(1);
    if !other_joined {
        let _ = bounded(&mut other).await;
    }
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_keeps_shared_ipc_other_rid_and_late_inline_response() {
    disconnected_response_case(Carrier::Inline, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_refunds_request_budget_and_late_buddy_response() {
    disconnected_response_case(Carrier::Buddy, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_reclaims_late_dedicated_response() {
    disconnected_response_case(Carrier::Dedicated, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_reclaims_late_file_reassembly_response() {
    disconnected_response_case(Carrier::File, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_finishes_chunked_upstream_and_keeps_same_client() {
    disconnected_response_case(Carrier::Chunked, 1).await;
}

// Incomplete real network sources remain transport/body terminal errors. They
// are not deadline expiry and the test never supplies missing bytes to IPC.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_partial_upload_source_fault_refunds_without_dispatch_or_withdrawal() {
    let fixture = Fixture::start(
        Carrier::Inline,
        2,
        forwarding_budget(Carrier::Inline, INPUT_LEN),
    )
    .await;
    let result = AssertUnwindSafe(async {
        for unknown in [false, true] {
            let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket))
                .await
                .unwrap();
            let framing = if unknown {
                "Transfer-Encoding: chunked".into()
            } else {
                format!("Content-Length: {INPUT_LEN}")
            };
            bounded(upload.write_all(fixture.head("target", &framing).as_bytes()))
                .await
                .unwrap();
            if unknown {
                bounded(upload.write_all(b"8\r\n\x07\x07\x07\x07\x07\x07\x07\x07\r\n"))
                    .await
                    .unwrap();
            } else {
                bounded(upload.write_all(&[7; 8])).await.unwrap();
            }
            let budget = forwarding_budget(Carrier::Inline, INPUT_LEN);
            let expected_charge = if unknown {
                initial_forwarding_charge(budget, 8)
            } else {
                let (upload, download) = fair_share_window(budget, INPUT_LEN as u64, 0);
                upload + download
            };
            eventually(|| {
                fixture
                    .state
                    .forwarding
                    .budget()
                    .clone()
                    .snapshot()
                    .memory
                    .used_bytes
                    == expected_charge
            })
            .await;
            assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
            assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
            let before_faults = fixture.state.forwarding.source_faults(unknown);
            bounded(upload.shutdown()).await.unwrap(); // Real TCP write EOF.
            let mut reply = Vec::new();
            if let Err(error) = bounded(upload.read_to_end(&mut reply)).await {
                assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::UnexpectedEof
                    ),
                    "unexpected HTTP failure while observing actual source EOF: {error}"
                );
            }
            // Hyper may terminate this failed HTTP connection before an
            // error response can be written. Observe the actual native Body
            // failure/classification, independently of reply delivery.
            eventually(|| fixture.state.forwarding.source_faults(unknown) == before_faults + 1)
                .await;
            // Error delivery across the failed H1 source is optional and
            // may be truncated. A complete JSON response corroborates the
            // observed native fault; classification does not depend on it.
            if let Some(header_end) = reply.windows(4).position(|part| part == b"\r\n\r\n")
                && serde_json::from_slice::<serde_json::Value>(&reply[header_end + 4..]).is_ok()
            {
                let status = if unknown {
                    b"HTTP/1.1 400 ".as_slice()
                } else {
                    b"HTTP/1.1 502 ".as_slice()
                };
                assert!(
                    reply.starts_with(status),
                    "natural input error: {}",
                    String::from_utf8_lossy(&reply)
                );
                let message = String::from_utf8_lossy(&reply);
                if unknown {
                    assert!(message.contains("RequestBodyReadError"));
                } else {
                    assert!(message.contains("pre_dispatch"));
                    assert!(message.contains("request body stream error"));
                }
                assert!(!message.contains("Deadline"));
            }
            eventually(|| fixture.state.forwarding.snapshot().used_operations == 0).await;
            assert_eq!(
                fixture
                    .state
                    .forwarding
                    .budget()
                    .clone()
                    .snapshot()
                    .memory
                    .used_bytes,
                0
            );
            assert!(fixture.state.local_route("grid").is_some());
            assert!(fixture.client.is_connected());
        }
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
        let ping = bounded(fixture.client.call_bound_phased(
            &fixture.binding,
            "ping",
            &[7; INPUT_LEN],
            &CallMetadata::empty(),
        ))
        .await
        .unwrap();
        assert_eq!(ping.into_owned_bytes().unwrap(), vec![2; 32]);
        eprintln!(
            "[relay-forwarding] known and unknown HTTP source faults: retention={:?}",
            fixture.state.forwarding.snapshot()
        );
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_unknown_chunk_growth_rejects_before_takeover_and_dispatch() {
    let fixture = Fixture::start(Carrier::Inline, 2, 10).await;
    let result = AssertUnwindSafe(async {
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            upload.write_all(
                fixture
                    .head("target", "Transfer-Encoding: chunked")
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(upload.write_all(b"8\r\n\x07\x07\x07\x07\x07\x07\x07\x07\r\n"))
            .await
            .unwrap();
        eventually(|| {
            fixture
                .state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes
                == 10
        })
        .await;
        bounded(upload.write_all(b"1\r\n\x07\r\n0\r\n\r\n"))
            .await
            .unwrap();
        let reply = bounded(read_framed_reply(&mut upload)).await.unwrap();
        assert!(
            reply.starts_with(b"HTTP/1.1 503 "),
            "actual incremental capacity rejection: {}",
            String::from_utf8_lossy(&reply)
        );
        assert!(String::from_utf8_lossy(&reply).contains("pre_dispatch"));
        eventually(|| fixture.state.forwarding.snapshot().used_operations == 0).await;
        let retention = fixture.state.forwarding.snapshot();
        let payload = fixture.state.forwarding.budget().clone().snapshot().memory;
        assert_eq!((payload.used_bytes, payload.peak_bytes), (0, 10));
        assert_eq!(retention.rejected_reservations, 0);
        assert!(payload.rejected_allocations > 0);
        assert_eq!(
            fixture.probe.calls[1].load(Ordering::SeqCst),
            0,
            "rejected body must not be dispatched"
        );
        assert!(fixture.state.local_route("grid").is_some());
        assert!(fixture.client.is_connected());
        eprintln!("[relay-forwarding] actual unknown chunk growth rejection: {retention:?}");
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_chunked_source_fault_reclaims_the_published_ipc_transaction() {
    chunked_upload_failure(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_chunked_upload_timeout_after_open_reports_dispatch_uncertainty() {
    chunked_upload_failure(true).await;
}

async fn chunked_upload_failure(timeout: bool) {
    let length = CHUNKED_INPUT_LEN;
    let fixture = Fixture::start_configured(
        Carrier::Chunked,
        1,
        forwarding_budget(Carrier::Chunked, length),
        length,
        if timeout {
            upload_config()
        } else {
            RelayConfig::default()
        },
        server_budget(Carrier::Chunked),
    )
    .await;
    let result = AssertUnwindSafe(async {
        let before_faults = fixture.state.forwarding.published_source_faults();
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            upload.write_all(
                fixture
                    .head("target", &format!("Content-Length: {length}"))
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(upload.write_all(&vec![7; length / 2]))
            .await
            .unwrap();
        // Only a real received OPEN creates an upstream reassembly backing.
        eventually(|| fixture.server.domain_snapshot().memory.used_bytes >= length as u64).await;
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);

        if timeout {
            let reply = bounded(read_framed_reply(&mut upload)).await.unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 502 "));
            let end = reply
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap();
            let body = &reply[end + 4..];
            let error = c2_error::C2Error::from_json_bytes(body).unwrap();
            assert_eq!(error.code, c2_error::ErrorCode::ResourceUnavailable);
            assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
            assert!(c2_http::decode_control_error(502, body).is_none());
        } else {
            bounded(upload.shutdown()).await.unwrap();
            let mut wire_reply = Vec::new();
            if let Err(error) = bounded(upload.read_to_end(&mut wire_reply)).await {
                assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::UnexpectedEof
                    ),
                    "unexpected HTTP fault: {error}"
                );
            }
        }
        eventually(|| fixture.state.forwarding.published_source_faults() == before_faults + 1)
            .await;
        eventually(|| fixture.state.forwarding.snapshot().used_operations == 0).await;
        eventually(|| fixture.state.domain_snapshot().memory.used_bytes == 0).await;
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
        assert!(fixture.state.local_route("grid").is_some());
        assert!(!fixture.client.is_connected());
        eventually(|| fixture.server.domain_snapshot().memory.used_bytes == 0).await;
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_relay_upload_keeps_ready_calls_and_reclaims_reassembly() {
    const READY_INPUT: [u8; 32] = [7; 32];
    let length = CHUNKED_INPUT_LEN;
    let mut fixture = Fixture::start_with_mode(
        Carrier::Chunked,
        3,
        forwarding_budget(Carrier::Chunked, length),
        READY_INPUT.len(),
        RelayConfig::default(),
        server_budget(Carrier::Chunked),
        ConcurrencyMode::Exclusive,
    )
    .await;
    let result = AssertUnwindSafe(async {
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        let head = fixture.head("target", &format!("Content-Length: {length}"));
        bounded(upload.write_all(head.as_bytes())).await.unwrap();
        bounded(upload.write_all(&vec![7; length / 2]))
            .await
            .unwrap();
        eventually(|| fixture.server.domain_snapshot().memory.used_bytes >= length as u64).await;

        let old_client = fixture.client.clone();
        let old_binding = fixture.binding.clone();
        let whole = tokio::spawn(async move {
            old_client
                .call_bound_phased(&old_binding, "other", &READY_INPUT, &CallMetadata::empty())
                .await
        });
        bounded(fixture.probe.entered[0].notified()).await;
        assert!(fixture.client.is_connected());

        bounded(upload.shutdown()).await.unwrap();
        eventually(|| !fixture.client.is_connected()).await;
        let (replacement, binding, _) =
            bounded(fixture.state.acquire_upstream_for_route(&fixture.entry))
                .await
                .unwrap_or_else(|_| panic!("a fresh connection must acquire the same route"));
        assert!(!Arc::ptr_eq(&fixture.client, &replacement.client()));
        let replacement_call = tokio::spawn(async move {
            replacement
                .client()
                .call_bound_phased(&binding, "ping", &READY_INPUT, &CallMetadata::empty())
                .await
        });

        fixture.release(0);
        assert_eq!(
            bounded(whole)
                .await
                .unwrap()
                .unwrap()
                .into_owned_bytes()
                .unwrap(),
            vec![0; 32]
        );
        assert_eq!(
            bounded(replacement_call)
                .await
                .unwrap()
                .unwrap()
                .into_owned_bytes()
                .unwrap(),
            vec![2; 32]
        );
        eventually(|| {
            fixture
                .client
                .connection_observation()
                .unwrap()
                .snapshot()
                .is_some()
        })
        .await;
        eventually(|| fixture.server.domain_snapshot().memory.used_bytes == 0).await;
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[derive(Clone, Copy)]
enum WriterPausePoint {
    BeforeFirstByte,
    AfterEightBytePrefix,
}

// The HTTP input is complete before its socket leaves; missing source bytes
// cannot be mistaken for a cancelled waiter in either regression.
async fn disconnect_during_ipc_write_preserves_same_client(pause_point: WriterPausePoint) {
    const LEN: usize = 32;
    let mut fixture = Fixture::start_with_input_len(Carrier::Inline, 1, 5 * LEN as u64, LEN).await;
    let client = fixture.client.clone();
    let binding = fixture.binding.clone();
    let mut other = tokio::spawn(async move {
        client
            .call_bound_phased(&binding, "other", &[7; LEN], &CallMetadata::empty())
            .await
    });
    let mut other_joined = false;
    let (acquired_tx, acquired_rx) = oneshot::channel();
    let (acquire_resume_tx, acquire_resume_rx) = oneshot::channel();
    let mut acquire_release = Some(acquire_resume_tx);
    let (write_started_tx, write_started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut write_release = Some(release_tx);
    let result = AssertUnwindSafe(async {
        // This other RID has already been dispatched and entered its actual
        // callback on the same connection before the target writer parks.
        bounded(fixture.probe.entered[0].notified()).await;
        fixture.state.set_acquire_recheck_seam_for_test(acquired_tx, acquire_resume_rx);
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket)).await.unwrap();
        bounded(upload.write_all(fixture.head("target", "Content-Length: 32").as_bytes())).await.unwrap();
        bounded(upload.write_all(&[7; LEN])).await.unwrap();
        // Finish the live route-token lookup before arming the writer pause,
        // so the pause observes the target business frame rather than lookup.
        bounded(acquired_rx).await.expect("target route-token lookup must finish");
        match pause_point {
            WriterPausePoint::BeforeFirstByte => fixture
                .client
                .set_write_pause_for_test(Some((write_started_tx, release_rx))),
            WriterPausePoint::AfterEightBytePrefix => fixture
                .client
                .set_write_prefix_pause_for_test(Some((write_started_tx, release_rx))),
        }
        acquire_release.take().unwrap().send(()).unwrap();
        bounded(write_started_rx).await.expect("the real IPC writer must reach the selected pause point");
        assert_eq!(fixture.client.pending_len_for_test(), 2, "target and previously dispatched other RID share one client");
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0, "the incomplete frame has not reached the target callback");
        let before = fixture.state.forwarding.detached_waiters();
        drop(upload);
        eventually(|| fixture.state.forwarding.detached_waiters() > before).await;
        let held = fixture.state.forwarding.snapshot();
        assert_eq!(held.used_operations, 1);
        let held_payload = fixture.state.forwarding.budget().clone().snapshot().memory;
        let (expected_upload, expected_download) = fair_share_window(5 * LEN as u64, LEN as u64, 0);
        assert_eq!(held_payload.used_bytes, expected_upload + expected_download, "upload and download windows stay charged while the native writer is parked");
        assert_eq!(held_payload.peak_bytes, expected_upload + expected_download, "only the copy windows are charged for inline forwarding");
        assert_eq!(fixture.client.pending_len_for_test(), 2);
        assert!(fixture.client.is_connected(), "waiter departure must preserve the started IPC write");
        let rejected = fixture.request_capacity_rejection(LEN).await;
        assert!(rejected.starts_with(b"HTTP/1.1 503 "));
        assert!(String::from_utf8_lossy(&rejected).contains("pre_dispatch"));
        assert_eq!(fixture.probe.calls[2].load(Ordering::SeqCst), 0, "exhausted slot rejects dispatch while target owner remains");
        fixture.release(0);
        let other_result = bounded(&mut other).await;
        other_joined = true;
        assert_eq!(other_result.unwrap().unwrap().into_owned_bytes().unwrap(), vec![0; 32], "already-dispatched RID must finish before the target writer resumes");
        assert!(fixture.client.is_connected());
        assert_eq!((fixture.state.forwarding.snapshot().used_operations, fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes), (1, expected_upload + expected_download));
        write_release.take().unwrap().send(()).unwrap();
        bounded(fixture.probe.entered[1].notified()).await;
        eventually(|| fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes == expected_download).await;
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1, "reply is still blocked with only its download window charged");
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1, "complete input reaches real upstream callback once after the writer resumes");
        fixture.release(1);
        eventually(|| fixture.state.forwarding.snapshot().used_operations == 0).await;
        eventually(|| fixture.client.pending_len_for_test() == 0).await;
        assert_eq!(fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes, 0);
        let ping = bounded(fixture.client.call_bound_phased(&fixture.binding, "ping", &[7; LEN], &CallMetadata::empty())).await.unwrap();
        assert_eq!(ping.into_owned_bytes().unwrap(), vec![2; 32]);
        let current = fixture.state.local_route("grid").expect("HTTP disconnect must not withdraw route");
        assert_eq!(current.route_uid, fixture.entry.route_uid);
        let (lease, _, _) = bounded(fixture.state.acquire_upstream_for_route(&fixture.entry)).await.unwrap_or_else(|_| panic!("same pooled IPC acquire failed"));
        assert!(Arc::ptr_eq(&lease.client(), &fixture.client), "same-client ping cannot be concealed by reconnecting");
        drop(lease);
        assert_eq!(fixture.probe.calls.each_ref().map(|calls| calls.load(Ordering::SeqCst)), [1, 1, 1]);
        assert_eq!(fixture.state.domain_snapshot().memory.used_bytes, 0);
        let bytes_written_before_pause = match pause_point {
            WriterPausePoint::BeforeFirstByte => 0,
            WriterPausePoint::AfterEightBytePrefix => 8,
        };
        eprintln!("[relay-forwarding] real H1 full_input=32 write_started=true bytes_written_before_pause={bytes_written_before_pause} same_client=true pending={} retention={:?}", fixture.client.pending_len_for_test(), fixture.state.forwarding.snapshot());
    }).catch_unwind().await;
    // Release the one-shot writer even after assertion failure, then release
    // bounded callback waits and confirm both actual listener tasks exit.
    if let Some(release) = acquire_release.take() {
        let _ = release.send(());
    }
    if let Some(release) = write_release.take() {
        let _ = release.send(());
    }
    fixture.client.set_write_pause_for_test(None);
    fixture.client.set_write_prefix_pause_for_test(None);
    fixture.release(0);
    fixture.release(1);
    if !other_joined {
        let _ = bounded(&mut other).await;
    }
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

// A complete unary response moves its charged cursor into Body. HTTP Bytes
// references then own the copied storage after both native work and Body end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unary_body_last_bytes_reference_refunds_download_window() {
    use futures::StreamExt;
    use tower::ServiceExt;

    const LEN: usize = 32;
    let memory_limit = 5 * LEN as u64;
    let expected_download = fair_share_window(memory_limit, LEN as u64, 0).1;
    let mut fixture = Fixture::start_with_input_len(Carrier::Inline, 1, memory_limit, LEN).await;
    fixture.release(1);
    let budget = fixture.state.forwarding.budget().clone();
    let result = AssertUnwindSafe(async {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/_c2/calls/call?route=grid&method=target");
        for line in fixture.head("target", "Content-Length: 32").lines().skip(1) {
            if let Some((name, value)) = line.split_once(':') {
                request = request.header(name, value.trim());
            }
        }
        let response = bounded(
            build_local_router(fixture.state.clone())
                .oneshot(request.body(axum::body::Body::from(vec![7; LEN])).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-length"], LEN.to_string());
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
        assert_eq!(budget.snapshot().memory.used_bytes, expected_download);
        let mut body = response.into_body().into_data_stream();
        let bytes = bounded(body.next()).await.unwrap().unwrap();
        assert_eq!(bytes.as_ref(), &[1; LEN]);
        let clone = bytes.clone();
        let slice = bytes.slice(7..12);
        drop(bytes);
        assert!(bounded(body.next()).await.is_none());
        drop(body);
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
        assert_eq!(
            budget.snapshot().memory.used_bytes,
            expected_download,
            "surviving Bytes retain the download window after the response body is dropped"
        );
        drop(clone);
        assert_eq!(
            budget.snapshot().memory.used_bytes,
            expected_download,
            "the final slice retains the full download window"
        );
        drop(slice);
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 0);
        assert_eq!(
            budget.snapshot().memory.used_bytes,
            0,
            "the final Bytes reference refunds its unique reservation"
        );
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1);
        assert!(fixture.client.is_connected());
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

// The first pause follows begin_io but precedes the first frame byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_after_ipc_write_begins_before_first_byte_preserves_same_client() {
    disconnect_during_ipc_write_preserves_same_client(WriterPausePoint::BeforeFirstByte).await;
}

// The second pause follows an actual write of the first eight frame bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_disconnect_after_real_eight_byte_ipc_prefix_preserves_same_client() {
    disconnect_during_ipc_write_preserves_same_client(WriterPausePoint::AfterEightBytePrefix).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eviction_during_ipc_frame_write_finishes_old_http_reply_and_reconnects() {
    const LEN: usize = 32;
    let mut fixture =
        Fixture::start_with_input_len(Carrier::Inline, 2, concurrent_forwarding_budget(LEN), LEN)
            .await;
    let (acquired_tx, acquired_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let mut resume = Some(resume_tx);
    let (write_started_tx, write_started_rx) = oneshot::channel();
    let (write_release_tx, write_release_rx) = oneshot::channel();
    let mut write_release = Some(write_release_tx);
    let result = AssertUnwindSafe(async {
        fixture
            .state
            .set_acquire_recheck_seam_for_test(acquired_tx, resume_rx);
        let socket = fixture.socket;
        let head = fixture.head("target", "Content-Length: 32");
        let old_request = tokio::spawn(async move {
            let mut stream = bounded(tokio::net::TcpStream::connect(socket))
                .await
                .unwrap();
            bounded(stream.write_all(head.as_bytes())).await.unwrap();
            bounded(stream.write_all(&[7; LEN])).await.unwrap();
            bounded(read_framed_reply(&mut stream)).await.unwrap()
        });
        bounded(acquired_rx)
            .await
            .expect("route-token lookup must complete");
        fixture
            .client
            .set_write_prefix_pause_for_test(Some((write_started_tx, write_release_rx)));
        resume.take().unwrap().send(()).unwrap();
        bounded(write_started_rx)
            .await
            .expect("eight real frame bytes must be written");
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
        let old = fixture.state.evict_connection("grid").unwrap();
        assert!(Arc::ptr_eq(&old, &fixture.client));
        fixture.state.clients.close(&old);
        assert!(!old.is_connected(), "deactivation must reject new calls");
        assert!(
            old.connection_observation().unwrap().snapshot().is_none(),
            "the started frame still owns the old connection"
        );
        assert!(
            bounded(old.call_bound_phased(
                &fixture.binding,
                "ping",
                &[7; LEN],
                &CallMetadata::empty()
            ))
            .await
            .is_err()
        );
        assert_eq!(fixture.probe.calls[2].load(Ordering::SeqCst), 0);
        assert!(
            !old_request.is_finished(),
            "started write must remain owned"
        );

        let mut new_stream = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(new_stream.write_all(fixture.head("ping", "Content-Length: 32").as_bytes()))
            .await
            .unwrap();
        bounded(new_stream.write_all(&[7; LEN])).await.unwrap();
        let new_reply = bounded(read_framed_reply(&mut new_stream)).await.unwrap();
        assert!(
            new_reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&new_reply)
        );
        assert_eq!(fixture.probe.calls[2].load(Ordering::SeqCst), 1);
        let (lease, _, _) = bounded(fixture.state.acquire_upstream_for_route(&fixture.entry))
            .await
            .unwrap_or_else(|_| panic!("new request must acquire a replacement upstream"));
        assert!(!Arc::ptr_eq(&lease.client(), &old));
        drop(lease);

        write_release.take().unwrap().send(()).unwrap();
        bounded(fixture.probe.entered[1].notified()).await;
        fixture.release(1);
        let old_reply = bounded(old_request).await.unwrap();
        assert!(
            old_reply.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&old_reply)
        );
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1);
        eventually(|| old.connection_observation().unwrap().snapshot().is_some()).await;
    })
    .catch_unwind()
    .await;
    if let Some(resume) = resume.take() {
        let _ = resume.send(());
    }
    if let Some(write_release) = write_release.take() {
        let _ = write_release.send(());
    }
    fixture.client.set_write_prefix_pause_for_test(None);
    fixture.release(1);
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_admitted_unknown_upload_can_finish_after_operation_admission_closes() {
    let mut fixture = Fixture::start(
        Carrier::Inline,
        1,
        forwarding_budget(Carrier::Inline, INPUT_LEN),
    )
    .await;
    let result = AssertUnwindSafe(async {
        let mut upload = bounded(tokio::net::TcpStream::connect(fixture.socket))
            .await
            .unwrap();
        bounded(
            upload.write_all(
                fixture
                    .head("target", "Transfer-Encoding: chunked")
                    .as_bytes(),
            ),
        )
        .await
        .unwrap();
        bounded(upload.write_all(b"8\r\n\x07\x07\x07\x07\x07\x07\x07\x07\r\n"))
            .await
            .unwrap();
        eventually(|| {
            fixture
                .state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes
                == initial_forwarding_charge(forwarding_budget(Carrier::Inline, INPUT_LEN), 8)
        })
        .await;
        assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
        fixture.state.forwarding.close();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), fixture.state.forwarding.drain())
                .await
                .is_err(),
            "closing admission cannot manufacture completed upload ownership"
        );
        // Closing operation admission does not revoke B for an admitted call.
        // Both sending windows were already reserved with the first segment.
        bounded(upload.write_all(format!("{:x}\r\n", INPUT_LEN - 8).as_bytes()))
            .await
            .unwrap();
        bounded(upload.write_all(&vec![7; INPUT_LEN - 8]))
            .await
            .unwrap();
        bounded(upload.write_all(b"\r\n0\r\n\r\n")).await.unwrap();
        bounded(async {
            tokio::select! {
                _ = fixture.probe.entered[1].notified() => {},
                reply = read_framed_reply(&mut upload) => {
                    let reply = reply.expect("admitted upload must retain complete HTTP framing");
                    panic!("admitted upload ended before resource entry: {}", String::from_utf8_lossy(&reply));
                },
            }
        }).await;
        // Input and upload storage refund after the write, leaving only the
        // download window while the response callback remains parked.
        eventually(|| {
            fixture
                .state
                .forwarding
                .budget()
                .clone()
                .snapshot()
                .memory
                .used_bytes
                == fair_share_window(forwarding_budget(Carrier::Inline, INPUT_LEN), 8, 8).1
        })
        .await;
        fixture.release(1);
        let reply = bounded(read_framed_reply(&mut upload)).await.unwrap();
        assert!(
            reply.starts_with(b"HTTP/1.1 200 "),
            "admitted call after close: {}",
            String::from_utf8_lossy(&reply)
        );
        bounded(fixture.state.forwarding.drain()).await;
        eventually(|| fixture.state.forwarding.budget().clone().snapshot().memory.used_bytes == 0).await;
        let refunded = fixture.state.forwarding.snapshot();
        let refunded_payload = fixture.state.forwarding.budget().clone().snapshot().memory;
        let expected_peak = initial_forwarding_charge(forwarding_budget(Carrier::Inline, INPUT_LEN), 8)
            + 2 * (INPUT_LEN as u64 - 8);
        assert_eq!(
            (
                refunded.used_operations,
                refunded_payload.used_bytes,
                refunded_payload.peak_bytes
            ),
            // First-segment admission takes input plus fair-share windows, then
            // remaining input bytes and upload-window widening reserve from slack.
            (0, 0, expected_peak)
        );
        assert_eq!(
            fixture.state.forwarding.source_faults(true),
            0,
            "complete HTTP source is not a sourcefault"
        );
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 1);
        assert!(fixture.state.local_route("grid").is_some());
        assert!(fixture.client.is_connected());
        let ping = bounded(fixture.client.call_bound_phased(
            &fixture.binding,
            "ping",
            &[7; INPUT_LEN],
            &CallMetadata::empty(),
        ))
        .await
        .unwrap();
        assert_eq!(ping.into_owned_bytes().unwrap(), vec![2; 32]);
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

const BODY_IDLE: Duration = Duration::from_millis(250);

fn expected_http_request(builder: http::request::Builder) -> http::request::Builder {
    builder
        .header("x-c2-expected-crm-ns", "test.echo")
        .header("x-c2-expected-crm-name", "Echo")
        .header("x-c2-expected-crm-ver", "0.1.0")
        .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
        .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
}

async fn assert_same_upstream(fixture: &Fixture) {
    let (lease, _, _) = bounded(fixture.state.acquire_upstream_for_route(&fixture.entry))
        .await
        .unwrap_or_else(|_| panic!("attested upstream must still be available"));
    assert!(Arc::ptr_eq(&fixture.client, &lease.client()));
    assert!(fixture.client.is_connected());
}

async fn start_edge(
    state: &Arc<RelayState>,
) -> (
    std::net::SocketAddr,
    tokio_util::sync::CancellationToken,
    JoinHandle<()>,
) {
    use super::transport::{EdgeLimits, HttpListener, ListenerSurface};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let config = state.config();
    let http = HttpListener {
        app: super::router::build_edge_router(state.clone()),
        surface: ListenerSurface::PublicEdge,
        tls: None,
        memory_budget: state.domain_snapshot().memory.limit_bytes,
        edge_limits: Some(EdgeLimits {
            max_connections: config.edge_max_connections,
            max_concurrent_streams: config.edge_max_concurrent_streams,
            handshake_timeout: config.effective_edge_handshake_timeout(),
            idle_timeout: config.edge_idle_timeout,
        }),
    };
    let task = tokio::spawn(http.serve(listener, stop.clone()));
    (addr, stop, task)
}

fn upload_config() -> RelayConfig {
    RelayConfig {
        request_body_idle_timeout: BODY_IDLE,
        edge_idle_timeout: BODY_IDLE,
        ..RelayConfig::default()
    }
}

fn assert_body_timeout(bytes: &[u8]) {
    let error = c2_http::decode_control_error(408, bytes).unwrap();
    assert_eq!(error.code, c2_error::ErrorCode::CallDeadlineExceeded);
    assert_eq!(error.details["stage"], "request_body_read");
    assert_eq!(error.details["dispatch_phase"], "pre_dispatch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h1_stalled_uploads_bound_memory_and_leave_the_ipc_connection_available() {
    let memory = c2_config::DEFAULT_MAX_PAYLOAD_SIZE;
    let fixture = Fixture::start_configured(
        Carrier::Inline,
        4,
        memory,
        32,
        upload_config(),
        server_budget(Carrier::Inline),
    )
    .await;
    let result = AssertUnwindSafe(async {
        for (framing, first_body) in [
            (format!("Content-Length: {}", memory - 2), vec![]),
            ("Content-Length: 4294967296".into(), vec![7; 64]),
            (
                format!("Content-Length: {}", 2 * c2_config::CHUNK_SIZE),
                vec![7; 64],
            ),
            (
                "Transfer-Encoding: chunked".into(),
                b"4\r\nbody\r\n".to_vec(),
            ),
        ] {
            let mut stalled = bounded(tokio::net::TcpStream::connect(fixture.socket))
                .await
                .unwrap();
            let mut head = fixture.head("target", &framing).into_bytes();
            head.extend_from_slice(&first_body);
            stalled.write_all(&head).await.unwrap();
            eventually(|| fixture.state.domain_snapshot().memory.used_bytes != 0).await;
            assert_eq!(fixture.state.forwarding.snapshot().used_operations, 1);
            let used = fixture.state.domain_snapshot().memory.used_bytes;
            assert!(
                used <= 2 * c2_config::CHUNK_SIZE + 4,
                "{framing}: {used} bytes"
            );
            assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);

            let mut sibling = bounded(tokio::net::TcpStream::connect(fixture.socket))
                .await
                .unwrap();
            let mut ping = fixture.head("ping", "Content-Length: 32").into_bytes();
            ping.extend_from_slice(&[7; 32]);
            sibling.write_all(&ping).await.unwrap();
            let reply = tokio::time::timeout(BODY_IDLE / 2, read_framed_reply(&mut sibling))
                .await
                .expect("a sibling must finish within the stalled upload's deadline")
                .unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 200 "));
            eventually(|| fixture.state.forwarding.snapshot().used_operations == 1).await;

            let reply = bounded(read_framed_reply(&mut stalled)).await.unwrap();
            assert!(
                reply.starts_with(b"HTTP/1.1 408 "),
                "{}",
                String::from_utf8_lossy(&reply)
            );
            let end = reply
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap();
            assert_body_timeout(&reply[end + 4..]);
            eventually(|| fixture.state.domain_snapshot().memory.used_bytes == 0).await;
            assert_eq!(fixture.state.forwarding.snapshot().used_operations, 0);
            assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
            assert_same_upstream(&fixture).await;
        }
    })
    .catch_unwind()
    .await;
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_edge_h1_and_h2_unary_calls_outlive_upload_and_edge_idle_timeouts() {
    let mut fixture = Fixture::start_configured(
        Carrier::Inline,
        4,
        1024 * 1024,
        32,
        upload_config(),
        server_budget(Carrier::Inline),
    )
    .await;
    let (edge, stop, task) = start_edge(&fixture.state).await;
    let result = AssertUnwindSafe(async {
        for (index, (method, version)) in [
            ("other", http::Version::HTTP_11),
            ("target", http::Version::HTTP_2),
        ]
        .into_iter()
        .enumerate()
        {
            let builder = crate::test_http::client_builder().no_proxy().timeout(STEP);
            let client = if version == http::Version::HTTP_2 {
                builder.http2_prior_knowledge()
            } else {
                builder.http1_only()
            }
            .build()
            .unwrap();
            let parts = expected_http_request(http::Request::builder())
                .body(())
                .unwrap();
            let mut call = Box::pin(
                client
                    .post(format!(
                        "http://{edge}{}?route=grid&method={method}",
                        c2_http::CALL_PATH
                    ))
                    .headers(parts.headers().clone())
                    .body(vec![7; 32])
                    .send(),
            );
            let entered = fixture.probe.entered[index].notified();
            tokio::select! {
                response = &mut call => panic!("call ended before entering Host: {response:?}"),
                _ = bounded(entered) => {}
            }
            assert!(
                tokio::time::timeout(4 * BODY_IDLE, &mut call)
                    .await
                    .is_err()
            );
            fixture.release(index);
            let response = bounded(call).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.version(), version);
            assert_eq!(
                bounded(response.bytes()).await.unwrap(),
                vec![index as u8; 32]
            );
        }
        assert_same_upstream(&fixture).await;
    })
    .catch_unwind()
    .await;
    fixture.release(0);
    fixture.release(1);
    stop.cancel();
    bounded(task).await.unwrap();
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2_empty_data_frames_do_not_extend_the_upload_deadline() {
    use axum::body::Bytes;
    let fixture = Fixture::start_configured(
        Carrier::Inline,
        4,
        1024 * 1024,
        32,
        upload_config(),
        server_budget(Carrier::Inline),
    )
    .await;
    let (addr, stop, driver) = start_edge(&fixture.state).await;
    let result = AssertUnwindSafe(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let reader = tokio::spawn(conn);
        let request = expected_http_request(
            http::Request::post(format!(
                "http://{addr}{}?route=grid&method=target",
                c2_http::CALL_PATH
            ))
            .version(http::Version::HTTP_2),
        )
        .header("content-length", "32")
        .body(())
        .unwrap();
        let (response, mut upload) = send.send_request(request, false).unwrap();
        tokio::pin!(response);
        let mut tick = tokio::time::interval(BODY_IDLE / 8);
        let response = tokio::time::timeout(3 * BODY_IDLE, async {
            loop {
                tokio::select! {
                    biased;
                    response = &mut response => break response.unwrap(),
                    _ = tick.tick() => {
                        if upload.send_data(Bytes::new(), false).is_err() {
                            break response.await.unwrap();
                        }
                    }
                }
            }
        })
        .await
        .expect("empty DATA frames must not keep the upload alive");
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(part) = bounded(body.data()).await {
            bytes.extend_from_slice(&part.unwrap());
        }
        assert_body_timeout(&bytes);
        assert_eq!(fixture.probe.calls[1].load(Ordering::SeqCst), 0);
        assert_same_upstream(&fixture).await;
        drop((send, upload, body));
        bounded(reader).await.unwrap().unwrap();
    })
    .catch_unwind()
    .await;
    stop.cancel();
    bounded(driver).await.unwrap();
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edge_h2_checks_routes_before_waiting_for_request_body_end() {
    let state = super::test_support::test_state_for_client();
    let (addr, stop, driver) = start_edge(&state).await;
    let result = AssertUnwindSafe(async {
        use c2_http::{OUTCOME_PATH, RECOVER_PATH, TOPIC_SUBSCRIBE_PATH};
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let reader = tokio::spawn(conn);
        for (method, path, query) in [
            ("GET", OUTCOME_PATH, "route=missing"),
            ("POST", RECOVER_PATH, "route=missing&method=ping"),
            ("POST", TOPIC_SUBSCRIBE_PATH, "route=missing&topic=state"),
        ] {
            let request = expected_http_request(
                http::Request::builder()
                    .method(method)
                    .uri(format!("http://{addr}{path}?{query}"))
                    .version(http::Version::HTTP_2),
            )
            .header("x-c2-call-id", "missing")
            .header("accept", c2_http::topic_wire::MEDIA_TYPE)
            .header("x-c2-topic-start", "latest")
            .header("x-c2-topic-on-lag", "skip")
            .body(())
            .unwrap();
            let (response, upload) = send.send_request(request, false).unwrap();
            let response = bounded(response).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            drop(upload);
        }
        drop(send);
        bounded(reader).await.unwrap().unwrap();
    })
    .catch_unwind()
    .await;
    stop.cancel();
    bounded(driver).await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edge_h2_header_list_limit_keeps_full_call_metadata_and_the_connection_usable() {
    let state = super::test_support::test_state_for_client();
    let (addr, stop, driver) = start_edge(&state).await;
    let result = AssertUnwindSafe(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let reader = tokio::spawn(conn);
        // The header value alone occupies 64 KiB. The header name, entry
        // overhead and pseudo-headers put the list over the receive limit.
        let request = http::Request::get(format!("http://{addr}/health"))
            .version(http::Version::HTTP_2)
            .header(
                "x-test-header",
                "a".repeat(crate::relay::EDGE_MAX_HEADER_LIST_SIZE as usize),
            )
            .body(())
            .unwrap();
        let (response, _) = send.send_request(request, true).unwrap();
        assert_eq!(
            bounded(response).await.unwrap().status(),
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
        );

        // Many tiny headers also exceed the 64 KiB RFC 7541 header-list size
        // budget (32 bytes overhead per entry plus name/value bytes).
        let mut many_entries =
            http::Request::get(format!("http://{addr}/health")).version(http::Version::HTTP_2);
        for _ in 0..2_100 {
            many_entries = many_entries.header("x", "a");
        }
        let (response, _) = send
            .send_request(many_entries.body(()).unwrap(), true)
            .unwrap();
        assert_eq!(
            bounded(response).await.unwrap().status(),
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
        );

        let mut request = expected_http_request(
            http::Request::get(format!("http://{addr}/health")).version(http::Version::HTTP_2),
        );
        let entry_len = c2_config::MAX_CALL_METADATA_TOTAL_BYTES / 4;
        for index in 0..4 {
            let key = format!("context{index}");
            let value = "v".repeat(entry_len - key.len());
            request = request.header(format!("x-c2-meta-{key}"), value);
        }
        let request = request.body(()).unwrap();
        let metadata = c2_http::http_wire::metadata_from_headers(request.headers()).unwrap();
        assert_eq!(
            metadata.total_bytes(),
            c2_config::MAX_CALL_METADATA_TOTAL_BYTES
        );
        let (response, _) = send.send_request(request, true).unwrap();
        assert_eq!(bounded(response).await.unwrap().status(), StatusCode::OK);
        drop(send);
        bounded(reader).await.unwrap().unwrap();
    })
    .catch_unwind()
    .await;
    stop.cancel();
    bounded(driver).await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_h2_invalid_topic_confirms_reject_before_body_wait_and_leave_outcome_controls_free() {
    let fixture = Fixture::start_configured(
        Carrier::Inline,
        64,
        1024 * 1024,
        32,
        upload_config(),
        server_budget(Carrier::Inline),
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let http = super::transport::HttpListener {
        app: super::router::build_local_router(fixture.state.clone()),
        surface: super::transport::ListenerSurface::LocalControl,
        tls: None,
        memory_budget: fixture.state.domain_snapshot().memory.limit_bytes,
        edge_limits: None,
    };
    let driver = tokio::spawn(http.serve(listener, stop.clone()));
    let result = AssertUnwindSafe(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let reader = tokio::spawn(conn);
        let confirm = || {
            expected_http_request(
                http::Request::post(format!(
                    "http://{addr}{}?route=grid&topic=state",
                    c2_http::TOPIC_CONFIRM_PATH
                ))
                .version(http::Version::HTTP_2),
            )
            .header("x-c2-relay-origin-only", "1")
            .header("x-c2-expected-registration", "0".repeat(64))
            .header("x-c2-topic-upstream-token", "0".repeat(32))
            .body(())
            .unwrap()
        };
        let permits = fixture.state.outcome_queries.available_permits();
        assert_eq!(permits, 64);

        let stalled: Vec<_> = (0..65)
            .map(|_| send.send_request(confirm(), false).unwrap())
            .collect();
        for (response, upload) in stalled {
            let response = bounded(response).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let mut body = response.into_body();
            let bytes = bounded(body.data()).await.unwrap().unwrap();
            assert_eq!(
                c2_http::decode_control_error(503, &bytes).unwrap().code,
                c2_error::ErrorCode::ResourceClosed
            );
            drop(upload);
        }
        assert_eq!(fixture.state.outcome_queries.available_permits(), permits);
        drop(send);
        bounded(reader).await.unwrap().unwrap();
    })
    .catch_unwind()
    .await;
    stop.cancel();
    bounded(driver).await.unwrap();
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_http_calls_reuse_one_host_connection_without_control_overflow() {
    use axum::body::Bytes;
    const CALLS: u64 = 128;
    let fixture = Fixture::start_configured(
        Carrier::Inline,
        CALLS,
        32 * 1024 * 1024,
        32,
        RelayConfig::default(),
        DomainBudget::from_limits(&DomainLimits {
            max_outstanding_calls: CALLS,
            ..Default::default()
        }),
    )
    .await;
    let (addr, stop, driver) = start_edge(&fixture.state).await;
    let result = AssertUnwindSafe(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let reader = tokio::spawn(conn);
        let request = || {
            expected_http_request(
                http::Request::post(format!(
                    "http://{addr}{}?route=grid&method=ping",
                    c2_http::CALL_PATH
                ))
                .version(http::Version::HTTP_2),
            )
            .header("content-length", "32")
            .body(())
            .unwrap()
        };

        let mut calls = Vec::new();
        for _ in 0..CALLS {
            bounded(std::future::poll_fn(|cx| send.poll_ready(cx)))
                .await
                .unwrap();
            let (response, mut upload) = send.send_request(request(), false).unwrap();
            upload
                .send_data(Bytes::from_static(&[7; 32]), true)
                .unwrap();
            calls.push(async move {
                let response = response.await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let mut body = response.into_body();
                let mut bytes = Vec::new();
                while let Some(part) = body.data().await {
                    bytes.extend_from_slice(&part.unwrap());
                }
                assert_eq!(bytes, vec![2; 32]);
            });
        }
        bounded(futures::future::join_all(calls)).await;
        assert_eq!(
            fixture.probe.calls[2].load(Ordering::SeqCst),
            CALLS as usize
        );
        assert_same_upstream(&fixture).await;
        drop(send);
        bounded(reader).await.unwrap().unwrap();
    })
    .catch_unwind()
    .await;
    stop.cancel();
    bounded(driver).await.unwrap();
    fixture.stop().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
