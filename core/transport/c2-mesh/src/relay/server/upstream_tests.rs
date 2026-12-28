use super::*;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use c2_server::{Server, ServerIdentity, ServerIpcConfig};
use serde_json::json;
use tower::ServiceExt;

use crate::relay::test_support::{
    TEST_ABI_HASH, TEST_SIGNATURE_HASH, register_echo_route_with_contract, reserve_echo_route,
    shutdown_live_server,
};

const NAME: &str = "grid";
const SERVER: &str = "grid-server";
const WAIT: Duration = Duration::from_secs(8);

struct Fixture {
    context: LocalEndpointContext,
    address: String,
    relay: RelayServer,
    #[cfg(unix)]
    _root: crate::relay::test_support::EndpointTestRoot,
}

impl Fixture {
    fn new() -> Self {
        #[cfg(unix)]
        let root = crate::relay::test_support::EndpointTestRoot::new();
        #[cfg(unix)]
        let context = root.context();
        #[cfg(windows)]
        let context = LocalEndpointContext::default_for_platform().unwrap();
        let mut suffix = [0; 8];
        getrandom::fill(&mut suffix).unwrap();
        let address = format!("ipc://upstream-{:x}", u64::from_ne_bytes(suffix));
        let relay = tokio::task::block_in_place(|| {
            RelayServer::start_resolved(
                RelayConfig {
                    bind: "127.0.0.1:0".into(),
                    ..Default::default()
                },
                context.clone(),
            )
        })
        .unwrap();
        Self {
            context,
            address,
            relay,
            #[cfg(unix)]
            _root: root,
        }
    }

    fn start_intent(&self) {
        let targets = UpstreamTargets::new(
            &self.context,
            vec![(NAME.into(), SERVER.into(), self.address.clone())],
        )
        .unwrap();
        tokio::task::block_in_place(|| self.relay.start_upstream_intents(targets)).unwrap();
    }

    async fn server(&self, id: &str, instance: &str, version: Option<&str>) -> Arc<Server> {
        self.server_at(&self.address, id, instance, version).await
    }

    async fn server_at(
        &self,
        address: &str,
        id: &str,
        instance: &str,
        version: Option<&str>,
    ) -> Arc<Server> {
        let server = Arc::new(
            Server::new_with_identity_and_endpoint(
                self.context.endpoint(address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: id.into(),
                    server_instance_id: instance.into(),
                },
            )
            .unwrap(),
        );
        if let Some(version) = version {
            register_echo_route_with_contract(
                &server,
                NAME,
                "test.echo",
                "Echo",
                version,
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )
            .await;
        }
        let running = server.clone();
        tokio::spawn(async move { running.run().await.unwrap() });
        server.wait_until_ready(WAIT).await.unwrap();
        server
    }

