mod support;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use c2_config::{CallMetadata, LocalEndpointContext};
use c2_contract::ExpectedRouteContract;
use c2_http::client::{
    HttpCallControl, HttpCallPhase, HttpClientPool, HttpError, HttpStreamCancellation,
    LOCAL_ENDPOINT_NAMESPACE_HEADER, RelayAwareClientConfig, RelayAwareHttpClient,
    RelayControlClient, RelayLocalIpcCandidate, RelayResolvedTarget, RelayRouteInfo,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn call_step(client: &RelayAwareHttpClient, data: &[u8]) -> Result<Vec<u8>, HttpError> {
    tokio::task::block_in_place(|| client.call("step", data, &CallMetadata::empty()))
}

fn missing_route(error: &HttpError) -> bool {
    let (status, body) = match error {
        HttpError::ServerError(status, body) => (*status, body.as_bytes()),
        HttpError::ResponseError(status, body) => (*status, body.as_slice()),
        _ => return false,
    };
    status == 404
        && c2_http::decode_control_error(status, body)
            .is_some_and(|error| error.code == c2_error::ErrorCode::ResourceNotFound)
}

fn fallback_denied(body: &str) -> bool {
    c2_http::http_wire::matched_control_error(409, body.as_bytes())
        .is_some_and(|error| error.code == c2_error::ErrorCode::FallbackDenied)
}

fn connect_budget(milliseconds: u64) -> c2_config::ConnectDeadline {
    c2_config::ConnectDeadline::start(
        c2_config::ConnectOptions::new().with_timeout(Duration::from_millis(milliseconds)),
    )
    .unwrap()
}

fn assert_connect_expired(error: HttpError, stage: &str) {
    let HttpError::LocalCallRejected(error) = error else {
        panic!("connection timeout must preserve the canonical error");
    };
    assert_eq!(error.code, c2_error::ErrorCode::CallDeadlineExceeded);
    assert_eq!(error.details["operation"], "connect");
    assert_eq!(error.details["transport_phase"], "pre_dispatch");
    assert_eq!(error.details["stage"], stage);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_deadline_cancels_unresponsive_resolve_then_recovers() {
    use std::sync::atomic::AtomicBool;
    let responsive = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let business_calls = Arc::clone(&calls);
    let (data_url, data_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(
                c2_http::CALL_PATH,
                post(move || {
                    let calls = Arc::clone(&business_calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            ),
    )
    .await;
    let registry_responsive = Arc::clone(&responsive);
    let route_url = data_url.clone();
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{route}",
        get(move || {
            let responsive = Arc::clone(&registry_responsive);
            let route_url = route_url.clone();
            async move {
                if !responsive.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                Json(vec![route_info("grid".into(), route_url)])
            }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig::default(),
    )
    .unwrap()
    .with_http_only();
    let start = std::time::Instant::now();
    let error =
        tokio::task::block_in_place(|| client.resolve_target_with_deadline(connect_budget(50)))
            .unwrap_err();
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_connect_expired(error, "relay_resolve");
    responsive.store(true, Ordering::SeqCst);
    assert_eq!(
        tokio::task::block_in_place(
            || client.resolve_http_target_with_deadline(connect_budget(1000))
        )
        .unwrap()
        .as_url(),
        data_url
    );
    assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    registry_handle.abort();
    data_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_deadline_resolve_and_probe_share_one_budget() {
    use std::sync::atomic::AtomicBool;
    let stall_probe = Arc::new(AtomicBool::new(true));
    let probes = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_stall = Arc::clone(&stall_probe);
    let probe_count = Arc::clone(&probes);
    let call_count = Arc::clone(&calls);
    let (data_url, data_handle) = spawn_app(
        Router::new()
            .route(
                "/_probe/{route}",
                get(move || {
                    let stall = Arc::clone(&probe_stall);
                    let probes = Arc::clone(&probe_count);
                    async move {
                        probes.fetch_add(1, Ordering::SeqCst);
                        if stall.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                        }
                        StatusCode::OK
                    }
                }),
            )
            .route(
                c2_http::CALL_PATH,
                post(move || {
                    let calls = Arc::clone(&call_count);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            ),
    )
    .await;
    let route_url = data_url.clone();
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{route}",
        get(move || {
            let route_url = route_url.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                Json(vec![route_info("grid".into(), route_url)])
            }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig::default(),
    )
    .unwrap()
    .with_http_only();
    assert_connect_expired(
        tokio::task::block_in_place(|| {
            client.resolve_http_target_with_deadline(connect_budget(200))
        })
        .unwrap_err(),
        "relay_probe",
    );
    assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    stall_probe.store(false, Ordering::SeqCst);
    tokio::task::block_in_place(|| client.resolve_http_target_with_deadline(connect_budget(1000)))
        .unwrap();
    assert_eq!(probes.load(Ordering::SeqCst), 2);
    assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
    registry_handle.abort();
    data_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_connect_budget_allows_slow_resolve_and_probe_in_one_attempt() {
    let resolves = Arc::new(AtomicUsize::new(0));
    let probes = Arc::new(AtomicUsize::new(0));
    let slow = Duration::from_millis(5200);
    let (data_url, data_handle) = spawn_app(Router::new().route(
        "/_probe/{route}",
        get({
            let probes = probes.clone();
            move || async move {
                probes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(slow).await;
                StatusCode::OK
            }
        }),
    ))
    .await;
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{route}",
        get({
            let resolves = resolves.clone();
            let data_url = data_url.clone();
            move || async move {
                resolves.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(slow).await;
                Json(vec![route_info("grid".into(), data_url)])
            }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig::default(),
    )
    .unwrap();
    let target = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(connect_budget(20_000))
    })
    .unwrap();
    assert_eq!(target.as_url(), data_url);
    assert_eq!(resolves.load(Ordering::SeqCst), 1);
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    registry_handle.abort();
    data_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_and_probe_without_a_caller_deadline_expire_at_the_default_guard() {
    async fn stall() -> StatusCode {
        tokio::time::sleep(Duration::from_secs(35)).await;
        StatusCode::SERVICE_UNAVAILABLE
    }

    let (data_url, data_handle) =
        spawn_app(Router::new().route("/_probe/{route}", get(stall))).await;
    let (registry_url, registry_handle) =
        spawn_app(Router::new().route("/_resolve/stalled", get(stall)).route(
            "/_resolve/grid",
            get(move || async move { Json(vec![route_info("grid".into(), data_url)]) }),
        ))
        .await;
    let attempt = |route_name: &str| {
        let expected = ExpectedRouteContract {
            route_name: route_name.into(),
            ..expected_contract()
        };
        let client = RelayAwareHttpClient::new(
            &registry_url,
            expected,
            &Default::default(),
            RelayAwareClientConfig {
                max_attempts: 1,
                ..Default::default()
            },
        )
        .unwrap();
        tokio::task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            let error = client
                .resolve_http_target_with_deadline(Default::default())
                .unwrap_err();
            assert!(
                matches!(error, HttpError::Request(ref request) if request.is_timeout()),
                "expected the HTTP stage guard, got {error:?}",
            );
            assert!(start.elapsed() >= Duration::from_secs(30));
        })
    };
    let (resolve, probe) = tokio::join!(attempt("stalled"), attempt("grid"));
    resolve.unwrap();
    probe.unwrap();
    registry_handle.abort();
    data_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_deadline_resolve_retry_keeps_original_budget() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempt_count = Arc::clone(&attempts);
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{route}",
        get(move || {
            let count = Arc::clone(&attempt_count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 10,
            ..Default::default()
        },
    )
    .unwrap()
    .with_http_only();
    let start = std::time::Instant::now();
    assert_connect_expired(
        tokio::task::block_in_place(|| {
            client.resolve_http_target_with_deadline(connect_budget(150))
        })
        .unwrap_err(),
        "relay_resolve",
    );
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    assert!(attempts.load(Ordering::SeqCst) <= 4);
    registry_handle.abort();
}

#[derive(Clone)]
struct RegistryState {
    stale_url: String,
    live_url: String,
    resolve_count: Arc<AtomicUsize>,
}

const TEST_ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TEST_SIGNATURE_HASH: &str =
    "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn expected_contract() -> ExpectedRouteContract {
    ExpectedRouteContract {
        route_name: "grid".to_string(),
        crm_ns: "test.grid".to_string(),
        crm_name: "Grid".to_string(),
        crm_ver: "0.1.0".to_string(),
        abi_hash: TEST_ABI_HASH.to_string(),
        signature_hash: TEST_SIGNATURE_HASH.to_string(),
    }
}

fn route_info(name: String, relay_url: String) -> RelayRouteInfo {
    RelayRouteInfo {
        name,
        relay_url: Some(relay_url),
        proxy_via_anchor: false,
        ipc_address: None,
        server_id: None,
        server_instance_id: None,
        crm_ns: "test.grid".to_string(),
        crm_name: "Grid".to_string(),
        crm_ver: "0.1.0".to_string(),
        abi_hash: TEST_ABI_HASH.to_string(),
        signature_hash: TEST_SIGNATURE_HASH.to_string(),
        max_payload_size: 1024,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_resolution_and_probe_keep_anchor_path() {
    let probes = Arc::new(AtomicUsize::new(0));
    let observed = probes.clone();
    let routes = Router::new()
        .route(
            "/_resolve/{route}",
            get(|| async {
                let mut route = route_info("grid".into(), "http://unused.example".into());
                route.relay_url = None;
                route.proxy_via_anchor = true;
                Json(vec![route])
            }),
        )
        .route(
            "/_probe/{route}",
            get(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async { StatusCode::OK }
            }),
        );
    let (base, server) = spawn_app(Router::new().nest("/c2", routes)).await;
    let anchor = format!("{base}/c2");
    let client = RelayAwareHttpClient::new(
        &anchor,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig::default(),
    )
    .unwrap()
    .with_http_only();
    let target = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(Default::default())
    });
    server.abort();
    assert_eq!(target.unwrap().as_url(), anchor);
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_found_probe_refreshes_same_relay_without_route_uid() {
    let probes = Arc::new(AtomicUsize::new(0));
    let observed_probes = probes.clone();
    let (relay_url, relay_task) = spawn_app(Router::new().route(
        "/_probe/{route}",
        get(move |headers: axum::http::HeaderMap| {
            let probes = observed_probes.clone();
            async move {
                assert!(!headers.contains_key("x-c2-route-uid"));
                if probes.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        StatusCode::NOT_FOUND,
                        Json(canonical_error_json(
                            701,
                            "ResourceNotFound",
                            "route unavailable",
                            "grid",
                        )),
                    )
                        .into_response()
                } else {
                    StatusCode::OK.into_response()
                }
            }
        }),
    ))
    .await;
    let resolves = Arc::new(AtomicUsize::new(0));
    let observed_resolves = resolves.clone();
    let advertised_relay = relay_url.clone();
    let (registry_url, registry_task) = spawn_app(Router::new().route(
        "/_resolve/{route}",
        get(move || {
            observed_resolves.fetch_add(1, Ordering::SeqCst);
            let route = route_info("grid".into(), advertised_relay.clone());
            async move { Json(vec![route]) }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 2,
            ..Default::default()
        },
    )
    .unwrap()
    .with_http_only();
    let result = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(Default::default())
    });
    registry_task.abort();
    relay_task.abort();
    let _ = registry_task.await;
    let _ = relay_task.await;
    assert_eq!(result.unwrap(), RelayResolvedTarget::Http { relay_url });
    assert_eq!(resolves.load(Ordering::SeqCst), 2);
    assert_eq!(probes.load(Ordering::SeqCst), 2);
}

async fn registry_resolve(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    state.resolve_count.fetch_add(1, Ordering::SeqCst);
    Json(vec![
        route_info(name.clone(), state.stale_url.clone()),
        route_info(name, state.live_url.clone()),
    ])
    .into_response()
}

fn canonical_error_json(code: u16, name: &str, message: &str, route: &str) -> serde_json::Value {
    json!({
        "version": 1,
        "code": code,
        "name": name,
        "message": message,
        "details": {
            "route": route,
        },
    })
}

#[derive(serde::Deserialize)]
struct CallQuery {
    route: String,
}

async fn not_found_call(Query(CallQuery { route }): Query<CallQuery>) -> Response {
    let mut error = canonical_error_json(701, "ResourceNotFound", "route not found", &route);
    error["details"]["dispatch_phase"] = json!("pre_dispatch");
    (StatusCode::NOT_FOUND, Json(error)).into_response()
}

async fn generic_bad_gateway() -> Response {
    (StatusCode::BAD_GATEWAY, "proxy exploded").into_response()
}

async fn transient_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "relay temporarily unavailable",
    )
        .into_response()
}

async fn dispatch_uncertain_unavailable(Query(CallQuery { route }): Query<CallQuery>) -> Response {
    let mut error = canonical_error_json(
        702,
        "ResourceUnavailable",
        "upstream connection lost after possible dispatch",
        &route,
    );
    error["details"]["dispatch_phase"] = json!("dispatch_uncertain");
    (StatusCode::BAD_GATEWAY, Json(error)).into_response()
}

async fn transient_resolve_error(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    let count = state.resolve_count.fetch_add(1, Ordering::SeqCst);
    if count == 0 {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "temporary registry error",
        )
            .into_response();
    }
    Json(vec![route_info(name, state.live_url.clone())]).into_response()
}

async fn misleading_bad_gateway() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        "proxy exploded while mentioning UpstreamUnavailable",
    )
        .into_response()
}

