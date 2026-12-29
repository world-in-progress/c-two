use super::*;
use crate::tests::EMPTY_METADATA;
use c2_config::{CHUNK_SIZE, DomainLimits, LocalEndpointContext, SHM_THRESHOLD};
use c2_local::LocalListener;
use c2_mem::DomainBudget;
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, RouteBuildSpec, SchedulerLimits, Server,
    ServerIpcConfig,
};
use c2_wire::handshake::{
    HANDSHAKE_VERSION, ServerIdentity, VersionPreambleKind, encode_server_handshake,
    encode_version_preamble,
};
use c2_wire::rpc::{
    CallMode, CallStatus, RpcRecord, RpcRecordKind, ValuePart, ValueStorage, decode_rpc_record,
    encode_call_end_frame, encode_value_continuation_frame,
};
use std::time::Duration;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

struct Endpoint {
    _root: tempfile::TempDir,
    endpoint: LocalEndpoint,
}
impl Endpoint {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("c2p4")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        #[cfg(unix)]
        let context = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            LocalEndpointContext::with_unix_root(root.path()).unwrap()
        };
        #[cfg(windows)]
        let context = LocalEndpointContext::default_for_platform().unwrap();
        let endpoint = context
            .endpoint(&format!(
                "ipc://p4-{}",
                CLIENT_CONN_COUNTER.fetch_add(1, Ordering::Relaxed)
            ))
            .unwrap();
        Self {
            _root: root,
            endpoint,
        }
    }
    fn client(&self) -> IpcClient {
        IpcClient::with_endpoint(self.endpoint.clone()).unwrap()
    }
    /// Client whose whole domain refuses SHM-style memory reservations;
    /// requests fall back to inline/chunked transfer.
    fn client_without_memory(&self) -> IpcClient {
        IpcClient::with_endpoint_and_budget(
            self.endpoint.clone(),
            DomainBudget::from_limits(&DomainLimits {
                memory_budget_bytes: 0,
                file_spill_budget_bytes: 0,
                max_outstanding_calls: 0,
            }),
        )
        .unwrap()
    }
}
fn identity() -> RouteCallIdentity {
    RouteCallIdentity {
        route_name: "grid".into(),
        crm_ns: "test.p4".into(),
        crm_name: "Grid".into(),
        crm_ver: "0.1.0".into(),
        abi_hash: "01".repeat(32),
        signature_hash: "02".repeat(32),
    }
}
fn contract() -> c2_contract::ExpectedRouteContract {
    let id = identity();
    c2_contract::ExpectedRouteContract::new(
        id.route_name,
        id.crm_ns,
        id.crm_name,
        id.crm_ver,
        id.abi_hash,
        id.signature_hash,
    )
    .unwrap()
}
async fn read_frame(stream: &mut LocalStream) -> (FrameHeader, Vec<u8>) {
    let mut header = [0; HEADER_SIZE];
    timeout(WAIT, stream.read_exact(&mut header))
        .await
        .unwrap()
        .unwrap();
    let (len, body) = frame::decode_total_len(&header).unwrap();
    let (header, _) = frame::decode_frame_body(body, len).unwrap();
    let mut payload = vec![0; header.payload_len()];
    timeout(WAIT, stream.read_exact(&mut payload))
        .await
        .unwrap()
        .unwrap();
    (header, payload)
}
// Closing may add one DISCONNECT after already-started work. Reject any
// additional business/control payload, preserving cancellation's no-replay proof.
async fn expect_disconnect_or_eof(stream: &mut LocalStream) {
    let mut header = [0; HEADER_SIZE];
    if timeout(WAIT, stream.read(&mut header[..1]))
        .await
        .unwrap()
        .unwrap()
        == 0
    {
        return;
    }
    timeout(WAIT, stream.read_exact(&mut header[1..]))
        .await
        .unwrap()
        .unwrap();
    let (len, body) = frame::decode_total_len(&header).unwrap();
    let (header, _) = frame::decode_frame_body(body, len).unwrap();
    assert_eq!(header.payload_len(), 1);
    let mut payload = [0];
    timeout(WAIT, stream.read_exact(&mut payload))
        .await
        .unwrap()
        .unwrap();
    expect_disconnect_eof(stream, header, &payload).await;
}

async fn expect_disconnect_eof(stream: &mut LocalStream, header: FrameHeader, payload: &[u8]) {
    assert_eq!(header.request_id, 0);
    assert_eq!(
        header.flags,
        flags::FLAG_SIGNAL,
        "only the normal close signal may follow"
    );
    assert_eq!(payload, c2_wire::msg_type::DISCONNECT_BYTES);
    assert_eq!(
        timeout(WAIT, stream.read(&mut [0])).await.unwrap().unwrap(),
        0,
        "no second DISCONNECT, replay or other frame may follow"
    );
}

async fn accept(listener: &mut LocalListener) -> LocalStream {
    accept_with_capabilities(listener, 0).await
}

async fn accept_with_capabilities(listener: &mut LocalListener, capabilities: u16) -> LocalStream {
    let mut stream = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    crate::tests::accept_version_preamble(&mut stream).await;
    let (_, payload) = read_frame(&mut stream).await;
    let hs = decode_handshake(&payload, false).unwrap();
    let payload = encode_server_handshake(
        hs.capability_flags | capabilities,
        &[] as &[RouteInfo],
        "/p4peer",
        &ServerIdentity {
            server_id: "p4-server".to_string(),
            server_instance_id: "p4-instance".to_string(),
        },
    )
    .unwrap();
    stream
        .write_all(&frame::encode_frame(
            0,
            flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE,
            &payload,
        ))
        .await
        .unwrap();
    stream
}

// A rejected handshake closes the client end as soon as the malformed reply is
// classified, which is exactly the behavior under test. On Windows a
// LocalStream write_all still drains the pipe adapter with a zero-byte flush
// write after the payload, and that probe fails once the client has closed,
// even though the payload itself was already delivered and read. Delivery
// stays proven by the client-side rejection asserts: an undelivered reply
// would surface as the connect timeout instead.
async fn write_malformed_reply(stream: &mut LocalStream, bytes: &[u8]) {
    if let Err(error) = stream.write_all(bytes).await {
        assert!(
            c2_local::is_peer_closed_error(&error),
            "fake peer failed to write its malformed reply: {error}"
        );
    }
}

async fn expect_fake_peer_handshake_error(
    preamble: [u8; 25],
    metadata_ack: Option<Vec<u8>>,
    expected_peer_version: Option<u32>,
) {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let (finish, finished) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let mut hello = [0; 25];
        stream.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello, encode_version_preamble(VersionPreambleKind::Hello));
        write_malformed_reply(&mut stream, &preamble).await;
        if let Some(ack) = metadata_ack {
            let (header, _) = read_frame(&mut stream).await;
            assert_eq!(header.flags, flags::FLAG_HANDSHAKE);
            write_malformed_reply(&mut stream, &ack).await;
        }
        // Keep the peer open until connect has returned. An EOF must not be
        // needed to classify a complete malformed reply.
        finished.await.unwrap();
        drop(stream);
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    let error = timeout(WAIT, client.connect())
        .await
        .expect("a complete rejection must return while the peer stays open")
        .unwrap_err();
    match expected_peer_version {
        Some(peer_version) => assert!(
            matches!(error, IpcError::ProtocolVersionMismatch { local, peer }
                if local == HANDSHAKE_VERSION && peer == peer_version),
            "unexpected rejection: {error:?}"
        ),
        None => assert!(
            matches!(error, IpcError::Protocol(_) | IpcError::Decode(_)),
            "malformed handshake was misclassified: {error:?}"
        ),
    }
    finish.send(()).unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn fixed_version_rejections_are_typed_only_after_a_trusted_preamble() {
    for peer_version in [1, 13, 15, 256, u32::MAX] {
        let mut response = encode_version_preamble(VersionPreambleKind::VersionMismatch);
        response[21..].copy_from_slice(&peer_version.to_le_bytes());
        expect_fake_peer_handshake_error(response, None, Some(peer_version)).await;
    }

    let mut malformed = encode_version_preamble(VersionPreambleKind::VersionMismatch);
    malformed[21..].copy_from_slice(&13u32.to_le_bytes());
    for byte in [0, 12, 16, 20, 21] {
        let mut response = malformed;
        response[byte] = 0;
        expect_fake_peer_handshake_error(response, None, None).await;
    }
    let mut wrong_request_id = malformed;
    wrong_request_id[4] = 1;
    expect_fake_peer_handshake_error(wrong_request_id, None, None).await;
    let mut contradictory = encode_version_preamble(VersionPreambleKind::Accepted);
    contradictory[21..].copy_from_slice(&13u32.to_le_bytes());
    expect_fake_peer_handshake_error(contradictory, None, None).await;
    expect_fake_peer_handshake_error(
        encode_version_preamble(VersionPreambleKind::VersionMismatch),
        None,
        None,
    )
    .await;
}

#[tokio::test]
async fn malformed_metadata_ack_returns_before_peer_eof() {
    let valid_preamble = encode_version_preamble(VersionPreambleKind::Accepted);
    for ack in [
        frame::encode_frame(1, flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE, b"bad"),
        frame::encode_frame(0, flags::FLAG_HANDSHAKE, b"bad"),
        frame::encode_frame(0, flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE, b"bad"),
    ] {
        expect_fake_peer_handshake_error(valid_preamble, Some(ack), None).await;
    }
}

