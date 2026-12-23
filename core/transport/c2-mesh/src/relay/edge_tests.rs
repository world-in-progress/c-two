use std::path::PathBuf;
use std::time::Duration;

use crate::relay::RelayConfig;
use c2_config::{LocalEndpointContext, RelayTlsTrust, ResolvedRelayClientConfig};
use http::StatusCode;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use reqwest::{Client, Version};

use super::RelayServer;

const WAIT: Duration = Duration::from_secs(5);

fn start(config: RelayConfig) -> RelayServer {
    RelayServer::start_resolved(
        config,
        LocalEndpointContext::default_for_platform().unwrap(),
    )
    .unwrap()
}

fn client(trust: RelayTlsTrust) -> Client {
    c2_http::relay_client_builder(&ResolvedRelayClientConfig {
        tls_trust: trust,
        ..Default::default()
    })
    .unwrap()
    .timeout(WAIT)
    .build()
    .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn edge_config(edge_bind: &str) -> RelayConfig {
    RelayConfig {
        bind: "127.0.0.1:0".into(),
        edge_bind: Some(edge_bind.into()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    }
}

fn health(url: &str, trust: RelayTlsTrust) -> Result<reqwest::Response, reqwest::Error> {
    runtime().block_on(async { client(trust).get(format!("{url}/health")).send().await })
}

#[test]
fn public_edge_defaults_to_tls_and_persists_the_leaf_fingerprint() {
    let wildcard = edge_config("0.0.0.0:0");
    assert_eq!(
        wildcard.edge_tls_mode().unwrap(),
        Some(super::RelayEdgeTlsMode::AutoSelfSigned)
    );
    assert!(
        wildcard
            .effective_advertise_url()
            .starts_with("https://127.0.0.1:")
    );
    let root = tempfile::tempdir().unwrap();
    let state_dir = root.path().join("relay-state");
    let config = RelayConfig {
        state_dir: Some(state_dir.clone()),
        tls_auto: true,
        ..edge_config("127.0.0.1:0")
    };
    let mut first = start(config.clone());
    let pin = first.edge_cert_sha256().unwrap();
    assert!(state_dir.join("edge-cert.pem").is_file());
    assert!(state_dir.join("edge-key.pem").is_file());
    assert!(first.advertise_url().starts_with("https://127.0.0.1:"));
    assert_eq!(
        health(&first.advertise_url(), RelayTlsTrust::CertSha256(pin))
            .unwrap()
            .version(),
        Version::HTTP_2,
    );
    first.stop().unwrap();

    let mut restarted = start(config);
    assert_eq!(restarted.edge_cert_sha256(), Some(pin));
    let mut wrong = pin;
    wrong[0] ^= 1;
    assert!(
        health(&restarted.advertise_url(), RelayTlsTrust::CertSha256(wrong))
            .unwrap_err()
            .is_connect()
    );
    restarted.stop().unwrap();

    let mut plaintext = start(RelayConfig {
        insecure_plaintext: true,
        ..edge_config("127.0.0.1:0")
    });
    assert_eq!(plaintext.edge_cert_sha256(), None);
    let response = health(&plaintext.advertise_url(), RelayTlsTrust::SystemDefault).unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_11);
    plaintext.stop().unwrap();
}

fn write_signed_identity(dir: &std::path::Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let cert_path = dir.join("chain.pem");
    let key_path = dir.join("key.pem");
    let ca_path = dir.join("root.pem");
    std::fs::write(&cert_path, leaf.pem() + &root.pem()).unwrap();
    std::fs::write(&key_path, key.serialize_pem()).unwrap();
    std::fs::write(&ca_path, root.pem()).unwrap();
    (cert_path, key_path, ca_path)
}

#[test]
fn explicit_edge_certificate_supports_ca_and_der_pin_with_h2_and_http1() {
    let root = tempfile::tempdir().unwrap();
    let (cert, key, ca) = write_signed_identity(root.path());
    let mut relay = start(RelayConfig {
        tls_cert: Some(cert),
        tls_key: Some(key),
        ..edge_config("127.0.0.1:0")
    });
    for trust in [
        RelayTlsTrust::CustomCaCert(ca),
        RelayTlsTrust::CertSha256(relay.edge_cert_sha256().unwrap()),
    ] {
        let response = health(&relay.advertise_url(), trust).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), Version::HTTP_2);
    }
    runtime().block_on(async {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let pin = RelayTlsTrust::CertSha256(relay.edge_cert_sha256().unwrap());
        let mut config = c2_http::relay_tls_config(&pin).unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = tokio::net::TcpStream::connect(relay.edge_local_addr().unwrap())
            .await
            .unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("127.0.0.1".try_into().unwrap(), tcp)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
        tls.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(WAIT, tls.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 "));
    });
    relay.stop().unwrap();
}

