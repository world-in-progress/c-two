use crate::bridge::BridgeConfig;
use crate::relay::types::{MeshPeerAddress, peer_address_from_iroh};
use axum::{
    Extension, Router,
    body::{Body, Bytes},
    routing::get,
};
use c2_config::{ConfigResolver, ConfigSources, DomainLimits, EnvCatalog};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use iroh::endpoint::{
    ApplicationClose, ConnectError, ConnectingError, ConnectionError, ReadError, ReadToEndError,
};
use std::{sync::Arc, time::Duration};

use super::*;
use crate::{
    bridge::BridgeServer,
    relay::{
        RelayServer,
        peer::{PROTOCOL_VERSION, PeerEnvelope, PeerMessage},
        stream_control::ResponseStreamControl,
        test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH},
        types::{
            FullSyncEnvelope, Locality, PeerAddress, PeerStatus, RouteEntry, ValidatedFullSync,
        },
    },
};

const WAIT: Duration = Duration::from_secs(10);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(WAIT, future).await.expect("mesh test timed out")
}

fn get_request(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

async fn bridge(dir: &std::path::Path, qad: bool) -> BridgeServer {
    BridgeServer::start(BridgeConfig {
        bind: "127.0.0.1:0".into(),
        quic_bind: qad.then(|| "127.0.0.1:0".into()),
        state_dir: Some(dir.join("bridge")),
        ..BridgeConfig::default()
    })
    .await
    .unwrap()
}

fn config(bridge: &BridgeServer, secret: &str) -> RelayConfig {
    RelayConfig {
        bridge: Some(bridge.bridge_url_template()),
        disable_portmapper: true,
        bridge_token: Some(bridge.read_token_for_test()),
        cluster_secret: Some(secret.to_owned()),
        domain_limits: DomainLimits {
            memory_budget_bytes: 128 * 1024,
            ..DomainLimits::default()
        },
        ..RelayConfig::default()
    }
}

struct MeshNode {
    transport: Arc<IrohMeshTransport>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MeshNode {
    async fn start(config: &RelayConfig, relay_only: bool, router: Router) -> Self {
        Self::start_with_key(
            config,
            relay_only,
            [router.clone(), router],
            SecretKey::generate(),
        )
        .await
    }

    async fn start_with_key(
        config: &RelayConfig,
        relay_only: bool,
        [control, data]: [Router; 2],
        key: SecretKey,
    ) -> Self {
        let transport = Arc::new(
            IrohMeshTransport::bind_with(
                config,
                key,
                config.validate_with_bridge_spec().unwrap(),
                relay_only,
            )
            .await
            .unwrap(),
        );
        let stop = CancellationToken::new();
        let task = {
            let transport = transport.clone();
            let stop = stop.clone();
            tokio::spawn(async move { transport.serve(control, data, stop).await })
        };
        if config.bridge.is_some() {
            bounded(transport.endpoint.online()).await;
        }
        Self {
            transport,
            stop,
            task,
        }
    }

    fn relay_hint(&self) -> EndpointAddr {
        let addr = self.transport.endpoint_addr();
        EndpointAddr::new(addr.id).with_relay_url(addr.relay_urls().next().unwrap().clone())
    }

    async fn done(self) {
        self.stop.cancel();
        bounded(self.task).await.unwrap();
    }
}

#[tokio::test]
async fn cold_mesh_lane_reauthenticates_after_remote_restart() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "restart-proof-fixture-0123456789abcdef");
    let app = Router::new().route("/health", get(|| async { "ok" }));
    let a = MeshNode::start(&cfg, true, app.clone()).await;
    let b = MeshNode::start(&cfg, true, Router::new()).await;
    let b_key = b.transport.endpoint.secret_key().clone();
    let response = bounded(b.transport.send_request(
        MeshLane::Control,
        &a.relay_hint(),
        get_request("/health"),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    bounded(response.into_body().collect()).await.unwrap();
    let b_id = b.transport.endpoint_id();
    assert!(a.transport.auth.state.lock().has_valid_grant(b_id));
    assert!(
        !a.transport
            .auth
            .state
            .lock()
            .lanes
            .contains_key(&(b_id, MeshLane::Control))
    );
    b.done().await;

    let b = MeshNode::start_with_key(&cfg, true, [app.clone(), app], b_key).await;
    assert_eq!(b.transport.endpoint_id(), b_id);
    let response = bounded(a.transport.send_request(
        MeshLane::Control,
        &b.relay_hint(),
        get_request("/health"),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        bounded(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
        "ok"
    );
    a.done().await;
    b.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn dropping_mesh_probe_waiter_stops_origin_without_closing_control_lane() {
    use tokio::sync::Notify;

    struct DropSignal(Arc<Notify>);
    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "cancel-proof-fixture-0123456789abcdef");
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let app = Router::new()
        .route(
            "/_probe",
            get({
                let started = started.clone();
                let dropped = dropped.clone();
                move || async move {
                    let _signal = DropSignal(dropped);
                    started.notify_one();
                    std::future::pending::<StatusCode>().await
                }
            }),
        )
        .route("/health", get(|| async { "ok" }));
    let a = MeshNode::start(&cfg, true, Router::new()).await;
    let b = MeshNode::start(&cfg, true, app).await;
    let address = b.relay_hint();
    let probe = tokio::spawn({
        let source = a.transport.clone();
        let address = address.clone();
        async move {
            source
                .send_request(MeshLane::Control, &address, get_request("/_probe"))
                .await
        }
    });
    bounded(started.notified()).await;
    let lane = a
        .transport
        .connection(MeshLane::Control, &address)
        .await
        .unwrap();
    probe.abort();
    assert!(bounded(probe).await.unwrap_err().is_cancelled());
    bounded(dropped.notified()).await;
    let sibling = bounded(a.transport.send_request(
        MeshLane::Control,
        &address,
        get_request("/health"),
    ))
    .await
    .unwrap();
    assert_eq!(sibling.status(), StatusCode::OK);
    bounded(sibling.into_body().collect()).await.unwrap();
    assert_eq!(
        a.transport
            .connection(MeshLane::Control, &address)
            .await
            .unwrap()
            .stable_id(),
        lane.stable_id(),
    );
    drop(lane);
    a.done().await;
    b.done().await;
    bridge.stop().await.unwrap();
}

#[test]
fn hmac_sha256_matches_rfc_4231() {
    for (key, text, expected) in [
        (
            vec![0x0b; 20],
            "Hi There",
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            vec![0xaa; 131],
            "Test Using Larger Than Block-Size Key - Hash Key First",
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
    ] {
        assert_eq!(
            hex::encode(HmacSha256::new(&key).sign(&[text.as_bytes()])),
            expected
        );
    }
}

#[tokio::test]
async fn authenticated_mesh_uses_direct_ip_when_available_and_bridge_without_udp() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), true).await;
    let cfg = config(&bridge, "mesh-proof-fixture-0123456789abcdef");
    for relay_only in [false, true] {
        let router = Router::new().route(
            "/peer",
            get(
                |Extension(peer): Extension<AuthenticatedIrohPeer>| async move {
                    assert_ne!(peer.endpoint_id.as_bytes(), &[0; 32]);
                    hex::encode(peer.endpoint_id.as_bytes())
                },
            ),
        );
        let b = MeshNode::start(&cfg, relay_only, router).await;
        let a = MeshNode::start(&cfg, relay_only, Router::new()).await;
        let addr = b.relay_hint();
        let response = bounded(a.transport.send_request(
            MeshLane::Control,
            &addr,
            get_request("/peer"),
        ))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = bounded(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body, hex::encode(a.transport.endpoint_id().as_bytes()));
        let conn = a
            .transport
            .connection(MeshLane::Control, &addr)
            .await
            .unwrap();
        if relay_only {
            assert!(a.transport.endpoint_addr().ip_addrs().next().is_none());
            assert!(conn.paths().iter().any(|p| p.is_selected() && p.is_relay()));
            assert!(!conn.paths().iter().any(|p| p.is_ip()));
        } else {
            bounded(
                conn.paths_stream()
                    .wait_any(|p| p.is_selected() && p.is_ip()),
            )
            .await
            .expect("direct IP path");
        }
        a.done().await;
        b.done().await;
    }
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn wrong_secret_and_unannounced_business_alpn_are_rejected() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let a = MeshNode::start(
        &config(&bridge, "secret-a-fixture-0123456789abcdef"),
        true,
        Router::new(),
    )
    .await;
    let b = MeshNode::start(
        &config(&bridge, "secret-b-fixture-0123456789abcdef"),
        true,
        Router::new(),
    )
    .await;
    assert!(a.transport.auth.auth_warnings.lock().last_warning.is_none());
    let target = b.relay_hint();
    let (first, second) = bounded(async {
        tokio::join!(
            a.transport.auth.authenticate(&target),
            a.transport.auth.authenticate(&target),
        )
    })
    .await;
    assert!(!first && !second);
    {
        let warnings = a.transport.auth.auth_warnings.lock();
        assert!(
            warnings.last_warning.is_some(),
            "initiator failure was not recorded"
        );
        assert_eq!(warnings.suppressed, 0, "shared attempt was counted twice");
    }
    for (from, to) in [(&a, &b), (&b, &a)] {
        assert!(
            bounded(
                from.transport
                    .connection(MeshLane::Control, &to.relay_hint())
            )
            .await
            .is_err()
        );
        assert!(
            !from
                .transport
                .auth
                .state
                .lock()
                .has_valid_grant(to.transport.endpoint_id())
        );
    }
    let unannounced = raw_mesh_endpoint(&bridge).await;
    for lane in [MeshLane::Control, MeshLane::Data] {
        assert_lane_denied(&unannounced, &b.relay_hint(), lane).await;
    }
    unannounced.close().await;
    a.done().await;
    b.done().await;
    bridge.stop().await.unwrap();
}

async fn raw_mesh_endpoint(bridge: &BridgeServer) -> Endpoint {
    let spec = RelayBridgeSpec::parse(&bridge.bridge_url_template()).unwrap();
    let pin = spec.cert_sha256().unwrap();
    let relay = iroh::RelayConfig::new(spec.base_url().parse().unwrap(), None)
        .with_auth_token(bridge.read_token_for_test());
    let endpoint = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .portmapper_config(PortmapperConfig::Disabled)
        .relay_mode(RelayMode::Custom(relay.into()))
        .net_report_config(mesh_net_report_config())
        .ca_tls_config(CaTlsConfig::custom_server_cert_verifier(Arc::new(
            move |provider| {
                relay_server_cert_verifier(&RelayTlsTrust::CertSha256(pin), provider)
                    .map_err(std::io::Error::other)
            },
        )))
        .bind()
        .await
        .unwrap();
    bounded(endpoint.online()).await;
    endpoint
}

fn assert_auth_close(error: ConnectionError, reason: &[u8]) {
    let ConnectionError::ApplicationClosed(closed) = error else {
        panic!("expected mesh authentication close, got {error:?}")
    };
    assert_eq!(closed.error_code, AUTH_DENIED);
    assert_eq!(closed.reason.as_ref(), reason);
}

async fn assert_lane_denied(endpoint: &Endpoint, address: &EndpointAddr, lane: MeshLane) {
    let error = match bounded(endpoint.connect(address.clone(), lane.alpn())).await {
        Ok(conn) => bounded(conn.closed()).await,
        Err(ConnectError::Connection { source, .. })
        | Err(ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        }) => source,
        Err(error) => panic!("business connection failed before mesh admission: {error}"),
    };
    assert_auth_close(error, AUTH_DENIED_REASON);
}

#[test]
fn grants_expire_and_evict_the_earliest_deadline() {
    let auth = MeshAuth::new(b"grant-table-test-fixture-0123456789abcdef");
    let first = SecretKey::from_bytes(&[1; 32]).public();
    assert!(auth.commit_grant(first, auth.begin_auth(first).id));
    auth.state.lock().grants.insert(first, Instant::now());
    assert!(!auth.state.lock().has_valid_grant(first));
    assert!(auth.state.lock().grants.is_empty());

    let now = Instant::now();
    let earliest = now + AUTH_GRANT_TTL / 2;
    let later = now + AUTH_GRANT_TTL;
    let mut state = auth.state.lock();
    let grants = &mut state.grants;
    grants.insert(first, earliest);
    for index in 0..MAX_AUTH_GRANTS - 1 {
        let mut seed = [0; 32];
        seed[..8].copy_from_slice(&(index as u64).to_le_bytes());
        grants.insert(SecretKey::from_bytes(&seed).public(), later);
    }
    assert_eq!(grants.len(), MAX_AUTH_GRANTS);
    drop(state);
    let peer = SecretKey::from_bytes(&[2; 32]).public();
    assert!(auth.commit_grant(peer, auth.begin_auth(peer).id));
    assert!(auth.state.lock().has_valid_grant(peer));
    assert!(!auth.state.lock().has_valid_grant(first));
    assert_eq!(auth.state.lock().grants.len(), MAX_AUTH_GRANTS);
}

#[test]
fn invalidated_auth_ids_cannot_commit_or_remove_a_new_attempt() {
    let auth = MeshAuth::new(b"auth-attempt-fixture-0123456789abcdef");
    let peer = SecretKey::from_bytes(&[1; 32]).public();
    let old = auth.begin_auth(peer);
    let canceled = auth.begin_auth(peer);
    let canceled_id = canceled.id;
    drop(canceled);
    assert!(!auth.commit_grant(peer, canceled_id));

    auth.state.lock().in_flight_auth.remove(&peer);
    let fresh = auth.begin_auth(peer);
    assert_ne!(fresh.id, old.id);
    assert!(!auth.commit_grant(peer, old.id));
    assert!(!auth.state.lock().has_valid_grant(peer));
    drop(old);
    assert!(auth.commit_grant(peer, fresh.id));
    drop(fresh);
    assert!(auth.state.lock().in_flight_auth.is_empty());
    assert!(auth.state.lock().has_valid_grant(peer));
}

#[test]
fn auth_warnings_aggregate_and_net_report_keeps_https_probes() {
    let mut limiter = AuthWarnLimiter::default();
    let now = Instant::now();
    assert_eq!(limiter.record(now), Some(0));
    for _ in 0..1000 {
        assert_eq!(limiter.record(now + Duration::from_millis(10)), None);
    }
    assert_eq!(limiter.record(now + AUTH_WARN_INTERVAL), Some(1000));
    assert_eq!(limiter.record(now + AUTH_WARN_INTERVAL * 2), Some(0));

    let config = mesh_net_report_config();
    assert!(!config.captive_portal_check);
    assert!(config.https_probes);
}

#[tokio::test]
async fn revoked_handshake_cannot_restore_grant() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "mesh-revocation-fixture-0123456789abcdef");
    let source = MeshNode::start(&cfg, true, Router::new()).await;
    let target = MeshNode::start(&cfg, true, Router::new()).await;
    let address = target.relay_hint();
    let source_id = source.transport.endpoint_id();

    for revoke_responder in [true, false] {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *source.transport.auth.pause_after_nonce.lock() = Some((entered_tx, resume_rx));
        let pending = tokio::spawn({
            let transport = source.transport.clone();
            let address = address.clone();
            async move { transport.auth.authenticate(&address).await }
        });
        bounded(entered_rx).await.unwrap();

        let (local, revoked_id) = if revoke_responder {
            (&target.transport, source_id)
        } else {
            (&source.transport, address.id)
        };
        let auth = &local.auth;
        assert_eq!(auth.state.lock().in_flight_auth[&revoked_id].len(), 1);
        if !revoke_responder {
            assert!(auth.attempts.lock().contains_key(&revoked_id));
        }
        local.revoke_peer(revoked_id);
        assert!(!auth.attempts.lock().contains_key(&revoked_id));
        assert!(!auth.state.lock().in_flight_auth.contains_key(&revoked_id));
        assert!(!auth.state.lock().has_valid_grant(revoked_id));
        if !revoke_responder {
            // A fresh outbound proof completes even while the old attempt waits.
            assert!(bounded(source.transport.auth.authenticate(&address)).await);
        }
        resume_tx.send(()).unwrap();
        assert!(!bounded(pending).await.unwrap());
        if revoke_responder {
            assert!(!auth.state.lock().has_valid_grant(revoked_id));
            assert!(bounded(source.transport.auth.authenticate(&address)).await);
        }
        assert!(auth.state.lock().has_valid_grant(revoked_id));
    }

    source.done().await;
    target.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn mesh_requires_initiator_proof_before_responder_proof() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "mesh-proof-fixture-0123456789abcdef");
    let node = MeshNode::start(&cfg, true, Router::new()).await;
    let address = node.relay_hint();
    let client = raw_mesh_endpoint(&bridge).await;

    let conn = bounded(client.connect(address.clone(), MESH_AUTH_ALPN))
        .await
        .unwrap();
    let (mut send, mut recv) = bounded(conn.open_bi()).await.unwrap();
    bounded(send.write_all(&[1; 32])).await.unwrap();
    let mut nonce_b = [0; 32];
    bounded(recv.read_exact(&mut nonce_b)).await.unwrap();
    let mut extra = [0; 1];
    assert!(
        timeout(Duration::from_millis(200), recv.read(&mut extra))
            .await
            .is_err()
    );

    bounded(send.write_all(&[0; 32])).await.unwrap();
    send.finish().unwrap();
    assert!(!matches!(bounded(recv.read(&mut extra)).await, Ok(Some(_))));
    assert_auth_close(bounded(conn.closed()).await, AUTH_DENIED_REASON);
    for lane in [MeshLane::Control, MeshLane::Data] {
        assert_lane_denied(&client, &address, lane).await;
    }
    client.close().await;
    node.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compressed_iroh_responses_reject_length_bombs_and_truncated_frames() {
    use crate::relay::{
        peer_client::PeerHttpClient, peer_forward, state::RelayState,
        test_support::NoopDisseminator,
    };
    use axum::{extract::Query, routing::post};
    use c2_mem::DomainBudget;
    use futures::StreamExt;
    use std::collections::HashMap;

    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let mut cfg = config(&bridge, "mesh-bad-response-fixture-0123456789abcdef");
    cfg.domain_limits.memory_budget_bytes = 32 * 1024 * 1024;
    let app = Router::new().route(
        c2_http::CALL_PATH,
        post(|Query(query): Query<HashMap<String, String>>| async move {
            let mode = query.get("method").unwrap().as_str();
            let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
            encoder.include_checksum(true).unwrap();
            std::io::Write::write_all(&mut encoder, &vec![7; 4096]).unwrap();
            let mut bytes = if mode == "zero_truncated" {
                let mut empty = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
                empty.include_checksum(true).unwrap();
                let mut encoded = empty.finish().unwrap();
                encoded.pop();
                encoded
            } else {
                encoder.finish().unwrap()
            };
            let length = match mode {
                "oversized" => "131073",
                "bomb" => "1",
                "zero_truncated" => "0",
                "truncated" => {
                    bytes.pop();
                    "4096"
                }
                "duplicate" | "unknown" => "4096",
                _ => panic!("unexpected mode"),
            };
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .header(
                    http::header::CONTENT_ENCODING,
                    if mode == "unknown" { "br" } else { "zstd" },
                )
                .header("x-c2-decoded-length", length);
            if mode == "duplicate" {
                response = response.header("x-c2-decoded-length", length);
            }
            response.body(Body::from(bytes)).unwrap()
        }),
    );
    let target = MeshNode::start(&cfg, true, app).await;
    let source = MeshNode::start(&cfg, true, Router::new()).await;
    let spec = cfg.validate_with_bridge_spec().unwrap();
    let client =
        Arc::new(PeerHttpClient::new(&cfg, Some(source.transport.clone()), spec.as_ref()).unwrap());
    let state = Arc::new(
        RelayState::new_with_peer_client(
            Arc::new(cfg.clone()),
            Arc::new(NoopDisseminator),
            client,
            c2_config::LocalEndpointContext::default_for_platform().unwrap(),
            DomainBudget::from_limits(&cfg.domain_limits),
            c2_config::IDLE_CONNECTION_TIMEOUT,
        )
        .unwrap(),
    );
    let address = peer_address_from_iroh(target.relay_hint(), None);
    let route = RouteEntry {
        name: "grid".into(),
        relay_id: "origin".into(),
        address,
        server_id: None,
        server_instance_id: None,
        ipc_address: None,
        crm_ns: "test".into(),
        crm_name: "Grid".into(),
        crm_ver: "1".into(),
        abi_hash: String::new(),
        signature_hash: String::new(),
        max_payload_size: 128 * 1024,
        route_uid: None,
        locality: Locality::Peer,
        registered_at: 0.0,
    };
    for mode in [
        "oversized",
        "duplicate",
        "unknown",
        "zero_truncated",
        "bomb",
        "truncated",
    ] {
        let work = state.clone();
        let route = route.clone();
        let waiter = state
            .forwarding
            .spawn(move |permit, cancelled| async move {
                let headers = http::HeaderMap::new();
                peer_forward::forward_call(
                    work,
                    peer_forward::Call {
                        route,
                        path: c2_http::CALL_PATH,
                        method: mode,
                        headers: &headers,
                        content_length: Some(0),
                        body: Body::empty(),
                        stream: false,
                    },
                    permit,
                    cancelled,
                )
                .await
            })
            .unwrap();
        let response = bounded(waiter).await.unwrap();
        if matches!(
            mode,
            "oversized" | "duplicate" | "unknown" | "zero_truncated"
        ) {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let bytes = bounded(response.into_body().collect())
                .await
                .unwrap()
                .to_bytes();
            let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(error["details"]["dispatch_phase"], "dispatch_uncertain");
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body().into_data_stream();
            assert!(
                matches!(bounded(body.next()).await, Some(Err(_))),
                "malformed {mode} response released plaintext"
            );
        }
    }
    state.forwarding.close();
    bounded(state.forwarding.drain()).await;
    assert_eq!(state.domain_snapshot().memory.used_bytes, 0);
    source.done().await;
    target.done().await;
    bridge.stop().await.unwrap();
}

