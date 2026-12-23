//! Exercise loss of a peer without a leave or QUIC CONNECTION_CLOSE.
use std::{
    io::{BufRead, BufReader},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use c2_config::LocalEndpointContext;
use c2_http::{
    MeshDiagnostics, PeerConnectionDiagnostics, PeerConnectionLane, PeerConnectionSide,
    PeerPathKind,
};
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, ResponsePool, RouteBuildSpec,
    SchedulerLimits, Server, ServerIdentity, ServerIpcConfig,
};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(10);
const REJOIN_WAIT: Duration = Duration::from_secs(5);
const ABI: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SIGNATURE: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const TOKEN: &str = "mesh-rejoin-test-bridge-token";

struct Process {
    child: Child,
    lines: mpsc::Receiver<String>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Process {
    fn start(root: &Path, name: &str, args: &[&str]) -> Self {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("c4"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("C2_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .env("C2_ENV_FILE", "")
            .env("C2_TEST_MESH_LOOPBACK", "1")
            .env("RUST_LOG", "warn")
            .args(args)
            .args(["--bind", "127.0.0.1:0", "--state-dir"])
            .arg(root.join(name))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("C-Two relay ") || line.starts_with("--bridge ") {
                    let _ = tx.send(line);
                }
            }
        });
        Self {
            child,
            lines,
            reader: Some(reader),
        }
    }