async fn reply(stream: &mut LocalStream, rid: u64, data: &[u8]) {
    let frame = encode_call_end_frame(
        rid,
        CallMode::Unary,
        CallStatus::Success,
        0,
        ValuePart::whole(ValueStorage::Inline(data)),
    )
    .unwrap();
    stream.write_all(&frame).await.unwrap();
}
async fn eventually(mut check: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn response_does_not_release_a_request_loan_and_peer_end_does() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let (close, closed) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (hdr, payload) = read_frame(&mut stream).await;
        assert!(hdr.is_buddy());
        assert!(
            matches!(decode_rpc_record(&hdr, &payload, None).unwrap(), RpcRecord::Open { value: ValuePart { storage: ValueStorage::Shm(descriptor), .. }, .. } if descriptor.loan_id != 0)
        );
        reply(&mut stream, hdr.request_id, b"ok").await;
        closed.await.unwrap();
        drop(stream);
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let pool = client.request_pool().unwrap();
    pool.write()
        .ensure_buddy_segments(1)
        .expect("this test requires real request SHM backing");
    assert_eq!(
        client
            .call_buddy(
                &identity(),
                0,
                &[7; 8193],
                None,
                DEFAULT_MAX_PAYLOAD_SIZE,
                None,
                &EMPTY_METADATA
            )
            .await
            .unwrap()
            .into_owned_bytes()
            .unwrap(),
        b"ok"
    );
    assert_eq!(
        pool.read().stats().alloc_count,
        1,
        "a reply is not release authority"
    );
    close.send(()).unwrap();
    peer.await.unwrap();
    eventually(|| pool.read().stats().alloc_count == 0).await;
    assert!(client.close_shared_bounded(WAIT).await);
}

#[tokio::test]
async fn high_request_bits_are_preserved_through_pending_and_delivery() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let ids = [7, (1u64 << 32) | 7, (1u64 << 53) | 7, u64::MAX - 1];
    let (sent, reads): (Vec<_>, Vec<_>) = ids.iter().map(|_| oneshot::channel()).unzip();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        for (id, received) in ids.into_iter().zip(sent) {
            let (header, _) = read_frame(&mut stream).await;
            assert_eq!(header.request_id, id);
            received.send(()).unwrap();
        }
        for id in ids.into_iter().rev() {
            reply(&mut stream, id, &id.to_le_bytes()).await;
        }
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let client = Arc::new(client);
    let mut callers = Vec::new();
    for (id, read) in ids.into_iter().zip(reads) {
        client
            .driver
            .read()
            .as_ref()
            .unwrap()
            .sequence
            .store(id - 1, Ordering::Relaxed);
        callers.push(tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call_inline(&identity(), 0, b"pending", &EMPTY_METADATA)
                    .await
                    .unwrap()
                    .into_owned_bytes()
                    .unwrap()
            }
        }));
        timeout(WAIT, read).await.unwrap().unwrap();
    }
    for (id, caller) in ids.into_iter().zip(callers) {
        assert_eq!(caller.await.unwrap(), id.to_le_bytes());
    }
    assert!(client.close_shared_bounded(WAIT).await);
    peer.await.unwrap();
}

#[tokio::test]
async fn exhausted_request_ids_deactivate_without_reconnect_or_any_frame() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        assert_eq!(
            timeout(WAIT, stream.read(&mut [0])).await.unwrap().unwrap(),
            0
        );
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let id = client.connection_observation().unwrap().connection_id();
    client
        .driver
        .read()
        .as_ref()
        .unwrap()
        .sequence
        .store(u64::MAX, Ordering::Relaxed);
    let error = client
        .call_inline(&identity(), 0, b"unpublished", &EMPTY_METADATA)
        .await
        .unwrap_err();
    assert_eq!(error.phase(), crate::TransportPhase::PreDispatch);
    assert!(
        matches!(error.source_error(), IpcError::Protocol(error) if error.contains("request ID space exhausted"))
    );
    assert!(!client.is_connected());
    let error = client
        .call_inline(&identity(), 0, b"again", &EMPTY_METADATA)
        .await
        .unwrap_err();
    assert_eq!(error.phase(), crate::TransportPhase::PreDispatch);
    assert!(matches!(error.source_error(), IpcError::Closed));
    assert_eq!(client.connection_observation().unwrap().connection_id(), id);
    assert!(client.close_shared_bounded(WAIT).await);
    assert_eq!(client.pending_len_for_test(), 0);
    peer.await.unwrap();
}

#[tokio::test]
async fn cancellation_before_writer_publication_releases_ordinary_and_stream_preparation() {
    // Adapt the original R13 experiment (89b20a0f): park the sole writer,
    // poll the next prepared send to Pending, cancel it, inspect the real pool.
    for streaming in [false, true] {
        let endpoint = Endpoint::new();
        let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
        let peer = tokio::spawn(async move {
            let mut stream = accept(&mut listener).await;
            let (hdr, _) = read_frame(&mut stream).await;
            reply(&mut stream, hdr.request_id, b"first").await;
            expect_disconnect_or_eof(&mut stream).await;
            crate::tests::close_listener(listener).await;
        });
        let mut client = endpoint.client();
        client.connect().await.unwrap();
        let client = Arc::new(client);
        let conn = client.driver.read().clone().unwrap();
        let (entered, paused) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        *conn.pause.lock() = Some((entered, resumed));
        let first = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call_inline(&identity(), 0, b"first", &EMPTY_METADATA)
                    .await
                    .unwrap()
            }
        });
        paused.await.unwrap();
        let pool = client.request_pool().unwrap();
        pool.write()
            .ensure_buddy_segments(1)
            .expect("this test requires real request SHM backing");
        pool.write()
            .ensure_buddy_segments(1)
            .expect("this test requires real request SHM backing");
        if streaming {
            let block = client.try_alloc_request_block(8193).unwrap().unwrap();
            let id = identity();
            let mut call = Box::pin(client.call_buddy_stream(
                &id,
                0,
                block,
                8193,
                DEFAULT_MAX_PAYLOAD_SIZE,
                futures_util::stream::iter([Ok::<_, std::io::Error>(vec![3; 8193])]),
                &EMPTY_METADATA,
            ));
            assert!(futures_util::poll!(call.as_mut()).is_pending());
            assert_eq!(pool.read().stats().alloc_count, 1);
            drop(call);
        } else {
            let id = identity();
            let mut call = Box::pin(client.call_buddy(
                &id,
                0,
                &[3; 8193],
                None,
                DEFAULT_MAX_PAYLOAD_SIZE,
                None,
                &EMPTY_METADATA,
            ));
            assert!(futures_util::poll!(call.as_mut()).is_pending());
            assert_eq!(pool.read().stats().alloc_count, 1);
            drop(call);
        }
        assert_eq!(pool.read().stats().alloc_count, 0);
        assert!(
            !conn.core.is_deactivated(),
            "unpublished cancellation has no effect on the earlier frame"
        );
        resume.send(()).unwrap();
        assert_eq!(first.await.unwrap().into_owned_bytes().unwrap(), b"first");
        assert!(client.close_shared_bounded(WAIT).await);
        peer.await.unwrap();
    }
}

struct Echo;
impl CrmCallback for Echo {
    fn invoke_recycled(
        &self,
        _: &str,
        _: u16,
        data: c2_server::RecycledBytes,
        _: Arc<c2_server::ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        Ok(ResponseMeta::Inline(data.into_vec()))
    }
}
async fn start(
    endpoint: &Endpoint,
    callback: Arc<dyn CrmCallback>,
    config: ServerIpcConfig,
) -> (Arc<Server>, tokio::task::JoinHandle<()>) {
    start_with_server_limits(endpoint, callback, config, DomainLimits::default()).await
}

