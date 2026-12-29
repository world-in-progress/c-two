//! Real relay-owned budget/lifetime regressions (phase 2).
//!
//! The first five tests cover RelayState -> IpcClient -> LocalStream -> Server,
//! not HTTP. Connections perform real identity/contract/token handshakes; no
//! injected pools, synthetic reservations, or acquire bypass.
//! The last test uses an actual TCP listener and build_local_router, including an
//! incomplete HTTP Content-Length upload and a later complete HTTP call.
//! IPC endpoints have unique owner incarnations. Reply reassembly is copied
//! into a local Vec before a public call returns; budget peaks and refunds
//! observe its real transport allocation during admission.
//! The HTTP EOF case requires pre_dispatch and the original healthy client;
//! it intentionally rejects the baseline's pre-publication classification bug.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::relay::RelayConfig;
use c2_config::{CallMetadata, DomainLimits, LocalEndpointContext};
use c2_ipc::{IpcClient, IpcError, ResponseData, RouteBinding};
use c2_mem::{DedicatedSegment, DomainBudget, DomainSnapshot};
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, RouteBuildSpec, SchedulerLimits, Server,
    ServerIdentity, ServerIpcConfig,
};
use futures::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::conn_pool::{CachedClient, UpstreamLease};
use super::router::build_local_router;
use super::state::{RegisterCommitResult, RelayState};
use super::test_support::{NoopDisseminator, TEST_ABI_HASH, TEST_SIGNATURE_HASH};
use super::types::RouteEntry;

const PAYLOAD_LEN: usize = 32 * 1024;
const HTTP_PAYLOAD_LEN: usize = c2_config::CHUNK_SIZE as usize + 128;
const REPLY_LEN: usize = 2 * c2_config::CHUNK_SIZE as usize;
const HTTP_REPLY_LEN: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(10);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(DEADLINE, future)
        .await
        .expect("real transport/lifecycle step exceeded 10s")
}

// Aborting a failed test's parked call drops its body future and real armed
// RequestBlock. The normal path still joins it and checks the actual result.
struct PendingCall<T>(JoinHandle<T>);

