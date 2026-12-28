//! ADR 0004: "新的按名字获取在派发前失败，报路由冲突错误" and
//! "不参与解析，也不能在别处注册，直到那个 relay 回来后自己撤下".

use std::sync::Arc;
use std::time::Instant;

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

use super::{authority::RouteAuthority, router::build_local_router, test_support::*, types::*};

fn entry(owner: &str, locality: Locality) -> RouteEntry {
    RouteEntry {
        name: "grid".into(),
        relay_id: owner.into(),
        address: PeerAddress::http(format!("http://{owner}:8080")),
        server_id: (locality == Locality::Local).then(|| "server-local".into()),
        server_instance_id: (locality == Locality::Local).then(|| "instance-local".into()),
        ipc_address: (locality == Locality::Local).then(|| "ipc://local".into()),
        crm_ns: "test.echo".into(),
        crm_name: "Echo".into(),
        crm_ver: "0.1.0".into(),
        abi_hash: TEST_ABI_HASH.into(),
        signature_hash: TEST_SIGNATURE_HASH.into(),
        max_payload_size: 1024,
        route_uid: (locality == Locality::Local).then(|| "grid-uid".into()),
        locality,
        registered_at: 1000.0,
    }
}

fn add_peer(state: &super::state::RelayState, status: PeerStatus) {
    state.register_peer(PeerInfo {
        relay_id: "relay-peer".into(),
        address: PeerAddress::http("http://relay-peer:8080"),
        route_count: 1,
        last_heartbeat: Instant::now(),
        status,
    });
    state.with_route_table_mut(|table| {
        assert!(table.register_route(entry("relay-peer", Locality::Peer)))
    });
}

#[test]
fn relay_leave_and_delayed_announcement_never_leave_an_orphan_registration() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::Duration;

    use super::peer::{PeerEnvelope, PeerMessage};

    // ADR 0004: a relay's departure frees its names. Deliver its earlier
    // announcement at the former two-lock boundary, without timing sleeps.
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    let (entered, resume) = state.pause_before_peer_removal();
    let leaving_state = state.clone();
    let leave = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let envelope = PeerEnvelope::new(
                    "relay-peer",
                    PeerMessage::RelayLeave {
                        relay_id: "relay-peer".into(),
                    },
                );
                build_local_router(leaving_state)
                    .oneshot(
                        Request::post("/_peer/leave")
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status()
            })
    });
    entered.recv_timeout(Duration::from_secs(5)).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let announce = PeerEnvelope::new(
        "relay-peer",
        PeerMessage::RouteAnnounce {
            name: "grid".into(),
            relay_id: "relay-peer".into(),
            address: PeerAddress::http("http://relay-peer:8080"),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
            registered_at: 1000.0,
        },
    );
    let response = runtime.block_on(
        build_local_router(state.clone()).oneshot(
            Request::post("/_peer/announce")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&announce).unwrap()))
                .unwrap(),
        ),
    );
    resume.send(()).unwrap();
    assert_eq!(response.unwrap().status(), 200);
    assert_eq!(leave.join().unwrap(), 200);
    assert!(!state.has_peer("relay-peer"));

    let resolution = catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(resolve(state.clone()))
    }));
    let registration = catch_unwind(AssertUnwindSafe(|| {
        RouteAuthority::new(&state).register_local_preflight(
            "grid",
            "candidate",
            "candidate-instance",
            "ipc://candidate",
        )
    }));
    let listing = catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(
            build_local_router(state.clone())
                .oneshot(Request::get("/_routes").body(Body::empty()).unwrap()),
        )
    }));
    assert!(
        resolution.is_ok(),
        "resolution panicked on an orphan registration"
    );
    assert!(
        registration.is_ok(),
        "registration panicked and the departed name stayed blocked"
    );
    assert!(
        listing.is_ok(),
        "route listing panicked on an orphan registration"
    );
    assert_eq!(resolution.unwrap().0, 404);
    assert!(registration.unwrap().is_ok());
    assert_eq!(listing.unwrap().unwrap().status(), 200);
    assert!(state.list_routes().is_empty());

    // An announcement that reaches the owner check after departure is ignored.
    runtime
        .block_on(
            build_local_router(state.clone()).oneshot(peer_request("/_peer/announce", &announce)),
        )
        .unwrap();
    assert!(state.list_routes().is_empty());
}

fn peer_request(path: &str, message: &super::peer::PeerEnvelope) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(message).unwrap()))
        .unwrap()
}

