mod support;

use c2_config::{CallMetadata, LocalEndpointContext};
use c2_contract::ExpectedRouteContract;
use c2_http::TOPIC_SUBSCRIBE_PATH;
use c2_http::client::{
    HttpCallControl, HttpError, HttpStreamCancellation, LOCAL_ENDPOINT_NAMESPACE_HEADER,
    RelayAwareHttpClient, RelayControlClient, RelayRegistration, RelayRouteInfo,
};
use parking_lot::Mutex;

fn expected_contract() -> c2_contract::ExpectedRouteContract {
    c2_contract::ExpectedRouteContract {
        route_name: "grid".to_string(),
        crm_ns: "test.ns".to_string(),
        crm_name: "Grid".to_string(),
        crm_ver: "0.1.0".to_string(),
        abi_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        signature_hash: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
            .to_string(),
    }
}

fn register(client: &RelayControlClient) -> Result<(), HttpError> {
    tokio::task::block_in_place(|| {
        client.register(RelayRegistration {
            expected: &expected_contract(),
            server_id: "server",
            server_instance_id: "instance",
            address: "ipc://server",
            max_payload_size: 1024,
        })
    })
}

#[tokio::test]
async fn each_acquisition_observes_current_relay_resolution() {
    use axum::{Router, http::StatusCode, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&requests);
    let app = Router::new().route(
        "/_resolve/{name}",
        get(move || {
            let request = observed.fetch_add(1, Ordering::SeqCst);
            async move {
                if request == 0 {
                    (StatusCode::OK, "[]")
                } else {
                    (StatusCode::CONFLICT, "current route conflict")
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = RelayControlClient::new(&url, false).unwrap();
    let expected = expected_contract();
    assert!(
        client
            .resolve_matching_async(&expected)
            .await
            .unwrap()
            .is_empty()
    );
    let second = client.resolve_matching_async(&expected).await;
    assert!(
        matches!(second, Err(HttpError::ServerError(409, _))),
        "{second:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_context_sends_only_namespace_and_legacy_sends_none() {
    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use std::sync::Arc;
    let seen = Arc::new(Mutex::new(Vec::new()));
    async fn capture(
        State(seen): State<Arc<Mutex<Vec<Option<String>>>>>,
        headers: HeaderMap,
    ) -> StatusCode {
        seen.lock().push(
            headers
                .get(LOCAL_ENDPOINT_NAMESPACE_HEADER)
                .map(|value| value.to_str().unwrap().to_owned()),
        );
        StatusCode::OK
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/_register", post(capture))
        .with_state(seen.clone());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let context = LocalEndpointContext::default_for_platform().unwrap();
    let legacy = RelayControlClient::new(&url, false).unwrap();
    register(&legacy).unwrap();
    let typed = RelayControlClient::new(&url, false)
        .unwrap()
        .with_local_endpoint_context(&context);
    register(&typed).unwrap();
    assert_eq!(
        *seen.lock(),
        vec![None, Some(context.namespace_id().to_owned())]
    );
    handle.abort();
}

#[test]
fn resolve_maps_404_status_from_real_relay_router() {
    let relay = c2_mesh::relay::RelayServer::start_resolved(
        c2_mesh::relay::RelayConfig {
            bind: "127.0.0.1:0".into(),
            ..Default::default()
        },
        LocalEndpointContext::default_for_platform().unwrap(),
    )
    .unwrap();
    let client = RelayControlClient::new(&format!("http://{}", relay.local_addr()), false).unwrap();
    let mut expected = expected_contract();
    expected.route_name = "missing/name".to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let err = match runtime.block_on(client.resolve_matching_async(&expected)) {
        Ok(_) => panic!("missing route should return a status error"),
        Err(err) => err,
    };
    match err {
        HttpError::ServerError(404, body) => {
            assert!(
                body.contains("ResourceNotFound"),
                "unexpected 404 body: {body}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_utf8_control_error_body_is_not_lossily_repaired_into_json() {
    use axum::{
        Router,
        http::StatusCode,
        routing::{get, post},
    };

    let corrupt = b"{\"version\":1,\"code\":719,\"name\":\"RouteConflict\",\"message\":\"bad \xff byte\",\"details\":{\"dispatch_phase\":\"pre_dispatch\"}}".to_vec();
    let corrupt_get = corrupt.clone();
    let corrupt_post = corrupt;
    let app = Router::new()
        .route(
            "/_resolve/{*name}",
            get(move || {
                let body = corrupt_get.clone();
                async move { (StatusCode::CONFLICT, body) }
            }),
        )
        .route(
            "/_register",
            post(move || {
                let body = corrupt_post.clone();
                async move { (StatusCode::CONFLICT, body) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = RelayControlClient::new(&format!("http://{addr}"), false).unwrap();
    let resolve_err = client
        .resolve_matching_async(&expected_contract())
        .await
        .unwrap_err();
    match resolve_err {
        HttpError::ServerError(409, body) => {
            let envelope: c2_error::C2ErrorEnvelope =
                serde_json::from_str(&body).expect("malformed control body emits 713 envelope");
            let parsed = c2_error::C2Error::from_envelope(envelope).unwrap();
            assert_eq!(parsed.code, c2_error::ErrorCode::ProtocolViolation);
            assert_eq!(
                parsed.details.get("reason").map(String::as_str),
                Some("error_body_invalid_utf8")
            );
        }
        other => panic!("unexpected resolve error: {other}"),
    }

    let post_err = register(&client).unwrap_err();
    match post_err {
        HttpError::ServerError(409, body) => {
            let envelope: c2_error::C2ErrorEnvelope = serde_json::from_str(&body).unwrap();
            let parsed = c2_error::C2Error::from_envelope(envelope).unwrap();
            assert_eq!(parsed.code, c2_error::ErrorCode::ProtocolViolation);
            assert_eq!(
                parsed.details.get("reason").map(String::as_str),
                Some("error_body_invalid_utf8")
            );
        }
        other => panic!("unexpected post error: {other}"),
    }

    server.abort();
}

#[tokio::test]
async fn topic_v2_client_requires_unique_valid_admission_and_head_headers() {
    use axum::{
        Json, Router,
        body::Body,
        http::StatusCode,
        response::Response,
        routing::{get, post},
    };
    use c2_http::http_wire::{TOPIC_ADMISSION_REQUIRED_HEADER, TOPIC_HEAD_SEQ_HEADER};
    use c2_wire::rpc::{WireLagPolicy, WireSubscribeOptions, WireTopicStart};

    let expected = ExpectedRouteContract {
        route_name: "grid".into(),
        crm_ns: "test.grid".into(),
        crm_name: "Grid".into(),
        crm_ver: "0.1.0".into(),
        abi_hash: "a".repeat(64),
        signature_hash: "b".repeat(64),
    };
    for (admission, head, reason) in [
        (&[][..], &["0"][..], "invalid_topic_admission_required"),
        (&["1", "1"], &["0"], "invalid_topic_admission_required"),
        (&["true"], &["0"], "invalid_topic_admission_required"),
        (&["1"], &[], "invalid_topic_head_seq"),
        (&["1"], &["0", "0"], "invalid_topic_head_seq"),
        (&["1"], &["+1"], "invalid_topic_head_seq"),
        (&["1"], &["18446744073709551616"], "invalid_topic_head_seq"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let route = RelayRouteInfo {
            name: expected.route_name.clone(),
            relay_url: Some(url.clone()),
            proxy_via_anchor: false,
            ipc_address: None,
            server_id: None,
            server_instance_id: None,
            crm_ns: expected.crm_ns.clone(),
            crm_name: expected.crm_name.clone(),
            crm_ver: expected.crm_ver.clone(),
            abi_hash: expected.abi_hash.clone(),
            signature_hash: expected.signature_hash.clone(),
            max_payload_size: 1024,
        };
        let app = Router::new()
            .route(
                "/_resolve/{name}",
                get(move || {
                    let route = route.clone();
                    async move { Json(vec![route]) }
                }),
            )
            .route("/_probe/{name}", get(|| async { StatusCode::OK }))
            .route(
                TOPIC_SUBSCRIBE_PATH,
                post(move || async move {
                    let mut response = Response::builder()
                        .header("content-type", c2_http::topic_wire::MEDIA_TYPE)
                        .header("x-c2-call-token", "00000000000000000000000000000001");
                    for value in admission {
                        response = response.header(TOPIC_ADMISSION_REQUIRED_HEADER, *value);
                    }
                    for value in head {
                        response = response.header(TOPIC_HEAD_SEQ_HEADER, *value);
                    }
                    response.body(Body::empty()).unwrap()
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = RelayAwareHttpClient::new(
            &url,
            expected.clone(),
            &Default::default(),
            Default::default(),
        )
        .unwrap()
        .with_http_only();
        let client = tokio::task::spawn_blocking(move || {
            client
                .resolve_http_target_with_deadline(Default::default())
                .unwrap();
            client
        })
        .await
        .unwrap();

        let result = client
            .subscribe_controlled_async(
                "frames",
                WireSubscribeOptions {
                    start: WireTopicStart::Next,
                    on_lag: WireLagPolicy::Skip,
                },
                Box::new(()),
                HttpStreamCancellation::new(),
                &HttpCallControl::new(|| Ok(()), || Ok(()))
                    .with_payload_budget(support::memory_only_budget(0), None),
                &CallMetadata::empty(),
            )
            .await
            .map_err(|error| error.into_source());
        server.abort();
        let Err(HttpError::ServerError(200, body)) = result else {
            panic!("malformed subscription headers must fail before reading the stream");
        };
        let error = c2_error::C2Error::from_json_bytes(body.as_bytes()).unwrap();
        assert_eq!(error.code, c2_error::ErrorCode::ProtocolViolation);
        assert_eq!(error.details["reason"], reason);
    }
}