#[test]
fn plaintext_listeners_accept_h2_prior_knowledge() {
    let mut relay = start(edge_config("127.0.0.1:0"));
    runtime().block_on(async {
        let client = crate::test_http::client_builder()
            .no_proxy()
            .timeout(WAIT)
            .http2_prior_knowledge()
            .build()
            .unwrap();
        for url in [
            format!("http://{}", relay.local_addr()),
            relay.advertise_url(),
        ] {
            let response = client.get(format!("{url}/health")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.version(), Version::HTTP_2);
        }
    });
    relay.stop().unwrap();
}

#[test]
fn loopback_edge_omits_local_control_and_ipc_discovery() {
    use super::state::RegisterCommitResult;
    use super::test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH};

    const TEST_CRM_NS: &str = "test.relay";
    const TEST_CRM_NAME: &str = "Grid";
    const TEST_CRM_VER: &str = "1.0.0";

    let mut relay = start(edge_config("127.0.0.1:0"));
    let state = relay.state_for_test();
    assert!(matches!(
        test_commit_registration!(
            state,
            "grid".into(),
            "grid".into(),
            "test-instance".into(),
            "ipc://grid".into(),
            TEST_CRM_NS.into(),
            TEST_CRM_NAME.into(),
            TEST_CRM_VER.into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            1024,
            "test-route-uid".into(),
            None,
        ),
        RegisterCommitResult::Registered { .. }
    ));
    let edge = relay.advertise_url();
    let local = format!("http://{}", relay.local_addr());
    runtime().block_on(async {
        let client = client(RelayTlsTrust::SystemDefault);
        for (method, path) in [
            (reqwest::Method::POST, "/_register"),
            (reqwest::Method::POST, "/_unregister"),
            (reqwest::Method::POST, "/_admin/unregister"),
            (reqwest::Method::POST, "/_admin/force-leave"),
            (reqwest::Method::GET, "/_peers"),
            (reqwest::Method::GET, "/_mesh"),
            (reqwest::Method::GET, "/_routes"),
            (reqwest::Method::POST, "/_peer/join"),
        ] {
            let response = client.request(method, format!("{edge}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        let routes = client.get(format!("{local}/_routes")).send().await.unwrap();
        assert_eq!(routes.status(), StatusCode::OK);
        let mesh = client.get(format!("{local}/_mesh"))
            .send().await.unwrap().error_for_status().unwrap();
        assert_eq!(mesh.json::<c2_http::MeshDiagnostics>().await.unwrap(), c2_http::MeshDiagnostics::default());
        for (base, expected) in [
            (&local, serde_json::json!({"status": "ok", "routes": ["grid"]})),
            (&edge, serde_json::json!({"status": "ok"})),
        ] {
            let response: serde_json::Value = client.get(format!("{base}/health"))
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert_eq!(response, expected);
        }
        let path = format!("/_resolve?route=grid&crm_ns={TEST_CRM_NS}&crm_name={TEST_CRM_NAME}&crm_ver={TEST_CRM_VER}&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}");
        for (base, expose) in [(local, true), (edge, false)] {
            let response = client.get(format!("{base}{path}"))
                .header(c2_http::client::LOCAL_ENDPOINT_NAMESPACE_HEADER, state.endpoint_context().namespace_id())
                .send().await.unwrap().error_for_status().unwrap();
            let routes: Vec<c2_http::client::RelayRouteInfo> = response.json().await.unwrap();
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].relay_url.as_deref(), expose.then_some(base.as_str()));
            assert_eq!(routes[0].proxy_via_anchor, !expose);
            assert_eq!(routes[0].ipc_address.as_deref(), expose.then_some("ipc://grid"));
            assert_eq!(routes[0].server_id.as_deref(), expose.then_some("grid"));
            assert_eq!(routes[0].server_instance_id.as_deref(), expose.then_some("test-instance"));
        }
    });
    relay.stop().unwrap();
}

const EDGE_IDLE: Duration = Duration::from_millis(250);
const HEALTH_REQUEST: &[u8] = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

async fn wait_for_close(mut stream: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    if let Err(error) = tokio::time::timeout(WAIT, stream.read_to_end(&mut bytes))
        .await
        .unwrap()
    {
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ),
            "{error}"
        );
    }
    bytes
}

