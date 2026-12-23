use super::*;
use crate::relay::types::FullSyncValidationError;
use tokio::sync::Notify;

const INSTANCE: &str = "0123456789abcdef0123456789abcdef";
const RESTARTED_INSTANCE: &str = "fedcba9876543210fedcba9876543210";
const REJOIN_WAIT: Duration = Duration::from_secs(5);

fn join_message(remote: &MeshNode, instance_id: &str) -> PeerEnvelope {
    PeerEnvelope::new(
        "remote",
        PeerMessage::RelayJoin {
            relay_id: "remote".into(),
            instance_id: instance_id.into(),
            address: peer_address_from_iroh(remote.relay_hint(), None),
        },
    )
}

#[derive(Clone, Default)]
struct HeldRequest {
    started: Arc<Notify>,
    resume: Arc<Notify>,
}

impl HeldRequest {
    fn router(&self) -> Router {
        let hold = self.clone();
        Router::new()
            .route(
                "/hold",
                get(move || async move {
                    hold.started.notify_one();
                    hold.resume.notified().await;
                    "original reply"
                }),
            )
            .route("/next", get(|| async { "new reply" }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_join_keeps_both_lanes_and_new_join_drains_data() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-data-test-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let mesh = relay.state_for_test().peer_client().iroh().unwrap().clone();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let hold = HeldRequest::default();
    let peer = MeshNode::start(&cfg, true, hold.router()).await;
    let remote = peer.relay_hint();
    let join = join_message(&peer, INSTANCE);
    assert_eq!(
        mesh_peer_request(&peer, &address, "/_peer/join", &join)
            .await
            .0,
        StatusCode::OK
    );
    let idle = async |lane| {
        bounded(mesh.connection(lane, &remote))
            .await
            .unwrap()
            .conn
            .clone()
    };
    let control = idle(MeshLane::Control).await;
    let data = idle(MeshLane::Data).await;
    let reverse = peer
        .transport
        .connection(MeshLane::Data, &address)
        .await
        .unwrap();
    assert_eq!(
        mesh_peer_request(&peer, &address, "/_peer/join", &join)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        control.stable_id(),
        idle(MeshLane::Control).await.stable_id()
    );
    assert_eq!(data.stable_id(), idle(MeshLane::Data).await.stable_id());

    assert_eq!(
        reverse.stable_id(),
        peer.transport
            .connection(MeshLane::Data, &address)
            .await
            .unwrap()
            .stable_id()
    );

    let pending = mesh.send_request(MeshLane::Data, &remote, get_request("/hold"));
    tokio::pin!(pending);
    tokio::select! {
        _ = bounded(hold.started.notified()) => {}
        _ = &mut pending => panic!("hold ended before release"),
    }
    let old = peer
        .transport
        .connection(MeshLane::Control, &address)
        .await
        .unwrap();
    old.close(AUTH_OK, b"reconnect");
    assert_eq!(
        mesh_peer_request(&peer, &address, "/_peer/join", &join)
            .await
            .0,
        StatusCode::OK
    );
    assert_ne!(
        reverse.stable_id(),
        peer.transport
            .connection(MeshLane::Data, &address)
            .await
            .unwrap()
            .stable_id()
    );
    bounded(reverse.closed()).await;
    bounded(control.closed()).await;
    assert!(mesh.auth.state.lock().has_valid_grant(remote.id));
    let fresh = bounded(mesh.send_request(MeshLane::Data, &remote, get_request("/next")))
        .await
        .unwrap();
    assert_eq!(
        fresh.into_body().collect().await.unwrap().to_bytes(),
        "new reply"
    );
    assert_ne!(data.stable_id(), idle(MeshLane::Data).await.stable_id());
    assert!(data.close_reason().is_none());
    hold.resume.notify_one();
    let response = bounded(pending).await.unwrap();
    assert_eq!(
        bounded(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
        "original reply"
    );
    bounded(data.closed()).await;
    tokio::task::block_in_place(|| relay.stop().unwrap());
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_peer_rejoin_closes_active_data_and_replaces_its_selected_path() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-restart-test-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let mesh = relay.state_for_test().peer_client().iroh().unwrap().clone();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let hold = HeldRequest::default();
    let peer = MeshNode::start(&cfg, true, hold.router()).await;
    let remote = peer.relay_hint();
    let join = async |instance: &str| {
        let message = join_message(&peer, instance);
        mesh_peer_request(&peer, &address, "/_peer/join", &message)
            .await
            .0
    };
    assert_eq!(join(INSTANCE).await, StatusCode::OK);

    let old_data = bounded(mesh.connection(MeshLane::Data, &remote))
        .await
        .unwrap()
        .conn
        .clone();
    let pending = mesh.send_request(MeshLane::Data, &remote, get_request("/hold"));
    tokio::pin!(pending);
    tokio::select! {
        _ = bounded(hold.started.notified()) => {}
        _ = &mut pending => panic!("hold ended before the peer rejoined"),
    }
    let diagnostics = || mesh.peer_connection_diagnostics(remote.id);
    assert!(diagnostics().iter().any(|entry| {
        entry.connection_id == old_data.stable_id() && entry.selected_path().is_some()
    }));
    let control = bounded(peer.transport.connection(MeshLane::Control, &address))
        .await
        .unwrap();
    control.close(AUTH_OK, b"reconnect");

    timeout(REJOIN_WAIT, async {
        assert_eq!(join(RESTARTED_INSTANCE).await, StatusCode::OK);
        let lost = pending.await.err().expect("old request returned a reply");
        assert!(!lost.is_pre_dispatch(), "{lost}");
        assert!(old_data.close_reason().is_some());
        assert!(
            diagnostics()
                .iter()
                .all(|entry| entry.connection_id != old_data.stable_id())
        );

        let fresh = mesh
            .send_request(MeshLane::Data, &remote, get_request("/next"))
            .await
            .unwrap();
        assert_eq!(
            fresh.into_body().collect().await.unwrap().to_bytes(),
            "new reply"
        );
        let new_data = mesh.connection(MeshLane::Data, &remote).await.unwrap();
        assert_ne!(new_data.stable_id(), old_data.stable_id());
    })
    .await
    .expect("peer restart must close the old request and restore data promptly");
    tokio::task::block_in_place(|| relay.stop().unwrap());
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn outbound_instance_change_retires_only_connections_snapshotted_before_join() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-outbound-test-0123456789abcdef");
    let hold = HeldRequest::default();
    let local = MeshNode::start(
        &cfg,
        true,
        Router::new().route(
            "/control",
            get(
                |Extension(peer): Extension<AuthenticatedIrohPeer>| async move {
                    peer.connection_id.to_string()
                },
            ),
        ),
    )
    .await;
    let peer = MeshNode::start(&cfg, true, hold.router()).await;
    let remote = peer.relay_hint();
    let mesh = local.transport.clone();
    let initial = mesh.snapshot_peer_connections(remote.id);
    mesh.observe_peer_instance(INSTANCE, &initial).close();

    let data = bounded(mesh.connection(MeshLane::Data, &remote))
        .await
        .unwrap()
        .conn
        .clone();
    let pending = mesh.send_request(MeshLane::Data, &remote, get_request("/hold"));
    tokio::pin!(pending);
    tokio::select! {
        _ = bounded(hold.started.notified()) => {}
        _ = &mut pending => panic!("hold ended before outbound join"),
    }
    let prior = mesh.snapshot_peer_connections(remote.id);
    mesh.observe_peer_instance(INSTANCE, &prior).close();
    assert!(data.close_reason().is_none());

    let control = bounded(mesh.connection(MeshLane::Control, &remote))
        .await
        .unwrap();
    let reverse = async || {
        let response = peer
            .transport
            .send_request(
                MeshLane::Control,
                &local.relay_hint(),
                get_request("/control"),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().collect().await.unwrap().to_bytes()
    };
    let reverse_id = bounded(reverse()).await;
    mesh.observe_peer_instance(RESTARTED_INSTANCE, &prior)
        .close();
    mesh.observe_peer_instance(INSTANCE, &prior).close();
    assert_eq!(
        mesh.auth.state.lock().sessions[&remote.id]
            .instance_id
            .as_deref(),
        Some(RESTARTED_INSTANCE)
    );
    timeout(REJOIN_WAIT, async {
        let lost = pending.await.err().expect("old request returned a reply");
        assert!(!lost.is_pre_dispatch(), "{lost}");
        assert!(data.close_reason().is_some());
        let current = mesh.connection(MeshLane::Control, &remote).await.unwrap();
        assert_eq!(current.stable_id(), control.stable_id());
        assert_eq!(reverse().await, reverse_id);

        let fresh = mesh
            .send_request(MeshLane::Data, &remote, get_request("/next"))
            .await
            .unwrap();
        assert_eq!(
            fresh.into_body().collect().await.unwrap().to_bytes(),
            "new reply"
        );
    })
    .await
    .expect("outbound join must close the old request and restore data promptly");
    local.done().await;
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mesh_join_requires_instance_fields_and_rejects_mesh_eleven() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-wire-test-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let mesh = relay.iroh_transport().unwrap();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let legacy = raw_mesh_endpoint(&bridge).await;
    for alpn in [b"c2/mesh-auth/11", b"c2/mesh-ctrl/11", b"c2/mesh-data/11"] {
        assert!(
            bounded(legacy.connect(address.clone(), alpn))
                .await
                .is_err()
        );
    }
    legacy.close().await;

    let peer = MeshNode::start(&cfg, true, Router::new()).await;
    let join = serde_json::to_value(join_message(&peer, INSTANCE)).unwrap();
    let mut missing = join.clone();
    missing["message"]
        .as_object_mut()
        .unwrap()
        .remove("instance_id");
    let mut invalid = join.clone();
    invalid["message"]["instance_id"] = "A".repeat(32).into();
    let mut old = join.clone();
    old["protocol_version"] = 11.into();
    for invalid in [missing, invalid, old] {
        assert_eq!(
            mesh_peer_request(&peer, &address, "/_peer/join", &invalid)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert!(relay.state_for_test().list_peers().is_empty());
    }

    let (status, response) = mesh_peer_request(&peer, &address, "/_peer/join", &join).await;
    assert_eq!(status, StatusCode::OK);
    let sync: FullSyncEnvelope = serde_json::from_slice(&response).unwrap();
    let validated = ValidatedFullSync::try_from(sync.clone()).unwrap();
    assert_eq!(
        validated.sender_instance_id(),
        relay.state_for_test().instance_id()
    );
    for invalid in [
        "a".repeat(31),
        "a".repeat(33),
        "A".repeat(32),
        "g".repeat(32),
    ] {
        let mut sync = sync.clone();
        sync.sender_instance_id = invalid.clone();
        assert!(
            matches!(ValidatedFullSync::try_from(sync), Err(FullSyncValidationError::InvalidInstance { sender_instance_id }) if sender_instance_id == invalid)
        );
    }
    let mut missing: serde_json::Value = serde_json::from_slice(&response).unwrap();
    let mut gossip = missing.clone();
    missing
        .as_object_mut()
        .unwrap()
        .remove("sender_instance_id");
    assert!(serde_json::from_value::<FullSyncEnvelope>(missing).is_err());
    gossip["snapshot"]["peers"][0]["instance_id"] = RESTARTED_INSTANCE.into();
    assert!(serde_json::from_value::<FullSyncEnvelope>(gossip).is_err());
    tokio::task::block_in_place(|| relay.stop().unwrap());
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_dial_cannot_publish_after_join_and_closed_cached_open_redials_once() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-dial-test-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let mesh = relay.state_for_test().peer_client().iroh().unwrap().clone();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = Router::new().route(
        "/echo",
        get({
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { "one" }
            }
        }),
    );
    let peer = MeshNode::start(&cfg, true, router).await;
    let remote = peer.relay_hint();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    *mesh.pause_dial.lock() = Some((entered, wait));
    let late = mesh.prepare_request(MeshLane::Data, &remote, get_request("/echo"));
    tokio::pin!(late);
    let stale = tokio::select! {
        result = bounded(ready) => result.unwrap(),
        _ = &mut late => panic!("dial was not paused"),
    };
    assert_eq!(
        mesh_peer_request(
            &peer,
            &address,
            "/_peer/join",
            &join_message(&peer, INSTANCE)
        )
        .await
        .0,
        StatusCode::OK
    );
    let fresh = bounded(mesh.connection(MeshLane::Data, &remote))
        .await
        .unwrap()
        .conn
        .clone();
    resume.send(()).unwrap();
    assert!(bounded(late).await.err().unwrap().is_pre_dispatch());
    assert!(stale.close_reason().is_some());
    assert_ne!(stale.stable_id(), fresh.stable_id());
    assert_eq!(
        mesh.connection(MeshLane::Data, &remote)
            .await
            .unwrap()
            .stable_id(),
        fresh.stable_id()
    );

    *mesh.close_before_open.lock() = Some(fresh.stable_id());
    let response = bounded(mesh.send_request(MeshLane::Data, &remote, get_request("/echo")))
        .await
        .unwrap();
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "one"
    );
    assert!(mesh.close_before_open.lock().is_none());
    assert_ne!(
        mesh.connection(MeshLane::Data, &remote)
            .await
            .unwrap()
            .stable_id(),
        fresh.stable_id()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    tokio::task::block_in_place(|| relay.stop().unwrap());
    peer.done().await;
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn join_reply_retires_cached_control_before_quic_close_arrives() {
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-control-test-0123456789abcdef");
    let router = Router::new()
        .route(
            "/_peer/join",
            axum::routing::post(|| async { ([(RETIRE_CONTROL, "1")], "snapshot") }),
        )
        .route(
            "/_peer/heartbeat",
            axum::routing::post(
                |Extension(peer): Extension<AuthenticatedIrohPeer>| async move {
                    peer.connection_id.to_string()
                },
            ),
        );
    let a = MeshNode::start(&cfg, true, Router::new()).await;
    let b = MeshNode::start(&cfg, true, router).await;
    let target = b.relay_hint();
    let old = a
        .transport
        .connection(MeshLane::Control, &target)
        .await
        .unwrap();
    let post = async |path: &str| {
        let request = Request::post(path).body(Body::empty()).unwrap();
        let response = bounded(
            a.transport
                .send_request(MeshLane::Control, &target, request),
        )
        .await
        .unwrap();
        response.into_body().collect().await.unwrap().to_bytes()
    };
    let before = post("/_peer/heartbeat").await;
    assert_eq!(post("/_peer/join").await, "snapshot");
    assert_ne!(post("/_peer/heartbeat").await, before);
    assert!(old.close_reason().is_none());
    drop(old);
    a.done().await;
    b.done().await;
    bridge.stop().await.unwrap();
}