async fn resolve(state: Arc<super::state::RelayState>) -> (u16, serde_json::Value) {
    let uri = format!(
        "/_resolve/grid?crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
    );
    let response = build_local_router(state)
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn same_name_live_registrations_refuse_new_acquisition() {
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    state.with_route_table_mut(|table| {
        assert!(table.register_route(entry("test-relay", Locality::Local)))
    });
    let (status, body) = resolve(state).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], 719);
    assert_eq!(body["details"]["dispatch_phase"], "pre_dispatch");
    let registrations: Vec<serde_json::Value> =
        serde_json::from_str(body["details"]["registrations"].as_str().unwrap()).unwrap();
    assert_eq!(registrations.len(), 2);
}

#[tokio::test]
async fn unreachable_peer_keeps_name_unavailable() {
    for status in [PeerStatus::Suspect, PeerStatus::Dead] {
        let state = test_state_for_client();
        add_peer(&state, status);
        let (code, body) = resolve(state.clone()).await;
        assert_eq!(code, 503, "{status:?}: {body}");
        assert_eq!(body["code"], 702);
        assert_eq!(state.list_routes().len(), 1);
    }
}

#[tokio::test]
async fn edge_preserves_route_error_codes_without_exposing_registrations() {
    use super::iroh_transport::MeshLane;
    use super::router::{build_edge_router, build_mesh_router};
    use c2_error::ErrorCode;

    let state = test_state_for_client();
    let peer_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
    let address = peer_address_from_iroh(iroh::EndpointAddr::new(peer_id), None);
    state.register_peer(PeerInfo {
        relay_id: "relay-peer".into(),
        address: address.clone(),
        route_count: 1,
        last_heartbeat: Instant::now(),
        status: PeerStatus::Alive,
    });
    state.with_route_table_mut(|table| {
        let mut peer = entry("relay-peer", Locality::Peer);
        peer.address = address;
        assert!(table.register_route(peer));
        assert!(table.register_route(entry("test-relay", Locality::Local)));
    });

    let resolve = || {
        Request::get(format!(
        "/_resolve/grid?crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
    )).body(Body::empty()).unwrap()
    };
    let probe = || {
        Request::get("/_probe/grid")
            .header("x-c2-expected-crm-ns", "test.echo")
            .header("x-c2-expected-crm-name", "Echo")
            .header("x-c2-expected-crm-ver", "0.1.0")
            .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
            .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
            .body(Body::empty())
            .unwrap()
    };
    let inspect = |response: axum::response::Response| async move {
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let error = c2_http::http_wire::matched_control_error(status, &bytes).unwrap();
        (status, error, String::from_utf8(bytes.to_vec()).unwrap())
    };

    let edge = build_edge_router(state.clone());
    let local = build_local_router(state.clone());
    let mesh = build_mesh_router(state.clone(), MeshLane::Control);
    for (app, request, public) in [
        (edge.clone(), resolve(), true),
        (edge.clone(), probe(), true),
        (local.clone(), resolve(), false),
        (local.clone(), probe(), false),
        (mesh, probe(), false),
    ] {
        let (status, error, wire) = inspect(app.oneshot(request).await.unwrap()).await;
        assert_eq!((status, error.code), (409, ErrorCode::RouteConflict));
        assert_eq!(error.details.contains_key("registrations"), !public);
        assert_eq!(wire.contains("relay_id"), !public);
        assert_eq!(wire.contains("iroh://"), !public);
    }
    let mut mismatch = probe();
    *mismatch.method_mut() = axum::http::Method::POST;
    *mismatch.uri_mut() = "/_c2/calls/call?route=grid&method=ping".parse().unwrap();
    mismatch
        .headers_mut()
        .insert("x-c2-expected-crm-name", "Other".parse().unwrap());
    let (status, error, _) = inspect(edge.oneshot(mismatch).await.unwrap()).await;
    assert_eq!((status, error.code), (409, ErrorCode::ContractMismatch));

    state.with_route_table_mut(|table| {
        assert!(
            table
                .unregister_route_with_tombstone("grid", state.relay_id(), 1001.0)
                .is_some()
        );
        table.set_peer_status("relay-peer", PeerStatus::Suspect);
    });
    for (app, public) in [(build_edge_router(state), true), (local, false)] {
        let (status, error, wire) = inspect(app.oneshot(resolve()).await.unwrap()).await;
        assert_eq!((status, error.code), (503, ErrorCode::ResourceUnavailable));
        assert_eq!(error.details.contains_key("registrations"), !public);
        assert_eq!(wire.contains("relay_id"), !public);
        assert_eq!(wire.contains("iroh://"), !public);
    }
}