async fn start_with_server_limits(
    endpoint: &Endpoint,
    callback: Arc<dyn CrmCallback>,
    config: ServerIpcConfig,
    limits: DomainLimits,
) -> (Arc<Server>, tokio::task::JoinHandle<()>) {
    let server = Arc::new(
        Server::new_with_identity_endpoint_and_budget(
            endpoint.endpoint.clone(),
            config,
            ServerIdentity {
                server_id: endpoint
                    .endpoint
                    .address()
                    .strip_prefix("ipc://")
                    .unwrap()
                    .into(),
                server_instance_id: format!(
                    "p4-instance-{}",
                    CLIENT_CONN_COUNTER.fetch_add(1, Ordering::Relaxed)
                ),
            },
            DomainBudget::from_limits(&limits),
        )
        .unwrap(),
    );
    let id = contract();
    let built = server
        .build_route(
            RouteBuildSpec {
                name: id.route_name().to_owned(),
                crm_ns: id.crm_ns().to_owned(),
                crm_name: id.crm_name().to_owned(),
                crm_ver: id.crm_ver().to_owned(),
                abi_hash: id.abi_hash().to_owned(),
                signature_hash: id.signature_hash().to_owned(),
                method_names: vec!["echo".into()],
                access_map: HashMap::new(),
                concurrency_mode: ConcurrencyMode::Parallel,
                limits: SchedulerLimits::default(),
            },
            callback,
        )
        .unwrap();
    let reservation = server.reserve_route(built).await.unwrap();
    server.commit_reserved_route(reservation).await.unwrap();
    let task = tokio::spawn({
        let server = server.clone();
        async move {
            server.run().await.unwrap();
        }
    });
    server.wait_until_ready(WAIT).await.unwrap();
    (server, task)
}
async fn stop(server: Arc<Server>, task: tokio::task::JoinHandle<()>) {
    server.shutdown_and_wait(WAIT).await.unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_server_releases_request_before_slow_callback() {
    struct Slow {
        entered: StdMutex<Option<oneshot::Sender<()>>>,
        gate: (std::sync::Mutex<bool>, std::sync::Condvar),
    }
    impl CrmCallback for Slow {
        fn invoke_recycled(
            &self,
            _: &str,
            _: u16,
            data: c2_server::RecycledBytes,
            _: Arc<c2_server::ResponsePool>,
        ) -> Result<ResponseMeta, CrmError> {
            self.entered.lock().take().unwrap().send(()).unwrap();
            let mut gate = self.gate.0.lock().unwrap();
            while !*gate {
                gate = self.gate.1.wait(gate).unwrap();
            }
            Ok(ResponseMeta::Inline(data.into_vec()))
        }
    }
    let endpoint = Endpoint::new();
    let (entered, ready) = oneshot::channel();
    let slow = Arc::new(Slow {
        entered: StdMutex::new(Some(entered)),
        gate: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
    });
    let (server, runner) = start(&endpoint, slow.clone(), ServerIpcConfig::default()).await;
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let binding = client.acquire_route(&contract()).await.unwrap();
    let pool = client.request_pool().unwrap();
    pool.write()
        .ensure_buddy_segments(1)
        .expect("this test requires real request SHM backing");
    let client = Arc::new(client);
    let request = vec![8; SHM_THRESHOLD as usize + 1];
    let call = tokio::spawn({
        let client = client.clone();
        let request = request.clone();
        async move {
            client
                .call_bound(&binding, "echo", &request, &EMPTY_METADATA)
                .await
                .unwrap()
        }
    });
    timeout(WAIT, ready).await.unwrap().unwrap();
    let released = timeout(WAIT, async {
        while pool.read().stats().alloc_count != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    *slow.gate.0.lock().unwrap() = true;
    slow.gate.1.notify_all();
    released.expect("client must receive the request release while callback is still blocked");
    assert_eq!(
        call.await.unwrap().into_owned_bytes().unwrap(),
        vec![8; SHM_THRESHOLD as usize + 1]
    );
    assert!(client.close_shared_bounded(WAIT).await);
    stop(server, runner).await;
}

#[tokio::test]
async fn real_response_is_released_before_local_copy_is_held_and_close() {
    let endpoint = Endpoint::new();
    let (server, runner) = start(&endpoint, Arc::new(Echo), ServerIpcConfig::default()).await;
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let binding = client.acquire_route(&contract()).await.unwrap();
    let payload = vec![5; SHM_THRESHOLD as usize + 1];
    let response = client
        .call_bound(&binding, "echo", &payload, &EMPTY_METADATA)
        .await
        .unwrap();
    assert!(
        matches!(response, ResponseData::Inline(_)),
        "no transport lease escapes a call"
    );
    let held_copy = response.into_owned_bytes().unwrap();
    let stats = server.response_pool_stats();
    assert!(
        stats.buddy_expanded_allocs + stats.buddy_reused_allocs + stats.dedicated_allocs > 0,
        "this test requires an actual server SHM response: {stats:?}"
    );
    eventually(|| server.response_pool_stats().alloc_count == 0).await;
    assert!(client.close_shared_bounded(WAIT).await);
    stop(server, runner).await;
    assert_eq!(held_copy, payload);
}

#[tokio::test]
async fn real_chunk_fallback_returns_reassembly_budget_before_delivery() {
    let endpoint = Endpoint::new();
    let (server, runner) = start(&endpoint, Arc::new(Echo), ServerIpcConfig::default()).await;
    let mut client = endpoint.client_without_memory();
    client.connect().await.unwrap();
    let binding = client.acquire_route(&contract()).await.unwrap();
    let data = vec![9; CHUNK_SIZE as usize + 1];
    assert_eq!(
        client
            .call_bound(&binding, "echo", &data, &EMPTY_METADATA)
            .await
            .unwrap()
            .into_owned_bytes()
            .unwrap(),
        data
    );
    assert_eq!(client.domain_snapshot().memory.used_bytes, 0);
    assert!(client.close_shared_bounded(WAIT).await);
    stop(server, runner).await;
}

#[tokio::test]
async fn cancelling_a_started_shm_write_keeps_the_driver_and_never_replays() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (hdr, payload) = read_frame(&mut stream).await;
        assert!(hdr.is_buddy());
        let loan = match decode_rpc_record(&hdr, &payload, None).unwrap() {
            RpcRecord::Open {
                value:
                    ValuePart {
                        storage: ValueStorage::Shm(descriptor),
                        ..
                    },
                ..
            } => descriptor.loan_id,
            _ => panic!("SHM OPEN"),
        };
        let release = c2_wire::release::encode_release_frame(
            &c2_wire::release::ReleaseBatch::new(&[loan]).unwrap(),
            true,
        );
        stream.write_all(&release).await.unwrap();
        reply(&mut stream, hdr.request_id, b"finished").await;
        // The helper permits only the normal close signal after this one
        // complete request; a replay or second request still fails.
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let pool = client.request_pool().unwrap();
    pool.write()
        .ensure_buddy_segments(1)
        .expect("this test requires real request SHM backing");
    let conn = client.driver.read().clone().unwrap();
    let client = Arc::new(client);
    let (entered, paused) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    *conn.pause.lock() = Some((entered, resumed));
    let caller = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call_buddy(
                    &identity(),
                    0,
                    &[7; 8193],
                    None,
                    DEFAULT_MAX_PAYLOAD_SIZE,
                    None,
                    &EMPTY_METADATA,
                )
                .await
        }
    });
    paused.await.unwrap();
    assert_eq!(pool.read().stats().alloc_count, 1);
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(!conn.core.is_deactivated());
    assert!(
        client
            .connection_observation()
            .unwrap()
            .snapshot()
            .is_none(),
        "a started frame still owns the physical stream"
    );
    assert_eq!(pool.read().stats().alloc_count, 1);
    resume.send(()).unwrap();
    eventually(|| pool.read().stats().alloc_count == 0).await;
    assert!(client.is_connected());
    assert!(client.close_shared_bounded(WAIT).await);
    timeout(WAIT, peer).await.unwrap().unwrap();
    assert_eq!(pool.read().stats().alloc_count, 0);
}

#[tokio::test]
async fn r13_prepared_reply_drop_before_publication_releases_buddy_and_dedicated() {
    struct Discard;
    impl CrmCallback for Discard {
        fn invoke_recycled(
            &self,
            _: &str,
            _: u16,
            _: c2_server::RecycledBytes,
            pool: Arc<c2_server::ResponsePool>,
        ) -> Result<ResponseMeta, CrmError> {
            // The original R13 cancellation point was after preparation and
            // before writer publication. The new move-only preparer owns Drop
            // at that point; the server writer's internals are outside P4.
            for size in [8193, 65537] {
                let prepared =
                    c2_server::response::try_prepare_shm_response(&pool, 1, size, |bytes| {
                        bytes.fill(1);
                        Ok(())
                    })
                    .unwrap()
                    .unwrap();
                assert_eq!(pool.read().stats().alloc_count, 1);
                drop(prepared);
                assert_eq!(pool.read().stats().alloc_count, 0);
            }
            Ok(ResponseMeta::Inline(vec![1]))
        }
    }
    let endpoint = Endpoint::new();
    let (server, runner) = start(&endpoint, Arc::new(Discard), ServerIpcConfig::default()).await;
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let binding = client.acquire_route(&contract()).await.unwrap();
    assert_eq!(
        timeout(
            WAIT,
            client.call_bound(&binding, "echo", &[], &EMPTY_METADATA)
        )
        .await
        .expect("prepared reply must complete")
        .unwrap()
        .into_owned_bytes()
        .unwrap(),
        [1]
    );
    assert!(client.close_shared_bounded(WAIT).await);
    stop(server, runner).await;
}

// Retained route, configuration and call-policy regression coverage.
#[test]
fn reassembly_pool_unique_prefixes() {
    let budget = DomainBudget::from_limits(&DomainLimits::default());
    let r1 = IpcClient::build_chunk_registry(&budget).unwrap();
    let r2 = IpcClient::build_chunk_registry(&budget).unwrap();
    let r3 = IpcClient::build_chunk_registry(&budget).unwrap();
    let prefix1 = r1.pool().read().prefix().to_string();
    let prefix2 = r2.pool().read().prefix().to_string();
    let prefix3 = r3.pool().read().prefix().to_string();
    assert_ne!(prefix1, prefix2);
    assert_ne!(prefix2, prefix3);
    assert_ne!(prefix1, prefix3);
    assert!(prefix1.starts_with("/cc3a"), "unexpected prefix: {prefix1}");
    assert!(
        prefix1.len() <= c2_contract::MAX_WIRE_TEXT_BYTES,
        "prefix exceeds handshake text limit: {}",
        prefix1.len()
    );
}

#[test]
fn client_projects_server_identity() {
    let identity = c2_wire::handshake::ServerIdentity {
        server_id: "identity-server".to_string(),
        server_instance_id: "identity-instance".to_string(),
    };
    let mut client = IpcClient::new("ipc://identity_projection").unwrap();
    client.server_identity = Some(identity.clone());

    assert_eq!(client.server_identity(), Some(&identity));
    assert_eq!(client.server_id(), Some("identity-server"));
    assert_eq!(client.server_instance_id(), Some("identity-instance"));
}