#[test]
fn silent_edge_connections_limit_accepts_without_using_local_control_slots() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut relay = start(RelayConfig {
        edge_max_connections: 4,
        edge_idle_timeout: EDGE_IDLE,
        ..edge_config("127.0.0.1:0")
    });
    runtime().block_on(async {
        let edge = relay.edge_local_addr().unwrap();
        let mut slots = Vec::new();
        for _ in 0..4 {
            slots.push(tokio::net::TcpStream::connect(edge).await.unwrap());
        }
        let mut queued = tokio::net::TcpStream::connect(edge).await.unwrap();
        queued.write_all(HEALTH_REQUEST).await.unwrap();
        let mut first = [0];
        assert!(
            tokio::time::timeout(EDGE_IDLE / 4, queued.read(&mut first))
                .await
                .is_err()
        );

        let local_url = format!("http://{}/health", relay.local_addr());
        let http = client(RelayTlsTrust::SystemDefault);
        let local = tokio::time::timeout(EDGE_IDLE / 2, http.get(local_url).send())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(local.status(), StatusCode::OK);

        let silent = futures::future::join_all(slots.into_iter().map(wait_for_close));
        let (silent, recovered) = tokio::join!(silent, wait_for_close(queued));
        assert!(silent.iter().all(Vec::is_empty));
        // The queued connection got a slot and then closed on HTTP/1.1
        // keep-alive idle while the client still held the socket open.
        assert!(recovered.starts_with(b"HTTP/1.1 200 "));
    });
    relay.stop().unwrap();
}

#[test]
fn edge_tls_and_h2_handshakes_close_stalled_connections() {
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let mut relay = start(RelayConfig {
        tls_auto: true,
        state_dir: Some(dir.path().join("state")),
        edge_idle_timeout: EDGE_IDLE,
        ..edge_config("127.0.0.1:0")
    });
    runtime().block_on(async {
        let addr = relay.edge_local_addr().unwrap();
        let silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert!(wait_for_close(silent).await.is_empty());

        let trust = RelayTlsTrust::CertSha256(relay.edge_cert_sha256().unwrap());
        let mut config = c2_http::relay_tls_config(&trust).unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("127.0.0.1".try_into().unwrap(), tcp)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        wait_for_close(tls).await;
    });
    relay.stop().unwrap();
}

#[test]
fn edge_h2_caps_active_streams_and_retires_the_idle_connection() {
    let mut relay = start(RelayConfig {
        edge_max_concurrent_streams: 1,
        edge_idle_timeout: EDGE_IDLE,
        request_body_idle_timeout: EDGE_IDLE,
        ..edge_config("127.0.0.1:0")
    });
    use super::test_support::{TEST_ABI_HASH, TEST_SIGNATURE_HASH};

    // The recover request waits for its body only after the route and
    // contract pass precheck. No Host is needed before that point.
    test_commit_registration!(
        &relay.state_for_test(),
        "grid".into(),
        "server-grid".into(),
        "grid-instance".into(),
        "ipc://grid".into(),
        "test.echo".into(),
        "Echo".into(),
        "0.1.0".into(),
        TEST_ABI_HASH.into(),
        TEST_SIGNATURE_HASH.into(),
        1024,
        "grid-uid".into(),
        None,
    );
    runtime().block_on(async {
        let edge = relay.edge_local_addr().unwrap();
        let tcp = tokio::net::TcpStream::connect(edge).await.unwrap();
        let (mut send, conn) = h2::client::handshake(tcp).await.unwrap();
        let conn = tokio::spawn(conn);
        let health = || {
            http::Request::get(format!("http://{edge}/health"))
                .body(())
                .unwrap()
        };

        let (ready, _) = send.send_request(health(), true).unwrap();
        assert_eq!(ready.await.unwrap().status(), StatusCode::OK);
        assert_eq!(send.current_max_send_streams(), 1);

        let request = http::Request::post(format!(
            "http://{edge}/_c2/calls/recover?route=grid&method=ping"
        ))
        .header("x-c2-call-id", "test")
        .header("x-c2-expected-crm-ns", "test.echo")
        .header("x-c2-expected-crm-name", "Echo")
        .header("x-c2-expected-crm-ver", "0.1.0")
        .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
        .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
        .body(())
        .unwrap();
        send = send.ready().await.unwrap();
        let (stalled, upload) = send.send_request(request, false).unwrap();
        let mut queued = Box::pin(async {
            std::future::poll_fn(|cx| send.poll_ready(cx))
                .await
                .unwrap();
            send.send_request(health(), true).unwrap().0.await
        });
        assert!(
            tokio::time::timeout(EDGE_IDLE / 4, &mut queued)
                .await
                .is_err()
        );
        assert_eq!(
            tokio::time::timeout(WAIT, stalled)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::REQUEST_TIMEOUT
        );
        drop(upload);
        assert_eq!(
            tokio::time::timeout(WAIT, queued)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::OK
        );

        tokio::time::timeout(WAIT, conn)
            .await
            .expect("idle h2 edge must send GOAWAY")
            .unwrap()
            .unwrap();
        drop(send);
    });
    relay.stop().unwrap();
}
