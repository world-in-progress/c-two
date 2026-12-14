//! HTTP handlers for `/_peer/*` mesh gossip endpoints.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequest, Request, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::iroh_transport::AuthenticatedIrohPeer;

use crate::relay::authority::RouteAuthority;
use crate::relay::peer::{
    DigestDiffEntry, PROTOCOL_VERSION, PeerEnvelope, PeerMessage, PeerSender,
    ValidatedRouteStateEnvelope, validate_route_state_envelope,
};
use crate::relay::state::RelayState;
use crate::relay::types::*;

/// Mesh envelope and the peer connection authenticated by the transport.
pub(super) struct PeerRequest(PeerEnvelope, Option<AuthenticatedIrohPeer>);

impl FromRequest<Arc<RelayState>> for PeerRequest {
    type Rejection = Response;

    async fn from_request(
        request: Request,
        state: &Arc<RelayState>,
    ) -> Result<Self, Self::Rejection> {
        let peer = request.extensions().get::<AuthenticatedIrohPeer>().copied();
        let join = request.uri().path() == "/_peer/join";
        let Json(envelope) = Json::<PeerEnvelope>::from_request(request, state)
            .await
            .map_err(|error| match error {
                JsonRejection::JsonDataError(_) if join => StatusCode::BAD_REQUEST.into_response(),
                other => other.into_response(),
            })?;
        if envelope.protocol_version != PROTOCOL_VERSION {
            return Err(StatusCode::BAD_REQUEST.into_response());
        }
        let sender = PeerSender {
            relay_id: &envelope.sender_relay_id,
            endpoint_id: peer.map(|peer| peer.endpoint_id),
        };
        if matches!(envelope.message, PeerMessage::DigestExchange { .. })
            && !state.with_route_table(|table| table.matches_sender(sender, true))
        {
            state.join_sync.wait_for_join(sender).await;
        }
        if !join
            && peer.is_some()
            && !state.with_route_table(|table| table.matches_sender(sender, false))
        {
            return Err(StatusCode::FORBIDDEN.into_response());
        }
        Ok(Self(envelope, peer))
    }
}

fn current_full_sync_envelope(state: &RelayState) -> FullSyncEnvelope {
    let mut snapshot = state.full_snapshot();
    snapshot
        .tombstones
        .retain(|tombstone| !tombstone.relay_id.is_empty());
    if !snapshot
        .peers
        .iter()
        .any(|peer| peer.relay_id == state.relay_id())
    {
        snapshot.peers.push(PeerSnapshot {
            relay_id: state.relay_id().to_string(),
            address: state.local_peer_address(),
            route_count: state.local_route_count(),
            status: PeerStatus::Alive,
        });
    }
    FullSyncEnvelope {
        protocol_version: PROTOCOL_VERSION,
        sender_relay_id: state.relay_id().to_string(),
        sender_instance_id: state.instance_id().to_string(),
        snapshot: FullSyncSnapshot::from_internal(snapshot),
    }
}

fn valid_peer_relay_id(relay_id: &str) -> bool {
    crate::relay::validate_relay_id(relay_id).is_ok()
}

/// POST /_peer/announce — receive RouteAnnounce or RouteWithdraw
pub(super) async fn handle_peer_announce(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    let Ok(ValidatedRouteStateEnvelope::Message(envelope)) =
        validate_route_state_envelope(envelope, None)
    else {
        return StatusCode::OK;
    };
    let sender = PeerSender {
        relay_id: &envelope.sender_relay_id,
        endpoint_id: peer.map(|peer| peer.endpoint_id),
    };
    match envelope.message {
        PeerMessage::RouteAnnounce {
            name,
            relay_id,
            address,
            crm_ns,
            crm_name,
            crm_ver,
            abi_hash,
            signature_hash,
            max_payload_size,

            registered_at,
        } => {
            // Peer wire data never carries owner-private fields; keep peer
            // route storage scrubbed as a second local invariant.
            let _ = RouteAuthority::new(&state).announce_peer(
                sender,
                RouteEntry {
                    name,
                    relay_id,
                    address,
                    server_id: None,
                    server_instance_id: None,
                    ipc_address: None,
                    crm_ns,
                    crm_name,
                    crm_ver,
                    abi_hash,
                    signature_hash,
                    max_payload_size,

                    route_uid: None,
                    locality: Locality::Peer,
                    registered_at,
                },
            );
        }
        PeerMessage::RouteWithdraw {
            name,
            relay_id,
            removed_at,
        } => {
            let _ = RouteAuthority::new(&state).withdraw_peer(sender, name, relay_id, removed_at);
        }
        _ => {}
    }
    StatusCode::OK
}