#[test]
fn route_binding_keeps_expected_contract_after_directory_update() {
    const ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SIG_HASH: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let client = IpcClient::new("ipc://route_binding_projection").unwrap();
    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable::from_entries(
            &[MethodEntry {
                name: "ping".to_string(),
                index: 0,
            }],
            RouteCallIdentity {
                route_name: "grid".to_string(),
                crm_ns: "test.grid".to_string(),
                crm_name: "Grid".to_string(),
                crm_ver: "0.1.0".to_string(),
                abi_hash: ABI_HASH.to_string(),
                signature_hash: SIG_HASH.to_string(),
            },
            1024,
        ),
    );
    let expected = c2_contract::ExpectedRouteContract::new(
        "grid".to_string(),
        "test.grid".to_string(),
        "Grid".to_string(),
        "0.1.0".to_string(),
        ABI_HASH.to_string(),
        SIG_HASH.to_string(),
    )
    .unwrap();
    let binding = client
        .bind_cached_route(&expected)
        .expect("initial route should bind");

    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable::from_entries(
            &[MethodEntry {
                name: "ping".to_string(),
                index: 0,
            }],
            RouteCallIdentity {
                route_name: "grid".to_string(),
                crm_ns: "test.grid".to_string(),
                crm_name: "Grid".to_string(),
                crm_ver: "0.1.0".to_string(),
                abi_hash: "0".repeat(64),
                signature_hash: SIG_HASH.to_string(),
            },
            1024,
        ),
    );

    let (_, identity, _) = binding
        .call_target_for("ping")
        .expect("bound method should still exist");
    assert_eq!(identity.abi_hash, ABI_HASH);
    assert!(matches!(
        client.bind_cached_route(&expected),
        Err(IpcError::ContractMismatch(_))
    ));
    let current_binding = client
        .bind_cached_route(
            &c2_contract::ExpectedRouteContract::new(
                expected.route_name(),
                expected.crm_ns(),
                expected.crm_name(),
                expected.crm_ver(),
                "0".repeat(64),
                expected.signature_hash(),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        current_binding.call_target_for("ping").unwrap().1.abi_hash,
        "0".repeat(64)
    );
}

#[test]
fn client_validates_route_crm_contract_from_handshake_metadata() {
    const ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SIG_HASH: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let client = IpcClient::new("ipc://contract_projection").unwrap();
    let mut methods = HashMap::new();
    methods.insert("ping".to_string(), 0);
    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable {
            route_name: "grid".to_string(),
            crm_ns: "test.grid".to_string(),
            crm_name: "Grid".to_string(),
            crm_ver: "0.1.0".to_string(),
            abi_hash: ABI_HASH.to_string(),
            signature_hash: SIG_HASH.to_string(),
            max_payload_size: 128 * 1024,
            name_to_idx: methods,
        },
    );
    let expected = c2_contract::ExpectedRouteContract::new(
        "grid".to_string(),
        "test.grid".to_string(),
        "Grid".to_string(),
        "0.1.0".to_string(),
        ABI_HASH.to_string(),
        SIG_HASH.to_string(),
    )
    .unwrap();

    client
        .validate_route_contract(&expected)
        .expect("matching CRM contract should be accepted");

    let mismatched_name = c2_contract::ExpectedRouteContract::new(
        expected.route_name(),
        expected.crm_ns(),
        "OtherGrid",
        expected.crm_ver(),
        expected.abi_hash(),
        expected.signature_hash(),
    )
    .unwrap();
    let err = client
        .validate_route_contract(&mismatched_name)
        .expect_err("mismatched CRM name should be rejected");
    assert!(
        err.to_string().contains("CRM contract mismatch"),
        "unexpected error: {err}"
    );

    let mismatched_hash = c2_contract::ExpectedRouteContract::new(
        expected.route_name(),
        expected.crm_ns(),
        expected.crm_name(),
        expected.crm_ver(),
        expected.abi_hash(),
        "1".repeat(64),
    )
    .unwrap();
    let err = client
        .validate_route_contract(&mismatched_hash)
        .expect_err("mismatched signature hash should be rejected");
    assert!(
        err.to_string().contains("signature_hash"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn client_rejects_request_over_route_payload_limit_before_transport() {
    const ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SIG_HASH: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let client = IpcClient::new("ipc://payload_limit").unwrap();
    let mut methods = HashMap::new();
    methods.insert("ping".to_string(), 0);
    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable {
            route_name: "grid".to_string(),
            crm_ns: "test.grid".to_string(),
            crm_name: "Grid".to_string(),
            crm_ver: "0.1.0".to_string(),
            abi_hash: ABI_HASH.to_string(),
            signature_hash: SIG_HASH.to_string(),
            max_payload_size: 4,
            name_to_idx: methods,
        },
    );

    let binding = client
        .bind_cached_route(
            &c2_contract::ExpectedRouteContract::new(
                "grid".to_string(),
                "test.grid".to_string(),
                "Grid".to_string(),
                "0.1.0".to_string(),
                ABI_HASH.to_string(),
                SIG_HASH.to_string(),
            )
            .unwrap(),
        )
        .expect("cached test route should bind");

    let err = client
        .call_bound(&binding, "ping", b"12345", &EMPTY_METADATA)
        .await
        .expect_err("oversized bound call should be rejected before writer access");
    assert!(
        matches!(err, IpcError::Config(_)),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains("max_payload_size"));

    let stream = futures_util::stream::once(async {
        panic!("oversized sized stream should not be polled");
        #[allow(unreachable_code)]
        Ok::<&'static [u8], std::io::Error>(b"12345")
    });
    let err = client
        .call_bound_sized_stream(&binding, "ping", 5, stream, &EMPTY_METADATA)
        .await
        .expect_err("oversized streaming call should be rejected before body polling");
    assert!(
        matches!(err, IpcError::Config(_)),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains("max_payload_size"));
}

#[tokio::test]
async fn client_rejects_path_like_ipc_region_before_connecting() {
    for address in [
        "ipc://../escape",
        "ipc://bad/name",
        "ipc://bad\\name",
        "ipc://.",
        "ipc://..",
        "ipc:// leading",
        "ipc://trailing ",
        "ipc://bad\nname",
        "tcp://not-ipc",
    ] {
        let mut client = IpcClient::new(address).unwrap();
        let error = client
            .connect()
            .await
            .expect_err("invalid IPC address should not attempt UDS connect");
        assert!(
            matches!(error, IpcError::Config(_)),
            "expected config error for {address:?}, got {error:?}"
        );
    }
}

fn cancellation_client(label: &str) -> (IpcClient, RouteBinding, Arc<RwLock<MemPool>>) {
    const ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SIG_HASH: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let client = IpcClient::new(&format!("ipc://{label}")).unwrap();
    client.negotiated_shm_request.store(true, Ordering::Release);
    let mut methods = HashMap::new();
    methods.insert("ping".to_string(), 0);
    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable {
            route_name: "grid".to_string(),
            crm_ns: "test.grid".to_string(),
            crm_name: "Grid".to_string(),
            crm_ver: "0.1.0".to_string(),
            abi_hash: ABI_HASH.to_string(),
            signature_hash: SIG_HASH.to_string(),
            max_payload_size: 1024,
            name_to_idx: methods,
        },
    );
    let binding = client
        .bind_cached_route(
            &c2_contract::ExpectedRouteContract::new(
                "grid".to_string(),
                "test.grid".to_string(),
                "Grid".to_string(),
                "0.1.0".to_string(),
                ABI_HASH.to_string(),
                SIG_HASH.to_string(),
            )
            .unwrap(),
        )
        .expect("cached test route should bind");
    let pool = client.request_pool().expect("transport-owned request pool");
    (client, binding, pool)
}

#[tokio::test]
async fn controlled_prepare_rejection_is_pure_and_preserves_canonical_error() {
    let (client, binding, pool) = cancellation_client("controlled_pure_prepare");
    let expected = C2Error::new(ErrorCode::CallDeadlineExceeded, "fake deadline").with_details(
        std::collections::BTreeMap::from([("call_id".into(), "pure-17".into())]),
    );
    for reject_at in [1, 2] {
        let checks = Arc::new(AtomicU64::new(0));
        let control = IpcCallControl::new(|| panic!("no dispatch permission before preparation"))
            .with_before_prepare({
                let checks = Arc::clone(&checks);
                let expected = expected.clone();
                move || {
                    if checks.fetch_add(1, Ordering::SeqCst) + 1 == reject_at {
                        Err(expected.clone())
                    } else {
                        Ok(())
                    }
                }
            });
        // Empty inline preparation needs neither OS backing nor a writer.
        let error = client
            .call_bound_controlled_phased(&binding, "ping", &[], &control, &EMPTY_METADATA)
            .await
            .unwrap_err();
        assert_eq!(error.phase(), crate::TransportPhase::PreDispatch);
        assert!(
            matches!(error.into_source(), IpcError::LocalCallRejected(error) if error == expected)
        );
        assert_eq!(checks.load(Ordering::SeqCst), reject_at);
        assert_eq!(client.pending_len_for_test(), 0);
        assert_eq!(pool.read().stats().alloc_count, 0);
        assert_eq!(pool.read().segment_count(), 0);
    }
}

#[tokio::test]
async fn controlled_method_contract_and_payload_limits_precede_preparation() {
    let (client, binding, pool) = cancellation_client("controlled_pure_limits");
    let control = IpcCallControl::new(|| panic!("invalid request must never dispatch"))
        .with_before_prepare(|| panic!("invalid request must never prepare"));
    let error = client
        .call_bound_controlled_phased(&binding, "missing", &[], &control, &EMPTY_METADATA)
        .await
        .unwrap_err();
    assert_eq!(error.phase(), crate::TransportPhase::PreDispatch);
    assert!(matches!(
        error.into_source(),
        IpcError::MethodNotFound { .. }
    ));
    let error = client
        .call_bound_controlled_phased(&binding, "ping", &[1; 1025], &control, &EMPTY_METADATA)
        .await
        .unwrap_err();
    assert_eq!(error.phase(), crate::TransportPhase::PreDispatch);
    assert!(matches!(error.into_source(), IpcError::Config(_)));
    let wrong_contract = c2_contract::ExpectedRouteContract::new(
        binding.route_name(),
        "test.grid",
        "Grid",
        "0.2.0",
        binding.table.abi_hash.clone(),
        binding.table.signature_hash.clone(),
    )
    .unwrap();
    assert!(matches!(
        client.bind_cached_route(&wrong_contract),
        Err(IpcError::ContractMismatch(_))
    ));
    assert_eq!(client.pending_len_for_test(), 0);
    assert_eq!(pool.read().segment_count(), 0);
}

