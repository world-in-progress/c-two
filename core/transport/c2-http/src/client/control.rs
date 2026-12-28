use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use super::http_client::{CONTROL_REQUEST_TIMEOUT, runtime};
use crate::HttpError;
use c2_config::{
    ConfigResolver, ConfigSources, ConnectDeadline, EnvCatalog, LocalEndpointContext,
    ResolvedRelayClientConfig,
};
use c2_contract::ExpectedRouteContract;
use c2_error::{C2Error, ErrorCode};

/// Optional discovery hint; it grants no permission to open an endpoint.
pub const LOCAL_ENDPOINT_NAMESPACE_HEADER: &str = "x-c2-local-namespace";

pub fn validate_local_endpoint_namespace(value: &str) -> Result<(), HttpError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(HttpError::InvalidInput(
            "invalid local endpoint namespace (expected v1 lowercase SHA-256 identity)".into(),
        ));
    }
    Ok(())
}

const CONTROL_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RETRY_ATTEMPTS: usize = 3;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(1);

fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, CONTROL_SEGMENT).to_string()
}

fn canonical_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_owned()
}

#[derive(Debug, Clone, Serialize)]
struct RegisterRequest<'a> {
    name: &'a str,
    server_id: &'a str,
    server_instance_id: &'a str,
    address: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_token: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    prepare_only: bool,
    crm_ns: &'a str,
    crm_name: &'a str,
    crm_ver: &'a str,
    abi_hash: &'a str,
    signature_hash: &'a str,
    max_payload_size: u64,
}

/// One contract-scoped route registration projected to a relay.
#[derive(Debug, Clone, Copy)]
pub struct RelayRegistration<'a> {
    pub expected: &'a ExpectedRouteContract,
    pub server_id: &'a str,
    pub server_instance_id: &'a str,
    pub address: &'a str,
    pub max_payload_size: u64,
}

impl<'a> RelayRegistration<'a> {
    fn request<'b>(
        &'b self,
        registration_token: Option<&'b str>,
        prepare_only: bool,
    ) -> RegisterRequest<'b> {
        RegisterRequest {
            name: &self.expected.route_name,
            server_id: self.server_id,
            server_instance_id: self.server_instance_id,
            address: self.address,
            registration_token,
            prepare_only,
            crm_ns: &self.expected.crm_ns,
            crm_name: &self.expected.crm_name,
            crm_ver: &self.expected.crm_ver,
            abi_hash: &self.expected.abi_hash,
            signature_hash: &self.expected.signature_hash,
            max_payload_size: self.max_payload_size,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Identity of one concrete registration, captured before beginning retirement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelayRegistrationScope {
    pub name: String,
    pub server_id: String,
    pub server_instance_id: String,
    pub route_uid: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminUnregisterRequest<'a> {
    name: &'a str,
    server_id: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayRouteInfo {
    pub name: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub proxy_via_anchor: bool,
    pub ipc_address: Option<String>,
    pub server_id: Option<String>,
    pub server_instance_id: Option<String>,
    pub crm_ns: String,
    pub crm_name: String,
    pub crm_ver: String,
    pub abi_hash: String,
    pub signature_hash: String,
    pub max_payload_size: u64,
}

/// Routes and the relay namespace advertised by the discovery response header.
#[derive(Debug, Clone)]
pub struct RelayResolvedRoutes {
    pub routes: Vec<RelayRouteInfo>,
    pub local_endpoint_namespace: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct RelayControlClientConfig {
    pub timeout: Duration,
    pub retry_attempts: usize,
    pub retry_delay: Duration,
}

impl Default for RelayControlClientConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            retry_attempts: DEFAULT_RETRY_ATTEMPTS,
            retry_delay: DEFAULT_RETRY_DELAY,
        }
    }
}