async fn stale_not_found(Query(CallQuery { route }): Query<CallQuery>) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(canonical_error_json(
            701,
            "ResourceNotFound",
            "relay route not found",
            &route,
        )),
    )
        .into_response()
}

async fn generic_not_found() -> Response {
    (StatusCode::NOT_FOUND, "missing ResourceNotFound marker").into_response()
}

async fn live_call(body: Bytes) -> Response {
    let mut out = b"ok:".to_vec();
    out.extend_from_slice(&body);
    (StatusCode::OK, out).into_response()
}

async fn registry_resolve_with_local_ipc(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    state.resolve_count.fetch_add(1, Ordering::SeqCst);
    let body = Json(vec![
        route_info(name.clone(), state.live_url.clone()),
        RelayRouteInfo {
            relay_url: Some(state.stale_url.clone()),
            ipc_address: Some("ipc://local-grid".to_string()),
            server_id: Some("local-grid".to_string()),
            server_instance_id: Some("inst-local-grid".to_string()),
            ..route_info(name, state.stale_url.clone())
        },
    ]);
    let context = LocalEndpointContext::default_for_platform().unwrap();
    (
        [(LOCAL_ENDPOINT_NAMESPACE_HEADER, context.namespace_id())],
        body,
    )
        .into_response()
}