#[tokio::test]
async fn started_inline_cancellation_finishes_the_original_frame_once() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (header, payload) = read_frame(&mut stream).await;
        assert!(matches!(
            decode_rpc_record(&header, &payload, None).unwrap(),
            RpcRecord::Open {
                value: ValuePart {
                    storage: ValueStorage::Inline(b"one side effect"),
                    ..
                },
                ..
            }
        ));
        reply(&mut stream, header.request_id, b"finished").await;
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let conn = client.driver.read().clone().unwrap();
    let (entered, paused) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    *conn.pause.lock() = Some((entered, resumed));
    let client = Arc::new(client);
    let caller = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call_inline(&identity(), 0, b"one side effect", &EMPTY_METADATA)
                .await
        }
    });
    paused.await.unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(!conn.core.is_deactivated());
    assert!(
        client
            .connection_observation()
            .unwrap()
            .snapshot()
            .is_none()
    );
    resume.send(()).unwrap();
    assert!(client.close_shared_bounded(WAIT).await);
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn unnegotiated_shm_reply_is_rejected_before_mapping_or_loan_admission() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        crate::tests::accept_version_preamble(&mut stream).await;
        let _ = read_frame(&mut stream).await;
        let hs = encode_server_handshake(
            0,
            &[] as &[RouteInfo],
            "",
            &ServerIdentity {
                server_id: "no-shm".to_string(),
                server_instance_id: "instance".to_string(),
            },
        )
        .unwrap();
        stream
            .write_all(&frame::encode_frame(
                0,
                flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE,
                &hs,
            ))
            .await
            .unwrap();
        let (call, _) = read_frame(&mut stream).await;
        let descriptor = encode_buddy_payload(&BuddyPayload {
            seg_idx: 0,
            generation: 1,
            offset: 0,
            data_size: 4096,
            is_dedicated: false,
            loan_id: 17,
        });
        stream
            .write_all(&frame::encode_frame_parts(
                call.request_id,
                flags::FLAG_RPC_RECORD | flags::FLAG_RESPONSE | flags::FLAG_BUDDY,
                &[
                    &[RpcRecordKind::CallEnd as u8, CallStatus::Success as u8],
                    &descriptor,
                ],
            ))
            .await
            .unwrap();
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let peer_pool = client.server_pool.lock().as_ref().unwrap().clone();
    let error = client
        .call_inline(&identity(), 0, b"x", &EMPTY_METADATA)
        .await
        .unwrap_err();
    assert_eq!(error.phase(), crate::TransportPhase::DispatchUncertain);
    assert!(
        matches!(error.source_error(), IpcError::ResponseFailure(error) if error.to_string().contains("not negotiated"))
    );
    // The protocol error ends the connection at once, and its retirement may
    // already have dropped the peer cache together with any mapping.
    assert_eq!(
        peer_pool
            .read()
            .cache
            .as_ref()
            .map_or(0, |cache| cache.mapped_segments()),
        0
    );
    assert!(client.close_shared_bounded(WAIT).await);
    peer.await.unwrap();
}

// Group: cancellation after first publication retains the whole chunk send,
// and an unrelated call keeps progressing on the same physical connection.
#[tokio::test]
async fn cancelled_chunk_sender_finishes_its_stream_and_preserves_other_calls() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let (first_sent, first_seen) = oneshot::channel();
    let (complete, completed) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (first, body) = read_frame(&mut stream).await;
        assert_eq!(
            first.flags,
            flags::FLAG_RPC_RECORD | flags::FLAG_CHUNKED | flags::FLAG_FIRST_CHUNK
        );
        assert!(
            matches!(decode_rpc_record(&first, &body, None).unwrap(), RpcRecord::Open { value: ValuePart { chunk: c2_wire::rpc::ChunkPosition::First { total_bytes }, .. }, .. } if total_bytes == 3 * CHUNK_SIZE)
        );
        first_sent.send(()).unwrap();
        let (other, _) = read_frame(&mut stream).await;
        assert_ne!(other.request_id, first.request_id);
        reply(&mut stream, other.request_id, b"other").await;
        for _ in 1..3 {
            let (header, body) = read_frame(&mut stream).await;
            assert_eq!(header.request_id, first.request_id);
            assert!(matches!(
                decode_rpc_record(&header, &body, None).unwrap(),
                RpcRecord::OpenContinuation { .. }
            ));
        }
        reply(&mut stream, first.request_id, b"cancelled result").await;
        complete.send(()).unwrap();
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let client = Arc::new(client);
    let (source, receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(2);
    let chunks = futures_util::stream::unfold(receiver, |mut receiver| async {
        receiver
            .recv()
            .await
            .map(|bytes| (Ok::<_, std::io::Error>(bytes), receiver))
    });
    let caller = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call_chunked_stream_phased(
                    &identity(),
                    0,
                    3 * CHUNK_SIZE as usize,
                    DEFAULT_MAX_PAYLOAD_SIZE,
                    chunks,
                    &EMPTY_METADATA,
                )
                .await
        }
    });
    source.send(vec![1; CHUNK_SIZE as usize]).await.unwrap();
    first_seen.await.unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(client.is_connected());
    assert_eq!(
        client
            .call_inline(&identity(), 0, b"other", &EMPTY_METADATA)
            .await
            .unwrap()
            .into_owned_bytes()
            .unwrap(),
        b"other"
    );
    source.send(vec![2; CHUNK_SIZE as usize * 2]).await.unwrap();
    drop(source);
    completed.await.unwrap();
    assert!(client.is_connected());
    eventually(|| client.pending_len_for_test() == 0).await;
    assert!(client.close_shared_bounded(WAIT).await);
    peer.await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum FramedFault {
    Direction,
    CallEndStatus,
    UnnegotiatedShm,
    ZeroLoan,
    MissingMapping,
    ChunkGeometry,
    DuplicateChunk,
}

fn publish_file_loan(
    conn: &ClientConnection,
    directory: &std::path::Path,
) -> (u64, Arc<RwLock<MemPool>>, c2_mem::DomainBudget) {
    let budget = crate::tests::memory_budget(1024);
    let pool = Arc::new(RwLock::new(
        MemPool::new_with_prefix_and_budget(
            c2_mem::PoolConfig {
                spill_dir: directory.join("loan"),
                ..Default::default()
            },
            format!(
                "/p4file{}",
                CLIENT_CONN_COUNTER.fetch_add(1, Ordering::Relaxed)
            ),
            budget.clone(),
        )
        .unwrap(),
    ));
    let handle = pool.write().alloc_handle(4096).unwrap();
    assert!(handle.is_file_spill());
    let loan = conn.core.prepare_loan(pool.clone(), handle).unwrap();
    let id = loan.id();
    let mut batch = conn
        .core
        .begin_write(WriteRequest::Business(vec![loan]))
        .unwrap()
        .unwrap();
    batch.begin_io().unwrap();
    batch.frame_completed();
    batch.flush_completed();
    (id, pool, budget)
}
fn reply_chunk(rid: u64, count: u32, index: u32, data: &[u8]) -> Vec<u8> {
    if count == 0 {
        return frame::encode_frame(
            rid,
            flags::FLAG_RPC_RECORD
                | flags::FLAG_RESPONSE
                | flags::FLAG_CHUNKED
                | flags::FLAG_FIRST_CHUNK,
            &[6, 0, 0],
        );
    }
    if count == 1 {
        return encode_call_end_frame(
            rid,
            CallMode::Unary,
            CallStatus::Success,
            0,
            ValuePart::whole(ValueStorage::Inline(data)),
        )
        .unwrap();
    }
    if index == 0 {
        encode_call_end_frame(
            rid,
            CallMode::Unary,
            CallStatus::Success,
            0,
            ValuePart::first(8192, ValueStorage::Inline(data)),
        )
        .unwrap()
    } else {
        encode_value_continuation_frame(rid, RpcRecordKind::CallEnd, ValueStorage::Inline(data))
            .unwrap()
    }
}

