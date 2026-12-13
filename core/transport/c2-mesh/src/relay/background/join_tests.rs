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
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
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