impl<T> PendingCall<T> {
    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for PendingCall<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn unique_id() -> String {
    format!(
        "rm_{}_{}_{:x}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn payload(len: usize, marker: u8) -> Vec<u8> {
    (0..len).map(|i| marker.wrapping_add(i as u8)).collect()
}

fn budget(memory: u64, file_spill: u64) -> DomainBudget {
    DomainBudget::from_limits(&DomainLimits {
        memory_budget_bytes: memory,
        file_spill_budget_bytes: file_spill,
        max_outstanding_calls: 64,
    })
}

fn state(memory: u64, file_spill: u64) -> Arc<RelayState> {
    Arc::new(RelayState::new_with_budget(
        Arc::new(RelayConfig {
            relay_id: unique_id(),
            ..RelayConfig::default()
        }),
        Arc::new(NoopDisseminator),
        LocalEndpointContext::default_for_platform().unwrap(),
        budget(memory, file_spill),
    ))
}

/// Checks the owned request bytes after the server has released its transport
/// carrier. Large replies force the server's checked chunk fallback and the
/// relay's real receive allocation.
struct Probe {
    expected: Vec<u8>,
    reply: Vec<u8>,
    large_reply: bool,
    calls: AtomicUsize,
}

impl CrmCallback for Probe {
    fn invoke_recycled(
        &self,
        _route: &str,
        method: u16,
        request: c2_server::RecycledBytes,
        _response_pool: Arc<c2_server::ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        if method == 1 {
            assert!(
                request.is_empty(),
                "response-only method has an inline empty request"
            );
        } else {
            assert_eq!(request.as_ref(), self.expected);
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ResponseMeta::Inline(if self.large_reply || method == 1 {
            self.reply.clone()
        } else {
            b"ok".to_vec()
        }))
    }
}

struct Upstream {
    server: Arc<Server>,
    task: JoinHandle<Result<(), c2_server::server::ServerError>>,
    entry: RouteEntry,
    probe: Arc<Probe>,
}

impl Upstream {
    async fn start(state: &RelayState, name: &str, marker: u8, large_reply: bool) -> Self {
        Self::start_with_payload_lengths(state, name, marker, large_reply, PAYLOAD_LEN, REPLY_LEN)
            .await
    }

    async fn start_with_payload_lengths(
        state: &RelayState,
        name: &str,
        marker: u8,
        large_reply: bool,
        payload_len: usize,
        reply_len: usize,
    ) -> Self {
        let id = unique_id();
        let address = format!("ipc://{id}");
        // This domain can copy a request into local bytes but cannot allocate
        // the larger SHM reply, forcing real reply reassembly in the relay.
        let server = Arc::new(
            Server::new_with_identity_endpoint_and_budget(
                state.endpoint_context().endpoint(&address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: id.clone(),
                    server_instance_id: format!("{id}-i"),
                },
                budget((payload_len + PAYLOAD_LEN) as u64, 0),
            )
            .unwrap(),
        );
        let probe = Arc::new(Probe {
            expected: payload(payload_len, marker),
            reply: payload(reply_len, marker),
            large_reply,
            calls: AtomicUsize::new(0),
        });
        let route = server
            .build_route(
                RouteBuildSpec {
                    name: name.into(),
                    crm_ns: "test.echo".into(),
                    crm_name: "Echo".into(),
                    crm_ver: "0.1.0".into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    method_names: vec!["probe".into(), "reply".into()],
                    access_map: HashMap::new(),
                    concurrency_mode: ConcurrencyMode::ReadParallel,
                    limits: SchedulerLimits::default(),
                },
                probe.clone(),
            )
            .unwrap();
        let reservation = server.reserve_route(route).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
        let running = server.clone();
        let task = tokio::spawn(async move { running.run().await });
        bounded(server.wait_until_responsive(Duration::from_secs(2)))
            .await
            .unwrap();
        // Attestation uses its own real, lazy control-plane connection.
        let mut attestor =
            IpcClient::with_endpoint(state.endpoint_context().endpoint(&address).unwrap()).unwrap();
        bounded(attestor.connect()).await.unwrap();
        let contract = attestor.route_contract(name).unwrap().unwrap();
        let attestation = bounded(attestor.attest_route_for_registration(&contract))
            .await
            .unwrap();
        let entry = match test_commit_registration!(
            state,
            name.into(),
            id.clone(),
            format!("{id}-i"),
            address,
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            attestation.max_payload_size,
            attestation.route_uid,
            None,
        ) {
            RegisterCommitResult::Registered { entry } => entry,
            _ => panic!("attested live upstream registration failed"),
        };
        bounded(attestor.close()).await;
        Self {
            server,
            task,
            entry,
            probe,
        }
    }

    async fn acquire(&self, state: &RelayState) -> (UpstreamLease, Arc<IpcClient>, RouteBinding) {
        let (lease, binding, _) = match bounded(state.acquire_upstream_for_route(&self.entry)).await
        {
            Ok(value) => value,
            Err(_) => panic!("real attested upstream acquisition failed"),
        };
        assert_eq!(binding.route_name(), self.entry.name);
        let client = lease.client();
        assert!(client.is_connected());
        assert_eq!(client.server_id(), self.entry.server_id.as_deref());
        assert_eq!(
            client.server_instance_id(),
            self.entry.server_instance_id.as_deref()
        );
        (lease, client, binding)
    }

    async fn stop(self, state: &RelayState) {
        if let Some(client) = state.evict_connection(&self.entry.name) {
            close(&client).await;
        }
        bounded(self.server.shutdown_and_wait(Duration::from_secs(2)))
            .await
            .unwrap();
        bounded(self.task).await.unwrap().unwrap();
        assert!(
            !self.server.is_running(),
            "listener/server task must finish normally"
        );
        let budget = self.server.domain_snapshot();
        eprintln!(
            "[relay-memory] {} route={} callbacks={} server-after-join={budget:?}",
            state.relay_id(),
            self.entry.name,
            self.probe.calls.load(Ordering::SeqCst),
        );
        assert_eq!(
            (
                budget.memory.used_bytes,
                budget.file_spill.used_bytes,
                budget.operations.used_operations
            ),
            (0, 0, 0),
            "callbacks and server shutdown must refund actual receive carriers"
        );
        #[cfg(unix)]
        assert!(!std::path::Path::new(self.server.local_endpoint().os_name()).exists());
    }
}

async fn close(client: &IpcClient) {
    assert!(
        bounded(client.close_shared_bounded(Duration::from_secs(2))).await,
        "close must confirm joins and pool detach, not silently time out"
    );
    assert!(!client.is_connected());
}

fn snapshot(state: &RelayState, label: &str) -> DomainSnapshot {
    let s = state.domain_snapshot();
    eprintln!("[relay-memory] {} {label}: {s:?}", state.relay_id());
    for cell in [s.memory, s.file_spill] {
        assert!(cell.peak_bytes <= cell.limit_bytes);
        assert!(cell.used_bytes <= cell.limit_bytes);
    }
    s
}

fn refunded(state: &RelayState) {
    let s = snapshot(state, "refunded");
    assert_eq!(
        (
            s.memory.used_bytes,
            s.file_spill.used_bytes,
            s.operations.used_operations
        ),
        (0, 0, 0)
    );
}

async fn call(client: &IpcClient, binding: &RouteBinding, upstream: &Upstream) -> ResponseData {
    bounded(client.call_bound(
        binding,
        "probe",
        &upstream.probe.expected,
        &CallMetadata::empty(),
    ))
    .await
    .unwrap()
}

fn expect_inline(response: ResponseData) -> Vec<u8> {
    let ResponseData::Inline(bytes) = response else {
        panic!("probe verdict must use the inline response carrier");
    };
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn different_upstreams_share_request_budget_and_fall_back_to_inline() {
    // One real dedicated allocation fits exactly; two cannot fit together.
    let charge = DedicatedSegment::required_shm_size(PAYLOAD_LEN).unwrap() as u64;
    let state = state(charge, 0);
    let a = Upstream::start(&state, "a", 17, false).await;
    let b = Upstream::start(&state, "b", 93, false).await;
    assert_ne!(a.entry.ipc_address, b.entry.ipc_address);
    // Both real endpoints independently serve the request before contention.
    for upstream in [&a, &b] {
        let (lease, client, binding) = upstream.acquire(&state).await;
        assert_eq!(
            expect_inline(call(&client, &binding, upstream).await),
            b"ok"
        );
        drop(lease);
        close(&state.evict_connection(&upstream.entry.name).unwrap()).await;
        refunded(&state);
    }
    let (lease_a, client_a, binding_a) = a.acquire(&state).await;
    let (lease_b, client_b, binding_b) = b.acquire(&state).await;
    let before = snapshot(&state, "requests-before-overlap");
    let (ready_tx, ready_rx) = oneshot::channel();
    let (body_tx, body_rx) = oneshot::channel();
    let pending = PendingCall(tokio::spawn(async move {
        // IpcClient allocates its real SHM block before polling the body.
        // No frame is published until this channel provides the entire body.
        let stream = futures::stream::once(async move {
            let _ = ready_tx.send(());
            body_rx.await.map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "test body producer cancelled",
                )
            })
        });
        let response = client_a
            .call_bound_sized_stream(
                &binding_a,
                "probe",
                PAYLOAD_LEN as u64,
                stream,
                &CallMetadata::empty(),
            )
            .await;
        drop(lease_a);
        response
    }));
    bounded(ready_rx).await.unwrap();
    let held = snapshot(&state, "request-a-unpublished");
    assert_eq!(held.memory.used_bytes, charge);
    assert!(
        state
            .evict_idle(0)
            .iter()
            .all(|(_, client)| client.is_none()),
        "active leases prevent idle eviction"
    );
    assert_eq!(expect_inline(call(&client_b, &binding_b, &b).await), b"ok");
    let competed = snapshot(&state, "request-b-fallback");
    assert_eq!(competed.memory.peak_bytes, charge);
    assert!(competed.memory.rejected_allocations > before.memory.rejected_allocations);
    assert!(competed.memory.rejected_bytes >= before.memory.rejected_bytes + charge);
    body_tx.send(a.probe.expected.clone()).unwrap();
    assert_eq!(
        expect_inline(bounded(pending.join()).await.unwrap().unwrap()),
        b"ok"
    );
    drop(lease_b);
    assert_eq!(a.probe.calls.load(Ordering::SeqCst), 2);
    assert_eq!(b.probe.calls.load(Ordering::SeqCst), 2);
    a.stop(&state).await;
    b.stop(&state).await;
    refunded(&state);
}