pub struct RelayControlClient {
    client: reqwest::Client,
    base_url: String,
    policy: ResolvedRelayClientConfig,
    config: RelayControlClientConfig,
    local_endpoint_context: Option<LocalEndpointContext>,
}

impl RelayControlClient {
    /// Resolve process TLS trust with an explicit proxy override.
    pub fn new(base_url: &str, use_proxy: bool) -> Result<Self, HttpError> {
        let catalog = EnvCatalog::load(ConfigSources::from_process())
            .map_err(|error| HttpError::InvalidInput(error.to_string()))?;
        let policy = ConfigResolver::resolve_relay_client(Some(use_proxy), &catalog)
            .map_err(|error| HttpError::InvalidInput(error.to_string()))?;
        Self::new_with_config(base_url, &policy, RelayControlClientConfig::default())
    }

    pub fn new_with_config(
        base_url: &str,
        policy: &ResolvedRelayClientConfig,
        config: RelayControlClientConfig,
    ) -> Result<Self, HttpError> {
        c2_config::ensure_owner_process()?;
        let client = crate::relay_client_builder(policy)?
            .build()
            .map_err(|e| HttpError::Transport(e.to_string()))?;
        Ok(Self {
            client,
            base_url: canonical_base_url(base_url),
            policy: policy.clone(),
            config,
            local_endpoint_context: None,
        })
    }

    /// Freeze the resource owner's native context for registration and discovery.
    /// Custom-root owners must explicitly project their context before registering.
    /// Without this projection, control requests carry no namespace header.
    pub fn with_local_endpoint_context(mut self, context: &LocalEndpointContext) -> Self {
        self.local_endpoint_context = Some(context.clone());
        self
    }

    pub fn register(&self, registration: RelayRegistration<'_>) -> Result<(), HttpError> {
        let request = registration.request(None, false);
        runtime()?.handle().block_on(self.post_json_with_retry(
            "/_register",
            &request,
            &[200, 201],
        ))?;
        Ok(())
    }

    pub fn prepare_register(
        &self,
        registration: RelayRegistration<'_>,
        registration_token: &str,
    ) -> Result<(), HttpError> {
        let request = registration.request(Some(registration_token), true);
        runtime()?
            .handle()
            .block_on(self.post_json_with_retry("/_register", &request, &[202]))?;
        Ok(())
    }

    /// Compare-remove one registration. A superseded or already absent target is a safe no-op.
    pub fn unregister_registration(&self, scope: &RelayRegistrationScope) -> Result<(), HttpError> {
        runtime()?.handle().block_on(self.post_json_with_retry(
            "/_unregister",
            scope,
            &[200, 204],
        ))?;
        Ok(())
    }

    /// Explicit administrative name/server-id removal; never used for ordinary Runtime teardown.
    pub fn admin_unregister(&self, name: &str, server_id: &str) -> Result<(), HttpError> {
        let request = AdminUnregisterRequest { name, server_id };
        runtime()?.handle().block_on(self.post_json_with_retry(
            "/_admin/unregister",
            &request,
            &[200],
        ))?;
        Ok(())
    }

    pub async fn resolve_matching_async(
        &self,
        expected: &ExpectedRouteContract,
    ) -> Result<Vec<RelayRouteInfo>, HttpError> {
        Ok(self
            .resolve_matching_with_namespace_async(expected)
            .await?
            .routes)
    }

    /// Resolve routes with the response's optional namespace header.
    pub async fn resolve_matching_with_namespace_async(
        &self,
        expected: &ExpectedRouteContract,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        self.resolve_matching_with_namespace_deadline_async(expected, ConnectDeadline::default())
            .await
    }

    /// Project an already frozen Runtime context; never resolve process configuration here.
    pub async fn resolve_matching_with_context_async(
        &self,
        expected: &ExpectedRouteContract,
        context: &LocalEndpointContext,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        self.resolve_matching_with_context_deadline_async(
            expected,
            context,
            ConnectDeadline::default(),
        )
        .await
    }