async fn registry_resolve_only_failed_local_ipc(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    state.resolve_count.fetch_add(1, Ordering::SeqCst);
    let body = Json(vec![RelayRouteInfo {
        relay_url: Some(state.stale_url.clone()),
        ipc_address: Some("ipc://local-grid".to_string()),
        server_id: Some("local-grid".to_string()),
        server_instance_id: Some("inst-local-grid".to_string()),
        ..route_info(name, state.stale_url.clone())
    }]);
    let context = LocalEndpointContext::default_for_platform().unwrap();
    (
        [(LOCAL_ENDPOINT_NAMESPACE_HEADER, context.namespace_id())],
        body,
    )
        .into_response()
}

async fn registry_resolve_contract_changes(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    let count = state.resolve_count.fetch_add(1, Ordering::SeqCst);
    let (crm_ns, crm_ver) = if count == 0 {
        ("other.grid", "0.1.0")
    } else {
        ("test.grid", "0.1.0")
    };
    let mut route = route_info(name, state.live_url.clone());
    route.crm_ns = crm_ns.to_string();
    route.crm_ver = crm_ver.to_string();
    Json(vec![route]).into_response()
}

async fn registry_resolve_expected_contract(
    State(state): State<RegistryState>,
    Path(name): Path<String>,
) -> Response {
    state.resolve_count.fetch_add(1, Ordering::SeqCst);
    Json(vec![route_info(name, state.live_url.clone())]).into_response()
}

fn expected_crm_headers_match(headers: &HeaderMap) -> bool {
    headers
        .get("x-c2-expected-crm-ns")
        .is_some_and(|v| v == "test.grid")
        && headers
            .get("x-c2-expected-crm-name")
            .is_some_and(|v| v == "Grid")
        && headers
            .get("x-c2-expected-crm-ver")
            .is_some_and(|v| v == "0.1.0")
        && headers
            .get("x-c2-expected-abi-hash")
            .is_some_and(|v| v == TEST_ABI_HASH)
        && headers
            .get("x-c2-expected-signature-hash")
            .is_some_and(|v| v == TEST_SIGNATURE_HASH)
}

fn route_uid_header_absent(headers: &HeaderMap) -> bool {
    !headers.contains_key("x-c2-route-uid")
}

async fn probe_requires_expected_crm_headers(headers: HeaderMap) -> Response {
    if expected_crm_headers_match(&headers) && route_uid_header_absent(&headers) {
        StatusCode::OK.into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(canonical_error_json(
                709,
                "ContractMismatch",
                "CRM contract mismatch for route grid",
                "grid",
            )),
        )
            .into_response()
    }
}

async fn call_requires_expected_crm_headers(
    headers: HeaderMap,
    Query(CallQuery { route }): Query<CallQuery>,
    body: Bytes,
) -> Response {
    if expected_crm_headers_match(&headers) && route_uid_header_absent(&headers) {
        let mut out = b"ok:".to_vec();
        out.extend_from_slice(&body);
        (StatusCode::OK, out).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(canonical_error_json(
                709,
                "ContractMismatch",
                "CRM contract mismatch for route grid",
                &route,
            )),
        )
            .into_response()
    }
}

