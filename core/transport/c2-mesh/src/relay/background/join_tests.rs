use super::*;
use crate::relay::{
    RelayConfig, RelayServer,
    test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH},
};
use axum::{Json, Router, routing::post};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(3);

fn relay(id: &str) -> RelayServer {
    tokio::task::block_in_place(|| {
        RelayServer::start(RelayConfig {
            relay_id: id.into(),
            bind: "127.0.0.1:0".into(),
            heartbeat_interval: Duration::ZERO,
            dead_peer_probe_interval: Duration::ZERO,
            ..Default::default()
        })
        .unwrap()
    })
}

fn register(state: &RelayState, name: &str) {
    state.with_route_table_mut(|rt| {
        assert!(rt.register_route(RouteEntry {
            name: name.into(),
            relay_id: state.relay_id().into(),
            address: state.local_peer_address(),
            server_id: Some("server".into()),
            server_instance_id: Some("instance".into()),
            ipc_address: Some("ipc://test".into()),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
            route_uid: Some(format!("{name}-uid")),
            locality: Locality::Local,
            registered_at: 1000.,
        }))
    });
}

async fn eventually(mut test: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !test() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("join must converge before periodic anti-entropy");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_pulls_preexisting_routes_from_each_new_peer() {
    let mut relays = [relay("a"), relay("b"), relay("c")];
    let [a, b, c] = relays.each_ref().map(RelayServer::state_for_test);
    for state in [&a, &b, &c] {
        register(state, state.relay_id());
    }
    assert!(join_seed(&b, &a.local_peer_address()).await);
    eventually(|| a.list_routes().len() == 2 && b.list_routes().len() == 2).await;
    assert!(join_seed(&c, &a.local_peer_address()).await);
    eventually(|| [&a, &b, &c].iter().all(|s| s.list_routes().len() == 3)).await;
    tokio::task::block_in_place(|| {
        for relay in &mut relays {
            relay.stop().unwrap();
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_or_both_dead_peer_probes_reveal_conflicts_on_both_relays() {
    for mutual in [false, true] {
        let mut relays = [relay("left"), relay("right")];
        let [a, b] = relays.each_ref().map(RelayServer::state_for_test);
        for (state, other) in [(&a, &b), (&b, &a)] {
            register(state, "grid");
            state.register_peer(PeerInfo {
                relay_id: other.relay_id().into(),
                address: other.local_peer_address(),
                route_count: 0,
                last_heartbeat: std::time::Instant::now(),
                status: PeerStatus::Dead,
            });
        }
        // A probe only commits membership. Its response snapshot is deliberately
        // not merged, so the withdrawal reaches the other end through a digest.
        register(&a, "gone");
        a.with_route_table_mut(|rt| {
            rt.unregister_route_with_tombstone("gone", "left", 1001.)
                .unwrap();
        });
        let to_a = a.local_peer_address();
        let to_b = b.local_peer_address();
        tokio::join!(recover_dead_peer(&a, "right", &to_b), async {
            if mutual {
                recover_dead_peer(&b, "left", &to_a).await;
            }
        });
        eventually(|| {
            [&a, &b]
                .iter()
                .all(|s| s.with_route_table(|rt| rt.conflicts().contains_key("grid")))
        })
        .await;
        eventually(|| {
            b.route_digest()
                .contains_key(&("gone".into(), "left".into(), true))
        })
        .await;
        let http = crate::test_http::client_builder().no_proxy().build().unwrap();
        for server in &relays {
            let response = http.get(format!("http://{}/_resolve?route=grid&crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}", server.local_addr()))
                .send().await.unwrap();
            assert_eq!(response.status(), 409);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["code"],
                719
            );
        }
        tokio::task::block_in_place(|| {
            for relay in &mut relays {
                relay.stop().unwrap();
            }
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joins_coalesce_followup_use_latest_address_and_stop_cancels_pending_pull() {
    let mut relay = relay("local");
    let state = relay.state_for_test();
    let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut addresses = Vec::new();
    let mut peers = tokio::task::JoinSet::new();
    for index in 0..2 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addresses.push(PeerAddress::http(format!(
            "http://{}",
            listener.local_addr().unwrap()
        )));
        let started = started.clone();
        let app = Router::new()
            .route(
                "/_peer/digest",
                post(move || {
                    let started = started.clone();
                    async move {
                        let (release, wait) = tokio::sync::oneshot::channel::<()>();
                        started.send((index, release)).unwrap();
                        let _ = wait.await;
                        Json(PeerEnvelope::new(
                            "remote",
                            PeerMessage::DigestDiff { entries: vec![] },
                        ))
                    }
                }),
            )
            .route("/_peer/leave", post(|| async { "ok" }));
        peers.spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
    }
    let join = |address: PeerAddress| {
        let state = state.clone();
        let from = PeerEnvelope::new(
            "remote",
            PeerMessage::RelayJoin {
                relay_id: "remote".into(),
                instance_id: "a".repeat(32),
                address,
            },
        );
        async move {
            let response = state
                .peer_client()
                .post_control(&state.local_peer_address(), "/_peer/join", &from)
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
        }
    };
    join(addresses[0].clone()).await;
    let (first, release) = timeout(WAIT, received.recv()).await.unwrap().unwrap();
    assert_eq!(first, 0);
    for _ in 0..12 {
        join(addresses[1].clone()).await;
    }
    assert!(received.try_recv().is_err());
    release.send(()).unwrap();
    let (second, blocked) = timeout(WAIT, received.recv()).await.unwrap().unwrap();
    assert_eq!(second, 1);
    let weak = Arc::downgrade(&state);
    drop(state);
    timeout(
        WAIT,
        tokio::task::spawn_blocking(move || relay.stop().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        weak.upgrade().is_none(),
        "background task retained RelayState"
    );
    assert!(received.try_recv().is_err());
    drop(blocked);
    peers.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_seed_recovers_locally_dead_seed_and_converges_without_recovering_third_peer() {
    let mut relays = [relay("seed"), relay("edge")];
    let [seed, edge] = relays.each_ref().map(RelayServer::state_for_test);
    let third_address = PeerAddress::http("http://127.0.0.1:19999");

    // Seed reports an unrelated third peer as Alive; edge locally considers
    // both `seed` and `third` Dead and still retains a stale pre-crash route
    // previously owned by `seed`.
    seed.register_peer(PeerInfo {
        relay_id: "third".into(),
        address: third_address.clone(),
        route_count: 0,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Alive,
    });
    edge.register_peer(PeerInfo {
        relay_id: "seed".into(),
        address: seed.local_peer_address(),
        route_count: 1,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Dead,
    });
    edge.register_peer(PeerInfo {
        relay_id: "third".into(),
        address: third_address,
        route_count: 0,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Dead,
    });
    edge.with_route_table_mut(|rt| {
        assert!(rt.register_route(RouteEntry {
            name: "stale-seed-svc".into(),
            relay_id: "seed".into(),
            address: seed.local_peer_address(),
            server_id: None,
            server_instance_id: None,
            ipc_address: None,
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
            route_uid: None,
            locality: Locality::Peer,
            registered_at: 900.,
        }));
    });
    register(&edge, "edge-svc");

    assert!(join_seed(&edge, &seed.local_peer_address()).await);

    assert_eq!(
        edge.with_route_table(|rt| rt.get_peer("seed").map(|p| p.status)),
        Some(PeerStatus::Alive)
    );
    assert_eq!(
        edge.with_route_table(|rt| rt.get_peer("third").map(|p| p.status)),
        Some(PeerStatus::Dead)
    );
    // Reverse JoinSync pulls `edge-svc` into `seed` immediately once `seed`
    // flips back to Alive, and edge's direct recovery digest prunes seed's
    // stale pre-crash route via authoritative missing tombstone.
    eventually(|| seed.list_routes().iter().any(|r| r.name == "edge-svc")).await;
    eventually(|| !edge.list_routes().iter().any(|r| r.name == "stale-seed-svc")).await;
    assert!(
        edge.route_digest()
            .contains_key(&("stale-seed-svc".into(), "seed".into(), true))
    );

    tokio::task::block_in_place(|| {
        for relay in &mut relays {
            relay.stop().unwrap();
        }
    });
}

#[test]
fn record_peer_probe_success_refreshes_iroh_direct_addrs_and_rejects_identity_mismatch() {
    let endpoint_a = hex::encode(iroh::SecretKey::from_bytes(&[1; 32]).public().as_bytes());
    let endpoint_b = hex::encode(iroh::SecretKey::from_bytes(&[2; 32]).public().as_bytes());
    let old_addr = PeerAddress {
        http_url: None,
        iroh: Some(IrohPeerAddr {
            endpoint_id: endpoint_a.clone(),
            bridge_url: Some("https://bridge.example:443".into()),
            direct_addrs: vec!["127.0.0.1:41001".into()],
        }),
    };
    let refreshed_addr = PeerAddress {
        http_url: None,
        iroh: Some(IrohPeerAddr {
            endpoint_id: endpoint_a,
            bridge_url: Some("https://bridge.example:443".into()),
            direct_addrs: vec!["127.0.0.1:42002".into()],
        }),
    };
    let wrong_identity = PeerAddress {
        http_url: None,
        iroh: Some(IrohPeerAddr {
            endpoint_id: endpoint_b,
            bridge_url: Some("https://bridge.example:443".into()),
            direct_addrs: vec!["127.0.0.1:43003".into()],
        }),
    };

    let state = RelayState::new(
        Arc::new(RelayConfig {
            relay_id: "edge".into(),
            ..Default::default()
        }),
        Arc::new(crate::relay::test_support::NoopDisseminator),
    );
    state.register_peer(PeerInfo {
        relay_id: "hub".into(),
        address: old_addr.clone(),
        route_count: 1,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Dead,
    });
    state.with_route_table_mut(|rt| {
        assert!(rt.register_route(RouteEntry {
            name: "svc".into(),
            relay_id: "hub".into(),
            address: old_addr,
            server_id: None,
            server_instance_id: None,
            ipc_address: None,
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
            route_uid: None,
            locality: Locality::Peer,
            registered_at: 1000.,
        }));
    });

    assert!(state.with_route_table_mut(|rt| !rt.record_peer_probe_success("hub", &wrong_identity)));
    assert_eq!(
        state.with_route_table(|rt| rt.get_peer("hub").map(|p| p.status)),
        Some(PeerStatus::Dead)
    );

    assert!(state.with_route_table_mut(|rt| rt.record_peer_probe_success("hub", &refreshed_addr)));
    state.with_route_table(|rt| {
        let peer = rt.get_peer("hub").unwrap();
        assert_eq!(peer.status, PeerStatus::Alive);
        assert_eq!(peer.address, refreshed_addr);
        let route = rt.list_routes().into_iter().find(|r| r.name == "svc").unwrap();
        assert_eq!(route.address, refreshed_addr);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_seed_rejects_mismatched_http_address_for_non_alive_peer_and_recovers_suspect() {
    let mut relays = [relay("seed"), relay("edge")];
    let [seed, edge] = relays.each_ref().map(RelayServer::state_for_test);
    let seed_addr = seed.local_peer_address();

    // Case 1: locally Dead `seed` is pinned at `pinned_a`, while a different
    // HTTP seed (`seed_addr`) responds as `seed` advertising `seed_addr`.
    let pinned_a = PeerAddress::http("http://127.0.0.1:19888");
    edge.register_peer(PeerInfo {
        relay_id: "seed".into(),
        address: pinned_a.clone(),
        route_count: 1,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Dead,
    });
    assert!(!join_seed(&edge, &seed_addr).await);
    edge.with_route_table(|rt| {
        let peer = rt.get_peer("seed").unwrap();
        assert_eq!(peer.status, PeerStatus::Dead);
        assert_eq!(peer.address, pinned_a);
    });

    // Case 2: dialed `impostor_addr` matches pinned `seed`, but the response
    // snapshot advertises a different HTTP address `other_addr`.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let impostor_addr = PeerAddress::http(format!("http://{}", listener.local_addr().unwrap()));
    let other_addr = PeerAddress::http("http://127.0.0.1:19889");
    let app = Router::new().route(
        "/_peer/join",
        post({
            let other_addr = other_addr.clone();
            move || {
                let other_addr = other_addr.clone();
                async move {
                    Json(serde_json::json!({
                        "protocol_version": crate::relay::peer::PROTOCOL_VERSION,
                        "sender_relay_id": "seed",
                        "sender_instance_id": "b".repeat(32),
                        "snapshot": {
                            "routes": [],
                            "peers": [{
                                "relay_id": "seed",
                                "address": other_addr,
                                "status": "Alive",
                                "route_count": 0
                            }]
                        }
                    }))
                }
            }
        }),
    );
    let impostor = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    edge.with_route_table_mut(|rt| {
        rt.unregister_peer("seed");
    });
    edge.register_peer(PeerInfo {
        relay_id: "seed".into(),
        address: impostor_addr.clone(),
        route_count: 0,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Dead,
    });
    assert!(!join_seed(&edge, &impostor_addr).await);
    edge.with_route_table(|rt| {
        let peer = rt.get_peer("seed").unwrap();
        assert_eq!(peer.status, PeerStatus::Dead);
        assert_eq!(peer.address, impostor_addr);
    });
    impostor.abort();
    let _ = impostor.await;

    // Case 3: locally Suspect `seed` at matching address recovers to Alive.
    edge.with_route_table_mut(|rt| {
        rt.unregister_peer("seed");
    });
    edge.register_peer(PeerInfo {
        relay_id: "seed".into(),
        address: seed_addr.clone(),
        route_count: 0,
        last_heartbeat: std::time::Instant::now(),
        status: PeerStatus::Suspect,
    });
    register(&edge, "edge-suspect-svc");
    assert!(join_seed(&edge, &seed_addr).await);
    assert_eq!(
        edge.with_route_table(|rt| rt.get_peer("seed").map(|p| p.status)),
        Some(PeerStatus::Alive)
    );
    eventually(|| seed.list_routes().iter().any(|r| r.name == "edge-suspect-svc")).await;

    tokio::task::block_in_place(|| {
        for relay in &mut relays {
            relay.stop().unwrap();
        }
    });
}

#[tokio::test]
async fn wait_for_join_waits_for_all_overlapping_matching_joins() {
    let sync = JoinSync::default();
    let addr = PeerAddress::http("http://127.0.0.1:19890");
    let first = sync.begin(&addr, Some("seed"));
    let second = sync.begin(&addr, None);
    let waiter = sync.wait_for_join(PeerSender::http("seed"));
    tokio::pin!(waiter);
    assert!(futures::poll!(waiter.as_mut()).is_pending());

    drop(first);
    tokio::task::yield_now().await;
    assert!(futures::poll!(waiter.as_mut()).is_pending());

    drop(second);
    timeout(WAIT, waiter).await.unwrap();
}
