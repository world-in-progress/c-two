use std::sync::Arc;
use std::time::Duration;

use c2_ipc::IpcClient;

use crate::relay::gossip::broadcast_route_withdraw;
use crate::relay::state::RelayState;
use crate::relay::types::{RouteEntry, UpstreamEndpointKey};

const CONTROL_RETRY_DELAY: Duration = Duration::from_secs(1);
const CONTROL_OBSERVE_INTERVAL: Duration = Duration::from_millis(50);

pub(crate) type UpstreamOwnerKey = UpstreamEndpointKey;

pub(crate) struct UpstreamControlTask {
    token: Arc<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl UpstreamControlTask {
    pub(crate) fn new(token: Arc<()>, handle: tokio::task::JoinHandle<()>) -> Self {
        Self { token, handle }
    }

    pub(crate) fn token_matches(&self, token: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.token, token)
    }

    pub(crate) async fn abort_and_wait(self) {
        self.handle.abort();
        let _ = self.handle.await;
    }

    pub(crate) fn abort(self) {
        self.handle.abort();
    }
}

pub(crate) fn owner_key_for_route(entry: &RouteEntry) -> Option<UpstreamOwnerKey> {
    UpstreamEndpointKey::from_route(entry)
}

pub(crate) fn spawn(state: Arc<RelayState>, key: UpstreamOwnerKey) -> UpstreamControlTask {
    let task_key = key.clone();
    let token = Arc::new(());
    let task_token = Arc::clone(&token);
    let handle = tokio::spawn(async move {
        run_control_watch(state, task_key, task_token).await;
    });
    UpstreamControlTask::new(token, handle)
}

async fn run_control_watch(state: Arc<RelayState>, key: UpstreamOwnerKey, token: Arc<()>) {
    loop {
        if state.clear_upstream_control_if_idle_and_matches(&key, &token) {
            return;
        }

        let endpoint = match state.endpoint_context().endpoint(key.address()) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                state.set_upstream_watch_status(
                    &key,
                    &token,
                    Some(format!("control watch endpoint invalid: {error}")),
                );
                tokio::time::sleep(CONTROL_RETRY_DELAY).await;
                continue;
            }
        };
        let mut client = match state.clients.manage(|| IpcClient::with_endpoint(endpoint)) {
            Ok(client) => client,
            Err(error) => {
                if state.clients.is_closed() {
                    state.clear_upstream_control_if_matches(&key, &token);
                    return;
                }
                state.set_upstream_watch_status(
                    &key,
                    &token,
                    Some(format!("control watch client unavailable: {error}")),
                );
                tokio::time::sleep(CONTROL_RETRY_DELAY).await;
                continue;
            }
        };
        match client.connect().await {
            Ok(()) => {}
            Err(err) => {
                eprintln!(
                    "[relay] Upstream control watch connect failed: server_id={} server_instance_id={} address={} error={err}",
                    key.server_id(),
                    key.server_instance_id(),
                    key.address()
                );
                state.set_upstream_watch_status(
                    &key,
                    &token,
                    Some(format!("control watch connect failed: {err}")),
                );
                tokio::time::sleep(CONTROL_RETRY_DELAY).await;
                continue;
            }
        }

        if client.server_id() != Some(key.server_id())
            || client.server_instance_id() != Some(key.server_instance_id())
        {
            eprintln!(
                "[relay] Upstream control watch identity mismatch: expected_server_id={} expected_server_instance_id={} address={} actual_server_id={} actual_server_instance_id={}",
                key.server_id(),
                key.server_instance_id(),
                key.address(),
                client.server_id().unwrap_or(""),
                client.server_instance_id().unwrap_or("")
            );
            remove_owner_routes(&state, &key, "identity_mismatch").await;
            drop(client);
            if state.clear_upstream_control_if_idle_and_matches(&key, &token) {
                return;
            }
            tokio::time::sleep(CONTROL_RETRY_DELAY).await;
            continue;
        }
        state.set_upstream_watch_status(&key, &token, None);

        loop {
            if state.clear_upstream_control_if_idle_and_matches(&key, &token) {
                drop(client);
                return;
            }

            for route in state.local_routes_for_owner(&key) {
                if route_is_semantically_gone(&client, &route).await {
                    remove_route(&state, &route, "route_catalog_update").await;
                }
            }

            if !client.is_connected() {
                eprintln!(
                    "[relay] Upstream control watch disconnected: server_id={} server_instance_id={} address={}",
                    key.server_id(),
                    key.server_instance_id(),
                    key.address()
                );
                state.set_upstream_watch_status(
                    &key,
                    &token,
                    Some("control watch disconnected".into()),
                );
                break;
            }
            tokio::time::sleep(CONTROL_OBSERVE_INTERVAL).await;
        }

        drop(client);
        tokio::time::sleep(CONTROL_RETRY_DELAY).await;
    }
}