async fn spawn_app(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}

fn acquire_http(client: &RelayAwareHttpClient) {
    let target = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(Default::default())
    })
    .unwrap();
    assert!(matches!(target, RelayResolvedTarget::Http { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_found_post_is_not_replayed_and_explicit_reacquisition_selects_new_relay() {
    let (missing_url, missing_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(not_found_call)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let observed_resolves = resolve_count.clone();
    let advertised_missing = missing_url.clone();
    let advertised_live = live_url.clone();
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{name}",
        get(move |Path(name): Path<String>| {
            let count = observed_resolves.fetch_add(1, Ordering::SeqCst);
            let url = if count == 0 {
                advertised_missing.clone()
            } else {
                advertised_live.clone()
            };
            async move { Json(vec![route_info(name, url)]) }
        }),
    ))
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let error = call_step(&client, b"payload").unwrap_err();
    assert!(missing_route(&error));
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "one logical call does not replay its POST"
    );
    drop(error);
    acquire_http(&client);
    let next = call_step(&client, b"payload").unwrap();
    assert_eq!(next, b"ok:payload");
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        2,
        "explicit reacquisition performs a fresh resolution"
    );

    registry_handle.abort();
    missing_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_selects_reachable_route_before_first_call() {
    let stale_url = "http://127.0.0.1:9".to_string();
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url,
        live_url: live_url.clone(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();

    let target = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(Default::default())
    })
    .unwrap();
    assert_eq!(target.as_url(), live_url);
    let bytes = call_step(&client, b"payload").unwrap();
    assert_eq!(bytes, b"ok:payload");

    registry_handle.abort();
    live_handle.abort();
}

