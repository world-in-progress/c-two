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
                    client.client.probe_route_async(&self.expected, deadline),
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
    matching_routes: &[RelayRouteInfo],
) -> Option<RelayLocalIpcCandidate> {
    if !prefer_local_ipc || !anchor_allows_local_ipc {
        return None;
    }
    matching_routes.iter().find_map(|route| {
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

#[cfg(test)]
mod tests {
    use super::*;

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
            HttpError::ResponseError(404, b"plain upstream 404".to_vec()),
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
            assert!(!terminal_route_refusal(&error));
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
            select_local_ipc_candidate(true, true, &routes).map(|candidate| candidate.address),
            Some("ipc://local-grid".to_string())
        );
        assert_eq!(select_local_ipc_candidate(true, false, &routes), None);
        assert_eq!(select_local_ipc_candidate(false, true, &routes), None);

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
            select_local_ipc_candidate(true, true, &[missing_instance]),
            None,
        );
        assert_eq!(
            select_local_ipc_candidate(true, true, &[missing_server_id]),
            None,
        );
        assert_eq!(
            select_local_ipc_candidate(true, true, &[complete]),
            Some(RelayLocalIpcCandidate {
                address: "ipc://grid-server".to_string(),
                server_id: "grid-server".to_string(),
                server_instance_id: "inst-a".to_string(),
            }),
        );
    }

    #[tokio::test]
    async fn relay_discovery_filters_contract_before_selecting_local_ipc() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_url = format!("http://{}", listener.local_addr().unwrap());
        let context = LocalEndpointContext::default_for_platform().unwrap();
        let namespace = context.namespace_id().to_owned();
        let matched_local = RelayRouteInfo {
            ipc_address: Some("ipc://grid-server".to_string()),
            server_id: Some("grid-server".to_string()),
            server_instance_id: Some("inst-a".to_string()),
            ..route_info("grid".to_string(), relay_url.clone())
        };
        let mismatched_name = RelayRouteInfo {
            ipc_address: Some("ipc://wrong-model".to_string()),
            server_id: Some("wrong-model".to_string()),
            server_instance_id: Some("inst-wrong-model".to_string()),
            crm_name: "OtherGrid".to_string(),
            ..matched_local.clone()
        };
        let mismatched_namespace = RelayRouteInfo {
            ipc_address: Some("ipc://wrong-grid".to_string()),
            server_id: Some("wrong-grid".to_string()),
            server_instance_id: Some("inst-wrong-grid".to_string()),
            crm_ns: "other.grid".to_string(),
            ..matched_local.clone()
        };
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut [0; 2048]).await.unwrap() > 0);
            let body =
                serde_json::to_string(&[mismatched_namespace, mismatched_name, matched_local])
                    .unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nx-c2-local-namespace: {namespace}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let client = RelayAwareHttpClient::new(
            &relay_url,
            expected_contract(),
            &Default::default(),
            RelayAwareClientConfig::default(),
        )
        .unwrap()
        .with_local_endpoint_context(&context);
        let target = client.select_target_async(true).await.unwrap();
        server.await.unwrap();
        let RelayResolvedTarget::Ipc { candidate } = target else {
            panic!("expected a local IPC target, got {target:?}");
        };
        assert_eq!(candidate.address, "ipc://grid-server");
        assert_eq!(candidate.server_id, "grid-server");
        assert_eq!(candidate.server_instance_id, "inst-a");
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