    pub(crate) async fn resolve_matching_with_namespace_deadline_async(
        &self,
        expected: &ExpectedRouteContract,
        deadline: ConnectDeadline,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        super::connect_deadline::run(
            deadline,
            "relay_resolve",
            self.resolve_with_query_async(expected, self.local_endpoint_context.as_ref(), deadline),
        )
        .await
    }

    pub(crate) async fn resolve_matching_with_context_deadline_async(
        &self,
        expected: &ExpectedRouteContract,
        context: &LocalEndpointContext,
        deadline: ConnectDeadline,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        super::connect_deadline::run(
            deadline,
            "relay_resolve",
            self.resolve_with_query_async(expected, Some(context), deadline),
        )
        .await
    }

    async fn resolve_with_query_async(
        &self,
        expected: &ExpectedRouteContract,
        context: Option<&LocalEndpointContext>,
        deadline: ConnectDeadline,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        c2_contract::validate_expected_route_contract(expected)
            .map_err(|err| HttpError::InvalidInput(err.to_string()))?;
        let route = encode_segment(&expected.route_name);
        // The URL parser normalizes dot segments even when percent-encoded.
        let prefix = if matches!(expected.route_name.as_str(), "." | "..") {
            format!("/_resolve?route={route}&")
        } else {
            format!("/_resolve/{route}?")
        };
        let path = format!(
            "{prefix}crm_ns={}&crm_name={}&crm_ver={}&abi_hash={}&signature_hash={}",
            encode_segment(&expected.crm_ns),
            encode_segment(&expected.crm_name),
            encode_segment(&expected.crm_ver),
            encode_segment(&expected.abi_hash),
            encode_segment(&expected.signature_hash),
        );
        let request = self.client.get(format!("{}{}", self.base_url, path));
        let mut request = match context {
            Some(context) => {
                request.header(LOCAL_ENDPOINT_NAMESPACE_HEADER, context.namespace_id())
            }
            None => request,
        };
        if deadline.instant().is_none() {
            request = request.timeout(CONTROL_REQUEST_TIMEOUT);
        }
        let resp = request.send().await.map_err(HttpError::Request)?;
        let status = resp.status().as_u16();
        if resp
            .headers()
            .get_all(LOCAL_ENDPOINT_NAMESPACE_HEADER)
            .iter()
            .count()
            > 1
        {
            return Err(HttpError::Transport(
                "repeated local endpoint namespace header".into(),
            ));
        }
        let local_endpoint_namespace = resp
            .headers()
            .get(LOCAL_ENDPOINT_NAMESPACE_HEADER)
            .map(|value| {
                let value = value.to_str().map_err(|_| {
                    HttpError::Transport("invalid local endpoint namespace header".into())
                })?;
                validate_local_endpoint_namespace(value)
                    .map_err(|error| HttpError::Transport(error.to_string()))?;
                Ok::<_, HttpError>(value.to_owned())
            })
            .transpose()?;
        let routes = match status {
            200 => resp
                .json::<Vec<RelayRouteInfo>>()
                .await
                .map_err(|e| HttpError::Transport(e.to_string()))?,
            code => return Err(strict_control_error(code, resp.bytes().await)),
        };
        Ok(RelayResolvedRoutes {
            routes,
            local_endpoint_namespace,
        })
    }