// Group: readable frame-content faults still settle the original loan book.
// A zero loan ID or an unnegotiated SHM direction stops new admission.
// No SHM allocation is claimed by this proof:
// the file handle isolates the driver's control/read and error-phase wiring.
#[tokio::test]
async fn framed_response_faults_remain_uncertain_and_still_settle_release_records() {
    for fault in [
        FramedFault::Direction,
        FramedFault::CallEndStatus,
        FramedFault::UnnegotiatedShm,
        FramedFault::ZeroLoan,
        FramedFault::MissingMapping,
        FramedFault::ChunkGeometry,
        FramedFault::DuplicateChunk,
    ] {
        let endpoint = Endpoint::new();
        let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
        let (loan_sent, loan_received) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            crate::tests::accept_version_preamble(&mut stream).await;
            let (_, metadata) = read_frame(&mut stream).await;
            let hs = decode_handshake(&metadata, false).unwrap();
            let caps = if matches!(fault, FramedFault::UnnegotiatedShm) {
                0
            } else {
                hs.capability_flags
            };
            let hs = encode_server_handshake(
                caps,
                &[] as &[RouteInfo],
                "/p4missing",
                &ServerIdentity {
                    server_id: "fault-peer".to_string(),
                    server_instance_id: "instance".to_string(),
                },
            )
            .unwrap();
            stream
                .write_all(&frame::encode_frame(
                    0,
                    flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE,
                    &hs,
                ))
                .await
                .unwrap();
            let (request, _) = read_frame(&mut stream).await;
            let bad = match fault {
                FramedFault::Direction => {
                    frame::encode_frame(request.request_id, flags::FLAG_RPC_RECORD, &[6, 0])
                }
                FramedFault::CallEndStatus => frame::encode_frame(
                    request.request_id,
                    flags::FLAG_RESPONSE | flags::FLAG_RPC_RECORD,
                    &[6, 0xff],
                ),
                FramedFault::ChunkGeometry => reply_chunk(request.request_id, 0, 0, b"x"),
                FramedFault::DuplicateChunk => {
                    let first = reply_chunk(request.request_id, 2, 0, &[1; 4096]);
                    stream.write_all(&first).await.unwrap();
                    first
                }
                _ => {
                    let descriptor = encode_buddy_payload(&BuddyPayload {
                        seg_idx: 0,
                        generation: 1,
                        offset: 0,
                        data_size: 4096,
                        is_dedicated: false,
                        loan_id: if matches!(fault, FramedFault::ZeroLoan) {
                            0
                        } else {
                            77
                        },
                    });
                    frame::encode_frame_parts(
                        request.request_id,
                        flags::FLAG_RESPONSE | flags::FLAG_RPC_RECORD | flags::FLAG_BUDDY,
                        &[&[6, 0], &descriptor],
                    )
                }
            };
            stream.write_all(&bad).await.unwrap();
            let loan = loan_received.await.unwrap();
            stream
                .write_all(&c2_wire::release::encode_release_frame(
                    &c2_wire::release::ReleaseBatch::new(&[loan]).unwrap(),
                    true,
                ))
                .await
                .unwrap();
            // Ignore any receiver release control, but never accept a replay.
            let mut byte = [0];
            loop {
                match timeout(WAIT, stream.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap()
                {
                    0 => break,
                    _ => {
                        let mut header = [0u8; HEADER_SIZE];
                        header[0] = byte[0];
                        stream.read_exact(&mut header[1..]).await.unwrap();
                        let (len, body) = frame::decode_total_len(&header).unwrap();
                        let (header, _) = frame::decode_frame_body(body, len).unwrap();
                        let mut payload = vec![0; header.payload_len()];
                        stream.read_exact(&mut payload).await.unwrap();
                        if header.is_signal() {
                            expect_disconnect_eof(&mut stream, header, &payload).await;
                            break;
                        }
                        assert!(
                            header.flags == flags::FLAG_RPC_RECORD && payload.first() == Some(&7),
                            "response failure must not replay a business call"
                        );
                    }
                }
            }
            crate::tests::close_listener(listener).await;
        });
        let mut client = IpcClient::with_endpoint_and_budget(
            endpoint.endpoint.clone(),
            crate::tests::memory_budget(1024),
        )
        .unwrap();
        client.connect().await.unwrap();
        let conn = client.driver.read().clone().unwrap();
        let (loan, _pool, budget) = publish_file_loan(&conn, endpoint._root.path());
        let error = client
            .call_inline(&identity(), 0, b"execute once", &EMPTY_METADATA)
            .await
            .unwrap_err();
        assert_eq!(
            error.phase(),
            crate::TransportPhase::DispatchUncertain,
            "{fault:?}: {error}"
        );
        assert_eq!(
            client.is_connected(),
            !matches!(fault, FramedFault::ZeroLoan | FramedFault::UnnegotiatedShm),
            "{fault:?}"
        );
        assert!(budget.snapshot().file_spill.used_bytes > 0);
        loan_sent.send(loan).unwrap();
        eventually(|| budget.snapshot().file_spill.used_bytes == 0).await;
        assert!(client.close_shared_bounded(WAIT).await);
        assert_eq!(client.domain_snapshot().memory.used_bytes, 0);
        assert_eq!(
            client
                .connection_observation()
                .unwrap()
                .snapshot()
                .unwrap()
                .reason(),
            if matches!(fault, FramedFault::ZeroLoan | FramedFault::UnnegotiatedShm) {
                ConnectionEndReason::ProtocolError
            } else {
                ConnectionEndReason::LocalClose
            }
        );
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn materialization_failure_is_uncertain_and_refunds_local_backing_once() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let (sent, request_sent) = oneshot::channel();
    let (finish, finish_requested) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (other, _) = read_frame(&mut stream).await;
        sent.send(()).unwrap();
        finish_requested.await.unwrap();
        reply(&mut stream, other.request_id, b"other").await;
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let client = Arc::new(client);
    let other = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call_inline(&identity(), 0, b"other", &EMPTY_METADATA)
                .await
        }
    });
    request_sent.await.unwrap();
    let budget = crate::tests::memory_budget(1024);
    let pool = Arc::new(RwLock::new(
        MemPool::new_with_prefix_and_budget(
            c2_mem::PoolConfig {
                spill_dir: endpoint._root.path().join("materialize"),
                ..Default::default()
            },
            "/p4materialize".into(),
            budget.clone(),
        )
        .unwrap(),
    ));
    let mut backing = c2_wire::chunk::ReassemblyBacking::admit(pool, 1, 4096).unwrap();
    backing.release();
    let error = owned_response(Ok(ResponseData::Handle(backing)), &budget).unwrap_err();
    assert!(matches!(error, IpcError::ResponseFailure(_)));
    assert_eq!(
        crate::sync_client::call_error_phase(&error),
        crate::TransportPhase::DispatchUncertain
    );
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    assert_eq!(budget.snapshot().file_spill.used_bytes, 0);
    assert!(client.is_connected());
    assert_eq!(client.pending_len_for_test(), 1);
    assert!(!other.is_finished());
    finish.send(()).unwrap();
    assert_eq!(
        timeout(WAIT, other)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_owned_bytes()
            .unwrap(),
        b"other"
    );
    assert!(client.close_shared_bounded(WAIT).await);
    peer.await.unwrap();
}

// Group: an abandoned waiter retains partial reply storage until peer end.
// Maintenance references end with the driver rather than a live client shell.
#[tokio::test]
async fn abandoned_waiter_keeps_partial_reply_storage_until_peer_end() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let (end_peer, peer_done) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (request, _) = read_frame(&mut stream).await;
        stream
            .write_all(&reply_chunk(request.request_id, 2, 0, &[1; 4096]))
            .await
            .unwrap();
        peer_done.await.unwrap();
        drop(stream);
        crate::tests::close_listener(listener).await;
    });
    let mut client = IpcClient::with_endpoint_and_budget(
        endpoint.endpoint.clone(),
        crate::tests::memory_budget(1024),
    )
    .unwrap();
    client.connect().await.unwrap();
    let registry = client.chunk_registry.lock().clone().unwrap();
    let weak = Arc::downgrade(registry.pool());
    drop(registry);
    let client = Arc::new(client);
    let caller = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call_inline(&identity(), 0, b"partial", &EMPTY_METADATA)
                .await
        }
    });
    eventually(|| client.domain_snapshot().file_spill.used_bytes > 0).await;
    assert_eq!(client.domain_snapshot().memory.used_bytes, 2);
    caller.abort();
    let _ = caller.await;
    assert_eq!(client.pending_len_for_test(), 1);
    assert!(client.domain_snapshot().file_spill.used_bytes > 0);
    assert_eq!(client.domain_snapshot().memory.used_bytes, 2);
    end_peer.send(()).unwrap();
    peer.await.unwrap();
    eventually(|| client.pending_len_for_test() == 0).await;
    assert!(client.close_shared_bounded(WAIT).await);
    assert_eq!(client.domain_snapshot().file_spill.used_bytes, 0);
    assert_eq!(client.domain_snapshot().memory.used_bytes, 0);
    eventually(|| weak.upgrade().is_none()).await;
}

#[path = "p4_continuation_tests.rs"]
mod continuation;

#[path = "p4_lifecycle_tests.rs"]
mod lifecycle;

#[path = "f2_tests.rs"]
mod fixes;

#[path = "g1_tests.rs"]
mod g1;

#[path = "stream_receive_tests.rs"]
mod stream_receive;

#[tokio::test]
async fn inline_unary_has_one_rpc_record_in_each_direction() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = accept(&mut listener).await;
        let (header, body) = read_frame(&mut stream).await;
        assert_eq!(header.flags, 0x1000, "one inline OPEN, no credit exchange");
        assert_eq!(body[0], 1);
        assert!(body.ends_with(b"one input"));
        let result = frame::encode_frame(header.request_id, 0x1002, &[6, 0, 42]);
        stream.write_all(&result).await.unwrap();
        expect_disconnect_or_eof(&mut stream).await;
        crate::tests::close_listener(listener).await;
    });
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let result = client
        .call_inline(&identity(), 0, b"one input", &EMPTY_METADATA)
        .await
        .unwrap();
    assert_eq!(result.into_owned_bytes().unwrap(), vec![42]);
    assert!(client.close_shared_bounded(WAIT).await);
    peer.await.unwrap();
}