async fn wait_in_flight_auth_empty(auth: &MeshAuth) {
    let deadline = Instant::now() + WAIT;
    while !auth.state.lock().in_flight_auth.is_empty() {
        assert!(
            Instant::now() < deadline,
            "in-flight mesh auth did not drain"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn responder_proof_delivery_distinguishes_normal_close_from_failures() {
    assert!(responder_proof_delivered(Ok(None)));
    assert!(responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: AUTH_OK,
            reason: Bytes::new(),
        }),)
    )));
    assert!(responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: AUTH_OK,
            reason: Bytes::from_static(b"peer-chosen-diagnostic"),
        }),)
    )));
    assert!(!responder_proof_delivered(Ok(Some(AUTH_OK))));
    assert!(!responder_proof_delivered(Ok(Some(VarInt::from_u32(7)))));
    assert!(!responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: AUTH_DENIED,
            reason: Bytes::from_static(AUTH_DENIED_REASON),
        })),
    )));
    assert!(!responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::LocallyClosed),
    )));
    assert!(!responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::Reset),
    )));
    assert!(!responder_proof_delivered(Err(
        StoppedError::ConnectionLost(ConnectionError::TimedOut),
    )));
    assert!(!responder_proof_delivered(Err(
        StoppedError::ZeroRttRejected,
    )));
}

