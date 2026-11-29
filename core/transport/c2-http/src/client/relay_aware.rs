//! Relay-aware HTTP client with acquisition-time route selection.

use c2_mem::{BudgetedBuffer, DomainBudget, MemoryReservation};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;

use super::call_control::check_active;
use super::http_client::{HttpCallInput, HttpUnaryMode};
use super::{
    HttpCallControl, HttpClientPool, HttpError, HttpInputOwner, HttpResponseStream,
    HttpStreamCancellation, RelayControlClient, RelayResolvedRoutes, RelayRouteInfo,
};
use c2_config::{CallMetadata, LocalEndpointContext, RelayTlsTrust, ResolvedRelayClientConfig};
use c2_contract::ExpectedRouteContract;

/// Whether an HTTP call failure is proven to precede CRM dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpCallPhase {
    PreDispatch,
    DispatchUncertain,
}

/// An HTTP call failure paired with its authoritative dispatch phase.
#[derive(Debug)]
pub struct HttpCallError {
    phase: HttpCallPhase,
    source: HttpError,
}

impl HttpCallError {
    const fn new(phase: HttpCallPhase, source: HttpError) -> Self {
        Self { phase, source }
    }

    pub const fn phase(&self) -> HttpCallPhase {
        self.phase
    }

    pub const fn is_retry_safe(&self) -> bool {
        matches!(self.phase, HttpCallPhase::PreDispatch)
    }

    pub const fn source_error(&self) -> &HttpError {
        &self.source
    }

    pub fn into_source(self) -> HttpError {
        self.source
    }
}

impl std::fmt::Display for HttpCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "HTTP call failed during {:?}: {}",
            self.phase, self.source
        )
    }
}

impl std::error::Error for HttpCallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RelayAwareClientConfig {
    pub max_attempts: usize,
}