async fn route_is_semantically_gone(client: &IpcClient, route: &RouteEntry) -> bool {
    let expected = expected_contract_for_route(route);
    // Ordinary IPC connections do not subscribe to route updates, so cached
    // validation can retain a removed route indefinitely. Query the owner for
    // the complete contract on this existing observer cycle. Registration
    // publishes before opening business admission: Closed(RegisterCommitted)
    // still exists, so use the same control-plane attestation as registration.
    // Other closed states and contract errors remain semantic withdrawal;
    // transport errors still do not authorize withdrawal.
    match client.attest_route_for_registration(&expected).await {
        Ok(binding) => route.route_uid.as_deref().is_some_and(|advertised_uid| {
            !advertised_uid.is_empty() && advertised_uid != binding.route_uid.as_str()
        }),
        Err(c2_ipc::IpcError::RouteNotFound(_))
        | Err(c2_ipc::IpcError::RouteRemoved { .. })
        | Err(c2_ipc::IpcError::RouteClosed { .. })
        | Err(c2_ipc::IpcError::ContractMismatch(_)) => true,
        Err(_) => false,
    }
}

async fn remove_owner_routes(state: &Arc<RelayState>, key: &UpstreamOwnerKey, reason: &str) {
    for route in state.local_routes_for_owner(key) {
        remove_route(state, &route, reason).await;
    }
}

async fn remove_route(state: &Arc<RelayState>, route: &RouteEntry, reason: &str) {
    let Some((entry, removed_at, client)) =
        state.remove_unreachable_local_upstream_if_matches(route)
    else {
        return;
    };
    if let Some(client) = client {
        state.clients.close(&client);
    }
    eprintln!(
        "[relay] Upstream control watch removed route: name={} server_id={} server_instance_id={} address={} removed_at={} reason={reason}",
        entry.name,
        entry.server_id.as_deref().unwrap_or(""),
        entry.server_instance_id.as_deref().unwrap_or(""),
        entry.ipc_address.as_deref().unwrap_or(""),
        removed_at,
    );
    broadcast_route_withdraw(state, &entry, removed_at);
}

