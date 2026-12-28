//! Live server streams and topics over the authenticated relay mesh.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use crate::bridge::BridgeConfig;
use crate::relay::RelayConfig;
use c2_config::LocalEndpointContext;
use c2_contract::{ExpectedRouteContract, ValidatedContractDescriptor};
use c2_error::ErrorCode;
use c2_server::{
    AdmissionContext, AdmissionDecision, AdmissionOperation, AdmissionTransport, ConcurrencyMode,
    CrmCallback, CrmError, CrmStream, CrmStreamCallback, CrmStreamItem, ResponseMeta, ResponsePool,
    RouteBuildSpec, SchedulerLimits, Server, ServerIdentity, ServerIpcConfig,
    topic::{RouteTopics, TopicConfig},
};
use c2_wire::rpc::WireLagPolicy;
use tokio::task::JoinHandle;

use super::RelayServer;
use crate::bridge::BridgeServer;
use c2_http::{
    client::{HttpError, HttpResponseStream, HttpStreamCancellation, HttpTopicSubscription},
    stream_wire::{self, HttpStreamStatus},
    topic_wire,
};

const WAIT: Duration = Duration::from_secs(30);
const ROUTE: &str = "portable";
const TOPIC: &str = "state";
const PREFIX_ITEMS: u64 = 3;
const ITEM_BYTES: usize = 64 * 1024;
const DESCRIPTOR: &[u8] =
    include_bytes!("../../../../foundation/c2-contract/tests/fixtures/server-stream.contract.json");

async fn within<T>(label: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, work)
        .await
        .unwrap_or_else(|_| panic!("{label} timed out"))
}

#[derive(Default)]
struct Observed {
    stream_finishes: AtomicUsize,
    last_produced: AtomicUsize,
    topic_admissions: parking_lot::Mutex<Vec<String>>,
}

struct Resource(Arc<Observed>);

impl CrmCallback for Resource {
    fn invoke_recycled(
        &self,
        _: &str,
        _: u16,
        _: c2_server::RecycledBytes,
        _: Arc<ResponsePool>,
    ) -> Result<ResponseMeta, CrmError> {
        Ok(ResponseMeta::Inline(Vec::new()))
    }
}

impl CrmStreamCallback for Resource {
    fn open_stream_recycled(
        &self,
        _: &str,
        method: u16,
        input: c2_server::RecycledBytes,
    ) -> Result<Box<dyn CrmStream>, CrmError> {
        assert_eq!(method, 1);
        let (finite, random) = match input.as_slice() {
            b"finite" => (true, false),
            b"open" => (false, false),
            b"random" => (true, true),
            value if value.len() == ITEM_BYTES && value.iter().all(|byte| *byte == 0x55) => {
                (true, false)
            }
            value if value == random_bytes(777, ITEM_BYTES) => (true, false),
            _ => return Err(CrmError::InternalError("unexpected stream input".into())),
        };
        Ok(Box::new(Sequence {
            next: 0,
            finite,
            random,
            observed: self.0.clone(),
        }))
    }
}

struct Sequence {
    next: u64,
    finite: bool,
    random: bool,
    observed: Arc<Observed>,
}

impl CrmStream for Sequence {
    fn step(&mut self) -> Result<Option<Box<dyn CrmStreamItem>>, CrmError> {
        if self.next >= PREFIX_ITEMS {
            if self.finite {
                return Ok(None);
            }
            // Keep the stream open while putting sparse work on the data lane.
            std::thread::sleep(Duration::from_millis(5));
        }
        let item = if self.random {
            random_bytes(self.next, ITEM_BYTES)
        } else {
            vec![self.next as u8; ITEM_BYTES]
        };
        self.next += 1;
        Ok(Some(Box::new(item)))
    }