    fn announcement(&self, prefix: &str) -> String {
        let start = Instant::now();
        loop {
            let line = self
                .lines
                .recv_timeout(WAIT.saturating_sub(start.elapsed()))
                .expect("c4 did not announce readiness");
            if let Some(value) = line.strip_prefix(prefix) {
                return value.trim_matches('\'').to_owned();
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reader.take().unwrap().join().unwrap();
    }
}

struct Echo {
    calls: AtomicUsize,
    held: Notify,
    release: Mutex<mpsc::Receiver<()>>,
}

impl CrmCallback for Echo {
    fn invoke(
        &self,
        _: &str,
        _: u16,
        input: Vec<u8>,
        _: Arc<ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if input == b"hold" {
            self.held.notify_one();
            let _ = self.release.lock().unwrap().recv();
        }
        Ok(ResponseMeta::Inline(input))
    }
}

fn contract(request: RequestBuilder) -> RequestBuilder {
    request
        .header("x-c2-expected-crm-ns", "test.echo")
        .header("x-c2-expected-crm-name", "Echo")
        .header("x-c2-expected-crm-ver", "0.1.0")
        .header("x-c2-expected-abi-hash", ABI)
        .header("x-c2-expected-signature-hash", SIGNATURE)
}

async fn peer(http: &Client, url: &str) -> Value {
    http.get(format!("{url}/_peers"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Vec<Value>>()
        .await
        .unwrap()
        .pop()
        .unwrap_or_default()
}

async fn loopback_mesh_socket(http: &Client, url: &str) -> SocketAddr {
    let mesh = http
        .get(format!("{url}/_mesh"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<MeshDiagnostics>()
        .await
        .unwrap();
    assert!(mesh.enabled);
    assert!(!mesh.portmapper_enabled);
    let [socket] = mesh.bound_sockets.as_slice() else {
        panic!(
            "expected one loopback mesh socket, got {:?}",
            mesh.bound_sockets
        );
    };
    let socket: SocketAddr = socket.parse().unwrap();
    assert_eq!(socket.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(socket.port(), 0);
    socket
}

fn port(view: &Value) -> Option<u16> {
    view["address"]["iroh"]["direct_addrs"][0]
        .as_str()?
        .parse::<SocketAddr>()
        .ok()
        .map(|a| a.port())
}

async fn probe_and_call(
    http: &Client,
    url: &str,
    old_port: Option<u16>,
    payload: &'static str,
) -> u16 {
    // Poll local membership and route discovery only. A failed first remote
    // probe or call must fail the regression instead of being hidden by polling.
    let resolve = format!(
        "{url}/_resolve?route=grid&crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={ABI}&signature_hash={SIGNATURE}"
    );
    let port = loop {
        let view = peer(http, url).await;
        if let Some(port) = port(&view)
            && view["relay_id"] == "relay-b"
            && view["status"] == "Alive"
            && Some(port) != old_port
            && http.get(&resolve).send().await.unwrap().status() == 200
        {
            break port;
        }
        sleep(Duration::from_millis(20)).await;
    };
    let probe = contract(http.get(format!("{url}/_probe?route=grid")))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), 200);
    let response = contract(http.post(format!("{url}/_c2/calls/call?route=grid&method=echo")))
        .body(payload)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(response.bytes().await.unwrap().as_ref(), payload.as_bytes());
    port
}

async fn wait_for_direct_lanes(http: &Client, url: &str) {
    loop {
        let view = peer(http, url).await;
        if let Some(connections) = view.get("connections") {
            let connections: Vec<PeerConnectionDiagnostics> =
                serde_json::from_value(connections.clone()).unwrap();
            let both_direct = [PeerConnectionLane::Control, PeerConnectionLane::Data]
                .into_iter()
                .all(|lane| {
                    connections.iter().any(|conn| {
                        conn.lane == lane
                            && conn.side == PeerConnectionSide::Initiator
                            && conn.selected_path().is_some_and(|path| {
                                matches!(
                                    path.kind,
                                    PeerPathKind::DirectIpv4 | PeerPathKind::DirectIpv6
                                )
                            })
                    })
                });
            if both_direct && connections.iter().all(|conn| conn.selected_path().is_some()) {
                return;
            }
        }
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn same_identity_after_hard_kill_replaces_both_direct_lanes() {
    let files = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let ipc = tempfile::Builder::new()
        .prefix("c4")
        .tempdir_in("/tmp")
        .unwrap();
    #[cfg(unix)]
    let context = LocalEndpointContext::with_unix_root(ipc.path()).unwrap();
    #[cfg(windows)]
    let context = LocalEndpointContext::default_for_platform().unwrap();
    let address = format!("ipc://rejoin-{}", std::process::id());
    let host = Arc::new(
        Server::new_with_identity_and_endpoint(
            context.endpoint(&address).unwrap(),
            ServerIpcConfig::default(),
            ServerIdentity {
                server_id: "origin".into(),
                server_instance_id: "origin-1".into(),
            },
        )
        .unwrap(),
    );
    let (release, held) = mpsc::channel();
    let echo = Arc::new(Echo {
        calls: AtomicUsize::new(0),
        held: Notify::new(),
        release: Mutex::new(held),
    });
    let route = host
        .build_route(
            RouteBuildSpec {
                name: "grid".into(),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: ABI.into(),
                signature_hash: SIGNATURE.into(),
                method_names: vec!["echo".into()],
                access_map: Default::default(),
                concurrency_mode: ConcurrencyMode::Parallel,
                limits: SchedulerLimits::default(),
            },
            echo.clone(),
        )
        .unwrap();
    let reservation = host.reserve_route(route).await.unwrap();
    host.commit_reserved_route(reservation).await.unwrap();
    host.begin_start_attempt().unwrap();
    let server = tokio::spawn({
        let host = host.clone();
        async move { host.run().await }
    });
    host.wait_until_responsive(WAIT).await.unwrap();

    let bridge = Process::start(
        files.path(),
        "bridge",
        &["bridge", "--quic-bind", "off", "--token", TOKEN],
    );
    let bridge_url = bridge.announcement("--bridge ");
    let start = |id: &str, seed: Option<&str>| {
        let upstream = format!("grid=origin@{address}");
        let mut args = vec![
            "relay",
            "--relay-id",
            id,
            "--bridge",
            &bridge_url,
            "--disable-portmapper",
            "--bridge-token",
            TOKEN,
            "--cluster-secret",
            "test-rejoin-same-identity-0123456789abcdef",
        ];
        #[cfg(unix)]
        args.extend(["--ipc-root", ipc.path().to_str().unwrap()]);
        if let Some(seed) = seed {
            args.extend(["--seeds", seed, "--upstream", &upstream]);
        }
        let child = Process::start(files.path(), id, &args);
        let url = child.announcement("C-Two relay listening at ");
        let identity = child.announcement("C-Two relay mesh seed ");
        (child, url, identity)
    };
    let (a, url, seed) = start("relay-a", None);
    let (mut b, b_url, identity) = start("relay-b", Some(&seed));
    let tls = c2_http::relay_tls_config(&c2_config::RelayTlsTrust::SystemDefault).unwrap();
    let http = Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .build()
        .unwrap();
    loopback_mesh_socket(&http, &url).await;
    let old_socket = loopback_mesh_socket(&http, &b_url).await;
    let old_port = timeout(Duration::from_secs(20), async {
        let port = probe_and_call(&http, &url, None, "before").await;
        wait_for_direct_lanes(&http, &url).await;
        port
    })
    .await
    .expect("failed to warm up both direct lanes");
    assert_eq!(old_port, old_socket.port());
    let instance_id = async |b_url: &str| {
        let snapshot: Value = http
            .get(format!("{b_url}/_peer/sync"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = snapshot["sender_instance_id"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        id.to_owned()
    };
    let old_instance = instance_id(&b_url).await;
    let request =
        contract(http.post(format!("{url}/_c2/calls/call?route=grid&method=echo"))).body("hold");
    let pending = tokio::spawn(async move {
        let response = request.send().await.unwrap();
        let status = response.status();
        let error = response.json::<Value>().await.unwrap();
        (status, error, Instant::now())
    });
    timeout(WAIT, echo.held.notified())
        .await
        .expect("call did not reach the Host through relay-b");
    assert!(!pending.is_finished());

    // SIGKILL on Unix, TerminateProcess on Windows. Keep the Host and the key.
    let started = Instant::now();
    b.child.kill().unwrap();
    assert!(!b.child.wait().unwrap().success());
    drop(b);
    let (b, b_url, restarted) = start("relay-b", Some(&seed));
    assert_eq!(identity, restarted);
    let failed = async {
        let (status, error, ended) = pending.await.unwrap();
        assert_eq!(status, 502, "{error}");
        assert_eq!(
            error["details"]["dispatch_phase"], "dispatch_uncertain",
            "{error}"
        );
        assert!(ended >= started, "held call ended before the kill");
        eprintln!(
            "held mesh call failed in {:?}",
            ended.duration_since(started)
        );
    };
    let recovered = async {
        probe_and_call(&http, &url, Some(old_port), "after").await;
        eprintln!(
            "fresh mesh probe and RPC recovered in {:?}",
            started.elapsed()
        );
    };
    timeout(REJOIN_WAIT.saturating_sub(started.elapsed()), async {
        tokio::join!(failed, recovered)
    })
    .await
    .expect("held call and fresh RPC did not settle within 5 seconds of the kill");
    assert!(started.elapsed() < REJOIN_WAIT);
    loopback_mesh_socket(&http, &b_url).await;
    assert_ne!(old_instance, instance_id(&b_url).await);
    assert_eq!(echo.calls.load(Ordering::SeqCst), 3);
    timeout(WAIT, wait_for_direct_lanes(&http, &url))
        .await
        .expect("control and data did not select direct paths");
    release.send(()).unwrap();
    drop((b, a, bridge));
    host.shutdown_and_wait(WAIT).await.unwrap();
    server.await.unwrap().unwrap();
}