async fn assert_namespace_selection(
    context: &LocalEndpointContext,
    response_namespaces: Vec<axum::http::HeaderValue>,
    body_namespace: String,
    expected: Result<bool, &str>,
) {
    let probes = Arc::new(AtomicUsize::new(0));
    let probe_count = probes.clone();
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route(
                "/_probe/{route}",
                get(move || {
                    let probe_count = probe_count.clone();
                    async move {
                        probe_count.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let expected_namespace = context.namespace_id().to_owned();
    let resolved_url = live_url.clone();
    let (registry_url, registry_handle) = spawn_app(Router::new().route(
        "/_resolve/{name}",
        get(move |headers: HeaderMap| {
            let expected_namespace = expected_namespace.clone();
            let response_namespaces = response_namespaces.clone();
            let body_namespace = body_namespace.clone();
            let resolved_url = resolved_url.clone();
            async move {
                assert_eq!(
                    headers.get(LOCAL_ENDPOINT_NAMESPACE_HEADER).unwrap(),
                    expected_namespace.as_str()
                );
                let mut body = serde_json::to_value(vec![RelayRouteInfo {
                    ipc_address: Some("ipc://local-grid".into()),
                    server_id: Some("local-grid".into()),
                    server_instance_id: Some("inst-local-grid".into()),
                    ..route_info("grid".into(), resolved_url)
                }])
                .unwrap();
                body[0]["local_endpoint_namespace"] = json!(body_namespace);
                let mut response = Json(body).into_response();
                for namespace in response_namespaces {
                    response
                        .headers_mut()
                        .append(LOCAL_ENDPOINT_NAMESPACE_HEADER, namespace);
                }
                response
            }
        }),
    ))
    .await;
    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig::default(),
    )
    .unwrap()
    .with_local_endpoint_context(context);
    let result =
        tokio::task::block_in_place(|| client.resolve_target_with_deadline(Default::default()));
    match expected {
        Ok(expect_ipc) => {
            let target = result.unwrap();
            assert_eq!(
                matches!(target, RelayResolvedTarget::Ipc { .. }),
                expect_ipc
            );
            assert_eq!(probes.load(Ordering::SeqCst), usize::from(!expect_ipc));
            if !expect_ipc {
                assert_eq!(target.as_url(), live_url);
                assert_eq!(call_step(&client, b"namespace").unwrap(), b"ok:namespace");
            }
        }
        Err(message) => {
            assert!(
                matches!(result, Err(HttpError::Transport(ref error)) if error.contains(message)),
                "{result:?}"
            );
            assert_eq!(probes.load(Ordering::SeqCst), 0);
        }
    }
    registry_handle.abort();
    live_handle.abort();
    let _ = registry_handle.await;
    let _ = live_handle.await;
}

// Windows uses the real current-user namespace; Unix also exercises a custom root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_header_alone_selects_ipc_and_missing_or_mismatched_keeps_http() {
    for context in [
        LocalEndpointContext::default_for_platform().unwrap(),
        #[cfg(unix)]
        LocalEndpointContext::with_unix_root(std::path::Path::new("/tmp/c2-ns-test")).unwrap(),
    ] {
        let namespace = context.namespace_id();
        let mismatch = if namespace == "a".repeat(64) {
            "b"
        } else {
            "a"
        }
        .repeat(64);
        for (headers, body_namespace, expected) in [
            (vec![namespace.parse().unwrap()], mismatch.clone(), Ok(true)),
            (vec![namespace.parse().unwrap()], "invalid".into(), Ok(true)),
            (vec![], namespace.to_owned(), Ok(false)),
            (
                vec![mismatch.parse().unwrap()],
                namespace.to_owned(),
                Ok(false),
            ),
            (
                vec!["invalid".parse().unwrap()],
                namespace.to_owned(),
                Err("invalid local endpoint namespace"),
            ),
            (
                vec![axum::http::HeaderValue::from_bytes(b"\xff").unwrap()],
                namespace.to_owned(),
                Err("invalid local endpoint namespace header"),
            ),
            (
                vec![namespace.parse().unwrap(); 2],
                namespace.to_owned(),
                Err("repeated local endpoint namespace header"),
            ),
        ] {
            assert_namespace_selection(&context, headers, body_namespace, expected).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_target_prefers_local_ipc_route_without_http_probe() {
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: "http://127.0.0.1:9".to_string(),
        live_url: "http://127.0.0.1:10".to_string(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve_with_local_ipc))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();

    let target =
        tokio::task::block_in_place(|| client.resolve_target_with_deadline(Default::default()))
            .unwrap();
    assert_eq!(target.as_url(), "ipc://local-grid");
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "local IPC target selection should not probe or iterate HTTP routes"
    );

    registry_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_ipc_failure_selects_distinct_http_candidate_only() {
    let (live_url, live_handle) =
        spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK }))).await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: "http://127.0.0.1:9".to_string(),
        live_url: live_url.clone(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve_with_local_ipc))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let failed = RelayLocalIpcCandidate {
        address: "ipc://local-grid".to_string(),
        server_id: "local-grid".to_string(),
        server_instance_id: "inst-local-grid".to_string(),
    };

    let target = tokio::task::block_in_place(|| {
        client.resolve_target_after_local_ipc_failures_with_deadline(
            std::slice::from_ref(&failed),
            Default::default(),
        )
    })
    .unwrap();

    assert_eq!(
        target,
        RelayResolvedTarget::Http {
            relay_url: live_url,
        }
    );
    assert_eq!(resolve_count.load(Ordering::SeqCst), 1);
    registry_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_ipc_failure_without_distinct_http_candidate_is_fallback_denied() {
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: "http://127.0.0.1:9".to_string(),
        live_url: String::new(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route(
                "/_resolve/{name}",
                get(registry_resolve_only_failed_local_ipc),
            )
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let failed = RelayLocalIpcCandidate {
        address: "ipc://local-grid".to_string(),
        server_id: "local-grid".to_string(),
        server_instance_id: "inst-local-grid".to_string(),
    };

    let err = tokio::task::block_in_place(|| {
        client.resolve_target_after_local_ipc_failures_with_deadline(
            std::slice::from_ref(&failed),
            Default::default(),
        )
    })
    .unwrap_err();

    assert!(matches!(&err, HttpError::ServerError(409, body) if fallback_denied(body.as_str())));
    assert_eq!(resolve_count.load(Ordering::SeqCst), 1);
    registry_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_failure_with_empty_fresh_resolution_is_fallback_denied() {
    for status in [200, 404] {
        let (url, task) = spawn_app(Router::new().route(
            "/_resolve/{name}",
            get(move || async move {
                let body = if status == 200 {
                    "[]".to_string()
                } else {
                    canonical_error_json(701, "ResourceNotFound", "route not found", "grid")
                        .to_string()
                };
                (StatusCode::from_u16(status).unwrap(), body)
            }),
        ))
        .await;
        let client = RelayAwareHttpClient::new(
            &url,
            expected_contract(),
            &Default::default(),
            RelayAwareClientConfig {
                max_attempts: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let failed = RelayLocalIpcCandidate {
            address: "ipc://failed".into(),
            server_id: "failed".into(),
            server_instance_id: "failed-process".into(),
        };
        let error = tokio::task::block_in_place(|| {
            client.resolve_target_after_local_ipc_failures_with_deadline(
                &[failed],
                Default::default(),
            )
        })
        .unwrap_err();
        assert!(matches!(&error, HttpError::ServerError(409, body)
            if fallback_denied(body)));
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_refresh_excludes_failed_endpoint_identity() {
    let count = Arc::new(AtomicUsize::new(0));
    let (url, task) = spawn_app(
        Router::new()
            .route(
                "/_resolve/{name}",
                get(registry_resolve_only_failed_local_ipc),
            )
            .with_state(RegistryState {
                stale_url: "http://127.0.0.1:9".into(),
                live_url: String::new(),
                resolve_count: count.clone(),
            }),
    )
    .await;
    let client = RelayAwareHttpClient::new(
        &url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let failed = RelayLocalIpcCandidate {
        address: "ipc://local-grid".into(),
        server_id: "local-grid".into(),
        server_instance_id: "inst-local-grid".into(),
    };
    let result = tokio::task::block_in_place(|| {
        client.resolve_target_after_local_ipc_failures_with_deadline(&[failed], Default::default())
    });
    task.abort();
    let _ = task.await;
    assert!(matches!(result, Err(HttpError::ServerError(409, body))
        if fallback_denied(&body)));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_contract_response_is_rejected_without_repeated_lookup() {
    let (live_url, live_handle) =
        spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK }))).await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: String::new(),
        live_url: live_url.clone(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve_contract_changes))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let error = tokio::task::block_in_place(|| client.connect()).unwrap_err();
    assert!(matches!(error, HttpError::ServerError(409, _)));
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "one acquisition resolves once before rejecting a mismatched contract"
    );

    registry_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expected_crm_headers_are_sent_on_probe_and_call() {
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(probe_requires_expected_crm_headers))
            .route(c2_http::CALL_PATH, post(call_requires_expected_crm_headers)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: String::new(),
        live_url,
        resolve_count,
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve_expected_contract))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();

    tokio::task::block_in_place(|| client.connect()).unwrap();
    let bytes = call_step(&client, b"payload").unwrap();
    assert_eq!(bytes, b"ok:payload");

    registry_handle.abort();
    live_handle.abort();
}

#[test]
fn construction_rejects_malformed_expected_contract_without_panic() {
    let mut malformed = expected_contract();
    malformed.abi_hash = "not-a-sha256".to_string();

    let result = RelayAwareHttpClient::new(
        "http://relay.example",
        malformed,
        &Default::default(),
        RelayAwareClientConfig::default(),
    );
    let err = match result {
        Ok(_) => panic!("malformed expected contract must return an error"),
        Err(err) => err,
    };

    assert!(err.to_string().contains("abi_hash"), "{err}");
}

#[test]
fn new_with_control_rejects_malformed_expected_contract_without_panic() {
    let mut malformed = expected_contract();
    malformed.signature_hash = String::new();
    let control = Arc::new(RelayControlClient::new("http://relay.example", false).unwrap());

    let result = RelayAwareHttpClient::new_with_control(
        control,
        malformed,
        RelayAwareClientConfig::default(),
    );
    let err = match result {
        Ok(_) => panic!("malformed expected contract must return an error"),
        Err(err) => err,
    };

    assert!(err.to_string().contains("signature_hash"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_502_does_not_prove_route_not_found() {
    let (bad_url, bad_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(generic_bad_gateway)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: bad_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let err = call_step(&client, b"payload").unwrap_err();
    assert!(matches!(err, HttpError::ResponseError(502, _)));
    assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

    registry_handle.abort();
    bad_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn misleading_502_text_does_not_prove_route_not_found() {
    let (bad_url, bad_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(misleading_bad_gateway)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: bad_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let err = call_step(&client, b"payload").unwrap_err();
    assert!(matches!(err, HttpError::ResponseError(502, _)));
    assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

    registry_handle.abort();
    bad_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_404_waits_for_explicit_reacquisition_without_replay() {
    let (stale_url, stale_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(stale_not_found)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let error = call_step(&client, b"payload").unwrap_err();
    assert!(missing_route(&error));
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "one logical call does not replay its POST"
    );
    drop(error);
    acquire_http(&client);
    let next = call_step(&client, b"payload").unwrap_err();
    assert!(missing_route(&next));
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        2,
        "explicit reacquisition performs a fresh resolution"
    );

    registry_handle.abort();
    stale_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_business_404_is_dispatch_uncertain_for_every_call_mode() {
    let (url, server) =
        spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK }))).await;
    let state = RegistryState {
        stale_url: url.clone(),
        live_url: url,
        resolve_count: Arc::new(AtomicUsize::new(0)),
    };
    let (registry, registry_task) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(state),
    )
    .await;
    let client = RelayAwareHttpClient::new(
        &registry,
        expected_contract(),
        &Default::default(),
        Default::default(),
    )
    .unwrap();
    acquire_http(&client);
    let control = HttpCallControl::new(|| Ok(()), || Ok(()));
    let metadata = CallMetadata::empty();
    let unary = client
        .call_controlled_async("step", Arc::new(Vec::new()), &control, &metadata)
        .await
        .unwrap_err();
    let keyed = client
        .call_keyed_controlled_async("step", "key", Arc::new(Vec::new()), &control, &metadata)
        .await
        .unwrap_err();
    let recover = client
        .recover_call_controlled_async("step", "key", &control, &metadata)
        .await
        .unwrap_err();
    let query = client.query_call_async("key", &metadata).await.unwrap_err();
    let budget = support::memory_only_budget(64);
    let stream = client
        .stream_controlled_async(
            "step",
            Arc::new(Vec::new()),
            budget.try_reserve_memory(16).unwrap(),
            Box::new(()),
            HttpStreamCancellation::new(),
            &control,
            &metadata,
        )
        .await
        .err()
        .expect("bare 404 must fail stream open");
    let subscription = client
        .subscribe_controlled_async(
            "state",
            c2_wire::rpc::WireSubscribeOptions::default(),
            Box::new(()),
            HttpStreamCancellation::new(),
            &control,
            &metadata,
        )
        .await
        .err()
        .expect("bare 404 must fail subscription open");
    for error in [unary, keyed, recover, query, stream, subscription] {
        assert_eq!(error.phase(), HttpCallPhase::DispatchUncertain);
        assert!(!missing_route(error.source_error()));
        assert!(matches!(
            error.source_error(),
            HttpError::ResponseError(404, _)
        ));
    }
    registry_task.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_404_does_not_prove_route_not_found() {
    let (bad_url, bad_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(generic_not_found)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: bad_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let err = call_step(&client, b"payload").unwrap_err();
    assert!(matches!(err, HttpError::ResponseError(404, _)));
    assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

    registry_handle.abort();
    bad_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_call_failure_is_not_replayed() {
    let (bad_url, bad_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(transient_unavailable)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: bad_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let err = call_step(&client, b"payload").unwrap_err();
    assert!(matches!(err, HttpError::ResponseError(503, _)));
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "ambiguous data-plane failures must not replay CRM calls"
    );

    registry_handle.abort();
    bad_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_dispatch_uncertain_failure_is_not_replayed() {
    let (bad_url, bad_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(dispatch_uncertain_unavailable)),
    )
    .await;
    let (live_url, live_handle) = spawn_app(
        Router::new()
            .route("/_probe/{route}", get(|| async { StatusCode::OK }))
            .route(c2_http::CALL_PATH, post(live_call)),
    )
    .await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: bad_url,
        live_url,
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(registry_resolve))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();
    acquire_http(&client);

    let error = client
        .call_controlled_async(
            "step",
            Arc::new(b"payload".to_vec()),
            &HttpCallControl::new(|| Ok(()), || Ok(())),
            &CallMetadata::empty(),
        )
        .await
        .expect_err("dispatch-uncertain relay failure");
    assert_eq!(error.phase(), HttpCallPhase::DispatchUncertain);
    assert_eq!(
        resolve_count.load(Ordering::SeqCst),
        1,
        "explicit dispatch uncertainty must never trigger a second data-plane attempt"
    );

    registry_handle.abort();
    bad_handle.abort();
    live_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_retries_transient_resolve_5xx() {
    let (live_url, live_handle) =
        spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK }))).await;
    let resolve_count = Arc::new(AtomicUsize::new(0));
    let registry_state = RegistryState {
        stale_url: String::new(),
        live_url: live_url.clone(),
        resolve_count: resolve_count.clone(),
    };
    let (registry_url, registry_handle) = spawn_app(
        Router::new()
            .route("/_resolve/{name}", get(transient_resolve_error))
            .with_state(registry_state),
    )
    .await;

    let client = RelayAwareHttpClient::new(
        &registry_url,
        expected_contract(),
        &Default::default(),
        RelayAwareClientConfig {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .unwrap();

    let target = tokio::task::block_in_place(|| {
        client.resolve_http_target_with_deadline(Default::default())
    })
    .unwrap();
    assert_eq!(target.as_url(), live_url);
    assert_eq!(resolve_count.load(Ordering::SeqCst), 2);

    registry_handle.abort();
    live_handle.abort();
}

mod stream_body_failures {
    use super::*;
    use c2_http::stream_wire::{self, HttpStreamRecordKind, HttpStreamStatus, HttpStreamTerminal};
    use std::future::Future;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;

    async fn bounded<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("HTTP stream acceptance step timed out")
    }

    struct Peer {
        url: String,
        task: tokio::task::JoinHandle<()>,
        written: oneshot::Receiver<()>,
        end: Option<oneshot::Sender<()>>,
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    // A non-relay HTTP/1 peer needs raw TCP: Hyper would enforce a known
    // Body length before exposing the contradictory bytes to the client.
    // The end barrier follows application delivery, never elapsed time.
    async fn peer(prefix: Vec<u8>, tail: Vec<u8>, declared: Option<usize>) -> Peer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (written, received) = oneshot::channel();
        let (end, may_end) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut probe_socket, _) = bounded(listener.accept()).await.unwrap();
            let mut probe_request = Vec::new();
            while !probe_request.ends_with(b"\r\n\r\n") {
                probe_request.push(bounded(probe_socket.read_u8()).await.unwrap());
            }
            assert!(probe_request.starts_with(b"GET /_probe/grid HTTP/1.1\r\n"));
            bounded(
                probe_socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            )
            .await
            .unwrap();
            drop(probe_socket);
            let (mut socket, _) = bounded(listener.accept()).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(bounded(socket.read_u8()).await.unwrap());
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(
                request.starts_with("post /_c2/calls/call?route=grid&method=step http/1.1\r\n")
            );
            assert!(request.contains("content-length: 0\r\n"));
            assert!(request.contains(&format!("accept: {}\r\n", stream_wire::MEDIA_TYPE)));
            let framing = match declared {
                Some(length) => format!("Content-Length: {length}\r\n"),
                None => "Transfer-Encoding: chunked\r\n".into(),
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nx-c2-call-token: 0123456789abcdef0123456789abcdef\r\n{framing}Connection: close\r\n\r\n",
                stream_wire::MEDIA_TYPE,
            );
            bounded(socket.write_all(head.as_bytes())).await.unwrap();
            if declared.is_none() {
                bounded(socket.write_all(format!("{:x}\r\n", prefix.len() + 1).as_bytes()))
                    .await
                    .unwrap();
            }
            bounded(socket.write_all(&prefix)).await.unwrap();
            written.send(()).unwrap();
            bounded(may_end).await.unwrap();
            if declared.is_some() {
                bounded(socket.write_all(&tail)).await.unwrap();
                bounded(socket.shutdown()).await.unwrap();
            } else {
                // Tokio exposes SO_LINGER(0) on Unix and Windows. This is
                // an actual TCP reset after the complete item was received.
                socket.set_zero_linger().unwrap();
            }
        });
        Peer {
            url,
            task,
            written: received,
            end: Some(end),
        }
    }

    fn forwarding_test_domain(memory: u64, operations: u64) -> c2_mem::DomainBudget {
        c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: memory,
            file_spill_budget_bytes: 0,
            max_outstanding_calls: operations,
        })
    }

    fn item(bytes: &[u8]) -> Vec<u8> {
        let mut record = stream_wire::encode_item_begin(bytes.len() as u64).to_vec();
        record.extend_from_slice(&stream_wire::encode_header(
            HttpStreamRecordKind::ItemData,
            bytes.len() as u64,
        ));
        record.extend_from_slice(bytes);
        record
    }

    async fn client_for(peer: &Peer) -> (RelayAwareHttpClient, tokio::task::JoinHandle<()>) {
        let selected = route_info("grid".into(), peer.url.clone());
        let (url, task) = spawn_app(Router::new().route(
            "/_resolve/{route}",
            get(move || {
                let selected = selected.clone();
                async move { Json(vec![selected]) }
            }),
        ))
        .await;
        let client = RelayAwareHttpClient::new(
            &url,
            expected_contract(),
            &Default::default(),
            RelayAwareClientConfig::default(),
        )
        .unwrap()
        .with_http_only();
        acquire_http(&client);
        (client, task)
    }

    // Requirement 9b4.4: a real reset in ITEM_DATA preserves the delivered
    // owner, refunds the partial item and slot, and is dispatch-uncertain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn body_reset_mid_record_keeps_item_and_refunds_b() {
        let mut prefix = item(b"kept");
        prefix.extend_from_slice(&stream_wire::encode_item_begin(8));
        prefix.extend_from_slice(&stream_wire::encode_header(
            HttpStreamRecordKind::ItemData,
            8,
        ));
        prefix.extend_from_slice(b"par");
        let mut peer = peer(prefix, Vec::new(), None).await;
        let (client, registry) = client_for(&peer).await;
        let retention = forwarding_test_domain(64, 1);
        let budget = retention.clone();
        let control =
            HttpCallControl::new(|| Ok(()), || Ok(())).with_payload_budget(budget.clone(), None);
        let mut stream = bounded(client.stream_controlled_async(
            "step",
            Arc::new(Vec::<u8>::new()),
            budget.try_reserve_memory(1).unwrap(),
            Box::new(retention.reserve_operation().unwrap()),
            HttpStreamCancellation::new(),
            &control,
            &CallMetadata::empty(),
        ))
        .await
        .unwrap();
        bounded(&mut peer.written).await.unwrap();
        let kept = bounded(stream.recv()).await.unwrap().unwrap();
        assert_eq!(kept.as_ref(), b"kept");
        bounded(async {
            while budget.snapshot().memory.used_bytes != 12 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(retention.snapshot().operations.used_operations, 1);
        peer.end.take().unwrap().send(()).unwrap();
        bounded(&mut peer.task).await.unwrap();
        let error = bounded(stream.recv()).await.unwrap_err();
        assert!(
            matches!(&error, HttpError::Transport(message) if message.contains("HTTP stream body read failed")),
            "{error:?}"
        );
        let terminal = bounded(stream.completion()).await.unwrap_err();
        assert!(matches!(terminal, HttpError::Transport(_)), "{terminal:?}");
        assert_eq!(kept.as_ref(), b"kept");
        assert_eq!(budget.snapshot().memory.used_bytes, 4);
        assert_eq!(retention.snapshot().operations.used_operations, 0);
        drop(kept);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        registry.abort();
    }

    // Requirement 9b4.3(a), streaming RPC design section 8: an already
    // obtained terminal cannot be replaced by a later EOF, even when the
    // HTTP Content-Length promises more bytes after the complete CALL_END.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_success_survives_short_http_body() {
        let prefix = item(b"kept");
        let tail = stream_wire::encode_terminal(&HttpStreamTerminal {
            status: HttpStreamStatus::Success,
            complete_items: Some(1),
            error: None,
        })
        .unwrap();
        let declared = prefix.len() + tail.len() + 1;
        let mut peer = peer(prefix, tail, Some(declared)).await;
        let (client, registry) = client_for(&peer).await;
        let retention = forwarding_test_domain(64, 1);
        let budget = retention.clone();
        let control =
            HttpCallControl::new(|| Ok(()), || Ok(())).with_payload_budget(budget.clone(), None);
        let mut stream = bounded(client.stream_controlled_async(
            "step",
            Arc::new(Vec::<u8>::new()),
            budget.try_reserve_memory(1).unwrap(),
            Box::new(retention.reserve_operation().unwrap()),
            HttpStreamCancellation::new(),
            &control,
            &CallMetadata::empty(),
        ))
        .await
        .unwrap();
        bounded(&mut peer.written).await.unwrap();
        let kept = bounded(stream.recv()).await.unwrap().unwrap();
        assert_eq!(kept.as_ref(), b"kept");
        peer.end.take().unwrap().send(()).unwrap();
        bounded(&mut peer.task).await.unwrap();
        let terminal = bounded(stream.completion()).await.unwrap();
        assert_eq!(terminal.status, HttpStreamStatus::Success);
        assert_eq!(terminal.complete_items, Some(1));
        assert!(terminal.error.is_none());
        assert!(bounded(stream.recv()).await.unwrap().is_none());
        assert_eq!(kept.as_ref(), b"kept");
        assert_eq!(budget.snapshot().memory.used_bytes, 4);
        assert_eq!(retention.snapshot().operations.used_operations, 0);
        drop(kept);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        registry.abort();
    }

    async fn truncated_response_is_dispatch_uncertain(truncate_item: bool) {
        let prefix = item(b"kept");
        let mut tail = if truncate_item {
            item(b"partial!")
        } else {
            Vec::new()
        };
        tail.extend_from_slice(
            &stream_wire::encode_terminal(&HttpStreamTerminal {
                status: HttpStreamStatus::Success,
                complete_items: Some(if truncate_item { 2 } else { 1 }),
                error: None,
            })
            .unwrap(),
        );
        let cut = if truncate_item {
            // Three of eight ITEM_DATA bytes fit in the declared body.
            stream_wire::encode_item_begin(8).len() + stream_wire::RECORD_HEADER_LEN + 3
        } else {
            // Only three bytes of the CALL_END status/count payload fit.
            stream_wire::RECORD_HEADER_LEN + 3
        };
        let declared = prefix.len() + cut;
        assert!(declared < prefix.len() + tail.len());
        let mut peer = peer(prefix, tail, Some(declared)).await;
        let (client, registry) = client_for(&peer).await;
        let retention = forwarding_test_domain(64, 1);
        let budget = retention.clone();
        let control =
            HttpCallControl::new(|| Ok(()), || Ok(())).with_payload_budget(budget.clone(), None);
        let mut stream = bounded(client.stream_controlled_async(
            "step",
            Arc::new(Vec::<u8>::new()),
            budget.try_reserve_memory(1).unwrap(),
            Box::new(retention.reserve_operation().unwrap()),
            HttpStreamCancellation::new(),
            &control,
            &CallMetadata::empty(),
        ))
        .await
        .unwrap();
        bounded(&mut peer.written).await.unwrap();
        let kept = bounded(stream.recv()).await.unwrap().unwrap();
        assert_eq!(kept.as_ref(), b"kept");
        peer.end.take().unwrap().send(()).unwrap();
        bounded(&mut peer.task).await.unwrap();
        let error = bounded(stream.recv()).await.unwrap_err();
        let terminal = bounded(stream.completion()).await.unwrap_err();
        assert_eq!(kept.as_ref(), b"kept");
        assert_eq!(budget.snapshot().memory.used_bytes, 4);
        assert_eq!(retention.snapshot().operations.used_operations, 0);
        drop(kept);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        registry.abort();
        let expected = if truncate_item {
            "HTTP stream ended mid ITEM_DATA"
        } else {
            "HTTP stream ended mid terminal"
        };
        for outcome in [&error, &terminal] {
            assert!(
                matches!(outcome, HttpError::Transport(message) if message.contains(expected)),
                "expected a peer end inside the record: {outcome:?}"
            );
        }
    }

    // Requirement 9b4.3(b): a too-small Content-Length truncates ITEM_DATA
    // before CALL_END. As in ipc-handshake.md's Server streams rule, a peer
    // end without CALL_END is dispatch-uncertain; earlier items stay valid.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn short_content_length_mid_item_is_dispatch_uncertain() {
        truncated_response_is_dispatch_uncertain(true).await;
    }

    // Requirement 9b4.3(b): a too-small Content-Length truncates CALL_END,
    // so no complete terminal is available. Treat the end as peer end,
    // matching the same IPC rule, and retain the earlier complete item.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn short_content_length_mid_call_end_is_dispatch_uncertain() {
        truncated_response_is_dispatch_uncertain(false).await;
    }
}