// A real request lease competes with a reply on a distinct connection for
// the same memory cell. The reply can instead use the relay's file-spill cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpublished_request_and_reply_reassembly_compete_for_same_memory_budget() {
    let reply_charge = DedicatedSegment::required_shm_size(REPLY_LEN).unwrap() as u64;
    let memory = reply_charge + 8;
    let state = state(memory, REPLY_LEN as u64);
    let request_charge = c2_config::PoolConfig::primary_for_budget(memory).segment_size as u64;
    let a = Upstream::start(&state, "request", 23, false).await;
    let b = Upstream::start(&state, "reply", 181, true).await;
    let (lease_b, client_b, binding_b) = b.acquire(&state).await;
    assert_eq!(
        expect_inline(
            bounded(client_b.call_bound(&binding_b, "reply", &[], &CallMetadata::empty()))
                .await
                .unwrap()
        ),
        b.probe.reply
    );
    let standalone = snapshot(&state, "reply-reassembly-alone");
    assert!(standalone.memory.peak_bytes >= reply_charge);
    assert_eq!(standalone.file_spill.peak_bytes, 0);

    let (lease_a, client_a, binding_a) = a.acquire(&state).await;
    let (ready_tx, ready_rx) = oneshot::channel();
    let (body_tx, body_rx) = oneshot::channel();
    let pending = PendingCall(tokio::spawn(async move {
        let stream = futures::stream::once(async move {
            ready_tx.send(()).unwrap();
            body_rx.await.map_err(std::io::Error::other)
        });
        let response = client_a
            .call_bound_sized_stream(
                &binding_a,
                "probe",
                PAYLOAD_LEN as u64,
                stream,
                &CallMetadata::empty(),
            )
            .await;
        drop(lease_a);
        response
    }));
    bounded(ready_rx).await.unwrap();
    let held = snapshot(&state, "request-SHM-held-before-reply");
    assert_eq!(held.memory.used_bytes, request_charge);
    assert_eq!(
        expect_inline(
            bounded(client_b.call_bound(&binding_b, "reply", &[], &CallMetadata::empty()))
                .await
                .unwrap()
        ),
        b.probe.reply
    );
    let overlap = snapshot(&state, "reply-used-file-spill");
    assert_eq!(overlap.memory.used_bytes, request_charge);
    assert!(overlap.memory.rejected_allocations > held.memory.rejected_allocations);
    assert_eq!(overlap.file_spill.peak_bytes, REPLY_LEN as u64);
    assert_eq!(overlap.file_spill.used_bytes, 0);
    body_tx.send(a.probe.expected.clone()).unwrap();
    assert_eq!(
        expect_inline(bounded(pending.join()).await.unwrap().unwrap()),
        b"ok"
    );
    assert_eq!(a.probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.probe.calls.load(Ordering::SeqCst), 2);
    drop(lease_b);
    a.stop(&state).await;
    b.stop(&state).await;
    refunded(&state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_reply_admission_uses_shared_file_spill_and_preserves_healthy_connections() {
    for file_limit in [REPLY_LEN as u64, 0] {
        let state = state(64, file_limit);
        let a = Upstream::start(&state, "a", 31, false).await;
        let b = Upstream::start(&state, "b", 149, false).await;
        for upstream in [&a, &b] {
            let (_lease, client, binding) = upstream.acquire(&state).await;
            let previous = snapshot(&state, "before-response-admission");
            let result =
                bounded(client.call_bound(&binding, "reply", &[], &CallMetadata::empty())).await;
            if file_limit == 0 {
                assert!(
                    matches!(
                        result,
                        Err(IpcError::ResponseFailure(inner))
                            if matches!(*inner, IpcError::Chunk(c2_ipc::client::ChunkError::Capacity(_)))
                    ),
                    "local reply admission must fail only this call"
                );
                assert_eq!(
                    expect_inline(call(&client, &binding, upstream).await),
                    b"ok"
                );
            } else {
                assert_eq!(expect_inline(result.unwrap()), upstream.probe.reply);
            }
            let after = snapshot(&state, "after-response-admission");
            assert_eq!(after.memory.used_bytes, 0);
            assert_eq!(after.file_spill.used_bytes, 0);
            assert!(after.memory.rejected_allocations > previous.memory.rejected_allocations);
            if file_limit == 0 {
                assert_eq!(
                    after.file_spill.rejected_allocations,
                    previous.file_spill.rejected_allocations + 1
                );
                assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 2);
            } else {
                assert_eq!(after.file_spill.peak_bytes, REPLY_LEN as u64);
                assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 1);
            }
            assert!(client.is_connected());
        }
        a.stop(&state).await;
        b.stop(&state).await;
        refunded(&state);
    }
}