    pub(super) fn policy(&self) -> &ResolvedRelayClientConfig {
        &self.policy
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn post_json_with_retry<T>(
        &self,
        path: &str,
        payload: &T,
        success_codes: &[u16],
    ) -> Result<(), HttpError>
    where
        T: Serialize + ?Sized,
    {
        c2_config::ensure_owner_process()?;
        let attempts = self.config.retry_attempts.max(1);
        let mut last_server_error = None;
        for attempt in 0..attempts {
            match self.post_json_once(path, payload, success_codes).await {
                Ok(()) => return Ok(()),
                Err((err, true)) => {
                    last_server_error = Some(err);
                }
                Err((err, false)) => return Err(err),
            }

            if attempt + 1 < attempts {
                tokio::time::sleep(self.config.retry_delay).await;
            }
        }
        Err(last_server_error
            .unwrap_or_else(|| HttpError::Transport("relay control request failed".to_string())))
    }

    async fn post_json_once<T>(
        &self,
        path: &str,
        payload: &T,
        success_codes: &[u16],
    ) -> Result<(), (HttpError, bool)>
    where
        T: Serialize + ?Sized,
    {
        let request = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .timeout(self.config.timeout)
            .json(payload);
        let request = match &self.local_endpoint_context {
            Some(context) => {
                request.header(LOCAL_ENDPOINT_NAMESPACE_HEADER, context.namespace_id())
            }
            None => request,
        };
        let resp = request.send().await.map_err(|error| {
            let retryable = !error.is_builder();
            (HttpError::Request(error), retryable)
        })?;
        let status = resp.status().as_u16();
        if success_codes.contains(&status) {
            return Ok(());
        }
        let is_5xx = (500..=599).contains(&status);
        match resp.bytes().await {
            Err(error) if is_5xx => {
                let retryable = !error.is_builder();
                Err((HttpError::Request(error), retryable))
            }
            Ok(bytes) if is_5xx => match String::from_utf8(bytes.to_vec()) {
                Ok(text) => {
                    let retryable = control_5xx_body_retryable(&text);
                    Err((HttpError::ServerError(status, text), retryable))
                }
                // A non-UTF-8 5xx body (e.g. binary proxy error page) is not a
                // canonical terminal C2E1 refusal; retry while preserving the
                // structured malformed-body diagnostic if retries exhaust.
                Err(error) => Err((
                    malformed_control_error(status, "error_body_invalid_utf8", &error),
                    true,
                )),
            },
            body => Err((strict_control_error(status, body), false)),
        }
    }
}

fn control_5xx_body_retryable(body: &str) -> bool {
    C2Error::from_json_bytes(body.as_bytes())
        .ok()
        .is_none_or(|error| {
            matches!(
                error.code,
                ErrorCode::Unknown
                    | ErrorCode::ResourceUnavailable
                    | ErrorCode::RegistryUnavailable
                    | ErrorCode::RouteWatchUnavailable
                    | ErrorCode::CallCapacityExceeded
                    | ErrorCode::CallDeadlineExceeded
            )
        })
}

fn strict_control_error(status: u16, body: reqwest::Result<bytes::Bytes>) -> HttpError {
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(error) => return malformed_control_error(status, "error_body_read_failed", &error),
    };
    match String::from_utf8(bytes.to_vec()) {
        Ok(text) => HttpError::ServerError(status, text),
        Err(error) => malformed_control_error(status, "error_body_invalid_utf8", &error),
    }
}