    fn finish(self: Box<Self>) -> Result<(), CrmError> {
        self.observed
            .last_produced
            .store(self.next as usize, Ordering::SeqCst);
        self.observed.stream_finishes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Host {
    server: Arc<Server>,
    task: JoinHandle<Result<(), c2_server::ServerError>>,
    expected: ExpectedRouteContract,
    topics: Arc<RouteTopics>,
    observed: Arc<Observed>,
}

impl Host {
    async fn start(context: &LocalEndpointContext, id: &str, address: &str) -> Self {
        let mut json: serde_json::Value = serde_json::from_slice(DESCRIPTOR).unwrap();
        let binding = json["methods"][1]["bindings"]["output"].clone();
        json["topics"] = serde_json::json!([{
            "name": TOPIC,
            "output": {"kind": "payload"},
            "binding": binding
        }]);
        let hashes =
            c2_contract::derive_contract_fingerprints_json(json.to_string().as_bytes()).unwrap();
        json["fingerprints"]["abi_hash"] = hashes.abi_hash().into();
        json["fingerprints"]["signature_hash"] = hashes.signature_hash().into();
        let descriptor =
            ValidatedContractDescriptor::from_json(json.to_string().as_bytes()).unwrap();
        let expected = ExpectedRouteContract {
            route_name: ROUTE.into(),
            crm_ns: descriptor.crm_namespace().into(),
            crm_name: descriptor.crm_name().into(),
            crm_ver: descriptor.crm_version().into(),
            abi_hash: descriptor.abi_hash().into(),
            signature_hash: descriptor.signature_hash().into(),
        };
        let observed = Arc::new(Observed::default());
        let hook = {
            let observed = observed.clone();
            Arc::new(move |context: &AdmissionContext<'_>| {
                if context.operation() == AdmissionOperation::Subscribe {
                    assert_eq!(context.target(), Some(TOPIC));
                    assert_eq!(context.transport(), AdmissionTransport::Ipc);
                    let name = context.metadata().get("subscriber").unwrap();
                    observed.topic_admissions.lock().push(name.into());
                    if name == "blocked" {
                        return AdmissionDecision::deny("subscriber refused");
                    }
                }
                AdmissionDecision::allow()
            })
        };
        let server = Arc::new(
            Server::new_with_identity_and_endpoint(
                context.endpoint(address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: id.into(),
                    server_instance_id: format!("{id}-instance"),
                },
            )
            .unwrap()
            .with_admission_hook(hook),
        );
        let topics = server.create_route_topics(
            expected.clone(),
            &BTreeMap::from([(TOPIC.into(), TopicConfig { capacity: 2 })]),
        );
        let route = server
            .build_stream_route(
                RouteBuildSpec {
                    name: expected.route_name.clone(),
                    crm_ns: expected.crm_ns.clone(),
                    crm_name: expected.crm_name.clone(),
                    crm_ver: expected.crm_ver.clone(),
                    abi_hash: expected.abi_hash.clone(),
                    signature_hash: expected.signature_hash.clone(),
                    method_names: vec!["ping".into(), "echo".into()],
                    access_map: [(0, c2_server::AccessLevel::Read)].into(),
                    concurrency_mode: ConcurrencyMode::Parallel,
                    limits: SchedulerLimits::default(),
                },
                Arc::new(Resource(observed.clone())),
                &descriptor,
            )
            .unwrap()
            .with_topics(topics.clone());
        let reservation = server.reserve_route(route).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
        server.begin_start_attempt().unwrap();
        let task = tokio::spawn({
            let server = server.clone();
            async move { server.run().await }
        });
        server.wait_until_responsive(WAIT).await.unwrap();
        Self {
            server,
            task,
            expected,
            topics,
            observed,
        }
    }

    async fn stop(self) {
        self.server.shutdown_and_wait(WAIT).await.unwrap();
        within("Host join", self.task).await.unwrap().unwrap();
    }
}

struct AnchorClient {
    http: reqwest::Client,
    url: String,
    expected: ExpectedRouteContract,
}

impl AnchorClient {
    fn with_contract(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header("x-c2-expected-crm-ns", &self.expected.crm_ns)
            .header("x-c2-expected-crm-name", &self.expected.crm_name)
            .header("x-c2-expected-crm-ver", &self.expected.crm_ver)
            .header("x-c2-expected-abi-hash", &self.expected.abi_hash)
            .header(
                "x-c2-expected-signature-hash",
                &self.expected.signature_hash,
            )
    }