fn http_headers(entry: &RouteEntry) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    for (key, value) in [
        ("x-c2-expected-crm-ns", entry.crm_ns.as_str()),
        ("x-c2-expected-crm-name", entry.crm_name.as_str()),
        ("x-c2-expected-crm-ver", entry.crm_ver.as_str()),
        ("x-c2-expected-abi-hash", entry.abi_hash.as_str()),
        (
            "x-c2-expected-signature-hash",
            entry.signature_hash.as_str(),
        ),
    ] {
        headers.insert(key, value.parse().unwrap());
    }
    headers
}

// Real HTTP -> router -> RelayState -> LocalStream/IPC. The follow-up lookup
// exchanges control frames on the original client; a cached token binding
// alone is insufficient to prove liveness. Neither invokes a resource method.
async fn exercise_http_upload(
    state: &Arc<RelayState>,
    upstream: &Upstream,
    original_client: &Arc<IpcClient>,
    address: std::net::SocketAddr,
    shm_charge: u64,
) {
    let mut upload = bounded(tokio::net::TcpStream::connect(address))
        .await
        .unwrap();
    let mut head = format!(
        "POST /_c2/calls/call?route=http&method=probe HTTP/1.1\r\nHost: {address}\r\nContent-Length: {HTTP_PAYLOAD_LEN}\r\nConnection: close\r\n"
    );
    for (key, value) in &http_headers(&upstream.entry) {
        head.push_str(&format!(
            "{}: {}\r\n",
            key.as_str(),
            value.to_str().unwrap()
        ));
    }
    head.push_str("\r\n");
    bounded(upload.write_all(head.as_bytes())).await.unwrap();
    const FIRST: usize = c2_config::CHUNK_SIZE as usize + 64;
    let copy_windows = 2 * c2_config::CHUNK_SIZE;
    bounded(upload.write_all(&upstream.probe.expected[..64]))
        .await
        .unwrap();
    bounded(async {
        while original_client.pending_len_for_test() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(state.domain_snapshot().memory.used_bytes, copy_windows);
    bounded(upload.write_all(&upstream.probe.expected[64..FIRST]))
        .await
        .unwrap();
    bounded(async {
        while state.domain_snapshot().memory.used_bytes < copy_windows + shm_charge {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let live = snapshot(&state, "HTTP-upload-before-publication");
    assert_eq!(live.memory.used_bytes, copy_windows + shm_charge);
    assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 0);
    assert!(
        state
            .evict_idle(0)
            .iter()
            .all(|(_, client)| client.is_none())
    );
    // A real TCP write EOF, not cancellation of an in-process handler future.
    bounded(upload.shutdown()).await.unwrap();
    let mut reply = Vec::new();
    bounded(upload.read_to_end(&mut reply)).await.unwrap();
    drop(upload);
    eprintln!(
        "[relay-memory] HTTP incomplete upload EOF: response={}",
        String::from_utf8_lossy(&reply)
    );
    assert_eq!(
        upstream.probe.calls.load(Ordering::SeqCst),
        0,
        "partial HTTP body must never publish IPC call",
    );
    let header_end = reply
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("actual HTTP EOF must return a framed error response");
    assert!(
        reply.starts_with(b"HTTP/1.1 502 "),
        "expected an HTTP body-read error, received {}",
        String::from_utf8_lossy(&reply)
    );
    let error: serde_json::Value = serde_json::from_slice(&reply[header_end + 4..]).unwrap();
    assert_eq!(error["code"], 702);
    assert_eq!(error["details"]["route"], "http");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("request body stream error")
    );
    assert_eq!(
        error["details"]["dispatch_phase"], "pre_dispatch",
        "HTTP EOF occurred while preparing SHM, before IPC publication; do not classify it as possible dispatch or evict the healthy client: {error}",
    );
    assert!(
        original_client.is_connected(),
        "pre-publication HTTP EOF closed the original healthy IPC client"
    );
    assert!(
        matches!(
            state.connection_lookup(&upstream.entry.name),
            CachedClient::Ready { .. }
        ),
        "pre-publication HTTP EOF lost the healthy Ready slot before idle eviction"
    );
    let expected = original_client
        .route_contract(&upstream.entry.name)
        .expect("original client must retain the attested contract")
        .expect("valid attested contract");
    bounded(original_client.lookup_route(&expected))
        .await
        .expect("original HTTP upload client must still complete real IPC route lookup");
    // Pointer identity rejects a fresh reconnect that would otherwise conceal
    // the unwanted eviction. This acquire may bind a cached route token.
    let (lease, surviving_client, binding) = upstream.acquire(&state).await;
    assert!(
        Arc::ptr_eq(&original_client, &surviving_client),
        "HTTP EOF replaced the original client instead of preserving it"
    );
    assert_eq!(
        surviving_client.server_id(),
        upstream.entry.server_id.as_deref()
    );
    assert_eq!(
        surviving_client.server_instance_id(),
        upstream.entry.server_instance_id.as_deref()
    );
    assert_eq!(binding.route_name(), upstream.entry.name);
    assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.domain_snapshot().operations.used_operations, 0);
    // SAFETY: observing allocation counters leaves the original pool unchanged.
    let pool = unsafe { original_client.request_pool_for_test() }.unwrap();
    assert_eq!(pool.read().stats().alloc_count, 0);
    drop(pool);
    drop(lease);
    let mut idle = state.evict_idle(0);
    assert_eq!(
        idle.len(),
        1,
        "HTTP EOF response must already have returned the handler lease; no polling for an evicted client"
    );
    let detached = idle
        .pop()
        .unwrap()
        .1
        .expect("healthy original client must be idle, not already evicted");
    assert!(Arc::ptr_eq(&detached, &original_client));
    // An unpublished freed dedicated mapping may stay cached until the pool
    // closes. The backing charge must then refund on the same shared context.
    snapshot(&state, "HTTP-body-error-original-client-survived");
    close(&detached).await;
    refunded(&state);

    let http = crate::test_http::client_builder().no_proxy().build().unwrap();
    let response = bounded(
        http.post(format!(
            "http://{address}/_c2/calls/call?route=http&method=probe"
        ))
        .headers(http_headers(&upstream.entry))
        .body(upstream.probe.expected.clone())
        .send(),
    )
    .await
    .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    assert_eq!(
        bounded(response.bytes()).await.unwrap().as_ref(),
        upstream.probe.reply
    );
    assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 1);
    let complete = snapshot(&state, "HTTP-complete-call-consumed-response");
    assert_eq!(
        complete.file_spill.peak_bytes,
        upstream.probe.reply.len() as u64
    );
    assert_eq!(complete.file_spill.used_bytes, 0);
    let idle = state.evict_idle(0);
    assert_eq!(idle.len(), 1);
    close(&idle.into_iter().next().unwrap().1.unwrap()).await;
    refunded(&state);
    // Reconnect after successful-call idle eviction, through HTTP again.
    let response = bounded(
        http.post(format!(
            "http://{address}/_c2/calls/call?route=http&method=probe"
        ))
        .headers(http_headers(&upstream.entry))
        .body(upstream.probe.expected.clone())
        .send(),
    )
    .await
    .unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        bounded(response.bytes()).await.unwrap().as_ref(),
        upstream.probe.reply
    );
    assert_eq!(upstream.probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_http_incomplete_upload_and_completed_call_refund_after_idle_close() {
    let dedicated = DedicatedSegment::required_shm_size(HTTP_PAYLOAD_LEN).unwrap() as u64;
    let budget_limit = dedicated + 4 * c2_config::CHUNK_SIZE;
    // The first upload needs both copy windows and dedicated SHM.
    // The larger reply must reassemble in the file spill budget.
    let state = state(budget_limit, HTTP_REPLY_LEN as u64);
    let upstream = Upstream::start_with_payload_lengths(
        &state,
        "http",
        113,
        true,
        HTTP_PAYLOAD_LEN,
        HTTP_REPLY_LEN,
    )
    .await;
    // Keep the original acquired client so an unnoticed eviction/replacement
    // cannot masquerade as survival of the HTTP upload's connection.
    let (lease, original_client, _) = upstream.acquire(&state).await;
    drop(lease);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let app = build_local_router(state.clone());
    let mut http_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
    });
    // Preserve assertion failures while still closing/joining our listeners.
    // This also makes the expected baseline phase failure a narrow repro,
    // rather than a timeout followed by abandoned server tasks.
    let verification = AssertUnwindSafe(exercise_http_upload(
        &state,
        &upstream,
        &original_client,
        address,
        dedicated,
    ))
    .catch_unwind()
    .await;

    // Do all independent cleanup steps before rethrowing the primary failure.
    // A failed cleanup is recorded, never substituted for the phase assertion.
    let http_cleanup = AssertUnwindSafe(async {
        let _ = stop_tx.send(());
        match tokio::time::timeout(DEADLINE, &mut http_task).await {
            Ok(joined) => joined.unwrap().unwrap(),
            Err(_) => {
                http_task.abort();
                let _ = (&mut http_task).await;
                panic!("HTTP server failed graceful shutdown; test-owned task aborted and joined");
            }
        }
        assert!(
            tokio::net::TcpStream::connect(address).await.is_err(),
            "HTTP listener must be closed after normal task join"
        );
    })
    .catch_unwind()
    .await;
    let original_close = tokio::time::timeout(
        DEADLINE,
        original_client.close_shared_bounded(Duration::from_secs(2)),
    )
    .await;
    let server_cleanup = AssertUnwindSafe(upstream.stop(&state)).catch_unwind().await;
    if let Err(primary) = verification {
        eprintln!(
            "[relay-memory] HTTP failed-assertion cleanup: http_join_ok={} original_close={original_close:?} upstream_join_ok={}",
            http_cleanup.is_ok(),
            server_cleanup.is_ok()
        );
        std::panic::resume_unwind(primary);
    }
    if let Err(error) = http_cleanup {
        std::panic::resume_unwind(error);
    }
    assert!(
        matches!(original_close, Ok(true)),
        "original IPC close cleanup did not confirm: {original_close:?}"
    );
    if let Err(error) = server_cleanup {
        std::panic::resume_unwind(error);
    }
    refunded(&state);
}