fn expected_contract_for_route(route: &RouteEntry) -> c2_contract::ExpectedRouteContract {
    c2_contract::ExpectedRouteContract {
        route_name: route.name.clone(),
        crm_ns: route.crm_ns.clone(),
        crm_name: route.crm_name.clone(),
        crm_ver: route.crm_ver.clone(),
        abi_hash: route.abi_hash.clone(),
        signature_hash: route.signature_hash.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH, reserve_echo_route};
    use crate::relay::types::{Locality, PeerAddress};
    use futures::FutureExt;

    const STEP: Duration = Duration::from_secs(2);
    const ROUTE_NAME: &str = "proxy/bypass/test";

    fn route_entry(server_id: &str, address: &str, route_uid: String) -> RouteEntry {
        RouteEntry {
            name: ROUTE_NAME.into(),
            relay_id: "test-relay".into(),
            address: PeerAddress::http("http://127.0.0.1:1"),
            server_id: Some(server_id.into()),
            server_instance_id: Some(format!("{server_id}-instance")),
            ipc_address: Some(address.into()),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: c2_server::ServerIpcConfig::default().max_payload_size,
            route_uid: Some(route_uid),

            locality: Locality::Local,
            registered_at: 0.0,
        }
    }

    /// Hold the real publish-before-open state, then observe later catalog
    /// transitions on the same connection without relying on watch timing.
    #[tokio::test]
    async fn watch_preserves_committed_registration_before_admission_opens() {
        let id = format!(
            "relay_watch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let address = format!("ipc://{id}");
        #[cfg(unix)]
        let root = crate::relay::test_support::EndpointTestRoot::new();
        #[cfg(unix)]
        let context = root.context();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let endpoint = context.endpoint(&address).unwrap();
        let server = Arc::new(
            c2_server::Server::new_with_identity_and_endpoint(
                endpoint.clone(),
                c2_server::ServerIpcConfig::default(),
                c2_server::ServerIdentity {
                    server_id: id.clone(),
                    server_instance_id: format!("{id}-instance"),
                },
            )
            .unwrap(),
        );
        let reservation = reserve_echo_route(&server, ROUTE_NAME).await;
        let admission = server
            .commit_reserved_route_closed(reservation)
            .await
            .unwrap();
        let route_uid = server.registered_route_identity(ROUTE_NAME).await.unwrap();
        let route = route_entry(&id, &address, route_uid);
        let expected = expected_contract_for_route(&route);
        let run_server = server.clone();
        let mut server_task = tokio::spawn(async move { run_server.run().await });
        let mut client = IpcClient::with_endpoint(endpoint).unwrap();

        // Cleanup runs after every assertion failure or bounded step timeout.
        let result = std::panic::AssertUnwindSafe(tokio::time::timeout(STEP, async {
            server.wait_until_ready(STEP).await.unwrap();
            client.connect().await.unwrap();
            assert_eq!(client.server_id(), Some(id.as_str()));
            assert_eq!(
                client.server_instance_id(),
                route.server_instance_id.as_deref()
            );
            assert!(
                matches!(
                    client.acquire_route(&expected).await,
                    Err(c2_ipc::IpcError::RouteClosed { .. })
                ),
                "business acquisition must reject the committed but unopened route"
            );
            assert!(
                client
                    .attest_route_for_registration(&expected)
                    .await
                    .is_ok()
            );
            let attested = crate::relay::authority::attest_ipc_route_contract(
                &client,
                crate::relay::authority::ClaimedRouteContract {
                    expected: &expected,
                    max_payload_size: route.max_payload_size,
                },
            )
            .await
            .expect("relay registration accepts a committed route before admission opens");
            assert_eq!(
                Some(attested.route_uid.as_str()),
                route.route_uid.as_deref()
            );
            client.rebuild_route_catalog().await.unwrap();
            // Operator registration without a claimed contract only adopts routes already opened and exported by their owner.
            assert_eq!(
                crate::relay::authority::read_ipc_route_contract(&client, ROUTE_NAME).await,
                Err(crate::relay::authority::RouteAttestationError::NotFound)
            );
            assert!(
                !route_is_semantically_gone(&client, &route).await,
                "watch must preserve Closed(RegisterCommitted) until publication completes"
            );

            server.open_route_admission(admission).await.unwrap();
            client.rebuild_route_catalog().await.unwrap();
            let discovered = crate::relay::authority::read_ipc_route_contract(&client, ROUTE_NAME)
                .await
                .expect("CLI registration accepts an opened and exported route");
            assert_eq!(discovered, attested);
            client.acquire_route(&expected).await.unwrap();
            assert!(!route_is_semantically_gone(&client, &route).await);

            for field in 0..5 {
                let mut mismatched = route.clone();
                match field {
                    0 => mismatched.crm_ns = "test.other".into(),
                    1 => mismatched.crm_name = "Other".into(),
                    2 => mismatched.crm_ver = "0.2.0".into(),
                    3 => mismatched.abi_hash = TEST_SIGNATURE_HASH.into(),
                    _ => mismatched.signature_hash = TEST_ABI_HASH.into(),
                }
                assert!(
                    route_is_semantically_gone(&client, &mismatched).await,
                    "watch must reject mismatched contract field {field}"
                );
            }
            let mut missing = route.clone();
            missing.name = "missing/route".into();
            assert!(route_is_semantically_gone(&client, &missing).await);

            // The ordinary connection has a cached Ready contract. Closing
            // admission leaves the listener alive, giving a deterministic
            // terminal Closed(Shutdown) record for a fresh control query.
            assert_eq!(server.close_business_admission("shutdown").await, 1);
            assert!(
                client.validate_route_contract(&expected).is_ok(),
                "test must retain a stale ready contract in the ordinary client cache"
            );
            assert!(matches!(
                client.attest_route_for_registration(&expected).await,
                Err(c2_ipc::IpcError::RouteClosed { reason, .. }) if reason.contains("Shutdown")
            ));
            assert!(
                route_is_semantically_gone(&client, &route).await,
                "terminal closure must withdraw even with a cached ready contract"
            );

            assert!(server.unregister_route(ROUTE_NAME).await);
            assert!(
                client.validate_route_contract(&expected).is_ok(),
                "test must retain the cached contract after owner removal"
            );
            assert!(matches!(
                client.attest_route_for_registration(&expected).await,
                Err(c2_ipc::IpcError::RouteNotFound(_))
                    | Err(c2_ipc::IpcError::RouteRemoved { .. })
            ));
            assert!(
                route_is_semantically_gone(&client, &route).await,
                "removal must be read from the owner rather than the cached contract"
            );
        }))
        .catch_unwind()
        .await;

        let client_closed = client.close_shared_bounded(STEP).await;
        let server_stopped = server.shutdown_and_wait(STEP).await;
        let joined = tokio::time::timeout(STEP, &mut server_task).await;
        if joined.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        assert!(client_closed, "watch test client did not close");
        assert!(joined.is_ok(), "watch test server task did not exit");
        match result {
            Ok(result) => result.expect("watch test exceeded its bounded observation window"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
        assert!(
            server_stopped.is_ok(),
            "watch test server did not stop: {server_stopped:?}"
        );
        assert!(
            matches!(joined, Ok(Ok(Ok(())))),
            "watch test server run failed: {joined:?}"
        );
    }

    #[tokio::test]
    async fn watch_transport_failure_does_not_withdraw_route() {
        let address = "ipc://relay_watch_unconnected";
        let client = IpcClient::new(address).unwrap();
        let route = route_entry("unconnected", address, "unconnected-route".into());
        assert!(matches!(
            client
                .attest_route_for_registration(&expected_contract_for_route(&route))
                .await,
            Err(c2_ipc::IpcError::Closed)
        ));
        assert!(
            !route_is_semantically_gone(&client, &route).await,
            "a missing transport connection is not proof that the route disappeared"
        );
        assert!(client.close_shared_bounded(STEP).await);
    }

    struct WatchFixture {
        state: Arc<RelayState>,
        entry: RouteEntry,
        endpoint: c2_config::LocalEndpoint,
        server: Arc<c2_server::Server>,
        server_task: Option<tokio::task::JoinHandle<()>>,
        observer: tokio::task::JoinHandle<()>,
        #[cfg(unix)]
        _root: crate::relay::test_support::EndpointTestRoot,
    }

    impl WatchFixture {
        async fn new() -> Self {
            let id = format!(
                "watch_transport_{}_{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let address = format!("ipc://{id}");
            #[cfg(unix)]
            let root = crate::relay::test_support::EndpointTestRoot::new();
            #[cfg(unix)]
            let context = root.context();
            #[cfg(windows)]
            let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
            let endpoint = context.endpoint(&address).unwrap();
            let state = Arc::new(RelayState::new_with_context(
                Arc::new(crate::relay::RelayConfig {
                    relay_id: "test-relay".into(),
                    ..Default::default()
                }),
                Arc::new(crate::relay::test_support::NoopDisseminator),
                context,
            ));
            let config = c2_server::ServerIpcConfig::default();
            let server = Arc::new(
                c2_server::Server::new_with_identity_and_endpoint(
                    endpoint.clone(),
                    config,
                    c2_server::ServerIdentity {
                        server_id: id.clone(),
                        server_instance_id: format!("{id}-instance"),
                    },
                )
                .unwrap(),
            );
            crate::relay::test_support::register_echo_route(&server, ROUTE_NAME).await;
            let uid = server.registered_route_identity(ROUTE_NAME).await.unwrap();
            let entry = route_entry(&id, &address, uid);
            assert!(matches!(
                test_commit_registration!(
                    &state,
                    entry.name.clone(),
                    id.clone(),
                    format!("{id}-instance"),
                    address,
                    entry.crm_ns.clone(),
                    entry.crm_name.clone(),
                    entry.crm_ver.clone(),
                    entry.abi_hash.clone(),
                    entry.signature_hash.clone(),
                    entry.max_payload_size,
                    entry.route_uid.clone().expect("local UID"),
                    None
                ),
                crate::relay::state::RegisterCommitResult::Registered { .. }
            ));
            let clients = state.clients.clone();
            let observer = tokio::spawn(async move { clients.run().await });
            Self {
                state,
                entry,
                endpoint,
                server,
                server_task: None,
                observer,
                #[cfg(unix)]
                _root: root,
            }
        }

        async fn start_server(&mut self) {
            let server = self.server.clone();
            self.server_task = Some(tokio::spawn(async move { server.run().await.unwrap() }));
            self.server.wait_until_ready(STEP).await.unwrap();
        }

        async fn observe_transport_failure(&self) {
            // The server is not listening yet: the real control connection
            // fails in this test's endpoint namespace, without an admission seam.
            self.state.start_upstream_control(&self.entry);
            wait_for_watch(|| {
                self.state
                    .upstream_control_watch_unavailable_for_route(&self.entry)
                    .is_some()
            })
            .await;
            let reason = self
                .state
                .upstream_control_watch_unavailable_for_route(&self.entry)
                .unwrap();
            assert!(reason.contains("control watch connect failed"), "{reason}");
            assert_eq!(self.state.controls_snapshot_for_test(), (false, 1));
            assert!(self.state.local_route(ROUTE_NAME).is_some());
            assert!(
                self.state
                    .with_route_table(|rt| rt.list_tombstones().is_empty())
            );
        }

        async fn finish(mut self) {
            let controls = tokio::time::timeout(STEP, self.state.stop_upstream_controls()).await;
            let clients = tokio::time::timeout(STEP, self.state.clients.shutdown()).await;
            let observed = tokio::time::timeout(STEP, &mut self.observer).await;
            if observed.is_err() {
                self.observer.abort();
                let _ = self.observer.await;
            }
            if let Some(mut task) = self.server_task {
                let stopped = self.server.shutdown_and_wait(STEP).await;
                let joined = tokio::time::timeout(STEP, &mut task).await;
                if joined.is_err() {
                    task.abort();
                    let _ = task.await;
                }
                assert!(stopped.is_ok(), "server did not stop: {stopped:?}");
                assert!(
                    matches!(joined, Ok(Ok(()))),
                    "server did not exit: {joined:?}"
                );
            }
            assert!(controls.is_ok(), "control watcher did not stop");
            assert!(clients.is_ok(), "native clients did not drain");
            assert!(
                matches!(observed, Ok(Ok(()))),
                "client observer did not exit"
            );
            assert_eq!(self.state.clients.outstanding(), 0);
            assert!(matches!(
                c2_local::inspect_endpoint(&self.endpoint),
                c2_local::EndpointInspection::Absent | c2_local::EndpointInspection::KernelManaged
            ));
        }
    }

    async fn wait_for_watch(condition: impl Fn() -> bool) {
        tokio::time::timeout(CONTROL_RETRY_DELAY * 3, async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("watcher did not reach the expected state");
    }

    #[tokio::test]
    async fn watch_stops_retrying_after_client_lifecycle_closes() {
        let fixture = WatchFixture::new().await;
        let result = std::panic::AssertUnwindSafe(async {
            fixture.observe_transport_failure().await;
            tokio::time::timeout(CONTROL_RETRY_DELAY * 3, fixture.state.clients.shutdown())
                .await
                .expect("closed lifecycle did not drain the failed watch client");
            wait_for_watch(|| fixture.state.controls_snapshot_for_test() == (false, 0)).await;
            assert!(fixture.state.clients.is_closed());
            assert!(fixture.state.local_route(ROUTE_NAME).is_some());
            assert!(
                fixture
                    .state
                    .upstream_control_watch_unavailable_for_route(&fixture.entry)
                    .is_none()
            );
        })
        .catch_unwind()
        .await;
        fixture.finish().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn live_acquire_succeeds_with_transport_watch_unavailable() {
        let mut fixture = WatchFixture::new().await;
        let result = std::panic::AssertUnwindSafe(async {
            fixture.observe_transport_failure().await;
            // Stop the failed observer before bringing up the owner. Its real
            // transport-error record remains, independent of the stopped task.
            fixture.state.stop_upstream_controls().await;
            fixture.start_server().await;
            assert!(
                fixture
                    .state
                    .upstream_control_watch_unavailable_for_route(&fixture.entry)
                    .is_some()
            );
            let (lease, binding, _) = tokio::time::timeout(
                STEP,
                fixture.state.acquire_upstream_for_route(&fixture.entry),
            )
            .await
            .unwrap()
            .unwrap_or_else(|_| panic!("live acquire must succeed"));
            assert_eq!(binding.route_name(), fixture.entry.name);
            let reply = tokio::time::timeout(
                STEP,
                lease
                    .client()
                    .call_bound(&binding, "ping", &[], &c2_config::CallMetadata::empty()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(reply.into_owned_bytes().unwrap(), b"echo");
            assert!(
                fixture
                    .state
                    .upstream_control_watch_unavailable_for_route(&fixture.entry)
                    .is_some()
            );
            assert!(fixture.state.local_route(ROUTE_NAME).is_some());
        })
        .catch_unwind()
        .await;
        fixture.finish().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn watch_recovers_after_transport_failure_and_observes_withdrawal() {
        let mut fixture = WatchFixture::new().await;
        let result = std::panic::AssertUnwindSafe(async {
            fixture.observe_transport_failure().await;
            fixture.start_server().await;
            wait_for_watch(|| {
                fixture.state.controls_snapshot_for_test() == (false, 1)
                    && fixture
                        .state
                        .upstream_control_watch_unavailable_for_route(&fixture.entry)
                        .is_none()
            })
            .await;
            assert!(fixture.server.unregister_route(ROUTE_NAME).await);
            wait_for_watch(|| {
                fixture.state.local_route(ROUTE_NAME).is_none()
                    && fixture.state.controls_snapshot_for_test() == (false, 0)
            })
            .await;
            assert_eq!(
                fixture
                    .state
                    .with_route_table(|rt| rt.list_tombstones().len()),
                1
            );
            assert!(
                fixture
                    .state
                    .upstream_control_watch_unavailable_for_route(&fixture.entry)
                    .is_none()
            );
        })
        .catch_unwind()
        .await;
        fixture.finish().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn watch_withdraws_old_uid_after_same_server_reregistration() {
        let mut fixture = WatchFixture::new().await;
        fixture.start_server().await;
        let old_uid = fixture.entry.route_uid.clone().unwrap();
        let mut observer = IpcClient::with_endpoint(fixture.endpoint.clone()).unwrap();
        observer.connect().await.unwrap();
        assert!(!route_is_semantically_gone(&observer, &fixture.entry).await);
        assert!(fixture.server.unregister_route(ROUTE_NAME).await);
        crate::relay::test_support::register_echo_route(&fixture.server, ROUTE_NAME).await;
        let new_uid = fixture
            .server
            .registered_route_identity(ROUTE_NAME)
            .await
            .unwrap();
        assert_ne!(old_uid, new_uid);

        assert_eq!(
            observer
                .attest_route_for_registration(&expected_contract_for_route(&fixture.entry))
                .await
                .unwrap()
                .route_uid,
            new_uid
        );
        assert!(route_is_semantically_gone(&observer, &fixture.entry).await);
        fixture.state.start_upstream_control(&fixture.entry);
        wait_for_watch(|| fixture.state.local_route(ROUTE_NAME).is_none()).await;
        assert_eq!(
            fixture
                .state
                .with_route_table(|rt| rt.list_tombstones().len()),
            1
        );
        assert!(observer.close_shared_bounded(STEP).await);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn clear_upstream_control_if_idle_retains_watch_when_new_uid_registers() {
        let mut fixture = WatchFixture::new().await;
        fixture.start_server().await;
        let key = owner_key_for_route(&fixture.entry).unwrap();
        fixture.state.start_upstream_control(&fixture.entry);
        let token = Arc::new(());
        assert!(
            !fixture
                .state
                .clear_upstream_control_if_idle_and_matches(&key, &token)
        );
        assert_eq!(fixture.state.controls_snapshot_for_test().1, 1);

        // Simulate withdrawing the old UID and immediately re-registering a new UID
        // for the same owner endpoint before the watch task decides to exit.
        assert!(fixture.server.unregister_route(ROUTE_NAME).await);
        wait_for_watch(|| fixture.state.local_route(ROUTE_NAME).is_none()).await;
        crate::relay::test_support::register_echo_route(&fixture.server, ROUTE_NAME).await;
        let new_uid = fixture
            .server
            .registered_route_identity(ROUTE_NAME)
            .await
            .unwrap();
        let mut fresh = fixture.entry.clone();
        fresh.route_uid = Some(new_uid);
        fixture.state.with_route_table_mut(|table| {
            fresh.registered_at = table.next_local_timestamp();
            assert!(table.register_route(fresh.clone()));
        });
        fixture.state.start_upstream_control(&fresh);
        assert_eq!(fixture.state.controls_snapshot_for_test().1, 1);
        assert!(
            !fixture
                .state
                .clear_upstream_control_if_idle_and_matches(&key, &token)
        );

        // Removing the new route on the server must still be observed and withdrawn.
        assert!(fixture.server.unregister_route(ROUTE_NAME).await);
        wait_for_watch(|| fixture.state.local_route(ROUTE_NAME).is_none()).await;
        fixture.finish().await;
    }
}