#[tokio::test]
async fn frame_caps_are_checked_before_reading_the_payload() {
    let mut oversized_handshake = [0; HEADER_SIZE];
    oversized_handshake[..4].copy_from_slice(&(MAX_HANDSHAKE_FRAME_BYTES as u32 + 1).to_le_bytes());
    oversized_handshake[12..]
        .copy_from_slice(&(flags::FLAG_HANDSHAKE | flags::FLAG_RESPONSE).to_le_bytes());
    expect_fake_peer_handshake_error(
        encode_version_preamble(VersionPreambleKind::Accepted),
        Some(oversized_handshake.to_vec()),
        None,
    )
    .await;

    for (control, active, limit) in [
        (false, false, MAX_RPC_FRAME_BYTES),
        (true, false, MAX_RPC_FRAME_BYTES),
        (true, true, MAX_HANDSHAKE_FRAME_BYTES),
    ] {
        let endpoint = Endpoint::new();
        let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
        let peer = tokio::spawn(async move {
            let mut stream = accept(&mut listener).await;
            let (request, _) = read_frame(&mut stream).await;
            let response_flags = flags::FLAG_RESPONSE
                | if control {
                    flags::FLAG_CTRL
                } else {
                    flags::FLAG_RPC_RECORD
                };
            let response_id = request.request_id + u64::from(control && !active);
            let mut header = Vec::new();
            header.extend((limit as u32 + 1).to_le_bytes());
            header.extend(response_id.to_le_bytes());
            header.extend(response_flags.to_le_bytes());
            write_malformed_reply(&mut stream, &header).await;
            expect_disconnect_or_eof(&mut stream).await;
            crate::tests::close_listener(listener).await;
        });
        let mut client = endpoint.client();
        client.connect().await.unwrap();
        let observation = client.connection_observation().unwrap();
        if control {
            assert!(
                timeout(WAIT, client.rebuild_route_catalog())
                    .await
                    .unwrap()
                    .is_err()
            );
        } else {
            assert!(
                timeout(
                    WAIT,
                    client.call_inline(&identity(), 0, b"request", &EMPTY_METADATA)
                )
                .await
                .unwrap()
                .is_err()
            );
        }
        let closed = observation.wait_closed(Some(WAIT)).await.unwrap();
        assert_eq!(closed.operation(), "response_frame_size");
        peer.await.unwrap();
    }
}

#[tokio::test]
async fn route_catalog_control_reply_can_exceed_the_business_frame_cap() {
    let endpoint = Endpoint::new();
    let server =
        Arc::new(Server::new_with_endpoint(endpoint.endpoint.clone(), Default::default()).unwrap());
    for route in 0..c2_wire::handshake::MAX_ROUTES {
        let id = contract();
        let built = server
            .build_route(
                RouteBuildSpec {
                    name: format!("grid_{route}"),
                    crm_ns: id.crm_ns().to_owned(),
                    crm_name: id.crm_name().to_owned(),
                    crm_ver: id.crm_ver().to_owned(),
                    abi_hash: id.abi_hash().to_owned(),
                    signature_hash: id.signature_hash().to_owned(),
                    method_names: (0..c2_wire::handshake::MAX_METHODS)
                        .map(|method| format!("method_{method}_{}", "a".repeat(100)))
                        .collect(),
                    access_map: HashMap::new(),
                    concurrency_mode: ConcurrencyMode::Parallel,
                    limits: SchedulerLimits::default(),
                },
                Arc::new(Echo),
            )
            .unwrap();
        let reservation = server.reserve_route(built).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
    }
    let runner = tokio::spawn({
        let server = server.clone();
        async move { server.run().await.unwrap() }
    });
    server.wait_until_ready(WAIT).await.unwrap();
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    client.rebuild_route_catalog().await.unwrap();
    assert_eq!(client.route_names().len(), c2_wire::handshake::MAX_ROUTES);
    let expected = contract().with_route_name("grid_63").unwrap();
    let binding = client.acquire_route(&expected).await.unwrap();
    let method = format!("method_255_{}", "a".repeat(100));
    let response = client
        .call_bound(&binding, &method, b"healthy", &EMPTY_METADATA)
        .await
        .unwrap();
    assert_eq!(response.into_owned_bytes().unwrap(), b"healthy");
    client.close().await;
    stop(server, runner).await;
}

#[tokio::test]
async fn oversized_business_error_preserves_concurrent_calls_on_the_connection() {
    struct LargeError;
    impl CrmCallback for LargeError {
        fn invoke_recycled(
            &self,
            _: &str,
            _: u16,
            data: c2_server::RecycledBytes,
            _: Arc<c2_server::ResponsePool>,
        ) -> Result<ResponseMeta, CrmError> {
            if data.as_ref() == b"fail" {
                return Err(CrmError::UserError(C2Error::new(
                    ErrorCode::ResourceFunctionExecuting,
                    "例".repeat(MAX_RPC_FRAME_BYTES as usize),
                )));
            }
            Ok(ResponseMeta::Inline(data.into_vec()))
        }
    }
    let endpoint = Endpoint::new();
    let (server, runner) = start(&endpoint, Arc::new(LargeError), Default::default()).await;
    let mut client = endpoint.client();
    client.connect().await.unwrap();
    let binding = client.acquire_route(&contract()).await.unwrap();
    let (failed, healthy) = timeout(WAIT, async {
        tokio::join!(
            client.call_bound(&binding, "echo", b"fail", &EMPTY_METADATA),
            client.call_bound(&binding, "echo", b"healthy", &EMPTY_METADATA)
        )
    })
    .await
    .unwrap();
    let IpcError::CrmError(bytes) = failed.unwrap_err() else {
        panic!("expected original CRM error")
    };
    let error = C2Error::from_wire_bytes(&bytes).unwrap().unwrap();
    assert_eq!(error.code, ErrorCode::ResourceFunctionExecuting);
    assert_eq!(error.details["truncated"], "true");
    assert_eq!(healthy.unwrap().into_owned_bytes().unwrap(), b"healthy");
    assert!(client.is_connected());
    client.close().await;
    stop(server, runner).await;
}