    fn instance(&self) -> Option<String> {
        self.relay
            .state
            .local_route(NAME)
            .and_then(|entry| entry.server_instance_id)
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> StatusCode {
        router::build_local_router(self.relay.state.clone())
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .header(
                        c2_http::client::LOCAL_ENDPOINT_NAMESPACE_HEADER,
                        self.context.namespace_id(),
                    )
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    fn intent_cancelled(&self) -> bool {
        self.relay
            .state
            .with_route_table(|table| table.upstream_intent_cancelled(NAME))
    }

    fn stop(&mut self) {
        tokio::task::block_in_place(|| self.relay.stop()).unwrap();
        assert_eq!(self.relay.state.clients.outstanding(), 0);
        assert_eq!(self.relay.state.controls_snapshot_for_test(), (true, 0));
    }
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("upstream intent did not reach the expected state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopts_ready_host_before_returning_and_recovers_after_restart() {
    let mut fixture = Fixture::new();
    let first = fixture.server(SERVER, "first", Some("0.1.0")).await;
    fixture.start_intent();
    assert_eq!(fixture.instance().as_deref(), Some("first"));
    let first_uid = fixture.relay.state.local_route(NAME).unwrap().route_uid;
    shutdown_live_server(&first).await;

    let restarted = fixture.server(SERVER, "restarted", Some("0.1.0")).await;
    wait_for(|| fixture.instance().as_deref() == Some("restarted")).await;
    let new_entry = fixture.relay.state.local_route(NAME).unwrap();
    assert_ne!(new_entry.route_uid, first_uid);
    assert!(!fixture.intent_cancelled());
    fixture.stop();
    shutdown_live_server(&restarted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_when_host_or_export_is_late_then_admin_withdrawal_pauses() {
    let mut fixture = Fixture::new();
    fixture.start_intent();
    assert!(fixture.instance().is_none());
    let server = fixture.server(SERVER, "late", None).await;
    let reservation = reserve_echo_route(&server, NAME).await;
    let admission = server
        .commit_reserved_route_closed(reservation)
        .await
        .unwrap();
    // Inspect the same registration path used by the intent while the route is closed.
    let target = UpstreamTarget::new(
        &fixture.context,
        NAME.into(),
        SERVER.into(),
        &fixture.address,
    )
    .unwrap();
    assert!(matches!(
        execute_registration(&fixture.relay.state, &target, RegistrationSource::Direct).await,
        Err(RegistrationError::Attestation(
            RouteAttestationError::NotFound
        ))
    ));
    assert!(fixture.instance().is_none());
    server.open_route_admission(admission).await.unwrap();
    wait_for(|| fixture.instance().as_deref() == Some("late")).await;

    assert_eq!(
        fixture
            .post(
                "/_admin/unregister",
                json!({"name": NAME, "server_id": "other"})
            )
            .await,
        StatusCode::FORBIDDEN
    );
    assert!(!fixture.intent_cancelled());
    assert_eq!(
        fixture
            .post(
                "/_admin/unregister",
                json!({"name": NAME, "server_id": SERVER})
            )
            .await,
        StatusCode::OK
    );
    assert!(fixture.intent_cancelled());
    assert!(fixture.instance().is_none());
    assert!(server.registered_route_identity(NAME).await.is_some());
    fixture.stop();
    shutdown_live_server(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_unregister_on_recently_withdrawn_tombstone_also_pauses_intent() {
    let mut fixture = Fixture::new();
    let server = fixture.server(SERVER, "first", Some("0.1.0")).await;
    fixture.start_intent();
    assert_eq!(fixture.instance().as_deref(), Some("first"));
    assert!(server.unregister_route(NAME).await);
    wait_for(|| fixture.instance().is_none()).await;
    assert!(!fixture.intent_cancelled());

    assert_eq!(
        fixture
            .post(
                "/_admin/unregister",
                json!({"name": NAME, "server_id": SERVER})
            )
            .await,
        StatusCode::OK
    );
    assert!(fixture.intent_cancelled());
    fixture.stop();
    shutdown_live_server(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contract_change_after_restart_terminates_intent() {
    let mut fixture = Fixture::new();
    let first = fixture.server(SERVER, "first", Some("0.1.0")).await;
    fixture.start_intent();
    assert_eq!(fixture.instance().as_deref(), Some("first"));
    shutdown_live_server(&first).await;

    let changed = fixture.server(SERVER, "changed", Some("0.2.0")).await;
    wait_for(|| fixture.intent_cancelled() && fixture.instance().is_none()).await;
    assert!(changed.registered_route_identity(NAME).await.is_some());
    fixture.stop();
    shutdown_live_server(&changed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anchor_prepares_commits_and_opens_with_a_matching_intent() {
    let mut fixture = Fixture::new();
    fixture.start_intent();
    let server = fixture.server(SERVER, "anchor", None).await;
    let reservation = reserve_echo_route(&server, NAME).await;
    let claim = json!({
        "name": NAME, "server_id": SERVER, "address": fixture.address, "server_instance_id": "anchor",
        "crm_ns": "test.echo", "crm_name": "Echo", "crm_ver": "0.1.0",
        "abi_hash": TEST_ABI_HASH, "signature_hash": TEST_SIGNATURE_HASH,
        "max_payload_size": server.config().max_payload_size,
    });
    let mut prepare = claim.clone();
    prepare["prepare_only"] = json!(true);
    prepare["registration_token"] = json!(reservation.registration_token());
    assert_eq!(
        fixture.post("/_register", prepare).await,
        StatusCode::ACCEPTED
    );
    assert!(fixture.instance().is_none());
    let admission = server
        .commit_reserved_route_closed(reservation)
        .await
        .unwrap();

    assert_eq!(fixture.post("/_register", claim).await, StatusCode::CREATED);
    let committed = fixture.relay.state.local_route(NAME).unwrap();
    assert_eq!(committed.server_instance_id.as_deref(), Some("anchor"));
    let target = UpstreamTarget::new(
        &fixture.context,
        NAME.into(),
        SERVER.into(),
        &fixture.address,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    assert!(matches!(
        execute_registration(
            &fixture.relay.state,
            &target,
            RegistrationSource::Intent { cancel: &cancel }
        )
        .await,
        Err(RegistrationError::Attestation(
            RouteAttestationError::NotFound
        ))
    ));
    server.open_route_admission(admission).await.unwrap();
    let satisfied = execute_registration(
        &fixture.relay.state,
        &target,
        RegistrationSource::Intent { cancel: &cancel },
    )
    .await
    .unwrap();
    assert!(matches!(satisfied, RegistrationResult::SameOwner));
    let after = fixture.relay.state.local_route(NAME).unwrap();
    assert_eq!(after.route_uid, committed.route_uid);
    assert_eq!(after.registered_at, committed.registered_at);
    assert!(!fixture.intent_cancelled());
    fixture.stop();
    shutdown_live_server(&server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_server_identity_is_terminal() {
    let mut fixture = Fixture::new();
    let stranger = fixture.server("stranger", "other", Some("0.1.0")).await;
    fixture.start_intent();
    assert!(fixture.intent_cancelled());
    assert!(fixture.instance().is_none());
    fixture.stop();
    shutdown_live_server(&stranger).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_relay_joins_sleeping_intents() {
    let mut fixture = Fixture::new();
    fixture.start_intent();
    assert!(!fixture.intent_cancelled());
    let start = std::time::Instant::now();
    fixture.stop();
    assert!(start.elapsed() < WAIT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_anchor_owner_blocks_intent_until_withdrawal() {
    let mut fixture = Fixture::new();
    let other_address = format!("{}-anchor", fixture.address);
    let other = fixture
        .server_at(&other_address, "other", "anchor", Some("0.1.0"))
        .await;
    let preferred = fixture.server(SERVER, "configured", Some("0.1.0")).await;
    assert_eq!(fixture.post("/_register", json!({
        "name": NAME, "server_id": "other", "address": other_address,
        "server_instance_id": "anchor", "max_payload_size": other.config().max_payload_size,
    })).await, StatusCode::CREATED);

    fixture.start_intent();
    assert_eq!(fixture.instance().as_deref(), Some("anchor"));
    assert!(!fixture.intent_cancelled());
    assert_eq!(
        fixture
            .post(
                "/_admin/unregister",
                json!({"name": NAME, "server_id": "other"})
            )
            .await,
        StatusCode::OK
    );
    wait_for(|| fixture.instance().as_deref() == Some("configured")).await;
    assert!(!fixture.intent_cancelled());
    fixture.stop();
    shutdown_live_server(&preferred).await;
    shutdown_live_server(&other).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incompatible_ipc_protocol_terminates_the_intent_on_its_first_attempt() {
    use tokio::io::AsyncReadExt;

    let mut fixture = Fixture::new();
    let mut listener =
        c2_local::LocalListener::bind(&fixture.context.endpoint(&fixture.address).unwrap())
            .unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let mut hello = [0; 25];
        stream.read_exact(&mut hello).await.unwrap();
        let mut mismatch = c2_wire::handshake::encode_version_preamble(
            c2_wire::handshake::VersionPreambleKind::VersionMismatch,
        );
        mismatch[21..].copy_from_slice(&(c2_wire::handshake::HANDSHAKE_VERSION - 1).to_le_bytes());
        stream.write_all(&mismatch).await.unwrap();
        listener
    });
    fixture.start_intent();
    assert!(fixture.intent_cancelled());
    assert!(fixture.instance().is_none());
    fixture.stop();
    peer.await.unwrap().close();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_an_intent_waiting_on_a_stalled_handshake() {
    use tokio::io::AsyncReadExt;

    let mut fixture = Fixture::new();
    let mut listener =
        c2_local::LocalListener::bind(&fixture.context.endpoint(&fixture.address).unwrap())
            .unwrap();
    let (retry_arrived, arrival) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut first = listener.accept().await.unwrap();
        let mut hello = [0; 25];
        first.read_exact(&mut hello).await.unwrap();
        let mut retry = listener.accept().await.unwrap();
        retry.read_exact(&mut hello).await.unwrap();
        let _ = retry_arrived.send(());
        let mut tail = [0; 1];
        assert_eq!(retry.read(&mut tail).await.unwrap(), 0);
        listener.close();
    });
    fixture.start_intent();
    assert!(fixture.instance().is_none());
    tokio::time::timeout(WAIT, arrival).await.unwrap().unwrap();
    fixture.stop();
    tokio::time::timeout(WAIT, peer).await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_post_handshake_catalog_request_closes_client_and_allows_stop() {
    use c2_wire::{
        flags::{FLAG_HANDSHAKE, FLAG_RESPONSE},
        frame::{HEADER_SIZE, encode_frame},
        handshake::{
            RouteInfo, ServerIdentity, VersionPreambleKind, encode_server_handshake,
            encode_version_preamble,
        },
    };
    use tokio::io::AsyncReadExt;

    let mut fixture = Fixture::new();
    let mut listener =
        c2_local::LocalListener::bind(&fixture.context.endpoint(&fixture.address).unwrap())
            .unwrap();
    let (catalog_seen, catalog_rx) = oneshot::channel();
    let (release_peer, release_rx) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let mut preamble = [0; 25];
        stream.read_exact(&mut preamble).await.unwrap();
        stream
            .write_all(&encode_version_preamble(VersionPreambleKind::Accepted))
            .await
            .unwrap();
        let mut hdr = [0; HEADER_SIZE];
        stream.read_exact(&mut hdr).await.unwrap();
        let total_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let rid = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
        let mut body = vec![0; total_len as usize - 12];
        stream.read_exact(&mut body).await.unwrap();
        let ack = encode_server_handshake(
            0,
            &[] as &[RouteInfo],
            "",
            &ServerIdentity {
                server_id: SERVER.to_string(),
                server_instance_id: "stalled-catalog".to_string(),
            },
        )
        .unwrap();
        stream
            .write_all(&encode_frame(rid, FLAG_HANDSHAKE | FLAG_RESPONSE, &ack))
            .await
            .unwrap();
        // Read the RouteList control request and intentionally never reply or close.
        stream.read_exact(&mut hdr).await.unwrap();
        let ctrl_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let mut ctrl_body = vec![0; ctrl_len as usize - 12];
        stream.read_exact(&mut ctrl_body).await.unwrap();
        let _ = catalog_seen.send(());
        let _ = release_rx.await;
        drop(stream);
        listener.close();
    });

    fixture.start_intent();
    tokio::time::timeout(WAIT, catalog_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(fixture.instance().is_none());
    // The timed-out initial attestation client must already be aborted and reclaimed,
    // and relay shutdown must complete promptly even while the silent peer stays open.
    wait_for(|| fixture.relay.state.clients.outstanding() == 0).await;
    let start = std::time::Instant::now();
    fixture.stop();
    assert!(start.elapsed() < WAIT);
    let _ = release_peer.send(());
    tokio::time::timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anchor_registration_during_backoff_records_contract_and_rejects_v2_restart() {
    let mut fixture = Fixture::new();
    fixture.start_intent();
    assert!(fixture.instance().is_none());

    // Simulate a Host registering v1 via anchor while the supervisor is backing off.
    let v1 = fixture.server(SERVER, "anchor-v1", Some("0.1.0")).await;
    assert_eq!(
        fixture
            .post(
                "/_register",
                json!({
                    "name": NAME,
                    "server_id": SERVER,
                    "address": fixture.address,
                    "server_instance_id": "anchor-v1",
                    "crm_ns": "test.echo",
                    "crm_name": "Echo",
                    "crm_ver": "0.1.0",
                    "abi_hash": TEST_ABI_HASH,
                    "signature_hash": TEST_SIGNATURE_HASH,
                    "max_payload_size": v1.config().max_payload_size,
                })
            )
            .await,
        StatusCode::CREATED
    );
    // Waking the intent + watch must capture v1 as the intent's expected contract.
    wait_for(|| {
        fixture
            .relay
            .state
            .with_route_table(|table| table.intent_expected_contract(NAME))
            .is_some_and(|contract| contract.crm_ver() == "0.1.0")
    })
    .await;

    // Unregister v1 via runtime scope withdrawal and restart with v2.
    let uid = v1.registered_route_identity(NAME).await.unwrap();
    assert_eq!(
        fixture
            .post(
                "/_unregister",
                json!({
                    "name": NAME,
                    "server_id": SERVER,
                    "server_instance_id": "anchor-v1",
                    "route_uid": uid,
                })
            )
            .await,
        StatusCode::OK
    );
    shutdown_live_server(&v1).await;

    let v2 = fixture.server(SERVER, "restarted-v2", Some("0.2.0")).await;
    wait_for(|| fixture.intent_cancelled() && fixture.instance().is_none()).await;
    fixture.stop();
    shutdown_live_server(&v2).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_host_exceeding_initial_budget_is_adopted_in_background() {
    let mut fixture = Fixture::new();
    // Create a proxy listener that delays the initial connection past the 1s
    // startup pass, then forwards the background retry to a real Host.
    let real_address = format!("{}-real", fixture.address);
    let real_server = fixture
        .server_at(&real_address, SERVER, "slow-host", Some("0.1.0"))
        .await;
    let real_endpoint = fixture.context.endpoint(&real_address).unwrap();
    let mut listener =
        c2_local::LocalListener::bind(&fixture.context.endpoint(&fixture.address).unwrap())
            .unwrap();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let attempts_proxy = Arc::clone(&attempts);
    let proxy = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => match res {
                    Ok(stream) => stream,
                    Err(_) => break,
                },
            };
            attempts_proxy.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let ep = real_endpoint.clone();
            tokio::spawn(async move {
                // Delay every attempt past the 1s initial budget so only a
                // background supervisor using control_timeout can adopt it.
                tokio::time::sleep(Duration::from_millis(1150)).await;
                let Ok(mut upstream) = c2_local::LocalStream::connect(&ep, WAIT).await else {
                    return;
                };
                let mut downstream = accepted;
                let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
            });
        }
        listener.close();
    });

    fixture.start_intent();
    // Startup returned after the 1s initial pass without blocking forever.
    assert!(fixture.instance().is_none());
    // Background supervisor uses control_timeout (> 1.15s) and adopts the slow host.
    wait_for(|| fixture.instance().as_deref() == Some("slow-host")).await;
    assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    assert!(!fixture.intent_cancelled());
    fixture.stop();
    let _ = stop_tx.send(());
    tokio::time::timeout(WAIT, proxy).await.unwrap().unwrap();
    shutdown_live_server(&real_server).await;
}
