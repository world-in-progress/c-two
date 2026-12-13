//! Exercise loss of a peer without a leave or QUIC CONNECTION_CLOSE.
use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use c2_config::LocalEndpointContext;
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, ResponsePool, RouteBuildSpec,
    SchedulerLimits, Server, ServerIdentity, ServerIpcConfig,
};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(10);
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

struct Echo(Arc<AtomicUsize>);

impl CrmCallback for Echo {
    fn invoke(
        &self,
        _: &str,
        _: u16,
        input: Vec<u8>,
        _: Arc<ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        self.0.fetch_add(1, Ordering::SeqCst);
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

fn port(view: &Value) -> Option<u16> {
    view["address"]["iroh"]["direct_addrs"][0]
        .as_str()?
        .parse::<SocketAddr>()
        .ok()
        .map(|a| a.port())
}

async fn exercise(http: &Client, url: &str, old_port: Option<u16>, payload: &'static str) -> u16 {
    // Poll local membership and route discovery only. A failed first remote
    // probe or call must fail the regression instead of being hidden by polling.
    let resolve = format!(
        "{url}/_resolve?route=grid&crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={ABI}&signature_hash={SIGNATURE}"
    );
    loop {
        let view = peer(http, url).await;
        if view["relay_id"] == "relay-b"
            && view["status"] == "Alive"
            && port(&view).is_some()
            && port(&view) != old_port
            && http.get(&resolve).send().await.unwrap().status() == 200
        {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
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
    loop {
        let view = peer(http, url).await;
        let connections = view["connections"].as_array().unwrap();
        if connections.iter().all(|c| !c["selected_path"].is_null())
            && ["control", "data"].iter().all(|lane| {
                connections.iter().any(|c| {
                    c["lane"] == *lane
                        && c["side"] == "initiator"
                        && matches!(
                            c["selected_path"]["kind"].as_str(),
                            Some("direct_ipv4" | "direct_ipv6")
                        )
                })
            })
        {
            return port(&view).unwrap();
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
    let calls = Arc::new(AtomicUsize::new(0));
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
                concurrency_mode: ConcurrencyMode::ReadParallel,
                limits: SchedulerLimits::default(),
            },
            Arc::new(Echo(calls.clone())),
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
    let (mut b, _, identity) = start("relay-b", Some(&seed));
    let http = Client::builder().no_proxy().build().unwrap();
    let old_port = timeout(
        Duration::from_secs(20),
        exercise(&http, &url, None, "before"),
    )
    .await
    .expect("failed to warm up both direct lanes");
    // SIGKILL on Unix, TerminateProcess on Windows. Keep the Host and the key.
    b.child.kill().unwrap();
    assert!(!b.child.wait().unwrap().success());
    drop(b);
    let started = Instant::now();
    let (b, _, restarted) = start("relay-b", Some(&seed));
    assert_eq!(identity, restarted);
    timeout(
        WAIT.saturating_sub(started.elapsed()),
        exercise(&http, &url, Some(old_port), "after"),
    )
    .await
    .expect("probe, call and direct paths did not recover in 10 seconds");
    assert!(started.elapsed() < WAIT);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    eprintln!(
        "direct mesh probe, RPC and selected paths recovered in {:?}",
        started.elapsed()
    );
    drop((b, a, bridge));
    host.shutdown_and_wait(WAIT).await.unwrap();
    server.await.unwrap().unwrap();
}