impl Default for RelayAwareClientConfig {
    fn default() -> Self {
        Self { max_attempts: 3 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayLocalIpcCandidate {
    pub address: String,
    pub server_id: String,
    pub server_instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayResolvedTarget {
    Ipc { candidate: RelayLocalIpcCandidate },
    Http { relay_url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedHttpTarget {
    relay_url: String,
}

impl RelayResolvedTarget {
    pub fn as_url(&self) -> &str {
        match self {
            Self::Ipc { candidate } => &candidate.address,
            Self::Http { relay_url, .. } => relay_url,
        }
    }
}

pub struct RelayAwareHttpClient {
    payload_budget: DomainBudget,
    control: Arc<RelayControlClient>,
    pool: &'static HttpClientPool,
    expected: ExpectedRouteContract,
    config: RelayAwareClientConfig,
    current: Mutex<Option<SelectedHttpTarget>>,
    anchor_allows_local_ipc: bool,
    local_endpoint_context: Option<LocalEndpointContext>,
    default_local_endpoint_context: OnceLock<Option<LocalEndpointContext>>,
    http_only: bool,
}

impl RelayAwareHttpClient {
    pub fn new(
        relay_url: &str,
        expected: ExpectedRouteContract,
        policy: &ResolvedRelayClientConfig,
        config: RelayAwareClientConfig,
    ) -> Result<Self, HttpError> {
        Self::new_with_budget(
            relay_url,
            expected,
            policy,
            config,
            DomainBudget::from_limits(&c2_config::DomainLimits::default()),
        )
    }

    /// Use the caller's role domain for calls and HTTP probe errors.
    pub fn new_with_budget(
        relay_url: &str,
        expected: ExpectedRouteContract,
        policy: &ResolvedRelayClientConfig,
        config: RelayAwareClientConfig,
        budget: DomainBudget,
    ) -> Result<Self, HttpError> {
        let control = Arc::new(RelayControlClient::new_with_config(
            relay_url,
            policy,
            Default::default(),
        )?);
        Self::new_with_control_and_budget(control, expected, config, budget)
    }

    pub fn new_with_control(
        control: Arc<RelayControlClient>,
        expected: ExpectedRouteContract,
        config: RelayAwareClientConfig,
    ) -> Result<Self, HttpError> {
        Self::new_with_control_and_budget(
            control,
            expected,
            config,
            DomainBudget::from_limits(&c2_config::DomainLimits::default()),
        )
    }

    /// Use a shared control client and the caller's role domain.
    pub fn new_with_control_and_budget(
        control: Arc<RelayControlClient>,
        expected: ExpectedRouteContract,
        config: RelayAwareClientConfig,
        budget: DomainBudget,
    ) -> Result<Self, HttpError> {
        c2_config::ensure_owner_process()?;
        c2_contract::validate_expected_route_contract(&expected)
            .map_err(|err| HttpError::InvalidInput(err.to_string()))?;
        // HTTP construction must not require a local logon SID or resolve an IPC
        // root. Local selection derives the platform default lazily.
        Ok(Self {
            payload_budget: budget,
            local_endpoint_context: None,
            default_local_endpoint_context: OnceLock::new(),
            http_only: false,
            anchor_allows_local_ipc: relay_anchor_allows_local_ipc(control.base_url()),
            control,
            pool: HttpClientPool::instance()?,
            expected,
            config,
            current: Mutex::new(None),
        })
    }

    /// Project the context whose endpoints the caller can open. Namespace agreement
    /// only proposes an IPC candidate; the caller still validates handshake identity
    /// and the complete expected route contract before using it.
    pub fn with_local_endpoint_context(mut self, context: &LocalEndpointContext) -> Self {
        self.local_endpoint_context = Some(context.clone());
        *self.current.get_mut() = None;
        self
    }

    /// Disable local candidate selection without constructing a placeholder
    /// endpoint context. Remote-only callers need no local platform capability.
    pub fn with_http_only(mut self) -> Self {
        self.http_only = true;
        *self.current.get_mut() = None;
        self
    }

    pub fn allows_local_ipc(&self) -> bool {
        self.anchor_allows_local_ipc && !self.http_only
    }

    /// The exact context used to compare local candidates. This observation is
    /// pure; it never binds/connects or freezes a Runtime's configuration.
    pub fn local_ipc_context(&self) -> Option<&LocalEndpointContext> {
        if !self.allows_local_ipc() {
            return None;
        }
        self.local_endpoint_context.as_ref().or_else(|| {
            self.default_local_endpoint_context
                .get_or_init(|| LocalEndpointContext::default_for_platform().ok())
                .as_ref()
        })
    }

    fn namespace_allows_local_ipc(&self, namespace: Option<&str>) -> bool {
        namespace.is_some_and(|namespace| {
            self.local_ipc_context()
                .is_some_and(|context| namespace == context.namespace_id())
        })
    }

    pub fn route_name(&self) -> &str {
        &self.expected.route_name
    }

    pub fn call(
        &self,
        method_name: &str,
        data: &[u8],
        metadata: &CallMetadata,
    ) -> Result<Vec<u8>, HttpError> {
        super::http_client::runtime()?
            .handle()
            .block_on(self.call_async(method_name, data, metadata))
    }

    /// Call with the owner's original scope guards and one shared, read-only
    /// input owner, including any caller-owned retention permit. Bodies retain
    /// that complete owner until their last slice is dropped; an attempt's
    /// completion alone does not release it. The data client has no reqwest
    /// total/upload timeout; inherited defaults, explicit deadlines and Unlimited
    /// belong to the caller's scope. No in-flight send is cancelled by this transport.
    pub async fn call_controlled_async(
        &self,
        method_name: &str,
        data: HttpInputOwner,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<BudgetedBuffer, HttpCallError> {
        self.call_inner_async(
            method_name,
            HttpCallInput::Owned(data),
            Some(control),
            HttpUnaryMode::Plain,
            metadata,
        )
        .await
        .map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    /// Submit a keyed unary call to the already selected source relay.
    pub async fn call_keyed_controlled_async(
        &self,
        method: &str,
        call_id: &str,
        data: HttpInputOwner,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<BudgetedBuffer, HttpCallError> {
        self.call_inner_async(
            method,
            HttpCallInput::Owned(data),
            Some(control),
            HttpUnaryMode::Keyed(call_id),
            metadata,
        )
        .await
        .map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    /// Attach to or replay an existing unary call via its source relay.
    pub async fn recover_call_controlled_async(
        &self,
        method: &str,
        call_id: &str,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<BudgetedBuffer, HttpCallError> {
        self.call_inner_async(
            method,
            HttpCallInput::Borrowed(&[]),
            Some(control),
            HttpUnaryMode::Recover(call_id),
            metadata,
        )
        .await
        .map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    /// Read the source relay's outcome snapshot using independent control admission.
    pub async fn query_call_async(
        &self,
        call_id: &str,
        metadata: &CallMetadata,
    ) -> Result<c2_wire::rpc::WireCallOutcome, HttpCallError> {
        let query = async {
            c2_config::validate_call_id(call_id).map_err(HttpError::InvalidInput)?;
            let _permit = self
                .payload_budget
                .reserve_control_operation()
                .map_err(|error| {
                    let code = if error.reason == c2_mem::RetentionRejectReason::Closed {
                        c2_error::ErrorCode::ResourceClosed
                    } else {
                        c2_error::ErrorCode::CallCapacityExceeded
                    };
                    HttpError::LocalCallRejected(c2_error::C2Error::new(
                        code,
                        "relay query admission refused",
                    ))
                })?;
            let target = self.selected_http_target()?;
            let client = self.acquire_route_client(&target.relay_url, None)?;
            client
                .client
                .query_call_route_async(&self.expected, call_id, metadata)
                .await
        };
        query
            .await
            .map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    /// Issue one route-bound streaming business POST to the selected target. The
    /// returned actor retains the original operation slot through CALL_END.
    #[doc(hidden)]
    pub async fn stream_controlled_async(
        &self,
        method_name: &str,
        data: HttpInputOwner,
        send_headroom: MemoryReservation,
        completion_owner: Box<dyn Send>,
        cancellation: HttpStreamCancellation,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<HttpResponseStream, HttpCallError> {
        let result = self
            .stream_inner_async(
                method_name,
                data,
                send_headroom,
                completion_owner,
                cancellation,
                control,
                metadata,
            )
            .await;
        result.map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    /// Start a route-bound topic subscription over the selected HTTP relay.
    ///
    /// Topic subscriptions always enter through the anchor relay rather than
    /// the resolved route's relay: the anchor's TopicHub then collapses every
    /// local subscriber of a remote route into one cross-relay upstream, so
    /// R subscribers on one anchor never multiply the wide-area link.
    pub async fn subscribe_controlled_async(
        &self,
        topic_name: &str,
        options: c2_wire::rpc::WireSubscribeOptions,
        completion_owner: Box<dyn Send>,
        cancellation: super::HttpStreamCancellation,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<super::HttpTopicSubscription, HttpCallError> {
        let result = async {
            check_active(Some(control))?;
            let target = self.selected_http_target()?;
            let anchor = self.control.base_url().trim_end_matches('/');
            let relay_url = if target.relay_url.trim_end_matches('/') == anchor {
                target.relay_url
            } else {
                anchor.to_string()
            };
            let client = self.acquire_route_client(&relay_url, Some(control))?;
            client
                .client
                .topic_route_async(
                    &self.expected,
                    topic_name,
                    options,
                    control.payload_budget().unwrap_or(&self.payload_budget),
                    completion_owner,
                    cancellation,
                    control,
                    metadata,
                )
                .await
        }
        .await;
        result.map_err(|source| HttpCallError::new(http_call_error_phase(&source), source))
    }

    async fn stream_inner_async(
        &self,
        method_name: &str,
        data: HttpInputOwner,
        send_headroom: MemoryReservation,
        completion_owner: Box<dyn Send>,
        cancellation: HttpStreamCancellation,
        control: &HttpCallControl,
        metadata: &CallMetadata,
    ) -> Result<HttpResponseStream, HttpError> {
        check_active(Some(control))?;
        let target = self.selected_http_target()?;
        let client = self.acquire_route_client(&target.relay_url, Some(control))?;
        client
            .client
            .stream_route_async(
                &self.expected,
                method_name,
                HttpCallInput::Owned(data),
                control.payload_budget().unwrap_or(&self.payload_budget),
                send_headroom,
                completion_owner,
                cancellation,
                control,
                metadata,
            )
            .await
    }

    pub fn connect(&self) -> Result<(), HttpError> {
        super::http_client::runtime()?
            .handle()
            .block_on(self.connect_async())
    }

    /// Resolve/probe using the caller's single connection budget.
    pub fn resolve_target_with_deadline(
        &self,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedTarget, HttpError> {
        super::connect_deadline::check(deadline, "relay_resolve")?;
        super::http_client::runtime_with_deadline(deadline)?
            .handle()
            .block_on(self.select_target_with_local_exclusions_async(true, &[], false, deadline))
    }

    pub fn resolve_http_target_with_deadline(
        &self,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedTarget, HttpError> {
        super::connect_deadline::check(deadline, "relay_resolve")?;
        super::http_client::runtime_with_deadline(deadline)?
            .handle()
            .block_on(self.select_target_with_local_exclusions_async(false, &[], false, deadline))
    }

    pub fn resolve_target_after_local_ipc_failures_with_deadline(
        &self,
        failed_candidates: &[RelayLocalIpcCandidate],
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedTarget, HttpError> {
        super::connect_deadline::check(deadline, "relay_resolve")?;
        super::http_client::runtime_with_deadline(deadline)?
            .handle()
            .block_on(self.select_target_with_local_exclusions_async(
                true,
                failed_candidates,
                true,
                deadline,
            ))
    }

    async fn connect_async(&self) -> Result<(), HttpError> {
        match self.select_target_async(false).await? {
            RelayResolvedTarget::Http { .. } => Ok(()),
            RelayResolvedTarget::Ipc { .. } => unreachable!("HTTP selection cannot return IPC"),
        }
    }

    async fn select_target_async(
        &self,
        prefer_local_ipc: bool,
    ) -> Result<RelayResolvedTarget, HttpError> {
        self.select_target_with_local_exclusions_async(
            prefer_local_ipc,
            &[],
            false,
            c2_config::ConnectDeadline::default(),
        )
        .await
    }

    async fn select_target_with_local_exclusions_async(
        &self,
        prefer_local_ipc: bool,
        excluded_local_ipc_candidates: &[RelayLocalIpcCandidate],
        fallback_denied_when_only_excluded: bool,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedTarget, HttpError> {
        c2_config::ensure_owner_process()?;
        let attempts = self.config.max_attempts.max(1);
        let mut last_error = None;

        for attempt in 0..attempts {
            super::connect_deadline::check(deadline, "relay_resolve")?;
            let routes = match self.resolve_routes_async(prefer_local_ipc, deadline).await {
                Ok(routes) if !routes.routes.is_empty() => routes,
                Ok(_) if fallback_denied_when_only_excluded => {
                    return Err(HttpError::ServerError(
                        409,
                        fallback_denied_body(self.route_name(), excluded_local_ipc_candidates),
                    ));
                }
                Ok(_) => {
                    return Err(HttpError::ServerError(
                        404,
                        resource_not_found_body(self.route_name()),
                    ));
                }
                Err(err) if fallback_denied_when_only_excluded && route_not_found(&err) => {
                    return Err(HttpError::ServerError(
                        409,
                        fallback_denied_body(self.route_name(), excluded_local_ipc_candidates),
                    ));
                }
                Err(err) => {
                    if resolve_retryable(&err) && attempt + 1 < attempts {
                        last_error = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            };
            let namespace_allows_local_ipc = prefer_local_ipc
                && self.namespace_allows_local_ipc(routes.local_endpoint_namespace.as_deref());
            let had_routes_before_local_exclusion = !routes.routes.is_empty();
            let routes =
                filter_failed_local_ipc_candidates(routes.routes, excluded_local_ipc_candidates);
            if routes.is_empty()
                && fallback_denied_when_only_excluded
                && had_routes_before_local_exclusion
            {
                return Err(HttpError::ServerError(
                    409,
                    fallback_denied_body(self.route_name(), excluded_local_ipc_candidates),
                ));
            }

            if let Some(candidate) = select_local_ipc_candidate(
                prefer_local_ipc,
                self.anchor_allows_local_ipc && namespace_allows_local_ipc,
                &routes,
                &self.expected,
            ) {
                *super::connect_deadline::lock(&self.current, deadline, "relay_select")? = None;
                return Ok(RelayResolvedTarget::Ipc { candidate });
            }

            let ordered = self.order_routes_with_deadline(routes, deadline)?;
            if ordered.is_empty() {
                return Err(last_error.unwrap_or_else(|| {
                    HttpError::ServerError(404, resource_not_found_body(self.route_name()))
                }));
            }

            for route in ordered {
                let relay_url = route
                    .relay_url
                    .as_deref()
                    .expect("validated relay target")
                    .trim_end_matches('/')
                    .to_string();
                let client =
                    match self.acquire_route_client_with_deadline(&relay_url, None, deadline) {
                        Ok(client) => client,
                        Err(err @ HttpError::LocalCallRejected(_)) => return Err(err),
                        Err(err) => {
                            last_error = Some(err);
                            continue;
                        }
                    };

                let probe = super::connect_deadline::run(
                    deadline,
                    "relay_probe",
                    client.client.probe_route_async(&self.expected),
                )
                .await;
                match probe {
                    Ok(()) => {
                        *super::connect_deadline::lock(&self.current, deadline, "relay_select")? =
                            Some(SelectedHttpTarget {
                                relay_url: relay_url.clone(),
                            });
                        return Ok(RelayResolvedTarget::Http { relay_url });
                    }
                    Err(err @ HttpError::LocalCallRejected(_)) => return Err(err),
                    Err(err) if route_not_found(&err) => last_error = Some(err),
                    Err(err) if terminal_route_refusal(&err) => return Err(err),
                    Err(err) => {
                        last_error = Some(err);
                    }
                }
            }

            if attempt + 1 < attempts {
                super::connect_deadline::run(deadline, "relay_retry", async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(())
                })
                .await?;
            }
        }

        Err(last_error.unwrap_or_else(|| {
            HttpError::ServerError(404, resource_not_found_body(self.route_name()))
        }))
    }

    pub(crate) async fn call_async(
        &self,
        method_name: &str,
        data: &[u8],
        metadata: &CallMetadata,
    ) -> Result<Vec<u8>, HttpError> {
        self.call_inner_async(
            method_name,
            HttpCallInput::Borrowed(data),
            None,
            HttpUnaryMode::Plain,
            metadata,
        )
        .await
        .map(|buffer| buffer.into_parts().0)
    }

    async fn call_inner_async(
        &self,
        method_name: &str,
        data: HttpCallInput<'_>,
        control: Option<&HttpCallControl>,
        mode: HttpUnaryMode<'_>,
        metadata: &CallMetadata,
    ) -> Result<BudgetedBuffer, HttpError> {
        let budget = control
            .and_then(HttpCallControl::payload_budget)
            .unwrap_or(&self.payload_budget);
        check_active(control)?;
        let target = self.selected_http_target()?;
        let client = self.acquire_route_client(&target.relay_url, control)?;
        client
            .client
            .call_route_async(
                &self.expected,
                method_name,
                data,
                budget,
                control,
                mode,
                metadata,
            )
            .await
    }

    fn selected_http_target(&self) -> Result<SelectedHttpTarget, HttpError> {
        c2_config::ensure_owner_process()?;
        self.current.lock().clone().ok_or_else(|| {
            HttpError::InvalidInput("HTTP route target has not been acquired".into())
        })
    }

    async fn resolve_routes_async(
        &self,
        prefer_local_ipc: bool,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        let routes = self
            .resolve_with_endpoint_context_async(prefer_local_ipc, deadline)
            .await?;
        let raw_routes_non_empty = !routes.routes.is_empty();
        let local_endpoint_namespace = routes.local_endpoint_namespace;
        let mut filtered = filter_routes_by_expected_contract(routes.routes, &self.expected);
        if raw_routes_non_empty && filtered.is_empty() {
            return Err(HttpError::ServerError(
                409,
                crm_contract_mismatch_body(self.route_name()),
            ));
        }
        let anchor_url = reqwest::Url::parse(self.control.base_url())
            .map_err(|_| HttpError::InvalidInput("invalid relay anchor URL".into()))?;
        for route in &mut filtered {
            normalize_resolved_target(
                &anchor_url,
                self.control.base_url(),
                route,
                &self.control.policy().tls_trust,
            )?;
        }
        Ok(RelayResolvedRoutes {
            routes: filtered,
            local_endpoint_namespace,
        })
    }

    async fn resolve_with_endpoint_context_async(
        &self,
        prefer_local_ipc: bool,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayResolvedRoutes, HttpError> {
        // A supplied Runtime snapshot may be advertised on HTTP-only paths too;
        // only local selection may lazily request the platform default/SID.
        let context = self.local_endpoint_context.as_ref().or_else(|| {
            if prefer_local_ipc {
                self.local_ipc_context()
            } else {
                None
            }
        });
        match context {
            Some(context) => {
                self.control
                    .resolve_matching_with_context_deadline_async(&self.expected, context, deadline)
                    .await
            }
            None => {
                self.control
                    .resolve_matching_with_namespace_deadline_async(&self.expected, deadline)
                    .await
            }
        }
    }

    fn acquire_route_client(
        &self,
        relay_url: &str,
        control: Option<&HttpCallControl>,
    ) -> Result<RelayPoolGuard, HttpError> {
        self.acquire_route_client_with_deadline(
            relay_url,
            control,
            c2_config::ConnectDeadline::default(),
        )
    }

    fn acquire_route_client_with_deadline(
        &self,
        relay_url: &str,
        control: Option<&HttpCallControl>,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<RelayPoolGuard, HttpError> {
        check_active(control)?;
        let client = self
            .pool
            .acquire_lease(relay_url, self.control.policy(), deadline);
        // The mutex/build wait is complete; rejection also drops the acquired lease.
        check_active(control)?;
        super::connect_deadline::check(deadline, "relay_pool_acquire")?;
        client
    }

    fn order_routes_with_deadline(
        &self,
        routes: Vec<RelayRouteInfo>,
        deadline: c2_config::ConnectDeadline,
    ) -> Result<Vec<RelayRouteInfo>, HttpError> {
        let current =
            super::connect_deadline::lock(&self.current, deadline, "relay_select")?.clone();
        let Some(current) = current else {
            return Ok(routes);
        };
        let mut preferred = Vec::new();
        let mut rest = Vec::new();
        for route in routes {
            if route
                .relay_url
                .as_deref()
                .expect("validated relay target")
                .trim_end_matches('/')
                == current.relay_url
            {
                preferred.push(route);
            } else {
                rest.push(route);
            }
        }
        preferred.extend(rest);
        Ok(preferred)
    }
}

type RelayPoolGuard = super::pool::HttpPoolLease;

fn response_error_parts(error: &HttpError) -> Option<(u16, &[u8])> {
    match error {
        HttpError::ServerError(status, body) => Some((*status, body.as_bytes())),
        HttpError::ResponseError(status, body) => Some((*status, body.as_slice())),
        _ => None,
    }
}

fn proven_control_refusal(error: &HttpError) -> Option<c2_error::C2Error> {
    let (status, body) = response_error_parts(error)?;
    crate::decode_control_error(status, body)
}

fn route_not_found(error: &HttpError) -> bool {
    proven_control_refusal(error)
        .is_some_and(|error| error.code == c2_error::ErrorCode::ResourceNotFound)
}

fn terminal_route_refusal(error: &HttpError) -> bool {
    use c2_error::ErrorCode::*;

    response_error_parts(error)
        .and_then(|(status, body)| crate::http_wire::matched_control_error(status, body))
        .is_some_and(|error| match error.code {
            RouteConflict | ContractMismatch | IdentityMismatch => true,
            ProtocolViolation => {
                error.details.get("stage").map(String::as_str) != Some("call_metadata_validation")
            }
            _ => false,
        })
}

fn http_call_error_phase(error: &HttpError) -> HttpCallPhase {
    match error {
        HttpError::LocalCallRejected(error)
            if error
                .details
                .get("transport_phase")
                .is_some_and(|phase| phase == "dispatch_uncertain") =>
        {
            HttpCallPhase::DispatchUncertain
        }
        HttpError::InvalidInput(_) | HttpError::LocalCallRejected(_) => HttpCallPhase::PreDispatch,
        error if proven_control_refusal(error).is_some() => HttpCallPhase::PreDispatch,
        _ => HttpCallPhase::DispatchUncertain,
    }
}

#[cfg(test)]
fn relay_error_code_is(body: &str, expected: c2_error::ErrorCode) -> bool {
    let Ok(envelope) = serde_json::from_str::<c2_error::C2ErrorEnvelope>(body) else {
        return false;
    };
    c2_error::C2Error::from_envelope(envelope).is_ok_and(|err| err.code == expected)
}

fn resource_not_found_body(route_name: &str) -> String {
    canonical_relay_error_body(
        c2_error::ErrorCode::ResourceNotFound,
        &format!("route not found: {route_name}"),
        route_name,
    )
}

fn crm_contract_mismatch_body(route_name: &str) -> String {
    canonical_relay_error_body(
        c2_error::ErrorCode::ContractMismatch,
        &format!("CRM contract mismatch for route {route_name}"),
        route_name,
    )
}

fn fallback_denied_body(route_name: &str, failed_candidates: &[RelayLocalIpcCandidate]) -> String {
    let last_failed = failed_candidates.last();
    let mut details = serde_json::Map::new();
    details.insert("route".to_string(), json!(route_name));
    details.insert(
        "reason".to_string(),
        json!("only_failed_local_ipc_candidates"),
    );
    details.insert(
        "failed_local_ipc_candidates".to_string(),
        json!(failed_candidates.len().to_string()),
    );
    if let Some(candidate) = last_failed {
        details.insert("ipc_address".to_string(), json!(candidate.address));
        details.insert("server_id".to_string(), json!(candidate.server_id));
        details.insert(
            "server_instance_id".to_string(),
            json!(candidate.server_instance_id),
        );
    }
    json!({
        "version": c2_error::ERROR_WIRE_VERSION,
        "code": u16::from(c2_error::ErrorCode::FallbackDenied),
        "name": c2_error::ErrorCode::FallbackDenied.name(),
        "message": format!("same local relay HTTP fallback denied for route {route_name}"),
        "details": details,
    })
    .to_string()
}

fn canonical_relay_error_body(
    code: c2_error::ErrorCode,
    message: &str,
    route_name: &str,
) -> String {
    json!({
        "version": c2_error::ERROR_WIRE_VERSION,
        "code": u16::from(code),
        "name": code.name(),
        "message": message,
        "details": {
            "route": route_name,
        },
    })
    .to_string()
}

fn resolve_retryable(err: &HttpError) -> bool {
    matches!(
        err,
        HttpError::Transport(_) | HttpError::Request(_) | HttpError::ServerError(500..=599, _)
    )
}

fn select_local_ipc_candidate(
    prefer_local_ipc: bool,
    anchor_allows_local_ipc: bool,
    routes: &[RelayRouteInfo],
    expected: &ExpectedRouteContract,
) -> Option<RelayLocalIpcCandidate> {
    if !prefer_local_ipc || !anchor_allows_local_ipc {
        return None;
    }
    routes.iter().find_map(|route| {
        if !route_matches_expected_contract(route, expected) {
            return None;
        }
        Some(RelayLocalIpcCandidate {
            address: route.ipc_address.clone()?,
            server_id: route.server_id.clone()?,
            server_instance_id: route.server_instance_id.clone()?,
        })
    })
}

fn filter_failed_local_ipc_candidates(
    routes: Vec<RelayRouteInfo>,
    failed_candidates: &[RelayLocalIpcCandidate],
) -> Vec<RelayRouteInfo> {
    if failed_candidates.is_empty() {
        return routes;
    }
    routes
        .into_iter()
        .filter(|route| {
            !failed_candidates
                .iter()
                .any(|failed| route_matches_local_ipc_candidate(route, failed))
        })
        .collect()
}

fn route_matches_local_ipc_candidate(
    route: &RelayRouteInfo,
    failed: &RelayLocalIpcCandidate,
) -> bool {
    route.ipc_address.as_deref() == Some(failed.address.as_str())
        && route.server_id.as_deref() == Some(failed.server_id.as_str())
        && route.server_instance_id.as_deref() == Some(failed.server_instance_id.as_str())
}

fn filter_routes_by_expected_contract(
    routes: Vec<RelayRouteInfo>,
    expected: &ExpectedRouteContract,
) -> Vec<RelayRouteInfo> {
    routes
        .into_iter()
        .filter(|route| route_matches_expected_contract(route, expected))
        .collect()
}

fn route_matches_expected_contract(
    route: &RelayRouteInfo,
    expected: &ExpectedRouteContract,
) -> bool {
    route.name == expected.route_name
        && route.crm_ns == expected.crm_ns
        && route.crm_name == expected.crm_name
        && route.crm_ver == expected.crm_ver
        && route.abi_hash == expected.abi_hash
        && route.signature_hash == expected.signature_hash
}

fn relay_anchor_allows_local_ipc(anchor_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(anchor_url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    is_loopback_url(&parsed)
}

fn is_loopback_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let ip_host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || ip_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

fn validate_resolved_target(
    anchor: &reqwest::Url,
    relay_url: &str,
    trust: &RelayTlsTrust,
) -> Result<(), HttpError> {
    let target = crate::parse_relay_url(relay_url)
        .ok_or_else(|| HttpError::InvalidInput("invalid resolved relay URL".into()))?;
    if anchor.scheme() == "https" && target.scheme() == "http" && !is_loopback_url(&target) {
        return Err(HttpError::InvalidInput(
            "HTTPS relay resolved to a non-loopback HTTP target".into(),
        ));
    }
    if matches!(trust, RelayTlsTrust::CertSha256(_))
        && target.scheme() == "https"
        && target.origin() != anchor.origin()
    {
        return Err(HttpError::InvalidInput(
            "relay certificate pin cannot be used for a different HTTPS origin".into(),
        ));
    }
    Ok(())
}

fn normalize_resolved_target(
    anchor: &reqwest::Url,
    anchor_base: &str,
    route: &mut RelayRouteInfo,
    trust: &RelayTlsTrust,
) -> Result<(), HttpError> {
    if route.proxy_via_anchor {
        route.relay_url = Some(anchor_base.to_owned());
    } else {
        let target = route
            .relay_url
            .as_deref()
            .ok_or_else(|| HttpError::InvalidInput("resolved relay URL is required".into()))?;
        validate_resolved_target(anchor, target, trust)?;
    }
    Ok(())
}

#[cfg(all(test, feature = "relay"))]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[tokio::test]
    async fn connect_deadline_cancels_unresponsive_resolve_then_recovers() {
        use std::sync::atomic::AtomicBool;
        let responsive = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let business_calls = Arc::clone(&calls);
        let (data_url, data_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(
                    crate::CALL_PATH,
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
        let error = client
            .select_target_with_local_exclusions_async(true, &[], false, connect_budget(50))
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_connect_expired(error, "relay_resolve");
        responsive.store(true, Ordering::SeqCst);
        assert_eq!(
            client
                .select_target_with_local_exclusions_async(false, &[], false, connect_budget(1000))
                .await
                .unwrap()
                .as_url(),
            data_url
        );
        assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        registry_handle.abort();
        data_handle.abort();
    }

    #[tokio::test]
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
                    crate::CALL_PATH,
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
            client
                .select_target_with_local_exclusions_async(false, &[], false, connect_budget(200))
                .await
                .unwrap_err(),
            "relay_probe",
        );
        assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        stall_probe.store(false, Ordering::SeqCst);
        client
            .select_target_with_local_exclusions_async(false, &[], false, connect_budget(1000))
            .await
            .unwrap();
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(HttpClientPool::instance().unwrap().refcount(&data_url), 0);
        registry_handle.abort();
        data_handle.abort();
    }

    #[tokio::test]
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
            client
                .select_target_with_local_exclusions_async(false, &[], false, connect_budget(150))
                .await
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

    #[test]
    fn anchor_proxy_uses_anchor_path_and_direct_targets_are_validated() {
        let anchor_base = "https://lab.example.com/c2";
        let anchor = reqwest::Url::parse(anchor_base).unwrap();
        let trust = RelayTlsTrust::SystemDefault;
        let mut route = route_info("grid".into(), "http://insecure.example".into());
        route.relay_url = None;
        route.proxy_via_anchor = true;
        normalize_resolved_target(&anchor, anchor_base, &mut route, &trust).unwrap();
        assert_eq!(route.relay_url.as_deref(), Some(anchor_base));
        route.proxy_via_anchor = false;
        route.relay_url = None;
        assert!(normalize_resolved_target(&anchor, anchor_base, &mut route, &trust).is_err());
        route.relay_url = Some("http://insecure.example".into());
        assert!(normalize_resolved_target(&anchor, anchor_base, &mut route, &trust).is_err());
        route.relay_url = Some("http://127.0.0.1:8080".into());
        normalize_resolved_target(&anchor, anchor_base, &mut route, &trust).unwrap();

        let mut value = serde_json::to_value(&route).unwrap();
        let fields = value.as_object_mut().unwrap();
        fields.remove("proxy_via_anchor");
        fields.remove("relay_url");
        let defaulted: RelayRouteInfo = serde_json::from_value(value.clone()).unwrap();
        assert!(!defaulted.proxy_via_anchor);
        assert!(defaulted.relay_url.is_none());
        value["proxy_via_anchor"] = serde_json::json!("true");
        assert!(serde_json::from_value::<RelayRouteInfo>(value).is_err());
    }

    #[tokio::test]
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
        let target = client.select_target_async(false).await;
        server.abort();
        assert_eq!(target.unwrap().as_url(), anchor);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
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
        let result = client.select_target_async(false).await;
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

    fn canonical_error_json(
        code: u16,
        name: &str,
        message: &str,
        route: &str,
    ) -> serde_json::Value {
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

    #[test]
    fn retry_proof_requires_canonical_not_found_and_never_capacity_or_crm_failure() {
        let missing = HttpError::ServerError(
            404,
            canonical_error_json(701, "ResourceNotFound", "route not found", "grid").to_string(),
        );
        assert!(route_not_found(&missing));
        assert_eq!(http_call_error_phase(&missing), HttpCallPhase::PreDispatch);

        let mut rejected = canonical_error_json(701, "ResourceNotFound", "not executed", "grid");
        rejected["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(404, rejected.to_string())),
            HttpCallPhase::PreDispatch
        );
        let mut unsupported =
            canonical_error_json(716, "UnsupportedCallMode", "not executed", "grid");
        unsupported["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(406, unsupported.to_string())),
            HttpCallPhase::PreDispatch
        );
        let bytes = unsupported.to_string().into_bytes();
        assert_eq!(
            http_call_error_phase(&HttpError::ResponseError(406, bytes)),
            HttpCallPhase::PreDispatch
        );
        let mut unavailable =
            canonical_error_json(702, "ResourceUnavailable", "not executed", "grid");
        unavailable["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(503, unavailable.to_string())),
            HttpCallPhase::PreDispatch
        );

        let mut capacity_rejected =
            canonical_error_json(717, "CallCapacityExceeded", "not executed", "grid");
        capacity_rejected["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(502, capacity_rejected.to_string())),
            HttpCallPhase::DispatchUncertain
        );
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(503, capacity_rejected.to_string())),
            HttpCallPhase::PreDispatch
        );
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(413, capacity_rejected.to_string())),
            HttpCallPhase::PreDispatch
        );
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(
                413,
                "<html>Request Entity Too Large</html>".to_string()
            )),
            HttpCallPhase::DispatchUncertain
        );

        let mut conflict_504 =
            canonical_error_json(719, "RouteConflict", "gateway timeout", "grid");
        conflict_504["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(504, conflict_504.to_string())),
            HttpCallPhase::DispatchUncertain
        );

        let mut unknown_future =
            canonical_error_json(720, "FutureRefusal", "unrecognized code", "grid");
        unknown_future["details"]["dispatch_phase"] = json!("pre_dispatch");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(503, unknown_future.to_string())),
            HttpCallPhase::DispatchUncertain
        );

        let mut failed_after_callback = rejected.clone();
        failed_after_callback["details"]["dispatch_phase"] = json!("dispatch_uncertain");
        assert_eq!(
            http_call_error_phase(&HttpError::ServerError(
                500,
                failed_after_callback.to_string()
            )),
            HttpCallPhase::DispatchUncertain
        );

        let capacity = canonical_error_json(702, "ResourceUnavailable", "capacity", "grid");
        for error in [
            HttpError::ServerError(502, capacity.to_string()),
            HttpError::ServerError(429, capacity.to_string()),
            HttpError::ServerError(404, "ResourceNotFound in an untrusted body".into()),
            HttpError::CrmError({
                let bytes = canonical_error_json(701, "ResourceNotFound", "user error", "grid")
                    .to_string()
                    .into_bytes();
                let budget = crate::payload::memory_only_budget(bytes.capacity() as u64);
                let reservation = budget
                    .reserve_memory_blocking(bytes.capacity() as u64, None)
                    .unwrap();
                BudgetedBuffer::new(bytes, reservation)
            }),
            HttpError::Transport("connection lost after POST".into()),
        ] {
            assert!(!route_not_found(&error));
            assert_eq!(
                http_call_error_phase(&error),
                HttpCallPhase::DispatchUncertain
            );
        }
    }

    #[test]
    fn contract_identity_and_protocol_probe_refusals_are_terminal() {
        for (status, code, name) in [
            (409, 709, "ContractMismatch"),
            (409, 710, "IdentityMismatch"),
            (502, 713, "ProtocolViolation"),
        ] {
            let refusal = HttpError::ServerError(
                status,
                canonical_error_json(code, name, "route refused", "grid").to_string(),
            );
            assert!(terminal_route_refusal(&refusal));
        }
        assert!(!terminal_route_refusal(&HttpError::ServerError(
            409,
            "untrusted ContractMismatch text".into(),
        )));
    }

    #[test]
    fn admission_and_metadata_refusals_keep_the_selected_route_usable() {
        for (status, code, name, stage) in [
            (403, 724, "AdmissionDenied", None),
            (
                400,
                713,
                "ProtocolViolation",
                Some("call_metadata_validation"),
            ),
        ] {
            let mut body = canonical_error_json(code, name, "this call was refused", "grid");
            body["details"]["dispatch_phase"] = json!("pre_dispatch");
            if let Some(stage) = stage {
                body["details"]["stage"] = json!(stage);
            }
            let error = HttpError::ResponseError(status, body.to_string().into_bytes());
            assert_eq!(http_call_error_phase(&error), HttpCallPhase::PreDispatch);
            assert!(!terminal_route_refusal(&error));
            assert!(!route_not_found(&error));
        }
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

    async fn dispatch_uncertain_unavailable(
        Query(CallQuery { route }): Query<CallQuery>,
    ) -> Response {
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
            [(
                super::super::LOCAL_ENDPOINT_NAMESPACE_HEADER,
                context.namespace_id(),
            )],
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
            [(
                super::super::LOCAL_ENDPOINT_NAMESPACE_HEADER,
                context.namespace_id(),
            )],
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

    async fn acquire_http(client: &RelayAwareHttpClient) {
        assert!(matches!(
            client.select_target_async(false).await.unwrap(),
            RelayResolvedTarget::Http { .. }
        ));
    }

    #[tokio::test]
    async fn not_found_post_is_not_replayed_and_explicit_reacquisition_selects_new_relay() {
        let (missing_url, missing_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(not_found_call)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let error = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(route_not_found(&error));
        assert_eq!(
            resolve_count.load(Ordering::SeqCst),
            1,
            "one logical call does not replay its POST"
        );
        drop(error);
        acquire_http(&client).await;
        let next = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap();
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

    #[tokio::test]
    async fn connect_selects_reachable_route_before_first_call() {
        let stale_url = "http://127.0.0.1:9".to_string();
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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

        client.connect_async().await.unwrap();
        assert_eq!(
            client
                .current
                .lock()
                .as_ref()
                .map(|target| target.relay_url.as_str()),
            Some(live_url.as_str())
        );
        let bytes = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap();
        assert_eq!(bytes, b"ok:payload");

        registry_handle.abort();
        live_handle.abort();
    }

    #[test]
    fn http_policy_never_requires_a_local_scope() {
        for anchor in ["http://127.0.0.1:9", "https://relay.example"] {
            let client = RelayAwareHttpClient::new(
                anchor,
                expected_contract(),
                &Default::default(),
                RelayAwareClientConfig::default(),
            )
            .unwrap();
            assert!(client.default_local_endpoint_context.get().is_none());
            let client = client.with_http_only();
            assert!(!client.allows_local_ipc());
            assert!(client.local_ipc_context().is_none());
            assert!(!client.namespace_allows_local_ipc(None));
            assert!(client.default_local_endpoint_context.get().is_none());
        }
    }

    #[test]
    fn unavailable_local_scope_proposes_http_without_a_fake_context() {
        let client = RelayAwareHttpClient::new(
            "http://127.0.0.1:9",
            expected_contract(),
            &Default::default(),
            RelayAwareClientConfig::default(),
        )
        .unwrap();
        // Synthetic result of a failed platform/SID lookup, without OS or env
        // mutation. There is no replacement SID/context and no local I/O.
        client.default_local_endpoint_context.set(None).unwrap();
        assert!(client.local_ipc_context().is_none());
        assert!(!client.namespace_allows_local_ipc(None));
        assert!(!client.namespace_allows_local_ipc(Some(&"f".repeat(64))));
    }

    async fn assert_namespace_selection(
        context: &LocalEndpointContext,
        response_namespaces: Vec<axum::http::HeaderValue>,
        body_namespace: String,
        expected: Result<bool, &str>,
    ) {
        use super::super::LOCAL_ENDPOINT_NAMESPACE_HEADER;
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
                .route(crate::CALL_PATH, post(live_call)),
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
        let result = client.select_target_async(true).await;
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
                    assert_eq!(
                        client
                            .call_async("step", b"namespace", &CallMetadata::empty())
                            .await
                            .unwrap(),
                        b"ok:namespace"
                    );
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
    #[tokio::test]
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

    #[tokio::test]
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

        let target = client.select_target_async(true).await.unwrap();
        assert_eq!(target.as_url(), "ipc://local-grid");
        assert_eq!(
            resolve_count.load(Ordering::SeqCst),
            1,
            "local IPC target selection should not probe or iterate HTTP routes"
        );

        registry_handle.abort();
    }

    #[tokio::test]
    async fn local_ipc_failure_selects_distinct_http_candidate_only() {
        let (live_url, live_handle) =
            spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK })))
                .await;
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

        let target = client
            .select_target_with_local_exclusions_async(
                true,
                std::slice::from_ref(&failed),
                true,
                c2_config::ConnectDeadline::default(),
            )
            .await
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

    #[tokio::test]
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

        let err = client
            .select_target_with_local_exclusions_async(
                true,
                std::slice::from_ref(&failed),
                true,
                c2_config::ConnectDeadline::default(),
            )
            .await
            .unwrap_err();

        assert!(
            matches!(&err, HttpError::ServerError(409, body) if relay_error_code_is(body.as_str(), c2_error::ErrorCode::FallbackDenied))
        );
        assert_eq!(resolve_count.load(Ordering::SeqCst), 1);
        registry_handle.abort();
    }

    #[tokio::test]
    async fn local_failure_with_empty_fresh_resolution_is_fallback_denied() {
        for status in [200, 404] {
            let (url, task) = spawn_app(Router::new().route(
                "/_resolve/{name}",
                get(move || async move {
                    let body = if status == 200 {
                        "[]".to_string()
                    } else {
                        resource_not_found_body("grid")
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
            let error = client
                .select_target_with_local_exclusions_async(
                    true,
                    &[failed],
                    true,
                    c2_config::ConnectDeadline::default(),
                )
                .await
                .unwrap_err();
            assert!(matches!(&error, HttpError::ServerError(409, body)
                if relay_error_code_is(body, c2_error::ErrorCode::FallbackDenied)));
            task.abort();
        }
    }

    #[test]
    fn failed_local_ipc_exclusion_uses_endpoint_identity() {
        let failed = RelayLocalIpcCandidate {
            address: "ipc://local-grid".to_string(),
            server_id: "local-grid".to_string(),
            server_instance_id: "inst-local-grid".to_string(),
        };
        let refreshed_same_endpoint = RelayRouteInfo {
            ipc_address: Some("ipc://local-grid".to_string()),
            server_id: Some("local-grid".to_string()),
            server_instance_id: Some("inst-local-grid".to_string()),

            ..route_info("grid".to_string(), "http://127.0.0.1:8080".to_string())
        };

        assert!(
            filter_failed_local_ipc_candidates(vec![refreshed_same_endpoint], &[failed]).is_empty(),
            "the failed endpoint identity must stay excluded"
        );
    }

    #[tokio::test]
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
        let result = client
            .select_target_with_local_exclusions_async(
                true,
                &[failed],
                true,
                c2_config::ConnectDeadline::default(),
            )
            .await;
        task.abort();
        let _ = task.await;
        assert!(matches!(result, Err(HttpError::ServerError(409, body))
            if relay_error_code_is(&body, c2_error::ErrorCode::FallbackDenied)));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wrong_contract_response_is_rejected_without_repeated_lookup() {
        let (live_url, live_handle) =
            spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK })))
                .await;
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

        let error = client.connect_async().await.unwrap_err();
        assert!(matches!(error, HttpError::ServerError(409, _)));
        assert_eq!(
            resolve_count.load(Ordering::SeqCst),
            1,
            "one acquisition resolves once before rejecting a mismatched contract"
        );

        registry_handle.abort();
        live_handle.abort();
    }

    #[tokio::test]
    async fn expected_crm_headers_are_sent_on_probe_and_call() {
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(probe_requires_expected_crm_headers))
                .route(crate::CALL_PATH, post(call_requires_expected_crm_headers)),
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

        client.connect_async().await.unwrap();
        let bytes = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap();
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

    #[test]
    fn local_ipc_selection_requires_loopback_anchor() {
        let routes = vec![RelayRouteInfo {
            relay_url: Some("http://relay.example".to_string()),
            ipc_address: Some("ipc://local-grid".to_string()),
            server_id: Some("local-grid".to_string()),
            server_instance_id: Some("inst-local-grid".to_string()),
            ..route_info("grid".to_string(), "http://relay.example".to_string())
        }];

        assert_eq!(
            select_local_ipc_candidate(true, true, &routes, &expected_contract())
                .map(|candidate| candidate.address),
            Some("ipc://local-grid".to_string())
        );
        assert_eq!(
            select_local_ipc_candidate(true, false, &routes, &expected_contract()),
            None
        );
        assert_eq!(
            select_local_ipc_candidate(false, true, &routes, &expected_contract()),
            None
        );

        assert!(relay_anchor_allows_local_ipc("http://127.0.0.1:8080"));
        assert!(relay_anchor_allows_local_ipc("http://[::1]:8080"));
        assert!(relay_anchor_allows_local_ipc("http://localhost:8080"));
        assert!(!relay_anchor_allows_local_ipc("http://192.0.2.10:8080"));
        assert!(!relay_anchor_allows_local_ipc("http://relay.example:8080"));
    }

    #[test]
    fn local_ipc_selection_requires_identity_complete_route() {
        let complete = RelayRouteInfo {
            ipc_address: Some("ipc://grid-server".to_string()),
            server_id: Some("grid-server".to_string()),
            server_instance_id: Some("inst-a".to_string()),
            ..route_info("grid".to_string(), "http://127.0.0.1:8080".to_string())
        };
        let missing_instance = RelayRouteInfo {
            server_instance_id: None,
            ..complete.clone()
        };
        let missing_server_id = RelayRouteInfo {
            server_id: None,
            ..complete.clone()
        };

        assert_eq!(
            select_local_ipc_candidate(true, true, &[missing_instance], &expected_contract()),
            None,
        );
        assert_eq!(
            select_local_ipc_candidate(true, true, &[missing_server_id], &expected_contract()),
            None,
        );
        assert_eq!(
            select_local_ipc_candidate(
                true,
                true,
                std::slice::from_ref(&complete),
                &expected_contract(),
            ),
            Some(RelayLocalIpcCandidate {
                address: "ipc://grid-server".to_string(),
                server_id: "grid-server".to_string(),
                server_instance_id: "inst-a".to_string(),
            }),
        );
    }

    #[test]
    fn relay_resolved_ipc_target_carries_expected_identity() {
        let route = RelayRouteInfo {
            ipc_address: Some("ipc://grid-server".to_string()),
            server_id: Some("grid-server".to_string()),
            server_instance_id: Some("inst-a".to_string()),
            ..route_info("grid".to_string(), "http://127.0.0.1:8080".to_string())
        };

        let candidate = select_local_ipc_candidate(true, true, &[route], &expected_contract())
            .expect("candidate");
        assert_eq!(candidate.address, "ipc://grid-server");
        assert_eq!(candidate.server_id, "grid-server");
        assert_eq!(candidate.server_instance_id, "inst-a");
    }

    #[test]
    fn crm_contract_filter_runs_before_local_ipc_selection() {
        let mismatched_local = RelayRouteInfo {
            ipc_address: Some("ipc://wrong-grid".to_string()),
            server_id: Some("wrong-grid".to_string()),
            server_instance_id: Some("inst-wrong".to_string()),
            crm_ns: "other.grid".to_string(),
            ..route_info("grid".to_string(), "http://127.0.0.1:8080".to_string())
        };
        let mismatched_crm_name = RelayRouteInfo {
            ipc_address: Some("ipc://wrong-model".to_string()),
            server_id: Some("wrong-model".to_string()),
            server_instance_id: Some("inst-wrong-model".to_string()),
            crm_name: "OtherGrid".to_string(),
            ..route_info("grid".to_string(), "http://127.0.0.1:8082".to_string())
        };
        let matched_http = route_info("grid".to_string(), "http://127.0.0.1:8081".to_string());

        let filtered = filter_routes_by_expected_contract(
            vec![mismatched_local, mismatched_crm_name, matched_http.clone()],
            &expected_contract(),
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].relay_url, matched_http.relay_url);
        assert_eq!(
            select_local_ipc_candidate(true, true, &filtered, &expected_contract()),
            None
        );
    }

    #[tokio::test]
    async fn generic_502_does_not_prove_route_not_found() {
        let (bad_url, bad_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(generic_bad_gateway)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let err = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(matches!(err, HttpError::ResponseError(502, _)));
        assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

        registry_handle.abort();
        bad_handle.abort();
        live_handle.abort();
    }

    #[tokio::test]
    async fn misleading_502_text_does_not_prove_route_not_found() {
        let (bad_url, bad_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(misleading_bad_gateway)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let err = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(matches!(err, HttpError::ResponseError(502, _)));
        assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

        registry_handle.abort();
        bad_handle.abort();
        live_handle.abort();
    }

    #[tokio::test]
    async fn structured_404_waits_for_explicit_reacquisition_without_replay() {
        let (stale_url, stale_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(stale_not_found)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let error = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(route_not_found(&error));
        assert_eq!(
            resolve_count.load(Ordering::SeqCst),
            1,
            "one logical call does not replay its POST"
        );
        drop(error);
        acquire_http(&client).await;
        let next = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(route_not_found(&next));
        assert_eq!(
            resolve_count.load(Ordering::SeqCst),
            2,
            "explicit reacquisition performs a fresh resolution"
        );

        registry_handle.abort();
        stale_handle.abort();
        live_handle.abort();
    }

    #[tokio::test]
    async fn bare_business_404_is_dispatch_uncertain_for_every_call_mode() {
        let (url, server) =
            spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK })))
                .await;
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
        acquire_http(&client).await;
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
        let budget = crate::payload::memory_only_budget(64);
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
            assert!(!route_not_found(error.source_error()));
            assert!(!terminal_route_refusal(error.source_error()));
            assert!(matches!(
                error.source_error(),
                HttpError::ResponseError(404, _)
            ));
        }
        registry_task.abort();
        server.abort();
    }

    #[tokio::test]
    async fn generic_404_does_not_prove_route_not_found() {
        let (bad_url, bad_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(generic_not_found)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let err = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
        assert!(matches!(err, HttpError::ResponseError(404, _)));
        assert_eq!(resolve_count.load(Ordering::SeqCst), 1);

        registry_handle.abort();
        bad_handle.abort();
        live_handle.abort();
    }

    #[tokio::test]
    async fn ambiguous_call_failure_is_not_replayed() {
        let (bad_url, bad_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(transient_unavailable)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

        let err = client
            .call_async("step", b"payload", &CallMetadata::empty())
            .await
            .unwrap_err();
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

    #[tokio::test]
    async fn canonical_dispatch_uncertain_failure_is_not_replayed() {
        let (bad_url, bad_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(dispatch_uncertain_unavailable)),
        )
        .await;
        let (live_url, live_handle) = spawn_app(
            Router::new()
                .route("/_probe/{route}", get(|| async { StatusCode::OK }))
                .route(crate::CALL_PATH, post(live_call)),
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
        acquire_http(&client).await;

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

    #[tokio::test]
    async fn connect_retries_transient_resolve_5xx() {
        let (live_url, live_handle) =
            spawn_app(Router::new().route("/_probe/{route}", get(|| async { StatusCode::OK })))
                .await;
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

        client.connect_async().await.unwrap();
        assert_eq!(
            client
                .current
                .lock()
                .as_ref()
                .map(|target| target.relay_url.as_str()),
            Some(live_url.as_str())
        );
        assert_eq!(resolve_count.load(Ordering::SeqCst), 2);

        registry_handle.abort();
        live_handle.abort();
    }

    mod stream_body_failures {
        use super::*;
        use crate::stream_wire::{
            self, HttpStreamRecordKind, HttpStreamStatus, HttpStreamTerminal,
        };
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
                bounded(probe_socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ))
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
            acquire_http(&client).await;
            (client, task)
        }

        // Requirement 9b4.4: a real reset in ITEM_DATA preserves the delivered
        // owner, refunds the partial item and slot, and is dispatch-uncertain.
        #[tokio::test]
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
            let control = HttpCallControl::new(|| Ok(()), || Ok(()))
                .with_payload_budget(budget.clone(), None);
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
            assert_eq!(
                http_call_error_phase(&error),
                HttpCallPhase::DispatchUncertain
            );
            let terminal = bounded(stream.completion()).await.unwrap_err();
            assert_eq!(
                http_call_error_phase(&terminal),
                HttpCallPhase::DispatchUncertain
            );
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
        #[tokio::test]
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
            let control = HttpCallControl::new(|| Ok(()), || Ok(()))
                .with_payload_budget(budget.clone(), None);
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
            let control = HttpCallControl::new(|| Ok(()), || Ok(()))
                .with_payload_budget(budget.clone(), None);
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
                assert_eq!(
                    http_call_error_phase(outcome),
                    HttpCallPhase::DispatchUncertain
                );
                assert!(
                    matches!(outcome, HttpError::Transport(message) if message.contains(expected)),
                    "expected a peer end inside the record: {outcome:?}"
                );
            }
        }

        // Requirement 9b4.3(b): a too-small Content-Length truncates ITEM_DATA
        // before CALL_END. As in ipc-handshake.md's Server streams rule, a peer
        // end without CALL_END is dispatch-uncertain; earlier items stay valid.
        #[tokio::test]
        async fn short_content_length_mid_item_is_dispatch_uncertain() {
            truncated_response_is_dispatch_uncertain(true).await;
        }

        // Requirement 9b4.3(b): a too-small Content-Length truncates CALL_END,
        // so no complete terminal is available. Treat the end as peer end,
        // matching the same IPC rule, and retain the earlier complete item.
        #[tokio::test]
        async fn short_content_length_mid_call_end_is_dispatch_uncertain() {
            truncated_response_is_dispatch_uncertain(false).await;
        }
    }

    #[test]
    fn http_call_error_phase_rejects_contradictory_404_and_array_envelopes() {
        fn response_error(status: u16, body: &[u8]) -> HttpError {
            HttpError::ResponseError(status, body.to_vec())
        }

        let ok_404 = response_error(
            404,
            br#"{"version":1,"code":701,"name":"ResourceNotFound","message":"missing","details":{}}"#,
        );
        assert_eq!(http_call_error_phase(&ok_404), HttpCallPhase::PreDispatch);

        for uncertain in [
            response_error(
                404,
                br#"{"version":1,"code":701,"name":"ResourceNotFound","message":"missing","details":{"dispatch_phase":"dispatch_uncertain"}}"#,
            ),
            response_error(
                404,
                br#"{"version":1,"code":701,"name":"ResourceNotFound","message":"missing","details":{"transport_phase":"dispatch_uncertain"}}"#,
            ),
            response_error(
                503,
                br#"[1,717,"CallCapacityExceeded","array",{"dispatch_phase":"pre_dispatch"}]"#,
            ),
            response_error(
                404,
                b"{\"version\":1,\"code\":701,\"name\":\"ResourceNotFound\",\"message\":\"missing\",\"details\":{},\"extra\":\"bad\xff\"}",
            ),
            response_error(
                503,
                b"\xef\xbb\xbf{\"version\":1,\"code\":717,\"name\":\"CallCapacityExceeded\",\"message\":\"cap\",\"details\":{\"dispatch_phase\":\"pre_dispatch\"}}",
            ),
            response_error(
                503,
                b"{\"version\":1,\"code\":717,\"name\":\"CallCapacityExceeded\",\"message\":\"bad \\ud800\",\"details\":{\"dispatch_phase\":\"pre_dispatch\"}}",
            ),
            response_error(
                503,
                b"{\"version\":1,\"code\":717,\"name\":\"CallCapacityExceeded\",\"message\":\"cap\",\"details\":{\"k\":1,\"k\":\"ok\",\"dispatch_phase\":\"pre_dispatch\"}}",
            ),
        ] {
            assert_eq!(
                http_call_error_phase(&uncertain),
                HttpCallPhase::DispatchUncertain,
                "expected DispatchUncertain for {uncertain:?}"
            );
        }
    }
}