fn malformed_control_error(
    status: u16,
    reason: &'static str,
    cause: &impl std::fmt::Display,
) -> HttpError {
    let error = c2_error::C2Error::new(
        c2_error::ErrorCode::ProtocolViolation,
        format!("HTTP control error body is malformed: {cause}"),
    )
    .with_details(std::collections::BTreeMap::from([
        ("transport".into(), "http".into()),
        ("reason".into(), reason.into()),
    ]));
    HttpError::ServerError(
        status,
        serde_json::to_string(&error.envelope()).expect("canonical error envelope is serializable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_contract() -> c2_contract::ExpectedRouteContract {
        c2_contract::ExpectedRouteContract {
            route_name: "grid".to_string(),
            crm_ns: "test.ns".to_string(),
            crm_name: "Grid".to_string(),
            crm_ver: "0.1.0".to_string(),
            abi_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string(),
            signature_hash: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .to_string(),
        }
    }

    #[test]
    fn namespace_metadata_validation_is_strict() {
        let context = LocalEndpointContext::default_for_platform().unwrap();
        validate_local_endpoint_namespace(context.namespace_id()).unwrap();
        for invalid in [
            "",
            "root=/tmp",
            "v2:abc",
            &"A".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            assert!(
                validate_local_endpoint_namespace(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn canonicalizes_base_url() {
        let client = RelayControlClient::new(" http://relay.test// ", false).unwrap();
        assert_eq!(client.base_url(), "http://relay.test");
    }

    #[test]
    fn relay_control_client_does_not_expose_name_only_resolve() {
        let source = include_str!("control.rs");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("control.rs must contain production section");
        for forbidden in [
            "pub fn resolve(&self, name: &str)",
            "pub async fn resolve_async(&self, name: &str)",
            "expected: Option<&ExpectedRouteContract>",
            "None => format!(\"/_resolve/{}\"",
        ] {
            assert!(
                !production.contains(forbidden),
                "RelayControlClient must not keep name-only runtime resolve surface: {forbidden}",
            );
        }
    }

    #[test]
    fn resolve_matching_rejects_malformed_expected_contract_before_request() {
        let client = RelayControlClient::new_with_config(
            "http://127.0.0.1:9",
            &Default::default(),
            RelayControlClientConfig {
                timeout: Duration::from_millis(50),
                retry_attempts: 1,
                retry_delay: Duration::from_millis(0),
                ..RelayControlClientConfig::default()
            },
        )
        .unwrap();
        let mut malformed = expected_contract();
        malformed.abi_hash = "not-a-sha256".to_string();

        let err = runtime()
            .unwrap()
            .handle()
            .block_on(client.resolve_matching_async(&malformed))
            .expect_err("malformed expected contract must be rejected locally");

        match err {
            HttpError::InvalidInput(message) => assert!(message.contains("abi_hash"), "{message}"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn discovery_deadline_covers_json_and_error_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, body) in [("200 OK", "[]"), ("409 Conflict", "conflict")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let client = RelayControlClient::new_with_config(
                &format!("http://{address}"),
                &Default::default(),
                RelayControlClientConfig {
                    timeout: Duration::from_millis(30),
                    ..Default::default()
                },
            )
            .unwrap();
            let (headers_sent, headers) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                for signal in [None, Some(headers_sent)] {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    assert!(socket.read(&mut [0; 2048]).await.unwrap() > 0);
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    if let Some(sent) = signal {
                        sent.send(()).unwrap();
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    socket.write_all(body.as_bytes()).await.unwrap();
                }
            });
            let expected = expected_contract();
            let deadline = |timeout| {
                ConnectDeadline::start(c2_config::ConnectOptions::new().with_timeout(timeout))
                    .unwrap()
            };
            let result = client
                .resolve_matching_with_namespace_deadline_async(
                    &expected,
                    deadline(Duration::from_secs(2)),
                )
                .await;
            if status.starts_with("200") {
                assert!(result.unwrap().routes.is_empty());
            } else {
                assert!(matches!(result, Err(HttpError::ServerError(409, text)) if text == body));
            }
            let (sent, result) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(2), headers),
                client.resolve_matching_with_namespace_deadline_async(
                    &expected,
                    deadline(Duration::from_millis(250)),
                ),
            );
            sent.unwrap().unwrap();
            let Err(HttpError::LocalCallRejected(error)) = result else {
                panic!("expected a connection deadline after {status} headers, got {result:?}");
            };
            assert_eq!(error.code, c2_error::ErrorCode::CallDeadlineExceeded);
            assert_eq!(error.details["stage"], "relay_resolve");
            server.abort();
        }
    }

    #[tokio::test]
    async fn registration_posts_keep_their_own_timeout() {
        assert_eq!(
            RelayControlClientConfig::default().timeout,
            Duration::from_secs(5)
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = RelayControlClient::new_with_config(
            &format!("http://{address}"),
            &Default::default(),
            RelayControlClientConfig {
                timeout: Duration::from_millis(50),
                retry_attempts: 1,
                ..Default::default()
            },
        )
        .unwrap();
        for path in ["/_register", "/_unregister", "/_admin/unregister"] {
            let error = tokio::time::timeout(
                Duration::from_secs(2),
                client.post_json_with_retry(path, &serde_json::json!({}), &[200]),
            )
            .await
            .expect("registration guard must expire before the test deadline")
            .unwrap_err();
            assert!(
                matches!(error, HttpError::Request(error) if error.is_timeout()),
                "{path}"
            );
        }
    }

    async fn mock_control_posts(
        path: &'static str,
        responses: Vec<(u16, String)>,
    ) -> (
        RelayControlClient,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let mut responses = responses.into_iter();
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::Relaxed);
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), format!("POST {path} HTTP/1.1"));
                let mut content_length = 0;
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                stream
                    .read_exact(&mut vec![0; content_length])
                    .await
                    .unwrap();
                let (status, body) = responses.next().unwrap();
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
                stream.get_mut().shutdown().await.unwrap();
            }
        });
        let client = RelayControlClient::new_with_config(
            &format!("http://{addr}"),
            &Default::default(),
            RelayControlClientConfig {
                timeout: Duration::from_secs(2),
                retry_attempts: 3,
                retry_delay: Duration::ZERO,
            },
        )
        .unwrap();
        (client, server, requests)
    }

    #[tokio::test]
    async fn registration_post_does_not_retry_terminal_502_envelopes() {
        use c2_error::{C2Error, ErrorCode};
        use std::sync::atomic::Ordering;

        // IPC protocol version mismatch is projected as ProtocolViolation on HTTP.
        let version_mismatch = C2Error::new(ErrorCode::ProtocolViolation, "IPC version mismatch")
            .with_details(std::collections::BTreeMap::from([
                ("transport".into(), "ipc".into()),
                ("local_protocol_version".into(), "18".into()),
                ("peer_protocol_version".into(), "17".into()),
            ]));
        for error in [
            version_mismatch,
            C2Error::new(ErrorCode::ContractMismatch, "CRM contract mismatch"),
            C2Error::new(ErrorCode::IdentityMismatch, "server identity mismatch"),
        ] {
            let body = serde_json::to_string(&error.envelope()).unwrap();
            let (client, server, requests) =
                mock_control_posts("/_register", vec![(502, body); 3]).await;
            let err = client
                .post_json_with_retry("/_register", &serde_json::json!({}), &[200])
                .await
                .unwrap_err();
            server.abort();
            assert_eq!(requests.load(Ordering::Relaxed), 1, "{error:?}");
            let HttpError::ServerError(502, body) = err else {
                panic!("expected the relay's 502 refusal, got {err:?}");
            };
            assert_eq!(C2Error::from_json_bytes(body.as_bytes()).unwrap(), error);
        }
    }

    #[tokio::test]
    async fn registration_post_retries_transient_5xx_responses() {
        use c2_error::{C2Error, ErrorCode};
        use std::sync::atomic::Ordering;

        let unavailable = C2Error::new(ErrorCode::ResourceUnavailable, "upstream unavailable");
        let mut malformed = C2Error::new(ErrorCode::ContractMismatch, "mismatch").envelope();
        malformed.name = "ProtocolViolation".into();
        for (status, body) in [
            (503, "service unavailable".into()),
            (502, serde_json::to_string(&unavailable.envelope()).unwrap()),
            (502, serde_json::to_string(&malformed).unwrap()),
        ] {
            let (client, server, requests) =
                mock_control_posts("/_register", vec![(status, body), (200, String::new())]).await;
            client
                .post_json_with_retry("/_register", &serde_json::json!({}), &[200])
                .await
                .unwrap();
            server.abort();
            assert_eq!(requests.load(Ordering::Relaxed), 2);
        }
    }

    #[tokio::test]
    async fn registration_post_retries_non_utf8_transient_5xx_responses() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let mut first = true;
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::Relaxed);
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let mut content_length = 0;
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                stream
                    .read_exact(&mut vec![0; content_length])
                    .await
                    .unwrap();
                if first {
                    first = false;
                    let raw = b"HTTP/1.1 503 Bad Proxy\r\nContent-Length: 3\r\nConnection: close\r\n\r\n\xff\xfe\xfd";
                    stream.get_mut().write_all(raw).await.unwrap();
                } else {
                    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.get_mut().write_all(raw).await.unwrap();
                }
                stream.get_mut().shutdown().await.unwrap();
            }
        });
        let client = RelayControlClient::new_with_config(
            &format!("http://{addr}"),
            &Default::default(),
            RelayControlClientConfig {
                timeout: Duration::from_secs(2),
                retry_attempts: 3,
                retry_delay: Duration::ZERO,
            },
        )
        .unwrap();
        client
            .post_json_with_retry("/_register", &serde_json::json!({}), &[200])
            .await
            .unwrap();
        server.abort();
        assert_eq!(requests.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn unregister_endpoints_accept_only_their_success_statuses() {
        use std::sync::atomic::Ordering;

        let scope = RelayRegistrationScope {
            name: "grid".into(),
            server_id: "grid-server".into(),
            server_instance_id: "grid-instance".into(),
            route_uid: "grid-registration".into(),
        };
        for (path, cases) in [
            (
                "/_unregister",
                [(200, true), (204, true), (202, false), (404, false)],
            ),
            (
                "/_admin/unregister",
                [(200, true), (204, false), (403, false), (404, false)],
            ),
        ] {
            let (client, server, requests) = mock_control_posts(
                path,
                cases
                    .iter()
                    .map(|&(status, _)| (status, String::new()))
                    .collect(),
            )
            .await;
            let scope = scope.clone();
            tokio::task::spawn_blocking(move || {
                for (status, success) in cases {
                    let result = if path == "/_unregister" {
                        client.unregister_registration(&scope)
                    } else {
                        client.admin_unregister(&scope.name, &scope.server_id)
                    };
                    if success {
                        result.unwrap();
                    } else {
                        assert!(
                            matches!(result, Err(HttpError::ServerError(actual, _)) if actual == status),
                            "{path} {status}: {result:?}",
                        );
                    }
                }
            })
            .await
            .unwrap();
            server.abort();
            assert_eq!(requests.load(Ordering::Relaxed), cases.len());
        }
    }

    #[tokio::test]
    async fn truncated_4xx_control_error_keeps_status_and_does_not_retry() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{\"version\":",
                    )
                    .await;
                let _ = stream.shutdown().await;
            }
        });

        let client = RelayControlClient::new_with_config(
            &format!("http://{addr}"),
            &Default::default(),
            RelayControlClientConfig {
                timeout: Duration::from_secs(2),
                retry_attempts: 3,
                retry_delay: Duration::from_millis(5),
            },
        )
        .unwrap();
        let err = client
            .post_json_with_retry("/_register", &serde_json::json!({"name": "r"}), &[200])
            .await
            .unwrap_err();
        server.abort();

        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "received 4xx headers must not retry even when error body is truncated"
        );
        match err {
            HttpError::ServerError(409, body) => {
                let envelope: c2_error::C2ErrorEnvelope = serde_json::from_str(&body).unwrap();
                let parsed = c2_error::C2Error::from_envelope(envelope).unwrap();
                assert_eq!(parsed.code, c2_error::ErrorCode::ProtocolViolation);
                assert_eq!(
                    parsed.details.get("reason").map(String::as_str),
                    Some("error_body_read_failed")
                );
            }
            other => panic!("expected ServerError(409, ...), got {other}"),
        }
    }
}