#[tokio::test]
async fn alive_heartbeat_and_metadata_writes_do_not_compare_conflicts() {
    use super::peer::{PeerEnvelope, PeerMessage};
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    state.with_route_table(|table| table.take_conflict_comparisons());
    let heartbeat = PeerEnvelope::new(
        "relay-peer",
        PeerMessage::Heartbeat {
            relay_id: "relay-peer".into(),
            route_count: 23,
        },
    );
    build_local_router(state.clone())
        .oneshot(peer_request("/_peer/heartbeat", &heartbeat))
        .await
        .unwrap();
    state.with_route_table_mut(|table| {
        table.next_local_timestamp();
    });
    state.gc_tombstones(std::time::Duration::ZERO);
    state.with_route_table(|table| {
        assert_eq!(table.get_peer("relay-peer").unwrap().route_count, 23);
        assert!(
            table.take_conflict_comparisons().is_empty(),
            "ordinary heartbeat scanned routes"
        );
    });
}

#[test]
fn route_changes_compare_only_affected_names() {
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    state.with_route_table_mut(|table| {
        let mut unrelated = entry("test-relay", Locality::Local);
        unrelated.name = "unrelated".into();
        assert!(table.register_route(unrelated));
    });
    state.with_route_table(|table| table.take_conflict_comparisons());
    state.with_route_table_mut(|table| {
        assert!(table.register_route(entry("test-relay", Locality::Local)));
    });
    state.with_route_table(|table| {
        assert_eq!(table.take_conflict_comparisons(), ["grid", "grid"]);
    });
    state.with_route_table_mut(|table| {
        table.unregister_route_with_tombstone("grid", "relay-peer", 1001.0);
    });
    state.with_route_table(|table| {
        assert_eq!(table.take_conflict_comparisons(), ["grid", "grid"]);
    });
}

#[test]
fn only_online_status_transitions_compare_the_owners_names() {
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    state.with_route_table_mut(|table| {
        assert!(table.register_route(entry("test-relay", Locality::Local)));
        let mut unrelated = entry("test-relay", Locality::Local);
        unrelated.name = "unrelated".into();
        assert!(table.register_route(unrelated));
    });
    state.with_route_table(|table| table.take_conflict_comparisons());
    state.with_route_table_mut(|table| table.set_peer_status("relay-peer", PeerStatus::Suspect));
    state.with_route_table(|table| {
        assert_eq!(table.take_conflict_comparisons(), ["grid", "grid"]);
    });
    state.with_route_table_mut(|table| table.set_peer_status("relay-peer", PeerStatus::Dead));
    state.with_route_table(|table| assert!(table.take_conflict_comparisons().is_empty()));
    state.with_route_table_mut(|table| {
        let address = table.get_peer("relay-peer").unwrap().address.clone();
        assert!(table.record_peer_probe_success("relay-peer", &address));
    });
    state.with_route_table(|table| {
        assert_eq!(table.take_conflict_comparisons(), ["grid", "grid"]);
    });
    state.with_route_table_mut(|table| {
        assert!(table.register_route(entry("relay-peer", Locality::Peer)));
    });
    state.with_route_table(|table| assert!(table.take_conflict_comparisons().is_empty()));
}

#[test]
fn conflict_comparison_records_one_before_image_per_transaction() {
    use super::route_table::RouteTable;
    let mut table = RouteTable::new("test-relay".into());
    table.register_peer(PeerInfo {
        relay_id: "relay-peer".into(),
        address: PeerAddress::http("http://relay-peer:8080"),
        route_count: 1,
        last_heartbeat: Instant::now(),
        status: PeerStatus::Alive,
    });
    assert!(table.register_route(entry("test-relay", Locality::Local)));
    assert!(table.register_route(entry("relay-peer", Locality::Peer)));
    table.begin_conflict_changes();
    table.unregister_route_with_tombstone("grid", "relay-peer", 1001.0);
    let mut replacement = entry("relay-peer", Locality::Peer);
    replacement.registered_at = 1002.0;
    assert!(table.register_route(replacement));
    let (before, after) = table.finish_conflict_changes();
    assert_eq!(before["grid"].len(), 2);
    assert_eq!(after["grid"].len(), 2);
    assert_eq!(table.take_conflict_comparisons(), ["grid", "grid"]);
    // The before-images are drained at commit, rather than cached across writes.
    table.begin_conflict_changes();
    assert!(table.finish_conflict_changes().0.is_empty());
    assert!(table.take_conflict_comparisons().is_empty());
}

#[test]
fn peer_held_name_refuses_registration_for_each_status() {
    for status in [PeerStatus::Alive, PeerStatus::Suspect, PeerStatus::Dead] {
        let state = test_state_for_client();
        add_peer(&state, status);
        assert!(
            RouteAuthority::new(&state)
                .register_local_preflight(
                    "grid",
                    "candidate",
                    "candidate-instance",
                    "ipc://candidate"
                )
                .is_err(),
            "{status:?}"
        );
    }
}

