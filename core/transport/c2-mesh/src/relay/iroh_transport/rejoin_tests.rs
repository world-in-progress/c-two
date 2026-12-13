use super::*;

fn join_message(remote: &MeshNode) -> PeerEnvelope {
    PeerEnvelope::new(
        "remote",
        PeerMessage::RelayJoin {
            relay_id: "remote".into(),
            address: peer_address_from_iroh(remote.relay_hint(), None),
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_join_keeps_both_lanes_and_new_join_drains_data() {
    use tokio::sync::Notify;
    let parent = tempfile::tempdir().unwrap();
    let bridge = bridge(parent.path(), false).await;
    let cfg = config(&bridge, "rejoin-data-test-0123456789abcdef");
    let mut relay = start_test_relay(&cfg, parent.path().join("relay"));
    let mesh = relay.state_for_test().peer_client().iroh().unwrap().clone();
    bounded(mesh.endpoint.online()).await;
    let address = mesh.endpoint_addr();
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let router = Router::new()
        .route(
            "/hold",
            get({
                let started = started.clone();
                let resume = resume.clone();
                move || {
                    let started = started.clone();
                    let resume = resume.clone();
                    async move {
                        started.notify_one();
                        resume.notified().await;
                        "original reply"
                    }
                }
            }),
        )
        .route("/next", get(|| async { "new reply" }));
    let peer = MeshNode::start(&cfg, true, router).await;
    let remote = peer.relay_hint();
    let join = join_message(&peer);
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
        _ = bounded(started.notified()) => {}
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
    resume.notify_one();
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
        mesh_peer_request(&peer, &address, "/_peer/join", &join_message(&peer))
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