/// POST /_peer/join — a new relay wants to join
pub(super) async fn handle_peer_join(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    if envelope.protocol_version != PROTOCOL_VERSION {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let PeerMessage::RelayJoin {
        relay_id,
        instance_id,
        address,
    } = envelope.message
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !valid_peer_relay_id(&relay_id)
        || !valid_relay_instance_id(&instance_id)
        || !valid_mesh_peer_address(&address)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if relay_id != envelope.sender_relay_id
        || relay_id == state.relay_id()
        || peer.is_some_and(|peer| address.endpoint_id() != Some(peer.endpoint_id))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut cleanup = None;
    let joined = state.with_route_table_mut(|table| {
        if peer.is_some_and(|peer| !state.is_peer_connection_active(peer)) {
            return None;
        }
        let accepted = table.record_peer_join(relay_id.clone(), address.clone());
        if accepted && let Some(peer) = peer {
            cleanup = state.peer_client().iroh()?.accept_join(peer, &instance_id);
        }
        Some(accepted)
    });
    match joined {
        Some(true) => {}
        Some(false) => {
            tracing::warn!(
                relay_id = %relay_id,
                target = %address.display_target(),
                "rejected peer join: relay_id is already bound to a different endpoint identity (retire the unreachable peer with `c3 registry force-leave <relay_id> --relay <local_control_url>` or local `POST /_admin/force-leave`)"
            );
            return StatusCode::FORBIDDEN.into_response();
        }
        None => return StatusCode::FORBIDDEN.into_response(),
    }
    let reset = cleanup.and_then(|cleanup| cleanup.close_old());
    let mut reply = Json(current_full_sync_envelope(&state)).into_response();
    if let Some(reset) = reset {
        reply.extensions_mut().insert(reset);
    }
    state.join_sync.request(relay_id);
    reply
}

/// GET /_peer/sync — return full route table + peer list
pub(super) async fn handle_peer_sync(State(state): State<Arc<RelayState>>) -> impl IntoResponse {
    Json(current_full_sync_envelope(&state))
}

/// POST /_peer/heartbeat — periodic liveness check
pub(super) async fn handle_peer_heartbeat(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    let Ok(ValidatedRouteStateEnvelope::Message(envelope)) =
        validate_route_state_envelope(envelope, None)
    else {
        return StatusCode::OK;
    };
    let sender = PeerSender {
        relay_id: &envelope.sender_relay_id,
        endpoint_id: peer.map(|peer| peer.endpoint_id),
    };
    if let PeerMessage::Heartbeat {
        relay_id,
        route_count,
    } = envelope.message
    {
        if sender.relay_id != relay_id {
            return StatusCode::OK;
        }
        state.with_route_table_mut(|rt| {
            if rt.matches_sender(sender, false) {
                rt.record_peer_heartbeat(&relay_id, route_count);
            }
        });
    }
    StatusCode::OK
}

/// POST /_peer/leave — graceful departure
pub(super) async fn handle_peer_leave(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    let Ok(ValidatedRouteStateEnvelope::Message(envelope)) =
        validate_route_state_envelope(envelope, None)
    else {
        return StatusCode::OK;
    };
    let sender = PeerSender {
        relay_id: &envelope.sender_relay_id,
        endpoint_id: peer.map(|peer| peer.endpoint_id),
    };
    if matches!(envelope.message, PeerMessage::RelayLeave { .. }) {
        state.unregister_peer(sender);
    }
    StatusCode::OK
}

/// POST /_peer/force-leave — a deployer declaration forwarded by a live peer
pub(super) async fn handle_peer_force_leave(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    let Ok(ValidatedRouteStateEnvelope::Message(envelope)) =
        validate_route_state_envelope(envelope, None)
    else {
        return StatusCode::OK;
    };
    let sender = PeerSender {
        relay_id: &envelope.sender_relay_id,
        endpoint_id: peer.map(|peer| peer.endpoint_id),
    };
    if let PeerMessage::RelayForceLeave { relay_id } = envelope.message
        && RouteAuthority::new(&state).force_leave_from_peer(sender, &relay_id)
    {
        crate::relay::gossip::broadcast_force_leave(&state, relay_id);
    }
    StatusCode::OK
}

/// POST /_peer/digest — anti-entropy digest exchange
pub(super) async fn handle_peer_digest(
    State(state): State<Arc<RelayState>>,
    PeerRequest(envelope, peer): PeerRequest,
) -> impl IntoResponse {
    let sender_relay_id = envelope.sender_relay_id.clone();
    let sender = PeerSender {
        relay_id: &sender_relay_id,
        endpoint_id: peer.map(|peer| peer.endpoint_id),
    };
    if !state.with_route_table(|rt| rt.matches_sender(sender, true)) {
        return StatusCode::OK.into_response();
    }
    let validated = match validate_route_state_envelope(envelope, Some(&sender_relay_id)) {
        Ok(validated) => validated,
        Err(_) => return StatusCode::OK.into_response(),
    };
    match validated {
        ValidatedRouteStateEnvelope::Message(PeerEnvelope {
            message: PeerMessage::DigestExchange { digest },
            ..
        }) => {
            let our_digest = state.route_digest();

            let peer_map: std::collections::HashMap<(String, String, bool), RouteDigestHash> =
                digest
                    .iter()
                    .map(|d| {
                        (
                            (d.name.clone(), d.relay_id.clone(), d.deleted),
                            d.hash.clone(),
                        )
                    })
                    .collect();

            let mut diff_entries = Vec::new();
            for (key, our_hash) in &our_digest {
                if key.1 != state.relay_id() {
                    continue;
                }
                match peer_map.get(key) {
                    Some(peer_hash) if peer_hash == our_hash => {}
                    _ => {
                        // We have this route and peer doesn't, or hashes differ.
                        if let Some(entry) = state.route_state_for_diff(&key.0, &key.1, key.2) {
                            diff_entries.push(entry);
                        }
                    }
                }
            }

            for peer_entry in digest {
                if peer_entry.relay_id == state.relay_id()
                    && !peer_entry.deleted
                    && state
                        .route_state_for_diff(&peer_entry.name, &peer_entry.relay_id, false)
                        .is_none()
                {
                    let tombstone = state.authoritative_missing_tombstone(
                        sender,
                        &peer_entry.name,
                        &peer_entry.relay_id,
                    );
                    if let Some(tombstone) = tombstone {
                        diff_entries.push(DigestDiffEntry::Deleted {
                            name: tombstone.name,
                            relay_id: tombstone.relay_id,
                            removed_at: tombstone.removed_at,
                        });
                    }
                }
            }

            let response = PeerEnvelope::new(
                state.relay_id(),
                PeerMessage::DigestDiff {
                    entries: diff_entries,
                },
            );
            Json(response).into_response()
        }
        ValidatedRouteStateEnvelope::DigestDiff(entries) => {
            for diff in entries {
                let _ = RouteAuthority::new(&state).apply_digest_diff(sender, diff);
            }
            StatusCode::OK.into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::RelayConfig;
    use axum::body::to_bytes;
    use axum::response::IntoResponse;

    const TEST_ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const TEST_SIGNATURE_HASH: &str =
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    struct NullDisseminator;

    impl crate::relay::disseminator::Disseminator for NullDisseminator {
        fn broadcast(
            &self,
            _envelope: PeerEnvelope,
            _peers: &[PeerSnapshot],
        ) -> Option<tokio::task::JoinHandle<()>> {
            None
        }
    }

    fn http_request(envelope: PeerEnvelope) -> PeerRequest {
        PeerRequest(envelope, None)
    }

    fn test_state() -> Arc<RelayState> {
        Arc::new(RelayState::new(
            Arc::new(RelayConfig {
                relay_id: "relay-a".into(),
                advertise_url: "http://relay-a:8080".into(),
                ..Default::default()
            }),
            Arc::new(NullDisseminator),
        ))
    }

    fn known_peer(state: &RelayState, relay_id: &str) {
        known_peer_with_status(state, relay_id, PeerStatus::Alive);
    }

    fn known_peer_with_status(state: &RelayState, relay_id: &str, status: PeerStatus) {
        state.register_peer(PeerInfo {
            relay_id: relay_id.into(),
            address: PeerAddress::http(format!("http://{relay_id}:8080")),
            route_count: 0,
            last_heartbeat: std::time::Instant::now(),
            status,
        });
    }

    fn tombstone_count(state: &RelayState) -> usize {
        state.with_route_table(|rt| rt.list_tombstones().len())
    }

    fn test_hash() -> String {
        "0".repeat(64)
    }

    fn active_diff(
        name: &str,
        relay_id: &str,
        relay_url: &str,
        crm_name: &str,
    ) -> crate::relay::peer::DigestDiffEntry {
        let entry = crate::relay::peer::DigestDiffEntry::Active {
            name: name.into(),
            relay_id: relay_id.into(),
            address: PeerAddress::http(relay_url),
            crm_ns: "test.ns".into(),
            crm_name: crm_name.into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,

            registered_at: 1000.0,
        };
        entry
    }

    fn deleted_diff(
        name: &str,
        relay_id: &str,
        removed_at: f64,
    ) -> crate::relay::peer::DigestDiffEntry {
        let entry = crate::relay::peer::DigestDiffEntry::Deleted {
            name: name.into(),
            relay_id: relay_id.into(),
            removed_at,
        };
        entry
    }

    fn announce_peer_route(state: &RelayState, entry: RouteEntry) {
        let sender_relay_id = entry.relay_id.clone();
        RouteAuthority::new(state)
            .announce_peer(PeerSender::http(&sender_relay_id), entry)
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_peer_announce_is_ignored() {
        let state = test_state();
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteAnnounce {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                registered_at: 1000.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.list_routes().is_empty());
    }

    #[tokio::test]
    async fn announce_relay_id_must_match_sender() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteAnnounce {
                name: "grid".into(),
                relay_id: "relay-c".into(),
                address: PeerAddress::http("http://relay-c:8080"),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                registered_at: 1000.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.list_routes().is_empty());
    }

    #[tokio::test]
    async fn announce_rejects_route_name_that_cannot_fit_wire_control() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let long_name = "x".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteAnnounce {
                name: long_name,
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                registered_at: 1000.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.route_names().is_empty());
    }

    #[tokio::test]
    async fn announce_rejects_invalid_crm_tag_fields() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let too_long = "x".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);

        for (idx, (crm_ns, crm_name, crm_ver)) in [
            ("", "Grid", "0.1.0"),
            ("test.ns", "", "0.1.0"),
            ("test.ns", "Grid", ""),
            ("test.ns", "Bad\0Grid", "0.1.0"),
            ("test.ns", too_long.as_str(), "0.1.0"),
        ]
        .into_iter()
        .enumerate()
        {
            let route_name = format!("grid-invalid-crm-{idx}");
            let envelope = PeerEnvelope::new(
                "relay-b",
                PeerMessage::RouteAnnounce {
                    name: route_name.clone(),
                    relay_id: "relay-b".into(),
                    address: PeerAddress::http("http://relay-b:8080"),
                    crm_ns: crm_ns.into(),
                    crm_name: crm_name.into(),
                    crm_ver: crm_ver.into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    max_payload_size: 1024,

                    registered_at: 1000.0,
                },
            );

            let response = handle_peer_announce(State(state.clone()), http_request(envelope))
                .await
                .into_response();

            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                state.list_routes().is_empty(),
                "invalid CRM tag should not be stored for {route_name}"
            );
        }
    }

    #[tokio::test]
    async fn announce_uses_known_peer_url_instead_of_message_url() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteAnnounce {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://spoofed:8080"),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                registered_at: 1000.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let routes = state.list_routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name, "grid");
        assert_eq!(routes[0].address.display_target(), "http://relay-b:8080");
    }

    #[tokio::test]
    async fn dead_peer_announce_is_ignored() {
        let state = test_state();
        known_peer_with_status(&state, "relay-b", PeerStatus::Dead);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteAnnounce {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                registered_at: 1000.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.list_routes().is_empty());
        assert!(state.list_routes().is_empty());
    }

    #[tokio::test]
    async fn join_requires_the_current_protocol_version() {
        for protocol_version in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let state = test_state();
            let mut envelope = PeerEnvelope::new(
                "relay-b",
                PeerMessage::RelayJoin {
                    relay_id: "relay-b".into(),
                    instance_id: "a".repeat(32),
                    address: PeerAddress::http("http://relay-b:8080"),
                },
            );
            envelope.protocol_version = protocol_version;
            let response = handle_peer_join(State(state.clone()), http_request(envelope))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                state.list_peers().is_empty(),
                "accepted version {protocol_version}"
            );
        }
    }

    #[tokio::test]
    async fn join_updates_existing_peer_url() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RelayJoin {
                relay_id: "relay-b".into(),
                instance_id: "a".repeat(32),
                address: PeerAddress::http("http://relay-b-new:8080"),
            },
        );

        let response = handle_peer_join(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            state
                .list_peers()
                .into_iter()
                .find(|peer| peer.relay_id == "relay-b")
                .unwrap()
                .address
                .display_target(),
            "http://relay-b-new:8080"
        );
    }

    #[tokio::test]
    async fn join_updates_existing_peer_route_urls() {
        let state = test_state();
        known_peer(&state, "relay-b");
        announce_peer_route(
            &state,
            RouteEntry {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://spoofed:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1000.0,
            },
        );
        assert!(
            matches!(state.list_routes().as_slice(), [route] if route.name == "grid" && route.address.display_target() == "http://relay-b:8080")
        );

        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RelayJoin {
                relay_id: "relay-b".into(),
                instance_id: "a".repeat(32),
                address: PeerAddress::http("http://relay-b-new:8080"),
            },
        );

        let response = handle_peer_join(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            matches!(state.list_routes().as_slice(), [route] if route.name == "grid" && route.address.display_target() == "http://relay-b-new:8080")
        );
    }

    #[tokio::test]
    async fn heartbeat_from_known_suspect_peer_marks_alive() {
        let state = test_state();
        known_peer_with_status(&state, "relay-b", PeerStatus::Suspect);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::Heartbeat {
                relay_id: "relay-b".into(),
                route_count: 7,
            },
        );

        let response = handle_peer_heartbeat(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let peer = state
            .list_peers()
            .into_iter()
            .find(|peer| peer.relay_id == "relay-b")
            .unwrap();
        assert_eq!(peer.status, PeerStatus::Alive);
        assert_eq!(peer.route_count, 7);
    }

    #[tokio::test]
    async fn heartbeat_from_known_dead_peer_does_not_bypass_recovery() {
        let state = test_state();
        known_peer_with_status(&state, "relay-b", PeerStatus::Dead);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::Heartbeat {
                relay_id: "relay-b".into(),
                route_count: 7,
            },
        );

        let response = handle_peer_heartbeat(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let peer = state
            .list_peers()
            .into_iter()
            .find(|peer| peer.relay_id == "relay-b")
            .unwrap();
        assert_eq!(peer.status, PeerStatus::Dead);
        assert_eq!(peer.route_count, 0);
    }

    #[tokio::test]
    async fn relay_leave_rejects_old_route_state_protocol_before_removing_routes() {
        let state = test_state();
        known_peer(&state, "relay-b");
        announce_peer_route(
            &state,
            RouteEntry {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1000.0,
            },
        );
        let mut envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RelayLeave {
                relay_id: "relay-b".into(),
            },
        );
        envelope.protocol_version = crate::relay::peer::PROTOCOL_VERSION - 1;

        let response = handle_peer_leave(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(matches!(state.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(state.peer_is_alive("relay-b"));
    }

    #[tokio::test]
    async fn route_withdraw_rejects_old_protocol_before_removing_route() {
        let state = test_state();
        known_peer(&state, "relay-b");
        announce_peer_route(
            &state,
            RouteEntry {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1000.0,
            },
        );
        let mut envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteWithdraw {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                removed_at: 1001.0,
            },
        );
        envelope.protocol_version = crate::relay::peer::PROTOCOL_VERSION - 1;

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(matches!(state.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(state.peer_is_alive("relay-b"));
        assert_eq!(tombstone_count(&state), 0);
    }

    #[tokio::test]
    async fn digest_exchange_rejects_old_protocol_before_creating_authoritative_tombstone() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let mut envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestExchange {
                digest: vec![crate::relay::peer::DigestEntry {
                    name: "grid".into(),
                    relay_id: "relay-a".into(),
                    deleted: false,
                    hash: test_hash(),
                }],
            },
        );
        envelope.protocol_version = crate::relay::peer::PROTOCOL_VERSION - 1;

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(tombstone_count(&state), 0);
    }

    #[tokio::test]
    async fn digest_diff_deleted_rejects_old_protocol_before_removing_route() {
        let state = test_state();
        known_peer(&state, "relay-b");
        announce_peer_route(
            &state,
            RouteEntry {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1000.0,
            },
        );
        let mut envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestDiff {
                entries: vec![deleted_diff("grid", "relay-b", 1001.0)],
            },
        );
        envelope.protocol_version = crate::relay::peer::PROTOCOL_VERSION - 1;

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(matches!(state.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(state.peer_is_alive("relay-b"));
        assert_eq!(tombstone_count(&state), 0);
    }

    #[tokio::test]
    async fn peer_withdraw_cannot_remove_local_route() {
        let state = test_state();
        known_peer(&state, "relay-b");
        state.with_route_table_mut(|rt| {
            rt.register_route(RouteEntry {
                name: "grid".into(),
                relay_id: "relay-a".into(),
                address: PeerAddress::http("http://relay-a:8080"),
                server_id: Some("server-secret".into()),
                server_instance_id: Some("instance-secret".into()),
                ipc_address: Some("ipc://secret".into()),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: Some("grid-local-uid".into()),
                locality: Locality::Local,
                registered_at: 1000.0,
            });
        });
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RouteWithdraw {
                name: "grid".into(),
                relay_id: "relay-a".into(),
                removed_at: 1001.0,
            },
        );

        let response = handle_peer_announce(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(matches!(state.list_routes().as_slice(), [route] if route.name == "grid"));
    }

    #[tokio::test]
    async fn join_relay_id_must_match_sender() {
        let state = test_state();
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::RelayJoin {
                relay_id: "relay-c".into(),
                instance_id: "a".repeat(32),
                address: PeerAddress::http("http://relay-c:8080"),
            },
        );

        let response = handle_peer_join(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!state.has_peer("relay-c"));
    }

    #[tokio::test]
    async fn join_rejects_invalid_relay_id_or_url_without_mutating_peer_table() {
        for (sender, relay_id, url) in [
            ("bad/relay", "bad/relay", "http://bad-relay:8080"),
            ("relay-b", "relay-b", "not a url"),
        ] {
            let state = test_state();
            let envelope = PeerEnvelope::new(
                sender,
                PeerMessage::RelayJoin {
                    relay_id: relay_id.into(),
                    instance_id: "a".repeat(32),
                    address: PeerAddress::http(url),
                },
            );

            let response = handle_peer_join(State(state.clone()), http_request(envelope))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                !state.has_peer(relay_id),
                "invalid join mutated peer {relay_id}"
            );
        }
    }

    #[tokio::test]
    async fn digest_diff_rejects_entire_batch_on_invalid_entry() {
        let mut invalid_crm = active_diff("grid", "relay-b", "http://relay-b:8080", "Grid");
        if let DigestDiffEntry::Active { crm_name, .. } = &mut invalid_crm {
            *crm_name = "Grid\nInjected".into();
        }
        for invalid in [
            active_diff("grid", "relay-c", "http://relay-c:8080", "Grid"),
            invalid_crm,
        ] {
            let state = test_state();
            known_peer(&state, "relay-b");
            let envelope = PeerEnvelope::new(
                "relay-b",
                PeerMessage::DigestDiff {
                    entries: vec![
                        active_diff("valid", "relay-b", "http://relay-b:8080", "Grid"),
                        invalid,
                    ],
                },
            );
            let response = handle_peer_digest(State(state.clone()), http_request(envelope))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(state.list_routes().is_empty());
            assert_eq!(tombstone_count(&state), 0);
        }
    }

    #[tokio::test]
    async fn digest_diff_uses_known_peer_url_instead_of_message_url() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestDiff {
                entries: vec![active_diff(
                    "grid",
                    "relay-b",
                    "http://spoofed:8080",
                    "Grid",
                )],
            },
        );

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let routes = state.list_routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name, "grid");
        assert_eq!(routes[0].address.display_target(), "http://relay-b:8080");
    }

    #[tokio::test]
    async fn dead_peer_digest_diff_is_ignored() {
        let state = test_state();
        known_peer_with_status(&state, "relay-b", PeerStatus::Dead);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestDiff {
                entries: vec![active_diff(
                    "grid",
                    "relay-b",
                    "http://relay-b:8080",
                    "Grid",
                )],
            },
        );

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.list_routes().is_empty());
        assert!(state.list_routes().is_empty());
    }

    #[tokio::test]
    async fn digest_exchange_only_advertises_sender_owned_routes() {
        let state = test_state();
        known_peer(&state, "relay-b");
        known_peer(&state, "relay-c");
        state.with_route_table_mut(|rt| {
            rt.register_route(RouteEntry {
                name: "local".into(),
                relay_id: "relay-a".into(),
                address: PeerAddress::http("http://relay-a:8080"),
                server_id: Some("server-local".into()),
                server_instance_id: Some("instance-local".into()),
                ipc_address: Some("ipc://local".into()),
                crm_ns: "test.ns".into(),
                crm_name: "Local".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: Some("grid-local-uid".into()),
                locality: Locality::Local,
                registered_at: 1000.0,
            });
        });
        announce_peer_route(
            &state,
            RouteEntry {
                name: "remote".into(),
                relay_id: "relay-c".into(),
                address: PeerAddress::http("http://spoofed:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Remote".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1001.0,
            },
        );
        let envelope = PeerEnvelope::new("relay-b", PeerMessage::DigestExchange { digest: vec![] });

        let response = handle_peer_digest(State(state), http_request(envelope))
            .await
            .into_response();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let decoded: PeerEnvelope = serde_json::from_slice(&bytes).unwrap();

        match decoded.message {
            PeerMessage::DigestDiff { entries } => {
                assert_eq!(entries.len(), 1);
                match &entries[0] {
                    crate::relay::peer::DigestDiffEntry::Active { name, relay_id, .. } => {
                        assert_eq!(name, "local");
                        assert_eq!(relay_id, "relay-a");
                    }
                    other => panic!("expected active diff, got {other:?}"),
                }
            }
            _ => panic!("expected DigestDiff"),
        }
    }

    #[tokio::test]
    async fn digest_exchange_repairs_stale_peer_route_with_tombstone() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestExchange {
                digest: vec![crate::relay::peer::DigestEntry {
                    name: "grid".into(),
                    relay_id: "relay-a".into(),
                    deleted: false,
                    hash: test_hash(),
                }],
            },
        );

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let decoded: PeerEnvelope = serde_json::from_slice(&bytes).unwrap();

        match decoded.message {
            PeerMessage::DigestDiff { entries } => {
                assert_eq!(entries.len(), 1);
                match &entries[0] {
                    crate::relay::peer::DigestDiffEntry::Deleted { name, relay_id, .. } => {
                        assert_eq!(name, "grid");
                        assert_eq!(relay_id, "relay-a");
                    }
                    other => panic!("expected deleted diff, got {other:?}"),
                }
            }
            _ => panic!("expected DigestDiff"),
        }
        assert_eq!(tombstone_count(&state), 1);
    }

    #[tokio::test]
    async fn digest_exchange_rejects_wire_invalid_authoritative_missing_name() {
        let state = test_state();
        known_peer(&state, "relay-b");
        let long_name = "x".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestExchange {
                digest: vec![crate::relay::peer::DigestEntry {
                    name: long_name,
                    relay_id: "relay-a".into(),
                    deleted: false,
                    hash: test_hash(),
                }],
            },
        );

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(tombstone_count(&state), 0);
    }

    #[tokio::test]
    async fn digest_diff_deleted_removes_sender_route() {
        let state = test_state();
        known_peer(&state, "relay-b");
        announce_peer_route(
            &state,
            RouteEntry {
                name: "grid".into(),
                relay_id: "relay-b".into(),
                address: PeerAddress::http("http://relay-b:8080"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1000.0,
            },
        );
        let envelope = PeerEnvelope::new(
            "relay-b",
            PeerMessage::DigestDiff {
                entries: vec![deleted_diff("grid", "relay-b", 1001.0)],
            },
        );

        // Other peer endpoints must acknowledge and ignore a valid digest diff.
        for response in [
            handle_peer_announce(State(state.clone()), http_request(envelope.clone()))
                .await
                .into_response(),
            handle_peer_heartbeat(State(state.clone()), http_request(envelope.clone()))
                .await
                .into_response(),
            handle_peer_leave(State(state.clone()), http_request(envelope.clone()))
                .await
                .into_response(),
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            assert!(matches!(state.list_routes().as_slice(), [route] if route.name == "grid"));
            assert_eq!(tombstone_count(&state), 0);
        }

        let response = handle_peer_digest(State(state.clone()), http_request(envelope))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.list_routes().is_empty());
        assert_eq!(tombstone_count(&state), 1);
    }

    #[tokio::test]
    async fn peer_sync_scrubs_local_owner_identity() {
        let state = test_state();
        state.with_route_table_mut(|rt| {
            rt.register_route(RouteEntry {
                name: "grid".into(),
                relay_id: "relay-a".into(),
                address: PeerAddress::http("http://relay-a:8080"),
                server_id: Some("server-secret".into()),
                server_instance_id: Some("instance-secret".into()),
                ipc_address: Some("ipc://secret".into()),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: Some("grid-local-uid".into()),
                locality: Locality::Local,
                registered_at: 1000.0,
            });
        });

        let response = handle_peer_sync(State(state)).await.into_response();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let envelope: FullSyncEnvelope = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(envelope.snapshot.routes.len(), 1);
        assert_eq!(envelope.snapshot.routes[0].name, "grid");
        assert!(envelope.snapshot.routes[0].hash.len() == 64);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value["snapshot"]["routes"][0].get("server_id").is_none());
        assert!(value["snapshot"]["routes"][0].get("ipc_address").is_none());
    }

    #[tokio::test]
    async fn peer_sync_snapshot_can_be_merged_by_receiver() {
        let state = test_state();
        state.with_route_table_mut(|rt| {
            rt.register_route(RouteEntry {
                name: "grid".into(),
                relay_id: "relay-a".into(),
                address: PeerAddress::http("http://relay-a:8080"),
                server_id: Some("server-grid".into()),
                server_instance_id: Some("instance-grid".into()),
                ipc_address: Some("ipc://grid".into()),
                crm_ns: "test.ns".into(),
                crm_name: "Grid".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,

                route_uid: Some("grid-local-uid".into()),
                locality: Locality::Local,
                registered_at: 1000.0,
            });
        });

        let response = handle_peer_sync(State(state)).await.into_response();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let envelope: FullSyncEnvelope = serde_json::from_slice(&bytes).unwrap();

        let mut receiver = crate::relay::route_table::RouteTable::new("relay-c".into());
        receiver.merge_validated_snapshot(ValidatedFullSync::try_from(envelope).unwrap());

        let routes = receiver.list_routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name, "grid");
        assert_eq!(routes[0].address.display_target(), "http://relay-a:8080");
        assert!(routes[0].ipc_address.is_none());
    }
}