#[tokio::test]
async fn normal_mesh_auth_leaves_responder_warnings_empty_across_direct_and_bridge() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), true).await;
    let cfg = config(&bridge, "mesh-clean-close-fixture-0123456789abcdef");
    let wrong_cfg = config(&bridge, "mesh-wrong-close-fixture-0123456789abcdef");
    for relay_only in [false, true] {
        let router = Router::new().route("/ok", get(|| async { "ok" }));
        let target = MeshNode::start(&cfg, relay_only, router).await;
        let source = MeshNode::start(&cfg, relay_only, Router::new()).await;
        let wrong = MeshNode::start(&wrong_cfg, relay_only, Router::new()).await;
        let addr = target.relay_hint();

        for _ in 0..4 {
            assert!(bounded(source.transport.auth.authenticate(&addr)).await);
            wait_in_flight_auth_empty(&target.transport.auth).await;
        }
        assert!(
            target
                .transport
                .auth
                .state
                .lock()
                .has_valid_grant(source.transport.endpoint_id())
        );
        assert!(
            source
                .transport
                .auth
                .state
                .lock()
                .has_valid_grant(target.transport.endpoint_id())
        );
        let response = bounded(source.transport.send_request(
            MeshLane::Control,
            &addr,
            get_request("/ok"),
        ))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            target
                .transport
                .auth
                .auth_warnings
                .lock()
                .last_warning
                .is_none(),
            "normal auth unexpectedly recorded an auth warning (relay_only={relay_only})"
        );
        assert!(
            target
                .transport
                .auth
                .proof_delivery_warnings
                .lock()
                .last_warning
                .is_none(),
            "normal auth unexpectedly recorded a proof delivery warning (relay_only={relay_only})"
        );

        // A subsequent wrong-secret peer must still receive the first unthrottled auth warning.
        assert!(!bounded(wrong.transport.auth.authenticate(&addr)).await);
        wait_in_flight_auth_empty(&target.transport.auth).await;
        let target_auth = target.transport.auth.clone();
        wrong.done().await;
        source.done().await;
        target.done().await;
        {
            let auth_warnings = target_auth.auth_warnings.lock();
            assert!(auth_warnings.last_warning.is_some());
            assert_eq!(auth_warnings.suppressed, 0);
        }
        assert!(
            target_auth
                .proof_delivery_warnings
                .lock()
                .last_warning
                .is_none()
        );
    }
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn responder_proof_stop_sending_and_initiator_cancel_emit_exact_close_and_warnings() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let secret = "mesh-stop-cancel-fixture-0123456789abcdef";
    let cfg = config(&bridge, secret);
    let target = MeshNode::start(&cfg, true, Router::new()).await;
    let address = target.relay_hint();

    // 1. After proving tag_a, STOP_SENDING(0) on the responder proof stream closes with 403,
    // preserves the committed grant, and records a proof-delivery warning without touching auth_warnings.
    let client = raw_mesh_endpoint(&bridge).await;
    let client_id = client.id();
    let conn = bounded(client.connect(address.clone(), MESH_AUTH_ALPN))
        .await
        .unwrap();
    let (mut send, mut recv) = bounded(conn.open_bi()).await.unwrap();
    let nonce_a = [0x42; 32];
    bounded(send.write_all(&nonce_a)).await.unwrap();
    let mut nonce_b = [0; 32];
    bounded(recv.read_exact(&mut nonce_b)).await.unwrap();
    let tag_a = HmacSha256::new(secret.as_bytes()).tag(
        b"c2-mesh-auth-v12-init",
        client_id,
        address.id,
        &nonce_a,
        &nonce_b,
    );
    bounded(send.write_all(&tag_a)).await.unwrap();
    send.finish().unwrap();
    recv.stop(AUTH_OK).unwrap();
    assert_auth_close(bounded(conn.closed()).await, AUTH_DENIED_REASON);
    wait_in_flight_auth_empty(&target.transport.auth).await;
    let target_auth = target.transport.auth.clone();
    client.close().await;
    target.done().await;
    assert!(target_auth.state.lock().has_valid_grant(client_id));
    assert!(target_auth.auth_warnings.lock().last_warning.is_none());
    assert!(
        target_auth
            .proof_delivery_warnings
            .lock()
            .last_warning
            .is_some()
    );

    // 2. Canceling an in-flight initiator handshake closes the auth connection with 403
    // and leaves no local grant or in-flight entry behind.
    let spec = RelayBridgeSpec::parse(&bridge.bridge_url_template()).unwrap();
    let pin = spec.cert_sha256().unwrap();
    let relay = iroh::RelayConfig::new(spec.base_url().parse().unwrap(), None)
        .with_auth_token(bridge.read_token_for_test());
    let peer = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .portmapper_config(PortmapperConfig::Disabled)
        .alpns(vec![MESH_AUTH_ALPN.to_vec()])
        .relay_mode(RelayMode::Custom(relay.into()))
        .net_report_config(mesh_net_report_config())
        .ca_tls_config(CaTlsConfig::custom_server_cert_verifier(Arc::new(
            move |provider| {
                relay_server_cert_verifier(&RelayTlsTrust::CertSha256(pin), provider)
                    .map_err(std::io::Error::other)
            },
        )))
        .bind()
        .await
        .unwrap();
    bounded(peer.online()).await;
    let peer_addr = EndpointAddr::new(peer.id())
        .with_relay_url(peer.addr().relay_urls().next().unwrap().clone());

    let source = MeshNode::start(&cfg, true, Router::new()).await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (_resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    *source.transport.auth.pause_after_nonce.lock() = Some((entered_tx, resume_rx));
    let accept_task = tokio::spawn({
        let peer = peer.clone();
        async move {
            let incoming = bounded(peer.accept()).await.unwrap();
            let conn = bounded(async move { incoming.await }).await.unwrap();
            let (mut send, mut recv) = bounded(conn.accept_bi()).await.unwrap();
            let mut nonce_a = [0; 32];
            bounded(recv.read_exact(&mut nonce_a)).await.unwrap();
            bounded(send.write_all(&[0x7f; 32])).await.unwrap();
            bounded(conn.closed()).await
        }
    });
    let auth_task = tokio::spawn({
        let transport = source.transport.clone();
        let peer_addr = peer_addr.clone();
        async move { transport.auth.authenticate(&peer_addr).await }
    });
    bounded(entered_rx).await.unwrap();
    auth_task.abort();
    let _ = auth_task.await;
    assert_auth_close(bounded(accept_task).await.unwrap(), AUTH_DENIED_REASON);
    assert!(
        !source
            .transport
            .auth
            .state
            .lock()
            .has_valid_grant(peer_addr.id)
    );
    assert!(source.transport.auth.state.lock().in_flight_auth.is_empty());

    source.done().await;
    peer.close().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn grant_expiry_preserves_live_lanes_and_revocation_requires_fresh_proof() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let secret = "mesh-grant-fixture-0123456789abcdef";
    let cfg = config(&bridge, secret);
    let node = MeshNode::start(&cfg, true, Router::new()).await;
    let address = node.relay_hint();
    let client = Arc::new(raw_mesh_endpoint(&bridge).await);
    let auth = MeshAuth::new(secret.as_bytes());
    auth.endpoint.set(Arc::downgrade(&client)).unwrap();
    assert!(bounded(auth.authenticate(&address)).await);
    let data = bounded(client.connect(address.clone(), MESH_DATA_ALPN))
        .await
        .unwrap();
    let control = bounded(client.connect(address.clone(), MESH_CTRL_ALPN))
        .await
        .unwrap();
    let peer = client.id();
    wait_for_connections(&node.transport, peer, 2).await;

    node.transport
        .auth
        .state
        .lock()
        .grants
        .insert(peer, Instant::now());
    assert_lane_denied(&client, &address, MeshLane::Data).await;
    assert!(data.close_reason().is_none());
    assert!(control.close_reason().is_none());

    assert!(bounded(auth.authenticate(&address)).await);
    assert!(node.transport.auth.state.lock().has_valid_grant(peer));
    node.transport.revoke_peer(peer);
    for lane in [data, control] {
        assert_auth_close(bounded(lane.closed()).await, b"mesh peer revoked");
    }
    assert!(!node.transport.auth.state.lock().has_valid_grant(peer));
    assert!(
        !node
            .transport
            .auth
            .state
            .lock()
            .connections
            .contains_key(&peer)
    );
    assert_lane_denied(&client, &address, MeshLane::Data).await;

    assert!(bounded(auth.authenticate(&address)).await);
    let lane = bounded(client.connect(address.clone(), MESH_DATA_ALPN))
        .await
        .unwrap();
    wait_for_connections(&node.transport, peer, 1).await;
    lane.close(VarInt::from_u32(0), b"test complete");
    wait_for_connections(&node.transport, peer, 0).await;

    client.close().await;
    node.done().await;
    bridge.stop().await.unwrap();
}