#[tokio::test]
async fn discarding_subscription_during_open_or_after_ready_sends_consumer_cancel() {
    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let mut client = endpoint.client();
    let ((), mut peer) = tokio::join!(
        async { client.connect().await.unwrap() },
        accept(&mut listener),
    );
    client.route_directory.write().insert_table(
        "grid".to_string(),
        MethodTable::from_entries(&[], identity(), 1024),
    );
    let binding = client.bind_cached_route(&contract()).unwrap();
    let budget = DomainBudget::from_limits(&DomainLimits {
        memory_budget_bytes: 1024,
        file_spill_budget_bytes: 0,
        max_outstanding_calls: 2,
    });

    for drop_after_ready in [false, true] {
        let id;
        {
            let control = IpcCallControl::new(|| Ok(()));
            let opening = client.subscribe_bound_controlled_phased(
                &binding,
                "state",
                rpc::WireSubscribeOptions::default(),
                budget.clone(),
                Box::new(budget.reserve_subscription_operation().unwrap()),
                crate::IpcSubscribeCancellation::new(),
                &control,
                &EMPTY_METADATA,
            );
            tokio::pin!(opening);
            let (header, payload) = tokio::select! {
                result = &mut opening => panic!("subscribe returned before READY: {}", result.is_ok()),
                open = read_frame(&mut peer) => open,
            };
            id = header.request_id;
            assert!(matches!(
                decode_rpc_record(&header, &payload, None).unwrap(),
                RpcRecord::OpenSubscribe { .. }
            ));
            if drop_after_ready {
                peer.write_all(&rpc::encode_ready_frame(id, 1, 0).unwrap())
                    .await
                    .unwrap();
                let sub = timeout(WAIT, opening).await.unwrap().unwrap();
                assert_eq!(sub.start_seq(), 1);
                drop(sub);
            }
        }
        let (header, payload) = read_frame(&mut peer).await;
        assert_eq!(header.request_id, id);
        assert!(matches!(
            decode_rpc_record(&header, &payload, None).unwrap(),
            RpcRecord::Cancel {
                cause: rpc::CancelCause::Consumer
            }
        ));
        assert_eq!(budget.snapshot().operations.used_operations, 1);
        peer.write_all(
            &rpc::encode_call_end_error_frame(
                id,
                CallMode::Subscribe,
                CallStatus::Failed,
                0,
                &C2Error::new(ErrorCode::CallCancelled, "consumer cancelled"),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        timeout(WAIT, async {
            while budget.snapshot().operations.used_operations != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    drop(peer);
    client.close().await;
    crate::tests::close_listener(listener).await;
}

#[path = "outcome_client_tests.rs"]
mod outcome_client_tests;

#[tokio::test]
async fn route_lookup_flight_shares_one_wire_result_and_restarts_after_cancellation() {
    use c2_wire::route_catalog_control::{
        RouteMethodWire, RouteRecordWire, RouteStateReasonWire, RouteStateWire,
        decode_route_lookup_request, encode_route_lookup_response,
    };

    for cancel_leader in [false, true] {
        let endpoint = Endpoint::new();
        let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
        let mut client = endpoint.client_without_memory();
        let (connected, mut peer) = tokio::join!(client.connect(), accept(&mut listener));
        connected.unwrap();

        let expected = contract();
        let frame_for = |request_id, response| {
            frame::encode_frame(
                request_id,
                flags::FLAG_CTRL | flags::FLAG_RESPONSE,
                &encode_route_lookup_response(&response).unwrap(),
            )
        };
        let ready = || RouteLookupResponse::Ready {
            current: RouteRecordWire {
                route_name: expected.route_name().to_owned(),
                route_uid: "p4-route".into(),
                owner_server_id: "p4-server".into(),
                owner_server_instance_id: "p4-instance".into(),
                contract: IpcClient::expected_contract_wire(&expected),
                methods: vec![RouteMethodWire {
                    name: "echo".into(),
                    index: 0,
                }],
                max_payload_size: 1024,
                state: RouteStateWire::Ready,
                state_reason: RouteStateReasonWire::RegisterCommitted,
            },
        };
        let mut leader = Box::pin(client.acquire_route(&expected));
        let mut waiter = Box::pin(client.acquire_route(&expected));
        assert!(futures_util::poll!(&mut leader).is_pending());
        let (first, request) = read_frame(&mut peer).await;
        assert_eq!(first.flags, flags::FLAG_CTRL);
        assert_eq!(
            decode_route_lookup_request(&request).unwrap().expected,
            IpcClient::expected_contract_wire(&expected)
        );
        assert!(futures_util::poll!(&mut waiter).is_pending());

        if cancel_leader {
            drop(leader);
            assert!(futures_util::poll!(&mut waiter).is_pending());
            assert_eq!(client.control_inflight.available_permits(), 0);
            let successor = client
                .inflight_route_lookups
                .lock()
                .get(&expected)
                .cloned()
                .unwrap();
            assert!(!successor.has_changed().unwrap());

            // The first request still occupies the wire slot. Its reply
            // releases that slot without changing the new flight's result.
            peer.write_all(&frame_for(
                first.request_id,
                RouteLookupResponse::Removed {
                    route_name: expected.route_name().to_owned(),
                },
            ))
            .await
            .unwrap();
            let serve_successor = async {
                let (second, _) = read_frame(&mut peer).await;
                assert_eq!(second.request_id, first.request_id + 1);
                peer.write_all(&frame_for(second.request_id, ready()))
                    .await
                    .unwrap();
            };
            let (outcome, ()) = timeout(WAIT, async { tokio::join!(&mut waiter, serve_successor) })
                .await
                .unwrap();
            assert_eq!(outcome.unwrap().max_payload_size(), 1024);
        } else {
            peer.write_all(&frame_for(first.request_id, ready()))
                .await
                .unwrap();
            let binding = timeout(WAIT, leader).await.unwrap().unwrap();
            assert_eq!(binding.max_payload_size(), 1024);
        }
        client.validate_route_contract(&expected).unwrap();

        // A subsequent lookup must go back to the wire. A duplicate queued by
        // either flight would consume the reply and leave this lookup pending.
        let mut next = Box::pin(client.lookup_route(&expected));
        assert!(futures_util::poll!(&mut next).is_pending());
        let (lookup, _) = read_frame(&mut peer).await;
        assert_eq!(
            lookup.request_id,
            first.request_id + 1 + u64::from(cancel_leader)
        );
        peer.write_all(&frame_for(
            lookup.request_id,
            RouteLookupResponse::Removed {
                route_name: expected.route_name().to_owned(),
            },
        ))
        .await
        .unwrap();
        assert!(
            matches!(timeout(WAIT, next).await.unwrap(), Err(IpcError::RouteRemoved { route_name }) if route_name == expected.route_name())
        );
        assert!(!client.has_route(expected.route_name()));
        if !cancel_leader {
            // The later lookup removed the directory entry before the waiter
            // consumed the original flight. It still owns the validated binding.
            let binding = timeout(WAIT, waiter).await.unwrap().unwrap();
            assert_eq!(binding.route_name(), expected.route_name());
            assert_eq!(binding.max_payload_size(), 1024);
        }

        let serve_publication = async {
            let (missing, _) = read_frame(&mut peer).await;
            peer.write_all(&frame_for(
                missing.request_id,
                RouteLookupResponse::NotFound {
                    route_name: expected.route_name().to_owned(),
                },
            ))
            .await
            .unwrap();
            let (published, _) = read_frame(&mut peer).await;
            assert_eq!(published.request_id, missing.request_id + 1);
            peer.write_all(&frame_for(published.request_id, ready()))
                .await
                .unwrap();
        };
        let (acquired, ()) = timeout(WAIT, async {
            tokio::join!(client.acquire_route(&expected), serve_publication)
        })
        .await
        .unwrap();
        assert_eq!(acquired.unwrap().max_payload_size(), 1024);

        // Inconsistent cross-process route lookup replies must fail with
        // Protocol instead of mutating another route or retrying NotFound.
        let serve_mismatched = async {
            let (wrong_name_req, _) = read_frame(&mut peer).await;
            peer.write_all(&frame_for(
                wrong_name_req.request_id,
                RouteLookupResponse::NotFound {
                    route_name: "other-route".into(),
                },
            ))
            .await
            .unwrap();
            let (wrong_state_req, _) = read_frame(&mut peer).await;
            let RouteLookupResponse::Ready { mut current } = ready() else {
                unreachable!();
            };
            current.state = RouteStateWire::Closed;
            peer.write_all(&frame_for(
                wrong_state_req.request_id,
                RouteLookupResponse::Ready { current },
            ))
            .await
            .unwrap();
        };
        let ((wrong_name_res, wrong_state_res), ()) = timeout(WAIT, async {
            tokio::join!(
                async {
                    let first = client.acquire_route(&expected).await;
                    let second = client.acquire_route(&expected).await;
                    (first, second)
                },
                serve_mismatched
            )
        })
        .await
        .unwrap();
        assert!(matches!(wrong_name_res, Err(IpcError::Protocol(_))));
        assert!(matches!(wrong_state_res, Err(IpcError::Protocol(_))));
        assert!(client.has_route(expected.route_name()));

        drop(peer);
        crate::tests::close_listener(listener).await;
    }
}

#[tokio::test]
async fn coalesced_route_lookup_does_not_share_leaders_local_deadline_error() {
    use c2_wire::route_catalog_control::{
        RouteMethodWire, RouteRecordWire, RouteStateReasonWire, RouteStateWire,
        encode_route_lookup_response,
    };

    let endpoint = Endpoint::new();
    let mut listener = LocalListener::bind(&endpoint.endpoint).unwrap();
    let mut client = endpoint.client_without_memory();
    let (connected, mut peer) = tokio::join!(client.connect(), accept(&mut listener));
    connected.unwrap();

    let expected = contract();
    let frame_for = |request_id: u64, response: RouteLookupResponse| {
        frame::encode_frame(
            request_id,
            flags::FLAG_CTRL | flags::FLAG_RESPONSE,
            &encode_route_lookup_response(&response).unwrap(),
        )
    };
    let ready = || RouteLookupResponse::Ready {
        current: RouteRecordWire {
            route_name: expected.route_name().to_owned(),
            route_uid: "route-uid-deadline".into(),
            owner_server_id: "p4-server".into(),
            owner_server_instance_id: "p4-instance".into(),
            contract: IpcClient::expected_contract_wire(&expected),
            methods: vec![RouteMethodWire {
                name: "echo".into(),
                index: 0,
            }],
            max_payload_size: 2048,
            state: RouteStateWire::Ready,
            state_reason: RouteStateReasonWire::RegisterCommitted,
        },
    };

    let leader_deadline = ConnectDeadline::start(
        c2_config::ConnectOptions::new().with_timeout(Duration::from_millis(80)),
    )
    .unwrap();
    let mut leader = Box::pin(client.acquire_route_with_deadline(&expected, leader_deadline));
    let mut waiter = Box::pin(client.acquire_route(&expected));
    assert!(futures_util::poll!(&mut leader).is_pending());
    let (first, _) = read_frame(&mut peer).await;
    assert!(futures_util::poll!(&mut waiter).is_pending());

    // Hold the route directory read lock past the leader's deadline so the
    // leader receives the reply but fails on route_directory_wait.
    let dir_guard = client.route_directory.read();
    peer.write_all(&frame_for(first.request_id, ready()))
        .await
        .unwrap();
    let leader_err = timeout(WAIT, leader).await.unwrap().unwrap_err();
    assert!(
        matches!(
            &leader_err,
            IpcError::LocalCallRejected(error)
                if error.code == ErrorCode::CallDeadlineExceeded
                    && error.details.get("stage").map(String::as_str)
                        == Some("route_directory_wait")
        ),
        "leader should observe its own route_directory_wait deadline: {leader_err:?}"
    );
    drop(dir_guard);

    // Waiter must re-elect and succeed rather than inheriting leader's timeout.
    let serve_successor = async {
        let (second, _) = read_frame(&mut peer).await;
        assert_eq!(second.request_id, first.request_id + 1);
        peer.write_all(&frame_for(second.request_id, ready()))
            .await
            .unwrap();
    };
    let (waiter_binding, ()) = timeout(WAIT, async { tokio::join!(waiter, serve_successor) })
        .await
        .unwrap();
    assert_eq!(waiter_binding.unwrap().max_payload_size(), 2048);

    drop(peer);
    crate::tests::close_listener(listener).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn distinct_route_lookups_share_host_with_one_control_reply_slot() {
    let endpoint = Endpoint::new();
    let (server, task) = start_with_server_limits(
        &endpoint,
        Arc::new(Echo),
        ServerIpcConfig::default(),
        DomainLimits {
            max_outstanding_calls: 1,
            ..DomainLimits::default()
        },
    )
    .await;
    let mut client = endpoint.client_without_memory();
    client.connect().await.unwrap();

    let lookups = (0..64).map(|index| {
        let client = &client;
        async move {
            let expected = if index == 0 {
                contract()
            } else {
                contract().with_route_name(format!("other-{index}")).unwrap()
            };
            let result = client.lookup_route(&expected).await;
            if index == 0 {
                result.unwrap();
            } else {
                assert!(
                    matches!(&result, Err(IpcError::RouteNotFound(name)) if name == expected.route_name()),
                    "expected RouteNotFound({}), got {result:?}",
                    expected.route_name(),
                );
            }
        }
    });
    timeout(WAIT, futures_util::future::join_all(lookups))
        .await
        .unwrap();
    assert!(client.is_connected());
    client.lookup_route(&contract()).await.unwrap();
    drop(client);
    stop(server, task).await;
}