#[test]
fn full_sync_keeps_dead_peer_registration_without_recovering_it() {
    let state = test_state_for_client();
    let sync = FullSync {
        routes: vec![entry("relay-peer", Locality::Peer)],
        tombstones: vec![],
        peers: vec![PeerSnapshot {
            relay_id: "relay-peer".into(),
            address: PeerAddress::http("http://relay-peer:8080"),
            route_count: 1,
            status: PeerStatus::Dead,
        }],
    };
    let validated = ValidatedFullSync::try_from(FullSyncEnvelope {
        protocol_version: super::peer::PROTOCOL_VERSION,
        sender_relay_id: "relay-peer".into(),
        sender_instance_id: "b".repeat(32),
        snapshot: FullSyncSnapshot::from_internal(sync),
    })
    .unwrap();
    state.with_route_table_mut(|table| table.merge_validated_snapshot(validated));
    assert_eq!(state.list_routes().len(), 1);
    assert!(!state.peer_is_alive("relay-peer"));
}

#[test]
fn registration_commit_rechecks_peer_announcement_after_preflight() {
    use super::authority::{
        AttestedRouteContract, ControlError, LocalRegistration, LocalRouteOwner,
    };
    let state = test_state_for_client();
    let before_announce = Arc::new(std::sync::Barrier::new(2));
    let after_announce = Arc::new(std::sync::Barrier::new(2));
    let peer_state = state.clone();
    let peer_before = before_announce.clone();
    let peer_after = after_announce.clone();
    let peer = std::thread::spawn(move || {
        peer_before.wait();
        add_peer(&peer_state, PeerStatus::Alive);
        peer_after.wait();
    });
    assert!(
        RouteAuthority::new(&state)
            .register_local_preflight("grid", "candidate", "candidate-instance", "ipc://candidate")
            .is_ok()
    );
    before_announce.wait();
    after_announce.wait();
    let result = RouteAuthority::new(&state).register_local(LocalRegistration {
        owner: LocalRouteOwner {
            name: "grid".into(),
            server_id: "candidate".into(),
            server_instance_id: "candidate-instance".into(),
            address: "ipc://candidate".into(),
        },
        contract: AttestedRouteContract {
            route_uid: "candidate-uid".into(),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
        },
        replacement: None,
        intent: None,
    });
    peer.join().unwrap();
    assert!(matches!(result, Err(ControlError::PeerRouteHeld { .. })));
    assert!(state.local_route("grid").is_none());
}

#[tokio::test]
async fn conflict_precedes_contract_filter_and_only_marks_live_rows() {
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Alive);
    state.with_route_table_mut(|table| {
        let mut local = entry("test-relay", Locality::Local);
        local.abi_hash = "c".repeat(64);
        assert!(table.register_route(local));
    });
    let (status, body) = resolve(state.clone()).await;
    assert_eq!((status, body["code"].as_u64()), (409, Some(719)));
    let response = build_local_router(state.clone())
        .oneshot(Request::get("/_routes").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(
        body["routes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["conflict"] == true)
    );
    state.with_route_table_mut(|table| table.set_peer_status("relay-peer", PeerStatus::Dead));
    let response = build_local_router(state)
        .oneshot(Request::get("/_routes").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(
        body["routes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["conflict"] == false)
    );
    assert!(
        body["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["relay_status"] == "Dead")
    );
}

#[test]
fn full_sync_absence_does_not_withdraw_known_unreachable_registration() {
    let state = test_state_for_client();
    add_peer(&state, PeerStatus::Suspect);
    let last_heartbeat =
        state.with_route_table(|table| table.get_peer("relay-peer").unwrap().last_heartbeat);
    let sync = FullSync {
        routes: vec![],
        tombstones: vec![],
        peers: vec![PeerSnapshot {
            relay_id: "relay-peer".into(),
            address: PeerAddress::http("http://relay-peer:8080"),
            route_count: 0,
            status: PeerStatus::Alive,
        }],
    };
    let validated = ValidatedFullSync::try_from(FullSyncEnvelope {
        protocol_version: super::peer::PROTOCOL_VERSION,
        sender_relay_id: "relay-peer".into(),
        sender_instance_id: "b".repeat(32),
        snapshot: FullSyncSnapshot::from_internal(sync),
    })
    .unwrap();
    state.with_route_table_mut(|table| table.merge_validated_snapshot(validated));
    assert_eq!(state.list_routes().len(), 1);
    state.with_route_table(|table| {
        let peer = table.get_peer("relay-peer").unwrap();
        assert_eq!(peer.status, PeerStatus::Suspect);
        assert_eq!(peer.last_heartbeat, last_heartbeat);
    });
}