async fn wait_for_connections(mesh: &IrohMeshTransport, peer: EndpointId, count: usize) {
    bounded(async {
        loop {
            let actual = mesh
                .auth
                .state
                .lock()
                .connections
                .get(&peer)
                .map_or(0, HashMap::len);
            if actual == count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

fn start_test_relay(cfg: &RelayConfig, state_dir: std::path::PathBuf) -> RelayServer {
    let cfg = RelayConfig {
        bind: "127.0.0.1:0".into(),
        state_dir: Some(state_dir),
        heartbeat_interval: Duration::ZERO,
        dead_peer_probe_interval: Duration::ZERO,
        ..cfg.clone()
    };
    let catalog = EnvCatalog::load(ConfigSources::empty()).unwrap();
    let context = ConfigResolver::resolve_local_endpoint(Default::default(), &catalog).unwrap();
    tokio::task::block_in_place(|| RelayServer::start_relay_only_for_test(cfg, context).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_leave_and_force_leave_revoke_mesh_grants_and_close_connections() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "membership-fixture-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let state = relay.state_for_test();
    let mesh = relay.iroh_transport().unwrap();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let peer = MeshNode::start(&cfg, true, Router::new()).await;
    let observer = MeshNode::start(&cfg, true, Router::new()).await;
    let peer_address = peer.relay_hint();

    let join = |relay_id: &str, address| {
        PeerEnvelope::new(
            relay_id,
            PeerMessage::RelayJoin {
                relay_id: relay_id.into(),
                instance_id: "a".repeat(32),
                address: peer_address_from_iroh(address, None),
            },
        )
    };
    assert_eq!(
        mesh_peer_request(
            &observer,
            &address,
            "/_peer/join",
            &join("relay-observer", observer.relay_hint()),
        )
        .await
        .0,
        StatusCode::OK
    );

    let peer_id = "relay-peer";
    let join_peer = join(peer_id, peer_address.clone());
    let http = crate::test_http::client_builder().no_proxy().build().unwrap();
    for removal in ["leave", "admin force-leave", "peer force-leave"] {
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &join_peer)
                .await
                .0,
            StatusCode::OK
        );
        assert!(state.has_peer(peer_id));

        let control = bounded(peer.transport.connection(MeshLane::Control, &address))
            .await
            .unwrap();
        let data = bounded(peer.transport.connection(MeshLane::Data, &address))
            .await
            .unwrap();
        let outgoing_control = bounded(mesh.connection(MeshLane::Control, &peer_address))
            .await
            .unwrap();
        let outgoing_data = bounded(mesh.connection(MeshLane::Data, &peer_address))
            .await
            .unwrap();
        wait_for_connections(mesh, peer_address.id, 4).await;

        if removal == "leave" {
            let envelope = PeerEnvelope::new(
                peer_id,
                PeerMessage::RelayLeave {
                    relay_id: peer_id.into(),
                },
            );
            let request = Request::post("/_peer/leave")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
                .unwrap();
            let prepared = bounded(peer.transport.prepare_request(
                MeshLane::Control,
                &address,
                request,
            ))
            .await
            .unwrap();
            // The relay closes the very connection carrying this declaration.
            let _ = bounded(prepared.dispatch()).await;
        } else {
            state.with_route_table_mut(|table| table.set_peer_status(peer_id, PeerStatus::Dead));
            if removal == "admin force-leave" {
                let response = bounded(
                    http.post(format!("http://{}/_admin/force-leave", relay.local_addr()))
                        .json(&serde_json::json!({"relay_id": peer_id}))
                        .send(),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            } else {
                let envelope = PeerEnvelope::new(
                    "relay-observer",
                    PeerMessage::RelayForceLeave {
                        relay_id: peer_id.into(),
                    },
                );
                assert_eq!(
                    mesh_peer_request(&observer, &address, "/_peer/force-leave", &envelope)
                        .await
                        .0,
                    StatusCode::OK
                );
            }
        }
        for lane in [control, data] {
            assert_auth_close(bounded(lane.closed()).await, b"mesh peer revoked");
        }
        for lane in [outgoing_control, outgoing_data] {
            assert!(matches!(
                bounded(lane.closed()).await,
                ConnectionError::LocallyClosed
            ));
        }
        assert!(!state.has_peer(peer_id), "{removal}");
        assert!(!mesh.auth.state.lock().has_valid_grant(peer_address.id));
        for lane in [MeshLane::Control, MeshLane::Data] {
            assert!(
                !mesh
                    .auth
                    .state
                    .lock()
                    .lanes
                    .contains_key(&(peer_address.id, lane))
            );
        }
        wait_for_connections(mesh, peer_address.id, 0).await;
        wait_for_connections(&peer.transport, address.id, 0).await;
    }

    assert_eq!(
        mesh_peer_request(&peer, &address, "/_peer/join", &join_peer)
            .await
            .0,
        StatusCode::OK
    );
    assert!(state.has_peer(peer_id));
    tokio::task::block_in_place(|| relay.stop().unwrap());
    observer.done().await;
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_join_is_refused_and_delayed_close_preserves_a_fresh_join() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "mesh-rejoin-fixture-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let state = relay.state_for_test();
    let mesh = relay.iroh_transport().unwrap();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let peer = MeshNode::start(&cfg, true, Router::new()).await;
    let peer_id = peer.transport.endpoint_id();
    let relay_id = "relay-peer";
    let join = PeerEnvelope::new(
        relay_id,
        PeerMessage::RelayJoin {
            relay_id: relay_id.into(),
            instance_id: "a".repeat(32),
            address: peer_address_from_iroh(peer.relay_hint(), None),
        },
    );

    for force in [false, true] {
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &join)
                .await
                .0,
            StatusCode::OK
        );
        let old = bounded(peer.transport.connection(MeshLane::Control, &address))
            .await
            .unwrap();
        // Hold the detached connections open across both join requests.
        let revoked = state.with_route_table_mut(|table| {
            let removed = if force {
                table.set_peer_status(relay_id, PeerStatus::Dead);
                table.force_leave_peer(relay_id).unwrap()
            } else {
                table.unregister_peer(relay_id).unwrap()
            };
            state.detach_peer_transport(&removed)
        });
        assert!(old.close_reason().is_none());
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &join)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert!(!state.has_peer(relay_id));

        // Retain the old connection and open a new authenticated lane.
        peer.transport
            .auth
            .state
            .lock()
            .lanes
            .remove(&(address.id, MeshLane::Control));
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &join)
                .await
                .0,
            StatusCode::OK
        );
        let fresh = bounded(peer.transport.connection(MeshLane::Control, &address))
            .await
            .unwrap();
        assert_ne!(fresh.stable_id(), old.stable_id());
        revoked.close();
        assert_auth_close(bounded(old.closed()).await, b"mesh peer revoked");
        assert!(mesh.auth.state.lock().has_valid_grant(peer_id));
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &join)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            bounded(peer.transport.connection(MeshLane::Control, &address))
                .await
                .unwrap()
                .stable_id(),
            fresh.stable_id()
        );
        assert!(state.has_peer(relay_id));
    }

    tokio::task::block_in_place(|| relay.stop().unwrap());
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn mesh_control_is_independent_and_slow_reader_reset_does_not_touch_siblings() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "mesh-proof-fixture-0123456789abcdef");
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
    let show = Router::new()
        .route(
            "/large",
            get(
                move |Extension(control): Extension<Arc<ResponseStreamControl>>| {
                    let tx = control_tx.clone();
                    async move {
                        tx.send(control).unwrap();
                        let chunk = Bytes::from(vec![b'x'; 8192]);
                        Body::from_stream(futures::stream::repeat(
                            Ok::<_, std::convert::Infallible>(chunk),
                        ))
                    }
                },
            ),
        )
        .route(
            "/continuous",
            get(|| async {
                let chunks = futures::stream::unfold(0, |sent| async move {
                    if sent == 120 {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let chunk = Bytes::from(vec![b'x'; 32 * 1024]);
                    Some((Ok::<_, std::convert::Infallible>(chunk), sent + 1))
                });
                Body::from_stream(chunks)
            }),
        )
        .route("/small", get(|| async { "ok" }));
    let a = MeshNode::start(&cfg, true, Router::new()).await;
    let b = MeshNode::start(&cfg, true, show).await;
    let addr = b.relay_hint();
    let data = bounded(a.transport.connection(MeshLane::Data, &addr))
        .await
        .unwrap();
    let (mut send, mut recv) = data.open_bi().await.unwrap();
    send.write_all(b"GET /large HTTP/1.1\r\nHost: mesh\r\n\r\n")
        .await
        .unwrap();
    send.finish().unwrap();
    let control = bounded(control_rx.recv()).await.unwrap();
    bounded(async {
        while !control.is_blocked() {
            control.changed.notified().await;
        }
    })
    .await;
    let response = bounded(a.transport.send_request(
        MeshLane::Data,
        &addr,
        get_request("/continuous"),
    ))
    .await
    .unwrap();
    let mut incoming = response.into_body();
    let first = bounded(incoming.frame())
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap()
        .len();
    let transfer =
        tokio::spawn(async move { first + incoming.collect().await.unwrap().to_bytes().len() });
    let controls = futures::future::try_join_all((0..16).map(|_| async {
        let response = a
            .transport
            .send_request(MeshLane::Control, &addr, get_request("/small"))
            .await?;
        assert_eq!(response.into_body().collect().await?.to_bytes(), "ok");
        Ok::<_, MeshError>(())
    }));
    timeout(Duration::from_secs(2), controls)
        .await
        .expect("control requests starved by data")
        .unwrap();
    let control_conn = a
        .transport
        .connection(MeshLane::Control, &addr)
        .await
        .unwrap();
    assert_ne!(control_conn.stable_id(), data.stable_id());
    assert!(
        !transfer.is_finished(),
        "control requests did not complete during the transfer"
    );
    assert_eq!(bounded(transfer).await.unwrap(), 120 * 32 * 1024);

    let sibling = bounded(
        a.transport
            .send_request(MeshLane::Data, &addr, get_request("/small")),
    )
    .await
    .unwrap();
    assert_eq!(
        bounded(sibling.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
        "ok"
    );
    control.abort();
    assert!(matches!(bounded(recv.read_to_end(1024 * 1024)).await,
        Err(ReadToEndError::Read(ReadError::Reset(code))) if code.into_inner() == 1));
    let sibling = bounded(
        a.transport
            .send_request(MeshLane::Data, &addr, get_request("/small")),
    )
    .await
    .unwrap();
    assert_eq!(
        bounded(sibling.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
        "ok"
    );
    assert_eq!(
        a.transport
            .connection(MeshLane::Data, &addr)
            .await
            .unwrap()
            .stable_id(),
        data.stable_id()
    );

    // A disconnected lane is re-established on the next request.
    data.close(VarInt::from_u32(0), b"test reconnect");
    let fresh = bounded(a.transport.connection(MeshLane::Data, &addr))
        .await
        .unwrap();
    assert_ne!(fresh.stable_id(), data.stable_id());
    drop((data, fresh, control_conn));
    a.done().await;
    b.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn surface_c_isolated_and_refusals_finish_before_stopping_upload() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "mesh-proof-fixture-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let state = relay.state_for_test();
    let mesh = relay.iroh_transport().unwrap();
    bounded(mesh.endpoint.online()).await;
    let addr = mesh.endpoint_addr();
    assert!(
        state.with_route_table_mut(|rt| rt.register_route(RouteEntry {
            name: "grid".into(),
            relay_id: state.relay_id().to_owned(),
            address: PeerAddress::http("http://localhost:8888"),
            server_id: Some("private-server-id".into()),
            server_instance_id: Some("private-server-instance".into()),
            ipc_address: Some("ipc://private-address".into()),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 4,
            route_uid: Some("local-route".into()),
            locality: Locality::Local,
            registered_at: 1.0,
        }))
    );

    let a = MeshNode::start(&cfg, true, Router::new()).await;
    for (lane, method, path, expected) in [
        (MeshLane::Control, "POST", "/_register", 404),
        (MeshLane::Control, "POST", "/_unregister", 404),
        (MeshLane::Control, "POST", "/_admin/force-leave", 404),
        (MeshLane::Control, "GET", "/_peers", 404),
        (MeshLane::Control, "GET", "/_mesh", 404),
        (MeshLane::Control, "GET", "/_resolve?route=grid", 404),
        (MeshLane::Control, "GET", "/_routes", 404),
        (MeshLane::Control, "GET", "/health", 200),
        (MeshLane::Control, "GET", "/_peer/sync", 200),
        (MeshLane::Control, "POST", c2_http::CALL_PATH, 404),
        (MeshLane::Data, "GET", "/health", 404),
        (MeshLane::Data, "GET", "/_mesh", 404),
        (MeshLane::Data, "GET", "/_peer/sync", 404),
        (MeshLane::Data, "POST", "/_peer/join", 404),
    ] {
        let response = bounded(
            a.transport.send_request(
                lane,
                &addr,
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status().as_u16(), expected, "{path}");
        let body = bounded(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes();
        let body = String::from_utf8_lossy(&body);
        for private in [
            "private-server-id",
            "private-server-instance",
            "ipc://private-address",
        ] {
            assert!(!body.contains(private), "{path}: {body}");
        }
    }

    let other_endpoint = MeshNode::start(&cfg, true, Router::new()).await;
    let sender = "explicit-relay-label";
    let heartbeat = PeerEnvelope::new(
        sender,
        PeerMessage::Heartbeat {
            relay_id: sender.into(),
            route_count: 2,
        },
    );
    let digest = PeerEnvelope::new(sender, PeerMessage::DigestExchange { digest: vec![] });
    let announce = PeerEnvelope::new(
        sender,
        PeerMessage::RouteAnnounce {
            name: "peer-grid".into(),
            relay_id: sender.into(),
            address: peer_address_from_iroh(a.relay_hint(), None),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 4,
            registered_at: 2.0,
        },
    );
    let peer_requests = [
        ("/_peer/announce", &announce),
        ("/_peer/digest", &digest),
        ("/_peer/heartbeat", &heartbeat),
    ];
    for (path, envelope) in peer_requests {
        assert_eq!(
            mesh_peer_request(&a, &addr, path, envelope).await.0,
            StatusCode::FORBIDDEN
        );
    }
    for (source, label, advertised, expected) in [
        (&a, "different-relay", a.relay_hint(), StatusCode::FORBIDDEN),
        (
            &a,
            sender,
            other_endpoint.relay_hint(),
            StatusCode::FORBIDDEN,
        ),
        (&a, sender, a.relay_hint(), StatusCode::OK),
        (
            &other_endpoint,
            sender,
            other_endpoint.relay_hint(),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let message = PeerEnvelope::new(
            sender,
            PeerMessage::RelayJoin {
                relay_id: label.into(),
                instance_id: "a".repeat(32),
                address: peer_address_from_iroh(advertised, None),
            },
        );
        let (status, body) = mesh_peer_request(source, &addr, "/_peer/join", &message).await;
        assert_eq!(status, expected);
        if status == StatusCode::OK {
            let envelope: FullSyncEnvelope = serde_json::from_slice(&body).unwrap();
            assert_eq!(envelope.protocol_version, PROTOCOL_VERSION);
            let snapshot = ValidatedFullSync::try_from(envelope).unwrap();
            let membership = snapshot
                .peers()
                .iter()
                .find(|peer| peer.relay_id == sender)
                .unwrap();
            assert_eq!(
                membership.address.endpoint_id(),
                Some(a.transport.endpoint_id())
            );
        }
    }
    for (path, envelope) in peer_requests {
        assert_eq!(
            mesh_peer_request(&other_endpoint, &addr, path, envelope)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            mesh_peer_request(&a, &addr, path, envelope).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(state.list_peers()[0].route_count, 2);
    assert!(
        state
            .list_routes()
            .iter()
            .any(|route| route.name == "peer-grid")
    );
    other_endpoint.done().await;

    let data = bounded(a.transport.connection(MeshLane::Data, &addr))
        .await
        .unwrap();
    for (path, status, error) in [
        (
            "/_c2/calls/call?route=grid&method=ping",
            413,
            "CallCapacityExceeded",
        ),
        (
            "/_c2/topics/subscribe?route=grid&topic=events",
            400,
            "ProtocolViolation",
        ),
    ] {
        let (mut send, mut recv) = data.open_bi().await.unwrap();
        let header = format!(
            concat!(
                "POST {} HTTP/1.1\r\nHost: mesh\r\nContent-Length: 1000000\r\n",
                "x-c2-expected-crm-ns: test.echo\r\nx-c2-expected-crm-name: Echo\r\n",
                "x-c2-expected-crm-ver: 0.1.0\r\nx-c2-expected-abi-hash: {}\r\n",
                "x-c2-expected-signature-hash: {}\r\nAccept: {}\r\n\r\na"
            ),
            path,
            TEST_ABI_HASH,
            TEST_SIGNATURE_HASH,
            c2_http::topic_wire::MEDIA_TYPE
        );
        send.write_all(header.as_bytes()).await.unwrap();
        // Keep the request open and parse the actual JSON bytes received before FIN.
        let response = timeout(Duration::from_secs(1), recv.read_to_end(16 * 1024))
            .await
            .expect("early rejection waited on the request body")
            .unwrap();
        let response = String::from_utf8(response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["name"], error);
        assert_eq!(body["details"]["dispatch_phase"], "pre_dispatch");
        assert_eq!(
            bounded(send.stopped()).await.unwrap(),
            Some(VarInt::from_u32(0))
        );
    }
    a.done().await;
    tokio::task::block_in_place(|| relay.stop().unwrap());
    bridge.stop().await.unwrap();
}

async fn mesh_peer_request(
    source: &MeshNode,
    target: &EndpointAddr,
    path: &str,
    envelope: &impl serde::Serialize,
) -> (StatusCode, Bytes) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(envelope).unwrap()))
        .unwrap();
    let response = bounded(
        source
            .transport
            .send_request(MeshLane::Control, target, request),
    )
    .await
    .unwrap();
    (
        response.status(),
        bounded(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
    )
}

#[test]
fn relay_server_owns_mesh_lifetime_and_reuses_endpoint_identity() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RelayConfig {
        bind: "127.0.0.1:0".into(),
        cluster_secret: Some("local-mesh-fixture-0123456789abcdef".into()),
        disable_portmapper: true,
        state_dir: Some(dir.path().join("mesh")),
        ..RelayConfig::default()
    };
    let catalog = EnvCatalog::load(ConfigSources::empty()).unwrap();
    let context = ConfigResolver::resolve_local_endpoint(Default::default(), &catalog).unwrap();
    let mut relay = RelayServer::start_resolved(cfg.clone(), context.clone()).unwrap();
    let id = relay.iroh_endpoint_id().unwrap();
    assert_eq!(relay.iroh_endpoint_addr().unwrap().id, id);
    assert_eq!(
        relay.state_for_test().relay_id(),
        RelayConfig::derive_iroh_relay_id(id.as_bytes())
    );
    let address = relay.state_for_test().local_peer_address();
    assert!(address.http_url.is_none());
    assert_eq!(address.endpoint_id(), Some(id));
    let endpoint = relay.iroh_transport().unwrap().endpoint.clone();
    relay.stop().unwrap();
    assert!(endpoint.is_closed());

    let mut relay = RelayServer::start_resolved(
        RelayConfig {
            relay_id: "custom-relay".to_owned(),
            relay_id_explicit: true,
            ..cfg
        },
        context,
    )
    .unwrap();
    assert_eq!(relay.iroh_endpoint_id(), Some(id));
    assert_eq!(relay.state_for_test().relay_id(), "custom-relay");
    relay.stop().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_peers_endpoint_reports_live_iroh_diagnostics_without_polluting_peer_snapshot() {
    use crate::relay::types::{
        LocalPeerView, PeerConnectionLane, PeerConnectionSide, PeerPathKind, PeerSnapshot,
    };

    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), true).await;
    let cfg = config(&bridge, "diagnostics-fixture-0123456789abcdef");

    // 1. Relay-only path verifies bridge classification, both inbound and outbound
    //    connections, closed-connection filtering, and PeerSnapshot isolation.
    let mut relay = start_test_relay(&cfg, parent.path().join("relay-bridge"));
    let mesh = relay.iroh_transport().unwrap();
    bounded(mesh.endpoint.online()).await;
    let relay_addr = mesh.endpoint_addr();
    let peer = MeshNode::start(&cfg, true, Router::new()).await;
    let peer_addr = peer.relay_hint();

    let join = PeerEnvelope::new(
        "relay-peer",
        PeerMessage::RelayJoin {
            relay_id: "relay-peer".into(),
            instance_id: "a".repeat(32),
            address: peer_address_from_iroh(peer_addr.clone(), None),
        },
    );
    assert_eq!(
        mesh_peer_request(&peer, &relay_addr, "/_peer/join", &join)
            .await
            .0,
        StatusCode::OK
    );
    let _inbound_data = bounded(peer.transport.connection(MeshLane::Data, &relay_addr))
        .await
        .unwrap();
    let outbound_data = bounded(mesh.connection(MeshLane::Data, &peer_addr))
        .await
        .unwrap();
    wait_for_connections(mesh, peer_addr.id, 4).await;

    let http = crate::test_http::client_builder()
        .no_proxy()
        .build()
        .unwrap();
    let local_mesh: MeshDiagnostics = bounded(async {
        http.get(format!("http://{}/_mesh", relay.local_addr()))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await;
    assert!(local_mesh.enabled);
    assert!(!local_mesh.portmapper_enabled);
    assert_eq!(
        local_mesh.endpoint_id,
        Some(hex::encode(relay_addr.id.as_bytes()))
    );
    assert!(local_mesh.bound_sockets.is_empty());
    assert!(local_mesh.home_relays.iter().any(|home| home.connected));
    let socket_metrics = local_mesh
        .socket_metrics
        .expect("live iroh socket counters");
    assert!(socket_metrics.relay_conns_success > 0);
    assert!(socket_metrics.send_relay > 0);
    assert!(socket_metrics.recv_data_relay > 0);

    let raw: serde_json::Value = bounded(async {
        http.get(format!("http://{}/_peers", relay.local_addr()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await;
    let views: Vec<LocalPeerView> = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(views.len(), 1);
    let view = &views[0];
    assert_eq!(view.relay_id, "relay-peer");
    assert_eq!(view.connections.len(), 4);
    assert!(view.connections.iter().any(|conn| {
        conn.lane == PeerConnectionLane::Control && conn.side == PeerConnectionSide::Initiator
    }));
    assert!(
        view.connections
            .windows(2)
            .all(|pair| (pair[0].lane, pair[0].connection_id)
                <= (pair[1].lane, pair[1].connection_id))
    );
    assert!(view.connections.iter().any(|conn| {
        conn.lane == PeerConnectionLane::Control && conn.side == PeerConnectionSide::Responder
    }));
    assert!(view.connections.iter().any(|conn| {
        conn.lane == PeerConnectionLane::Data && conn.side == PeerConnectionSide::Responder
    }));
    assert!(view.connections.iter().any(|conn| {
        conn.lane == PeerConnectionLane::Data
            && conn.side == PeerConnectionSide::Initiator
            && conn.connection_id == outbound_data.stable_id()
    }));
    for conn in &view.connections {
        let path = conn
            .selected_path()
            .expect("active bridge connection should have a selected path");
        assert_eq!(conn.paths.iter().filter(|path| path.selected).count(), 1);
        assert!(
            conn.paths
                .windows(2)
                .all(|pair| pair[0].path_id < pair[1].path_id)
        );
        assert_eq!(path.kind, PeerPathKind::Bridge);
        assert!(path.rtt_ms.is_finite() && path.rtt_ms >= 0.0);
        assert!(path.cwnd_bytes > 0);
        assert!(path.current_mtu >= 1200);
        assert!(path.sent_packets > 0);
        assert!(path.sent_bytes > 0);
        assert!(conn.stats.sent_packets >= path.sent_packets);
        assert!(conn.stats.sent_bytes >= path.sent_bytes);
        assert!(conn.stats.udp_rx_datagrams > 0);
    }

    // Mesh sync PeerSnapshot must stay clean and reject local diagnostic fields.
    assert!(serde_json::from_value::<Vec<PeerSnapshot>>(raw).is_err());

    // Closing one connection removes it immediately from `/_peers`.
    let closed_id = outbound_data.stable_id();
    outbound_data.close(VarInt::from_u32(0), b"done");
    let views_after_close: Vec<LocalPeerView> = bounded(async {
        http.get(format!("http://{}/_peers", relay.local_addr()))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await;
    assert_eq!(views_after_close[0].connections.len(), 3);
    assert!(
        views_after_close[0]
            .connections
            .iter()
            .all(|conn| conn.connection_id != closed_id)
    );

    peer.done().await;
    tokio::task::block_in_place(|| relay.stop().unwrap());

    // 2. Direct IP path verifies direct_ipv4 / direct_ipv6 classification on data lane.
    let receiver = MeshNode::start(
        &cfg,
        false,
        Router::new().route("/ping", get(|| async { "pong" })),
    )
    .await;
    let sender = MeshNode::start(&cfg, false, Router::new()).await;
    let target = receiver.relay_hint();
    let response = bounded(sender.transport.send_request(
        MeshLane::Data,
        &target,
        get_request("/ping"),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let data_conn = bounded(sender.transport.connection(MeshLane::Data, &target))
        .await
        .unwrap();
    bounded(
        data_conn
            .paths_stream()
            .wait_any(|path| path.is_selected() && path.is_ip()),
    )
    .await
    .expect("direct IP path");

    let direct_diags = sender.transport.peer_connection_diagnostics(target.id);
    let data_diag = direct_diags
        .iter()
        .find(|conn| conn.lane == PeerConnectionLane::Data)
        .expect("sender data connection diagnostics");
    assert_eq!(data_diag.side, PeerConnectionSide::Initiator);
    let path = data_diag.selected_path().expect("selected direct path");
    assert!(matches!(
        path.kind,
        PeerPathKind::DirectIpv4 | PeerPathKind::DirectIpv6
    ));
    assert!(path.sent_bytes > 0);

    sender.done().await;
    receiver.done().await;
    bridge.stop().await.unwrap();
}

#[test]
fn mesh_quic_windows_scale_with_budget_and_stay_bounded() {
    assert_eq!(mesh_quic_windows(0), (4096, 32 * 1024));
    assert_eq!(
        mesh_quic_windows(16 * 1024 * 1024),
        (1024 * 1024, 8 * 1024 * 1024)
    );
    assert_eq!(
        mesh_quic_windows(64 * 1024 * 1024),
        (4 * 1024 * 1024, 32 * 1024 * 1024)
    );
    assert_eq!(
        mesh_quic_windows(c2_config::DEFAULT_MEMORY_BUDGET_BYTES),
        (4 * 1024 * 1024, 32 * 1024 * 1024)
    );
}

#[path = "rejoin_tests.rs"]
mod rejoin_tests;