    async fn wait_for_route(&self) {
        within("iroh mesh route convergence", async {
            loop {
                let response = self
                    .http
                    .get(format!("{}/_resolve", self.url))
                    .query(&[
                        ("route", self.expected.route_name.as_str()),
                        ("crm_ns", &self.expected.crm_ns),
                        ("crm_name", &self.expected.crm_name),
                        ("crm_ver", &self.expected.crm_ver),
                        ("abi_hash", &self.expected.abi_hash),
                        ("signature_hash", &self.expected.signature_hash),
                    ])
                    .send()
                    .await
                    .unwrap();
                if response.status().is_success() {
                    let routes: serde_json::Value = response.json().await.unwrap();
                    assert_eq!(routes[0]["proxy_via_anchor"], true);
                    assert!(routes[0]["relay_url"].is_null());
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }

    async fn stream(&self, input: &'static str) -> (String, HttpResponseStream) {
        self.stream_bytes(input.as_bytes().to_vec()).await
    }

    async fn stream_bytes(&self, input: Vec<u8>) -> (String, HttpResponseStream) {
        let response = within(
            "server-stream headers",
            self.with_contract(self.http.post(format!(
                "{}/_c2/calls/call?route={ROUTE}&method=echo",
                self.url
            )))
            .header("accept", stream_wire::MEDIA_TYPE)
            .body(input)
            .send(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], stream_wire::MEDIA_TYPE);
        let token = response.headers()["x-c2-call-token"]
            .to_str()
            .unwrap()
            .to_owned();
        let stream = HttpResponseStream::start(
            response,
            self.http.clone(),
            self.url.clone(),
            token.clone(),
            crate::test_support::memory_only_budget(1024 * 1024),
            ITEM_BYTES as u64,
            Box::new(()),
            HttpStreamCancellation::new(),
        );
        (token, stream)
    }

    async fn cancel(&self, token: &str, cause: &str) {
        let response = within(
            "stream DELETE",
            self.http
                .delete(format!("{}/_calls/{token}", self.url))
                .query(&[("cause", cause)])
                .send(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 204);
    }

    async fn subscribe(&self, name: &str, head_seq: u64) -> HttpTopicSubscription {
        let response = within(
            "topic response headers",
            self.with_contract(self.http.post(format!(
                "{}/_c2/topics/subscribe?route={ROUTE}&topic={TOPIC}",
                self.url
            )))
            .header("accept", topic_wire::MEDIA_TYPE)
            .header("x-c2-topic-start", "next")
            .header("x-c2-topic-on-lag", "skip")
            .header("x-c2-meta-subscriber", name)
            .body("")
            .send(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], topic_wire::MEDIA_TYPE);
        assert_eq!(response.headers()["x-c2-topic-admission-required"], "1");
        assert_eq!(
            response.headers()["x-c2-topic-head-seq"],
            head_seq.to_string()
        );
        assert!(!response.headers().contains_key("x-c2-topic-registration"));
        let token = response.headers()["x-c2-call-token"]
            .to_str()
            .unwrap()
            .to_owned();
        let subscription = within(
            "topic READY",
            HttpTopicSubscription::start(
                response,
                self.http.clone(),
                self.url.clone(),
                token,
                crate::test_support::memory_only_budget(1024 * 1024),
                WireLagPolicy::Skip,
                Box::new(()),
                HttpStreamCancellation::new(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(subscription.start_seq(), head_seq + 1);
        subscription
    }
}

fn check_stream_item(item: &[u8], index: u64) {
    assert_eq!(item.len(), ITEM_BYTES);
    assert!(item.iter().all(|&value| value == index as u8));
}

fn random_bytes(seed: u64, length: usize) -> Vec<u8> {
    let mut value = 0x9e3779b97f4a7c15u64 ^ seed;
    (0..length)
        .map(|_| {
            value ^= value << 13;
            value ^= value >> 7;
            value ^= value << 17;
            value as u8
        })
        .collect()
}

async fn exercise_streams(
    client: &AnchorClient,
    observed: &Observed,
    origin_domain: u64,
    anchor_domain: u64,
) {
    let (_, mut finite) = client.stream("finite").await;
    within("finite server stream", async {
        for index in 0..PREFIX_ITEMS {
            let item = finite.recv().await.unwrap().unwrap();
            check_stream_item(item.as_ref(), index);
        }
        assert!(finite.recv().await.unwrap().is_none());
    })
    .await;
    let terminal = within("finite stream terminal", finite.completion())
        .await
        .unwrap();
    assert_eq!(terminal.status, HttpStreamStatus::Success);
    assert_eq!(terminal.complete_items, Some(PREFIX_ITEMS));
    assert_eq!(observed.stream_finishes.load(Ordering::SeqCst), 1);
    let encoded = super::compression::observation(origin_domain, super::compression::Flow::Stream);
    assert_eq!(encoded.streams, 1);
    assert!(encoded.plain_bytes >= PREFIX_ITEMS * ITEM_BYTES as u64);
    assert!(encoded.wire_bytes < encoded.plain_bytes / 4);
    eprintln!(
        "iroh server stream: {} -> {} bytes",
        encoded.plain_bytes, encoded.wire_bytes
    );

    let (_, mut consumer) = client.stream("open").await;
    let (token, mut lifecycle) = client.stream("open").await;
    for stream in [&mut consumer, &mut lifecycle] {
        within("server-stream prefix", async {
            for index in 0..PREFIX_ITEMS {
                let item = stream.recv().await.unwrap().unwrap();
                check_stream_item(item.as_ref(), index);
            }
        })
        .await;
    }

    consumer.cancel();
    let terminal = within(
        "consumer stream terminal",
        consumer.completion_after_cancel(),
    )
    .await
    .unwrap();
    assert_eq!(terminal.status, HttpStreamStatus::Failed);
    let error = terminal.error.unwrap();
    assert_eq!(error.code, ErrorCode::CallCancelled);
    assert_eq!(error.message, "server stream cancelled by consumer");
    let complete = terminal.complete_items.unwrap();
    let produced = observed.last_produced.load(Ordering::SeqCst) as u64;
    // A consumer may relinquish an item already produced by the Host.
    assert!((PREFIX_ITEMS..=produced).contains(&complete));
    assert_eq!(observed.stream_finishes.load(Ordering::SeqCst), 2);

    client.cancel(&token, "lifecycle").await;
    let received = within("remaining lifecycle stream items", async {
        let mut received = PREFIX_ITEMS;
        loop {
            match lifecycle.recv().await {
                Ok(Some(item)) => {
                    check_stream_item(item.as_ref(), received);
                    received += 1;
                }
                Err(HttpError::LocalCallRejected(error))
                    if error.code == ErrorCode::CallCancelled =>
                {
                    return received;
                }
                _ => panic!("lifecycle stream did not deliver its cancellation"),
            }
        }
    })
    .await;
    let terminal = within("lifecycle stream terminal", lifecycle.completion())
        .await
        .unwrap();
    assert_eq!(terminal.status, HttpStreamStatus::Failed);
    assert_eq!(terminal.complete_items, Some(received));
    let error = terminal.error.unwrap();
    assert_eq!(error.code, ErrorCode::CallCancelled);
    assert_eq!(error.message, "server stream cancelled by relay shutdown");
    assert_eq!(
        observed.last_produced.load(Ordering::SeqCst) as u64,
        received
    );
    assert_eq!(observed.stream_finishes.load(Ordering::SeqCst), 3);

    let (_, mut random) = client.stream("random").await;
    for index in 0..PREFIX_ITEMS {
        let item = within("random stream item", random.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.as_ref(), random_bytes(index, ITEM_BYTES));
    }
    assert!(
        within("random stream end", random.recv())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        within("random stream terminal", random.completion())
            .await
            .unwrap()
            .complete_items,
        Some(PREFIX_ITEMS)
    );

    let before = super::compression::observation(anchor_domain, super::compression::Flow::Upload);
    for input in [vec![0x55; ITEM_BYTES], random_bytes(777, ITEM_BYTES)] {
        let (_, mut stream) = client.stream_bytes(input).await;
        for index in 0..PREFIX_ITEMS {
            check_stream_item(
                within("large-input stream item", stream.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                index,
            );
        }
        assert!(
            within("large-input stream end", stream.recv())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            within("large-input stream terminal", stream.completion())
                .await
                .unwrap()
                .complete_items,
            Some(PREFIX_ITEMS)
        );
    }
    let after = super::compression::observation(anchor_domain, super::compression::Flow::Upload);
    assert_eq!(after.streams - before.streams, 2);
    assert_eq!(
        after.plain_bytes - before.plain_bytes,
        (ITEM_BYTES * 2) as u64
    );
}

async fn expect_topic(sub: &mut HttpTopicSubscription, seq: u64, value: &[u8]) {
    let item = within("topic delivery", sub.recv()).await.unwrap();
    assert_eq!(
        (item.seq, item.dropped, item.bytes.as_ref()),
        (seq, 0, value)
    );
}

async fn expect_topic_cancel(sub: &mut HttpTopicSubscription, cause: &str, count: u64) {
    let terminal = within("topic cancellation", sub.completion_after_cancel())
        .await
        .unwrap();
    assert_eq!(terminal.status, topic_wire::Status::Failed);
    assert_eq!(terminal.complete_items, count);
    assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
    assert_eq!(terminal.error.details["cause"], cause);
}

async fn exercise_topics(
    client: &AnchorClient,
    host: &Host,
    origin: &RelayServer,
    anchor: &mut RelayServer,
) {
    within("server-stream slot retirement", async {
        while origin.call_execution_snapshot().used_operations != 0
            || anchor.call_execution_snapshot().used_operations != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let publisher = host.topics.publisher(TOPIC).unwrap();
    let mut first = client.subscribe("first", 0).await;
    assert_eq!(publisher.publish(b"one".to_vec()).unwrap(), 1);
    expect_topic(&mut first, 1, b"one").await;
    assert_eq!(publisher.publish(Vec::new()).unwrap(), 2);
    expect_topic(&mut first, 2, b"").await;

    let refused = within(
        "refused subscriber",
        client
            .with_contract(client.http.post(format!(
                "{}/_c2/topics/subscribe?route={ROUTE}&topic={TOPIC}",
                client.url
            )))
            .header("accept", topic_wire::MEDIA_TYPE)
            .header("x-c2-topic-start", "next")
            .header("x-c2-topic-on-lag", "skip")
            .header("x-c2-meta-subscriber", "blocked")
            .body("")
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(refused.status(), 403);
    let error: serde_json::Value = refused.json().await.unwrap();
    assert_eq!(error["code"], 724);
    assert_eq!(host.topics.active_subscribers(), 1);

    // The late subscriber's Host admission must observe the head advanced
    // after the shared origin subscription opened.
    let mut second = client.subscribe("second", 2).await;
    assert_eq!(
        &*host.observed.topic_admissions.lock(),
        &["first", "blocked", "second"]
    );
    assert_eq!(host.topics.active_subscribers(), 1);
    assert_eq!(origin.call_execution_snapshot().used_operations, 1);
    assert_eq!(anchor.call_execution_snapshot().used_operations, 2);
    assert_eq!(publisher.publish(b"two".to_vec()).unwrap(), 3);
    expect_topic(&mut first, 3, b"two").await;
    expect_topic(&mut second, 3, b"two").await;

    let domain = origin.state_for_test().forwarding.budget().domain_id();
    let before = super::compression::observation(domain, super::compression::Flow::Topic);
    let scientific = vec![0x5a; 64 * 1024];
    assert_eq!(publisher.publish(scientific.clone()).unwrap(), 4);
    expect_topic(&mut first, 4, &scientific).await;
    expect_topic(&mut second, 4, &scientific).await;
    let after = super::compression::observation(domain, super::compression::Flow::Topic);
    let plain = after.plain_bytes - before.plain_bytes;
    let wire = after.wire_bytes - before.wire_bytes;
    assert_eq!(after.streams, 1);
    assert!(plain >= scientific.len() as u64);
    assert!(wire < plain / 4);
    eprintln!("iroh topic item: {plain} -> {wire} bytes");

    let random = random_bytes(42, 64 * 1024);
    assert_eq!(publisher.publish(random.clone()).unwrap(), 5);
    expect_topic(&mut first, 5, &random).await;
    expect_topic(&mut second, 5, &random).await;

    first.cancel();
    expect_topic_cancel(&mut first, "consumer_cancelled", 5).await;
    assert_eq!(host.topics.active_subscribers(), 1);
    assert_eq!(origin.call_execution_snapshot().used_operations, 1);
    assert_eq!(publisher.publish(b"three".to_vec()).unwrap(), 6);
    expect_topic(&mut second, 6, b"three").await;

    tokio::task::block_in_place(|| anchor.shutdown_and_wait(Duration::ZERO)).unwrap();
    expect_topic_cancel(&mut second, "relay_shutdown", 4).await;
    within("shared upstream retirement", async {
        while host.topics.active_subscribers() != 0
            || origin.call_execution_snapshot().used_operations != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn run_mesh_streams(relay_only: bool) {
    let files = tempfile::tempdir().unwrap();
    let bridge = within(
        "private bridge startup",
        BridgeServer::start(BridgeConfig {
            bind: "127.0.0.1:0".into(),
            quic_bind: Some("127.0.0.1:0".into()),
            state_dir: Some(files.path().join("bridge")),
            ..BridgeConfig::default()
        }),
    )
    .await
    .unwrap();
    #[cfg(unix)]
    let local_root = super::test_support::EndpointTestRoot::new();
    #[cfg(unix)]
    let context = local_root.context();
    #[cfg(windows)]
    let context = LocalEndpointContext::default_for_platform().unwrap();

    let id = format!(
        "mesh-stream-{}-{}",
        std::process::id(),
        u8::from(relay_only)
    );
    let address = format!("ipc://{id}");
    let host = Host::start(&context, &id, &address).await;
    let base = RelayConfig {
        bind: "127.0.0.1:0".into(),
        bridge: Some(bridge.bridge_url_template()),
        disable_portmapper: true,
        bridge_token: Some(bridge.read_token_for_test()),
        cluster_secret: Some("mesh-stream-and-topic-fixture-0123456789abcdef".into()),
        seed_retry_interval: Duration::from_millis(200),
        heartbeat_interval: Duration::from_secs(1),
        ..RelayConfig::default()
    };
    let start = |config: RelayConfig| {
        tokio::task::block_in_place(|| {
            if relay_only {
                RelayServer::start_relay_only_for_test(config, context.clone())
            } else {
                RelayServer::start_resolved(config, context.clone())
            }
        })
        .unwrap()
    };
    let mut origin = start(RelayConfig {
        state_dir: Some(files.path().join("origin")),
        ..base.clone()
    });
    tokio::task::block_in_place(|| origin.register_upstream(ROUTE, &id, &address)).unwrap();
    let origin_id = hex::encode(origin.iroh_endpoint_id().unwrap().as_bytes());
    let mut anchor = start(RelayConfig {
        state_dir: Some(files.path().join("anchor")),
        seeds: vec![format!("iroh://{origin_id}")],
        ..base
    });

    let client = AnchorClient {
        http: crate::test_http::client_builder().no_proxy().build().unwrap(),
        url: format!("http://{}", anchor.local_addr()),
        expected: host.expected.clone(),
    };
    client.wait_for_route().await;
    exercise_streams(
        &client,
        &host.observed,
        origin.state_for_test().forwarding.budget().domain_id(),
        anchor.state_for_test().forwarding.budget().domain_id(),
    )
    .await;
    exercise_topics(&client, &host, &origin, &mut anchor).await;

    tokio::task::block_in_place(|| {
        assert!(anchor.shutdown_and_wait(WAIT).unwrap().completed);
        assert!(origin.shutdown_and_wait(WAIT).unwrap().completed);
    });
    host.stop().await;
    within("private bridge shutdown", bridge.stop())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_and_topics_work_with_direct_iroh_paths() {
    run_mesh_streams(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_and_topics_work_via_private_bridge_without_ip_transports() {
    run_mesh_streams(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tight_128k_anchor_serves_unary_alongside_open_topics_and_stream() {
    let files = tempfile::tempdir().unwrap();
    let bridge = within(
        "private bridge startup",
        BridgeServer::start(BridgeConfig {
            bind: "127.0.0.1:0".into(),
            quic_bind: Some("127.0.0.1:0".into()),
            state_dir: Some(files.path().join("bridge")),
            ..BridgeConfig::default()
        }),
    )
    .await
    .unwrap();
    #[cfg(unix)]
    let local_root = super::test_support::EndpointTestRoot::new();
    #[cfg(unix)]
    let context = local_root.context();
    #[cfg(windows)]
    let context = LocalEndpointContext::default_for_platform().unwrap();

    let id = format!("mesh-tight-128k-{}", std::process::id());
    let address = format!("ipc://{id}");
    let host = Host::start(&context, &id, &address).await;
    let base = RelayConfig {
        bind: "127.0.0.1:0".into(),
        bridge: Some(bridge.bridge_url_template()),
        disable_portmapper: true,
        bridge_token: Some(bridge.read_token_for_test()),
        cluster_secret: Some("mesh-tight-128k-fixture-0123456789abcdef".into()),
        seed_retry_interval: Duration::from_millis(200),
        heartbeat_interval: Duration::from_secs(1),
        ..RelayConfig::default()
    };
    let start = |config: RelayConfig| {
        tokio::task::block_in_place(|| RelayServer::start_resolved(config, context.clone()))
            .unwrap()
    };
    let mut origin = start(RelayConfig {
        state_dir: Some(files.path().join("origin")),
        ..base.clone()
    });
    tokio::task::block_in_place(|| origin.register_upstream(ROUTE, &id, &address)).unwrap();
    let origin_id = hex::encode(origin.iroh_endpoint_id().unwrap().as_bytes());
    let mut anchor = start(RelayConfig {
        state_dir: Some(files.path().join("anchor")),
        seeds: vec![format!("iroh://{origin_id}")],
        domain_limits: c2_config::DomainLimits {
            memory_budget_bytes: 128 * 1024,
            file_spill_budget_bytes: 0,
            max_outstanding_calls: 16,
        },
        ..base
    });

    let client = AnchorClient {
        http: crate::test_http::client_builder().no_proxy().build().unwrap(),
        url: format!("http://{}", anchor.local_addr()),
        expected: host.expected.clone(),
    };
    client.wait_for_route().await;

    let publisher = host.topics.publisher(TOPIC).unwrap();
    let mut first = client.subscribe("first", 0).await;
    assert_eq!(publisher.publish(b"initial-frame".to_vec()).unwrap(), 1);
    expect_topic(&mut first, 1, b"initial-frame").await;
    let mut second = client.subscribe("second", 1).await;
    let (_, mut open_stream) = client.stream("open").await;
    let _ = within("first open stream item", open_stream.recv())
        .await
        .unwrap();

    // Anchor has memory_budget_bytes == COPY_CAP (128 KiB), an active TopicHub
    // retaining a frame, and an open server stream; unary forwarding must still
    // admit and complete immediately via fair-share windowing.
    let reply = within(
        "unary ping alongside open topics and stream",
        client
            .with_contract(client.http.post(format!(
                "{}/_c2/calls/call?route={ROUTE}&method=ping",
                client.url
            )))
            .body(b"hi".to_vec())
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.bytes().await.unwrap().as_ref(), b"");

    assert_eq!(publisher.publish(b"second-frame".to_vec()).unwrap(), 2);
    expect_topic(&mut first, 2, b"second-frame").await;
    expect_topic(&mut second, 2, b"second-frame").await;

    open_stream.cancel();
    let _ = within("open stream cancel", open_stream.completion_after_cancel())
        .await
        .unwrap();
    first.cancel();
    expect_topic_cancel(&mut first, "consumer_cancelled", 2).await;
    second.cancel();
    expect_topic_cancel(&mut second, "consumer_cancelled", 1).await;

    let origin_domain = origin.state_for_test().forwarding.budget().domain_id();
    let anchor_domain = anchor.state_for_test().forwarding.budget().domain_id();
    assert_eq!(
        super::compression::observation(anchor_domain, super::compression::Flow::Upload).streams,
        0
    );
    assert_eq!(
        super::compression::observation(origin_domain, super::compression::Flow::Stream).streams,
        0
    );
    assert_eq!(
        super::compression::observation(origin_domain, super::compression::Flow::Topic).streams,
        0
    );

    tokio::task::block_in_place(|| {
        assert!(anchor.shutdown_and_wait(WAIT).unwrap().completed);
        assert!(origin.shutdown_and_wait(WAIT).unwrap().completed);
    });
    assert_eq!(anchor.domain_snapshot().memory.used_bytes, 0);
    host.stop().await;
    within("private bridge shutdown", bridge.stop())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compressed_iroh_topic_evicts_a_stopped_subscriber_without_stopping_a_reader() {
    use super::topic_remote::{HubUpstreamRecord, open_remote_upstream};
    let files = tempfile::tempdir().unwrap();
    let bridge = BridgeServer::start(BridgeConfig {
        bind: "127.0.0.1:0".into(),
        quic_bind: Some("127.0.0.1:0".into()),
        state_dir: Some(files.path().join("bridge")),
        ..BridgeConfig::default()
    })
    .await
    .unwrap();
    #[cfg(unix)]
    let local_root = super::test_support::EndpointTestRoot::new();
    #[cfg(unix)]
    let context = local_root.context();
    #[cfg(windows)]
    let context = LocalEndpointContext::default_for_platform().unwrap();
    let id = format!("mesh-topic-eviction-{}", std::process::id());
    let address = format!("ipc://{id}");
    let host = Host::start(&context, &id, &address).await;
    let base = RelayConfig {
        bind: "127.0.0.1:0".into(),
        bridge: Some(bridge.bridge_url_template()),
        disable_portmapper: true,
        bridge_token: Some(bridge.read_token_for_test()),
        cluster_secret: Some("mesh-topic-eviction-fixture-0123456789abcdef".into()),
        seed_retry_interval: Duration::from_millis(200),
        heartbeat_interval: Duration::from_secs(1),
        ..RelayConfig::default()
    };
    let start = |config: RelayConfig| {
        tokio::task::block_in_place(|| RelayServer::start_resolved(config, context.clone()))
            .unwrap()
    };
    let mut origin = start(RelayConfig {
        state_dir: Some(files.path().join("origin")),
        domain_limits: c2_config::DomainLimits {
            memory_budget_bytes: 12 * 1024 * 1024,
            file_spill_budget_bytes: 0,
            max_outstanding_calls: 16,
        },
        ..base.clone()
    });
    tokio::task::block_in_place(|| origin.register_upstream(ROUTE, &id, &address)).unwrap();
    let origin_id = hex::encode(origin.iroh_endpoint_id().unwrap().as_bytes());
    let mut anchor = start(RelayConfig {
        state_dir: Some(files.path().join("anchor")),
        seeds: vec![format!("iroh://{origin_id}")],
        domain_limits: c2_config::DomainLimits {
            memory_budget_bytes: 32 * 1024 * 1024,
            file_spill_budget_bytes: 0,
            max_outstanding_calls: 16,
        },
        ..base
    });
    let ready = AnchorClient {
        http: crate::test_http::client_builder().no_proxy().build().unwrap(),
        url: format!("http://{}", anchor.local_addr()),
        expected: host.expected.clone(),
    };
    ready.wait_for_route().await;
    let state = anchor.state_for_test();
    let route = state.with_route_table(|table| {
        table
            .resolve_entry_matching(&host.expected)
            .unwrap()
            .unwrap()
    });
    let slow_metadata = c2_config::CallMetadata::from_entries([("subscriber", "slow")]).unwrap();
    let fast_metadata = c2_config::CallMetadata::from_entries([("subscriber", "fast")]).unwrap();
    let slow = within(
        "slow topic open",
        open_remote_upstream(
            state.peer_client().clone(),
            &route.address,
            &host.expected,
            TOPIC,
            &slow_metadata,
            state.forwarding.budget(),
            route.max_payload_size,
            None,
        ),
    )
    .await
    .unwrap();
    let mut fast = within(
        "fast topic open",
        open_remote_upstream(
            state.peer_client().clone(),
            &route.address,
            &host.expected,
            TOPIC,
            &fast_metadata,
            state.forwarding.budget(),
            route.max_payload_size,
            None,
        ),
    )
    .await
    .unwrap();
    let origin_state = origin.state_for_test();
    let slow_control = origin_state
        .topics
        .test_origin_stream_control(&slow.token)
        .unwrap();
    let fast_control = origin_state
        .topics
        .test_origin_stream_control(&fast.token)
        .unwrap();
    let origin_domain = origin_state.forwarding.budget().domain_id();
    assert_eq!(
        super::compression::observation(origin_domain, super::compression::Flow::Topic).streams,
        2
    );

    let copy_budget = c2_mem::DomainBudget::from_limits(&c2_config::DomainLimits {
        memory_budget_bytes: 128 * 1024,
        ..Default::default()
    });
    let window = copy_budget
        .try_reserve_memory(64 * 1024)
        .unwrap()
        .into_reusable_window();
    let payload = random_bytes(998, 6 * 1024 * 1024);
    let publisher = host.topics.publisher(TOPIC).unwrap();
    for seq in 1..=5 {
        assert_eq!(publisher.publish(payload.clone()).unwrap(), seq);
        match within("healthy topic item", fast.source.next_record())
            .await
            .unwrap()
        {
            HubUpstreamRecord::ItemBegin {
                seq: actual,
                total_bytes,
            } => {
                assert_eq!((actual, total_bytes), (seq, payload.len() as u64));
            }
            other => panic!("unexpected topic record: {other:?}"),
        }
        for expected in payload.chunks(64 * 1024) {
            let slice = window.reserve(expected.len() as u64).await.unwrap();
            let got = within(
                "healthy topic chunk",
                fast.source.read_chunk(slice, expected.len()),
            )
            .await
            .unwrap();
            assert_eq!(got.as_ref(), expected);
        }
        if seq == 1 {
            within("slow iroh topic write blocked", async {
                while !slow_control.is_blocked() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
        }
        if slow_control.is_aborted() {
            break;
        }
    }
    assert!(
        slow_control.is_aborted(),
        "slow compressed stream was not evicted"
    );
    assert!(
        !fast_control.is_aborted(),
        "healthy compressed stream was evicted"
    );
    drop(slow);
    fast.source
        .cancel_handle()
        .cancel(c2_wire::rpc::CancelCause::Consumer);
    let _ = within("fast topic cleanup", fast.source.completion()).await;
    drop(fast);
    drop(window);
    within("first topic subscriptions retire", async {
        while origin.call_execution_snapshot().used_operations != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let metadata = c2_config::CallMetadata::from_entries([("subscriber", "large")]).unwrap();
    let mut large = within(
        "large topic open",
        open_remote_upstream(
            state.peer_client().clone(),
            &route.address,
            &host.expected,
            TOPIC,
            &metadata,
            state.forwarding.budget(),
            route.max_payload_size,
            None,
        ),
    )
    .await
    .unwrap();
    let total = match within("retained topic item", large.source.next_record())
        .await
        .unwrap()
    {
        HubUpstreamRecord::ItemBegin { total_bytes, .. } => total_bytes,
        other => panic!("expected retained item: {other:?}"),
    };
    let window = copy_budget
        .try_reserve_memory(64 * 1024)
        .unwrap()
        .into_reusable_window();
    let mut remaining = total;
    while remaining != 0 {
        let width = remaining.min(window.capacity());
        let slice = window.reserve(width).await.unwrap();
        let chunk = within(
            "retained topic chunk",
            large.source.read_chunk(slice, width as usize),
        )
        .await
        .unwrap();
        remaining -= chunk.as_ref().len() as u64;
    }
    drop(window);
    publisher.publish(vec![3; 11 * 1024 * 1024]).unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(5), large.source.next_record())
        .await
        .expect("codec workspace blocked the topic memory domain")
        .unwrap();
    assert!(
        matches!(terminal, HubUpstreamRecord::End { error: Some(error) } if error.code == ErrorCode::CallCapacityExceeded)
    );
    drop(large);
    tokio::task::block_in_place(|| {
        assert!(anchor.shutdown_and_wait(WAIT).unwrap().completed);
        assert!(origin.shutdown_and_wait(WAIT).unwrap().completed);
    });
    assert_eq!(anchor.domain_snapshot().memory.used_bytes, 0);
    assert_eq!(origin.domain_snapshot().memory.used_bytes, 0);
    assert_eq!(copy_budget.snapshot().memory.used_bytes, 0);
    host.stop().await;
    within("private bridge shutdown", bridge.stop())
        .await
        .unwrap();
}
