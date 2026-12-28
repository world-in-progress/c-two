use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use c2_config::LocalEndpointContext;
use c2_server::{
    ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, ResponsePool, RouteBuildSpec,
    SchedulerLimits, Server, ServerIdentity, ServerIpcConfig,
};

struct RelayProcess(Child);

impl Drop for RelayProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_relay(
    root: &std::path::Path,
    options: &[&str],
) -> (RelayProcess, String, std::thread::JoinHandle<()>) {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin("c4"));
    for (key, _) in std::env::vars() {
        if key.starts_with("C2_") {
            command.env_remove(key);
        }
    }
    command
        .env("C2_ENV_FILE", "")
        .args(["relay", "--bind", "127.0.0.1:0"])
        .args(options)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(root.join("c4.stderr.log")).unwrap());
    #[cfg(unix)]
    command.arg("--ipc-root").arg(root);
    let mut relay = RelayProcess(command.spawn().unwrap());
    let stdout = relay.0.stdout.take().unwrap();
    let (announced, announcement) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some(url) = line.strip_prefix("C-Two relay listening at ") {
                let _ = announced.send(url.to_owned());
            }
        }
    });
    let url = announcement.recv_timeout(Duration::from_secs(10)).unwrap();
    (relay, url, reader)
}

#[test]
fn relay_ephemeral_bind_reports_a_reachable_actual_address() {
    let root = tempfile::tempdir().unwrap();
    let (relay, url, reader) = start_relay(root.path(), &[]);
    let address: SocketAddr = url.strip_prefix("http://").unwrap().parse().unwrap();
    assert!(address.ip().is_loopback(), "{url}");
    assert_ne!(address.port(), 0, "{url}");
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(10)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    drop(relay);
    reader.join().unwrap();
}

struct Echo;

impl CrmCallback for Echo {
    fn invoke_recycled(
        &self,
        _: &str,
        _: u16,
        payload: c2_server::RecycledBytes,
        _: Arc<ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        Ok(ResponseMeta::Inline(payload.into_vec()))
    }
}

async fn start_host(
    context: &LocalEndpointContext,
    address: &str,
) -> (Arc<Server>, tokio::task::JoinHandle<()>) {
    let server = Arc::new(
        Server::new_with_identity_and_endpoint(
            context.endpoint(address).unwrap(),
            ServerIpcConfig::default(),
            ServerIdentity {
                server_id: "grid-server".into(),
                server_instance_id: "grid-instance".into(),
            },
        )
        .unwrap(),
    );
    let route = server
        .build_route(
            RouteBuildSpec {
                name: "grid".into(),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: "0123456789abcdef".repeat(4),
                signature_hash: "abcdef0123456789".repeat(4),
                method_names: vec!["ping".into()],
                access_map: Default::default(),
                concurrency_mode: ConcurrencyMode::ReadParallel,
                limits: SchedulerLimits::default(),
            },
            Arc::new(Echo),
        )
        .unwrap();
    let pending = server.reserve_route(route).await.unwrap();
    server.commit_reserved_route(pending).await.unwrap();
    let running = server.clone();
    let task = tokio::spawn(async move { running.run().await.unwrap() });
    server
        .wait_until_ready(Duration::from_secs(5))
        .await
        .unwrap();
    (server, task)
}

async fn grid_is_registered(client: &reqwest::Client, url: &str) -> bool {
    let reply: serde_json::Value = client
        .get(format!("{url}/_routes"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    reply["routes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|route| route["name"] == "grid")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_registration_respects_readiness_with_early_and_late_hosts() {
    let tls = c2_http::relay_tls_config(&c2_config::RelayTlsTrust::SystemDefault).unwrap();
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for (index, early) in [true, false].into_iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let context = LocalEndpointContext::with_unix_root(root.path()).unwrap();
        #[cfg(windows)]
        let context = LocalEndpointContext::default_for_platform().unwrap();
        let address = format!("ipc://c4-upstream-{}-{index}", std::process::id());
        let mut host = if early {
            Some(start_host(&context, &address).await)
        } else {
            None
        };
        let spec = format!("grid=grid-server@{address}");
        let (relay, url, reader) =
            tokio::task::block_in_place(|| start_relay(root.path(), &["--upstream", &spec]));
        assert_eq!(grid_is_registered(&client, &url).await, early);
        if !early {
            host = Some(start_host(&context, &address).await);
            tokio::time::timeout(Duration::from_secs(8), async {
                while !grid_is_registered(&client, &url).await {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("late Host was never registered");
        }
        drop(relay);
        reader.join().unwrap();
        let (host, task) = host.unwrap();
        host.shutdown_and_wait(Duration::from_secs(5))
            .await
            .unwrap();
        task.await.unwrap();
    }
}
