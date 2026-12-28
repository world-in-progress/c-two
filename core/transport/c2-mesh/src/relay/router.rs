//! Axum router for the multi-upstream relay server.

use std::collections::BTreeMap;
#[cfg(test)]
use std::convert::Infallible;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::{Body, BodyDataStream, Bytes, HttpBody},
    extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use futures::StreamExt;

use crate::relay::authority::{
    ClaimedRouteContract, ControlError, LocalRegistration, LocalRouteOwner, RegisterPreparation,
    RegistrationWithdrawal, RouteAttestationError, RouteAuthority,
    attest_ipc_pending_route_contract, attest_ipc_route_contract, read_ipc_route_contract,
};
use crate::relay::conn_pool::UpstreamLease;
use crate::relay::gossip::{broadcast_route_announce, broadcast_route_withdraw};
use crate::relay::iroh_transport::MeshLane;
use crate::relay::peer_forward;
use crate::relay::peer_handlers;
use crate::relay::route_table::valid_route_name;
use crate::relay::server::connect_register_attestation_client;
use crate::relay::state::{RegisterCommitResult, RelayState, UpstreamAcquireError};
use crate::relay::types::{
    Locality, PeerStatus, RouteEntry, RouteResolutionError, UpstreamEndpointKey,
};
use c2_config::CallMetadata;
use c2_http::client::{LOCAL_ENDPOINT_NAMESPACE_HEADER, validate_local_endpoint_namespace};
use c2_http::http_wire::{MAX_CONTROL_ERROR_BYTES, metadata_from_headers};
use c2_http::outcome_wire::{CALL_ID_HEADER, OutcomeJson};
use c2_http::payload::SegmentedPayload;
use c2_http::send_budget::{SendBufferPlan, SendBuffers, reserve_send_buffers};
use c2_http::{
    CALL_PATH, KEYED_PATH, OUTCOME_PATH, RECOVER_PATH, TOPIC_CONFIRM_PATH, TOPIC_SUBSCRIBE_PATH,
};
use c2_ipc::IpcClient;
#[cfg(test)]
use c2_mem::BudgetedBuffer;
use c2_mem::{DomainBudget, MemoryReservation, PayloadBufferError};
use c2_wire::rpc::CancelCause;
use tokio_util::sync::CancellationToken;

use super::compression::{self, ContentCoding};
use super::stream_control::ResponseStreamControl;
use super::transport::{ListenerSurface, TransportKind};

const CONTROL_BODY_LIMIT_BYTES: usize = 64 * 1024;
const EXPECTED_CRM_NS_HEADER: &str = "x-c2-expected-crm-ns";
const EXPECTED_CRM_NAME_HEADER: &str = "x-c2-expected-crm-name";
const EXPECTED_CRM_VER_HEADER: &str = "x-c2-expected-crm-ver";
const EXPECTED_ABI_HASH_HEADER: &str = "x-c2-expected-abi-hash";
const EXPECTED_SIGNATURE_HASH_HEADER: &str = "x-c2-expected-signature-hash";
const UNKNOWN_LENGTH_BODY_LIMIT_BYTES: u64 = 64 * 1024;
const REJECTED_BODY_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

fn unsupported_content_encoding() -> Response {
    c2_error_response(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        c2_error::ErrorCode::ProtocolViolation,
        "unsupported Content-Encoding",
        [("dispatch_phase", "pre_dispatch")],
    )
}

fn identity_content_encoding(headers: &HeaderMap) -> bool {
    matches!(
        compression::parse_content_encoding(headers),
        Ok(ContentCoding::Identity)
    )
}

fn call_content_encoding_allowed(
    headers: &HeaderMap,
    surface: ListenerSurface,
    recover: bool,
) -> bool {
    match compression::parse_content_encoding(headers) {
        Ok(ContentCoding::Identity) => true,
        Ok(ContentCoding::Zstd) => surface == ListenerSurface::IrohMesh && !recover,
        Err(_) => false,
    }
}

struct ReadyRequestClient {
    lease: UpstreamLease,
    binding: c2_ipc::RouteBinding,
    route: RouteEntry,
}

enum RequestClient {
    Ready(Box<ReadyRequestClient>),
    WatchUnavailable {
        route: Box<RouteEntry>,
        reason: String,
    },
    NotFound,
    RouteError(c2_ipc::IpcError),
    Unreachable,
}

#[derive(Debug)]
pub(super) struct ResponseFailure(Box<Response>);

impl ResponseFailure {
    fn new(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<Response> for ResponseFailure {
    fn from(response: Response) -> Self {
        Self::new(response)
    }
}

impl IntoResponse for ResponseFailure {
    fn into_response(self) -> Response {
        *self.0
    }
}

type ResponseResult<T> = Result<T, ResponseFailure>;

fn duplicate_route_response(
    state: &RelayState,
    name: &str,
    existing_address: Option<&str>,
    registrations: Option<String>,
) -> Response {
    let registrations = registrations.unwrap_or_else(|| {
        state.with_route_table(|table| {
            serde_json::to_string(&table.name_holders(name))
                .expect("registration metadata serializes")
        })
    });
    let mut details = BTreeMap::from([
        ("name".into(), name.into()),
        ("registrations".into(), registrations),
    ]);
    if let Some(address) = existing_address {
        details.insert("existing_address".into(), address.into());
    }
    control_error_response(
        StatusCode::CONFLICT,
        c2_error::C2Error::new(
            c2_error::ErrorCode::ResourceAlreadyRegistered,
            format!("route already registered: {name}"),
        )
        .with_details(details),
    )
}

fn route_resolution_error_response(
    surface: ListenerSurface,
    name: &str,
    error: RouteResolutionError,
) -> Response {
    let (status, code, registrations) = match error {
        RouteResolutionError::Conflict(registrations) => (
            StatusCode::CONFLICT,
            c2_error::ErrorCode::RouteConflict,
            registrations,
        ),
        RouteResolutionError::Unavailable(registrations) => (
            StatusCode::SERVICE_UNAVAILABLE,
            c2_error::ErrorCode::ResourceUnavailable,
            registrations,
        ),
    };
    let mut details = vec![
        ("route", name.to_owned()),
        ("dispatch_phase", "pre_dispatch".into()),
    ];
    if surface != ListenerSurface::PublicEdge {
        details.push((
            "registrations",
            serde_json::to_string(&registrations).expect("registration metadata serializes"),
        ));
    }
    c2_error_response(status, code, format!("{}: {name}", code.name()), details)
}

fn probe_route_conflict_response(
    surface: ListenerSurface,
    name: &str,
    error: RouteResolutionError,
) -> Response {
    let RouteResolutionError::Conflict(registrations) = error else {
        unreachable!("probe conflict helper handles RouteResolutionError::Conflict only");
    };
    let mut details = vec![("route", name.to_owned())];
    if surface != ListenerSurface::PublicEdge {
        details.push((
            "registrations",
            serde_json::to_string(&registrations).expect("registration metadata serializes"),
        ));
    }
    c2_error_response(
        StatusCode::CONFLICT,
        c2_error::ErrorCode::RouteConflict,
        format!("{}: {name}", c2_error::ErrorCode::RouteConflict.name()),
        details,
    )
}

fn probe_resource_not_found_response(route_name: &str) -> Response {
    c2_error_response(
        StatusCode::NOT_FOUND,
        c2_error::ErrorCode::ResourceNotFound,
        format!("route not found: {route_name}"),
        [("route", route_name.to_string())],
    )
}

fn resource_not_found_response(route_name: &str) -> Response {
    c2_error_response(
        StatusCode::NOT_FOUND,
        c2_error::ErrorCode::ResourceNotFound,
        format!("route not found: {route_name}"),
        [
            ("route", route_name.to_string()),
            ("dispatch_phase", "pre_dispatch".to_string()),
        ],
    )
}

fn resource_unavailable_response(route_name: &str, message: impl Into<String>) -> Response {
    c2_error_response(
        StatusCode::BAD_GATEWAY,
        c2_error::ErrorCode::ResourceUnavailable,
        message,
        [("route", route_name.to_string())],
    )
}

pub(super) fn phased_resource_unavailable_response(
    route_name: &str,
    message: impl Into<String>,
    dispatch_phase: &str,
) -> Response {
    c2_error_response(
        StatusCode::BAD_GATEWAY,
        c2_error::ErrorCode::ResourceUnavailable,
        message,
        [
            ("route", route_name.to_string()),
            ("dispatch_phase", dispatch_phase.to_string()),
        ],
    )
}

fn route_watch_unavailable_response(route_name: &str, reason: impl Into<String>) -> Response {
    c2_error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        c2_error::ErrorCode::RouteWatchUnavailable,
        format!("route watch unavailable for {route_name}"),
        [("route", route_name.to_string()), ("reason", reason.into())],
    )
}

fn phased_route_watch_unavailable_response(
    route_name: &str,
    reason: impl Into<String>,
) -> Response {
    c2_error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        c2_error::ErrorCode::RouteWatchUnavailable,
        format!("route watch unavailable for {route_name}"),
        [
            ("route", route_name.to_string()),
            ("reason", reason.into()),
            ("dispatch_phase", "pre_dispatch".to_string()),
        ],
    )
}

fn c2_error_response<I, K, V>(
    status: StatusCode,
    code: c2_error::ErrorCode,
    message: impl Into<String>,
    details: I,
) -> Response
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let details = details
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    control_error_response(
        status,
        c2_error::C2Error::new(code, message).with_details(details),
    )
}

pub(super) fn control_error_response(status: StatusCode, error: c2_error::C2Error) -> Response {
    #[derive(serde::Serialize)]
    struct Envelope<'a> {
        version: u16,
        code: u16,
        name: &'static str,
        message: &'a str,
        details: &'a BTreeMap<String, String>,
    }

    struct ControlBody(Vec<u8>);
    impl Write for ControlBody {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_CONTROL_ERROR_BYTES - self.0.len() {
                return Err(std::io::Error::other(
                    "control error exceeds its size limit",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut body = ControlBody(Vec::new());
    let mut envelope = Envelope {
        version: c2_error::ERROR_WIRE_VERSION,
        code: error.code.into(),
        name: error.code.name(),
        message: &error.message,
        details: &error.details,
    };
    if serde_json::to_writer(&mut body, &envelope).is_err() {
        // Keep the fields that establish call disposition. The small fallback
        // fits even when JSON escapes every byte of its message and details.
        let mut details = BTreeMap::from([("truncated".into(), "true".into())]);
        for key in [
            "dispatch_phase",
            "transport_phase",
            "stage",
            "cause",
            "reason",
        ] {
            if let Some(value) = error.details.get(key)
                && value.len() <= 64
            {
                details.insert(key.into(), value.clone());
            }
        }
        envelope.details = &details;
        envelope.message = &error.message[..error.message.floor_char_boundary(256)];
        body.0.clear();
        serde_json::to_writer(&mut body, &envelope).expect("truncated control error fits");
    }
    (status, [(header::CONTENT_TYPE, "application/json")], body.0).into_response()
}

fn call_metadata(headers: &HeaderMap) -> ResponseResult<CallMetadata> {
    metadata_from_headers(headers)
        .map_err(|error| control_error_response(StatusCode::BAD_REQUEST, error).into())
}

#[derive(Clone, Copy)]
struct DeclaredBodyLength(Result<Option<u64>, &'static str>);

pub(super) fn content_length_from_headers(
    headers: &HeaderMap,
) -> Result<Option<u64>, &'static str> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("Content-Length must appear at most once");
    }
    let raw = value
        .to_str()
        .map_err(|_| "Content-Length must be an ASCII unsigned integer")?;
    let content_length = raw
        .parse::<u64>()
        .map_err(|_| "Content-Length must be an unsigned integer")?;
    Ok(Some(content_length))
}

fn payload_too_large_response(
    route_name: &str,
    content_length: u64,
    max_payload_size: u64,
) -> Response {
    c2_error_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        c2_error::ErrorCode::CallCapacityExceeded,
        format!(
            "request payload size {content_length} exceeds max_payload_size {max_payload_size}"
        ),
        [
            ("route", route_name.to_string()),
            ("reason", "PayloadTooLarge".to_string()),
            ("content_length", content_length.to_string()),
            ("max_payload_size", max_payload_size.to_string()),
            ("dispatch_phase", "pre_dispatch".to_string()),
        ],
    )
}

fn unknown_length_too_large_response(route_name: &str, limit: u64, compressed: bool) -> Response {
    let header_name = if compressed {
        compression::DECODED_LENGTH_HEADER
    } else {
        "Content-Length"
    };
    (
        StatusCode::LENGTH_REQUIRED,
        Json(serde_json::json!({
            "error": "ContentLengthRequired",
            "route": route_name,
            "message": format!("streaming relay calls larger than {limit} bytes require {header_name}"),
        })),
    )
        .into_response()
}

#[derive(Debug, Default, serde::Deserialize)]
struct ResolveQuery {
    crm_ns: Option<String>,
    crm_name: Option<String>,
    crm_ver: Option<String>,
    abi_hash: Option<String>,
    signature_hash: Option<String>,
}

#[cfg(test)]
struct DataPlanePrecheckHook {
    state: std::sync::Weak<RelayState>,
    route_name: String,
    action: Box<dyn FnOnce() + Send + 'static>,
}

#[cfg(test)]
static DATA_PLANE_AFTER_PRECHECK_HOOKS: std::sync::Mutex<Vec<DataPlanePrecheckHook>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn set_data_plane_after_precheck_hook(
    state: &Arc<RelayState>,
    route_name: String,
    action: impl FnOnce() + Send + 'static,
) {
    DATA_PLANE_AFTER_PRECHECK_HOOKS
        .lock()
        .unwrap()
        .push(DataPlanePrecheckHook {
            state: Arc::downgrade(state),
            route_name,
            action: Box::new(action),
        });
}

#[cfg(test)]
fn run_data_plane_after_precheck_hook(state: &Arc<RelayState>, route_name: &str) {
    let hook = {
        let mut guard = DATA_PLANE_AFTER_PRECHECK_HOOKS.lock().unwrap();
        guard
            .iter()
            .position(|hook| {
                hook.route_name == route_name && hook.state.ptr_eq(&Arc::downgrade(state))
            })
            .map(|index| guard.remove(index))
    };
    if let Some(hook) = hook {
        (hook.action)();
    }
}

fn expected_crm_from_headers(
    route_name: &str,
    headers: &HeaderMap,
) -> ResponseResult<c2_contract::ExpectedRouteContract> {
    let crm_ns = headers
        .get(EXPECTED_CRM_NS_HEADER)
        .map(|value| value.to_str().map(str::to_string));
    let crm_name = headers
        .get(EXPECTED_CRM_NAME_HEADER)
        .map(|value| value.to_str().map(str::to_string));
    let crm_ver = headers
        .get(EXPECTED_CRM_VER_HEADER)
        .map(|value| value.to_str().map(str::to_string));
    let abi_hash = headers
        .get(EXPECTED_ABI_HASH_HEADER)
        .map(|value| value.to_str().map(str::to_string));
    let signature_hash = headers
        .get(EXPECTED_SIGNATURE_HASH_HEADER)
        .map(|value| value.to_str().map(str::to_string));

    match (crm_ns, crm_name, crm_ver, abi_hash, signature_hash) {
        (None, None, None, None, None) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidCrmTag",
                "message": "expected CRM headers and hash headers are required",
            })),
        )
            .into_response()
            .into()),
        (
            Some(Ok(crm_ns)),
            Some(Ok(crm_name)),
            Some(Ok(crm_ver)),
            Some(Ok(abi_hash)),
            Some(Ok(signature_hash)),
        ) => {
            let expected = c2_contract::ExpectedRouteContract {
                route_name: route_name.to_string(),
                crm_ns,
                crm_name,
                crm_ver,
                abi_hash,
                signature_hash,
            };
            if let Err(err) = c2_contract::validate_expected_route_contract(&expected) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "InvalidCrmTag",
                        "message": err.to_string(),
                    })),
                )
                    .into_response()
                    .into());
            }
            Ok(expected)
        }
        (Some(Err(_)), _, _, _, _)
        | (_, Some(Err(_)), _, _, _)
        | (_, _, Some(Err(_)), _, _)
        | (_, _, _, Some(Err(_)), _)
        | (_, _, _, _, Some(Err(_))) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidCrmTag",
                "message": "expected CRM headers must be valid UTF-8",
            })),
        )
            .into_response()
            .into()),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidCrmTag",
                "message": "expected CRM headers and hash headers must be supplied together",
            })),
        )
            .into_response()
            .into()),
    }
}

fn crm_contract_mismatch_response(route_name: &str) -> Response {
    c2_error_response(
        StatusCode::CONFLICT,
        c2_error::ErrorCode::ContractMismatch,
        format!("CRM contract mismatch for route {route_name}"),
        [("route", route_name.to_string())],
    )
}

fn phased_crm_contract_mismatch_response(route_name: &str) -> Response {
    c2_error_response(
        StatusCode::CONFLICT,
        c2_error::ErrorCode::ContractMismatch,
        format!("CRM contract mismatch for route {route_name}"),
        [
            ("route", route_name.to_string()),
            ("dispatch_phase", "pre_dispatch".to_string()),
        ],
    )
}

fn route_matches_expected_crm(
    route: &RouteEntry,
    expected: &c2_contract::ExpectedRouteContract,
) -> bool {
    route.name == expected.route_name
        && route.crm_ns == expected.crm_ns
        && route.crm_name == expected.crm_name
        && route.crm_ver == expected.crm_ver
        && route.abi_hash == expected.abi_hash
        && route.signature_hash == expected.signature_hash
}

fn register_contract_claim_from_body(
    route_name: &str,
    body: &serde_json::Value,
) -> ResponseResult<Option<c2_contract::ExpectedRouteContract>> {
    let crm_ns = register_body_string_field(body, "crm_ns")?;
    let crm_name = register_body_string_field(body, "crm_name")?;
    let crm_ver = register_body_string_field(body, "crm_ver")?;
    let abi_hash = register_body_string_field(body, "abi_hash")?;
    let signature_hash = register_body_string_field(body, "signature_hash")?;

    match (crm_ns, crm_name, crm_ver, abi_hash, signature_hash) {
        (None, None, None, None, None) => Ok(None),
        (Some(crm_ns), Some(crm_name), Some(crm_ver), Some(abi_hash), Some(signature_hash)) => {
            let claimed = c2_contract::ExpectedRouteContract {
                route_name: route_name.to_string(),
                crm_ns: crm_ns.to_string(),
                crm_name: crm_name.to_string(),
                crm_ver: crm_ver.to_string(),
                abi_hash: abi_hash.to_string(),
                signature_hash: signature_hash.to_string(),
            };
            if let Err(err) = c2_contract::validate_expected_route_contract(&claimed) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "InvalidCrmTag",
                        "message": err.to_string(),
                    })),
                )
                    .into_response()
                    .into());
            }
            Ok(Some(claimed))
        }
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidCrmTag",
                "message": "crm_ns, crm_name, crm_ver, abi_hash, and signature_hash must be supplied together",
            })),
        )
            .into_response()
            .into()),
    }
}

fn local_namespace_from_headers(headers: &HeaderMap) -> Result<Option<&str>, Response> {
    let mut values = headers.get_all(LOCAL_ENDPOINT_NAMESPACE_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let namespace = value.to_str().ok();
    if values.next().is_some()
        || namespace.is_none_or(|value| validate_local_endpoint_namespace(value).is_err())
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid local endpoint namespace").into_response());
    }
    Ok(namespace)
}

fn with_local_namespace_response(state: &RelayState, mut response: Response) -> Response {
    response.headers_mut().insert(
        LOCAL_ENDPOINT_NAMESPACE_HEADER,
        state
            .endpoint_context()
            .namespace_id()
            .parse()
            .expect("native namespace is valid ASCII"),
    );
    response
}

fn register_body_string_field<'a>(
    body: &'a serde_json::Value,
    field: &'static str,
) -> ResponseResult<Option<&'a str>> {
    match body.get(field) {
        Some(value) => value.as_str().map(Some).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "InvalidCrmTag",
                    "message": format!("{field} must be a string"),
                })),
            )
                .into_response()
                .into()
        }),
        None => Ok(None),
    }
}

fn register_body_bool_field(body: &serde_json::Value, field: &'static str) -> ResponseResult<bool> {
    match body.get(field) {
        Some(value) => value.as_bool().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "InvalidRegisterRequest",
                    "message": format!("{field} must be a boolean"),
                })),
            )
                .into_response()
                .into()
        }),
        None => Ok(false),
    }
}

fn register_body_u64_field(body: &serde_json::Value, field: &'static str) -> ResponseResult<u64> {
    match body.get(field) {
        Some(value) => match value.as_u64() {
            Some(value) if value > 0 => Ok(value),
            _ => Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "InvalidRegisterRequest",
                    "message": format!("{field} must be a positive integer"),
                })),
            )
                .into_response()
                .into()),
        },
        None => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidRegisterRequest",
                "message": format!("Missing \"{field}\""),
            })),
        )
            .into_response()
            .into()),
    }
}

fn origin_requires_local_route(route_name: &str) -> Response {
    phased_resource_unavailable_response(
        route_name,
        "origin-only request must target a local route",
        "pre_dispatch",
    )
}

enum RouteLookup {
    Call,
    Probe,
    Subscription,
}

/// Whether this listener surface proxies a peer route through the anchor
/// rather than directing clients to the owning relay's HTTP URL.
fn proxies_peer_route(surface: ListenerSurface, route: &RouteEntry) -> bool {
    route.locality == Locality::Peer
        && (surface == ListenerSurface::PublicEdge || route.address.http_url.is_none())
}

/// Calls already bound to a local relay keep that relay's registration.
/// Discovery and subscription use the live mesh view even for local routes.
fn data_plane_route(
    state: &RelayState,
    expected: &c2_contract::ExpectedRouteContract,
    surface: ListenerSurface,
    origin_only: bool,
    lookup: RouteLookup,
) -> ResponseResult<RouteEntry> {
    let name = &expected.route_name;
    let probe = matches!(lookup, RouteLookup::Probe);
    state.with_route_table(|table| {
        let local = table.local_route(name);
        if local.is_none() && origin_only && !table.peer_name_holders(name).is_empty() {
            return Err(origin_requires_local_route(name).into());
        }
        if matches!(lookup, RouteLookup::Call)
            && let Some(local) = local
        {
            return if route_matches_expected_crm(&local, expected) {
                Ok(local)
            } else {
                Err(phased_crm_contract_mismatch_response(name).into())
            };
        }
        match table.resolve_entry_matching(expected) {
            Ok(Some(route)) => {
                // On LocalControl, HTTP-reachable peer routes resolve directly
                // to the owning relay (proxy_via_anchor = false). Rejecting
                // stale data/probe hits with 404 lets clients follow migration
                // back to the owning relay or local IPC instead of double-hopping.
                if route.locality == Locality::Peer
                    && !matches!(lookup, RouteLookup::Subscription)
                    && !proxies_peer_route(surface, &route)
                {
                    return Err(if probe {
                        probe_resource_not_found_response(name)
                    } else {
                        resource_not_found_response(name)
                    }
                    .into());
                }
                Ok(route)
            }
            Ok(None) if !table.name_holders(name).is_empty() => Err(if probe {
                crm_contract_mismatch_response(name)
            } else {
                phased_crm_contract_mismatch_response(name)
            }
            .into()),
            Ok(None) => Err(if probe {
                probe_resource_not_found_response(name)
            } else {
                resource_not_found_response(name)
            }
            .into()),
            Err(error @ RouteResolutionError::Conflict(_)) if probe => {
                Err(probe_route_conflict_response(surface, name, error).into())
            }
            Err(error) => Err(route_resolution_error_response(surface, name, error).into()),
        }
    })
}

pub(crate) fn build_local_router(state: Arc<RelayState>) -> Router {
    let control_router = Router::new()
        .route("/_register", post(handle_register))
        .route("/_unregister", post(handle_unregister))
        .route("/_admin/unregister", post(handle_admin_unregister))
        .route("/_admin/force-leave", post(handle_admin_force_leave))
        .route("/_peers", get(handle_peers))
        .route("/_mesh", get(handle_mesh))
        .route("/_routes", get(handle_list_routes))
        .layer(DefaultBodyLimit::max(CONTROL_BODY_LIMIT_BYTES));
    finish_router(
        control_router
            .merge(peer_router())
            .merge(business_router())
            .merge(topic_confirmation_router()),
        state,
        ListenerSurface::LocalControl,
    )
}

fn peer_router() -> Router<Arc<RelayState>> {
    Router::new()
        .route("/_peer/sync", get(peer_handlers::handle_peer_sync))
        .route("/_peer/announce", post(peer_handlers::handle_peer_announce))
        .route("/_peer/join", post(peer_handlers::handle_peer_join))
        .route(
            "/_peer/heartbeat",
            post(peer_handlers::handle_peer_heartbeat),
        )
        .route("/_peer/leave", post(peer_handlers::handle_peer_leave))
        .route(
            "/_peer/force-leave",
            post(peer_handlers::handle_peer_force_leave),
        )
        .route("/_peer/digest", post(peer_handlers::handle_peer_digest))
        .layer(DefaultBodyLimit::max(CONTROL_BODY_LIMIT_BYTES))
}

pub(super) fn build_edge_router(state: Arc<RelayState>) -> Router {
    finish_router(business_router(), state, ListenerSurface::PublicEdge)
}

pub(super) fn build_mesh_router(state: Arc<RelayState>, lane: MeshLane) -> Router {
    let router = match lane {
        MeshLane::Control => peer_router()
            .merge(origin_control_router())
            .merge(topic_confirmation_router()),
        MeshLane::Data => origin_data_router(),
    };
    finish_router(router, state, ListenerSurface::IrohMesh)
}

fn business_router() -> Router<Arc<RelayState>> {
    Router::new()
        .route("/_resolve", get(handle_resolve_query))
        .route("/_resolve/{*name}", get(handle_resolve))
        .layer(DefaultBodyLimit::max(CONTROL_BODY_LIMIT_BYTES))
        .merge(origin_control_router())
        .merge(origin_data_router())
}

fn origin_control_router() -> Router<Arc<RelayState>> {
    Router::new()
        .route("/_probe", get(handle_probe_query))
        .route("/_probe/{*name}", get(handle_probe))
        .route(OUTCOME_PATH, get(query_call_handler))
        .route("/_calls/{token}", delete(cancel_stream_call))
        .route("/health", get(handle_health))
        .layer(DefaultBodyLimit::max(CONTROL_BODY_LIMIT_BYTES))
}

fn topic_confirmation_router() -> Router<Arc<RelayState>> {
    Router::new()
        .route(TOPIC_CONFIRM_PATH, post(topic_confirm_handler))
        .layer(DefaultBodyLimit::disable())
}

fn origin_data_router() -> Router<Arc<RelayState>> {
    Router::new()
        .route(KEYED_PATH, post(keyed_call_handler))
        .route(RECOVER_PATH, post(recover_call_handler))
        .route(CALL_PATH, post(call_handler))
        .route(TOPIC_SUBSCRIBE_PATH, post(topic_handler))
        .layer(DefaultBodyLimit::disable())
}

fn finish_router(
    router: Router<Arc<RelayState>>,
    state: Arc<RelayState>,
    surface: ListenerSurface,
) -> Router {
    router
        .with_state(state)
        .layer(axum::middleware::from_fn(finish_unread_body_rejection))
        .layer(Extension(surface))
}

#[derive(serde::Deserialize)]
struct TopicQuery {
    route: String,
    topic: String,
}

async fn topic_handler(
    State(state): State<Arc<RelayState>>,
    Query(TopicQuery {
        route: route_name,
        topic: topic_name,
    }): Query<TopicQuery>,
    control: Option<Extension<Arc<ResponseStreamControl>>>,
    transport: Option<Extension<TransportKind>>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !identity_content_encoding(&headers) {
        return unsupported_content_encoding();
    }
    let expected = match expected_crm_from_headers(&route_name, &headers) {
        Ok(expected) => expected,
        Err(response) => return response.into_response(),
    };
    if headers.get(header::ACCEPT).and_then(|v| v.to_str().ok())
        != Some(c2_http::topic_wire::MEDIA_TYPE)
        || headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v != "0")
        || headers.contains_key(header::TRANSFER_ENCODING)
    {
        return c2_error_response(
            StatusCode::BAD_REQUEST,
            c2_error::ErrorCode::ProtocolViolation,
            "invalid topic request headers",
            [("dispatch_phase", "pre_dispatch")],
        );
    }
    let metadata = match c2_http::http_wire::metadata_from_headers(&headers) {
        Ok(metadata) => metadata,
        Err(error) => return topic_error_response(error),
    };
    let start = match headers
        .get("x-c2-topic-start")
        .and_then(|v| v.to_str().ok())
    {
        Some("latest") => c2_wire::rpc::WireTopicStart::Latest,
        Some("next") => c2_wire::rpc::WireTopicStart::Next,
        _ => {
            return c2_error_response(
                StatusCode::BAD_REQUEST,
                c2_error::ErrorCode::ProtocolViolation,
                "invalid topic start",
                [("dispatch_phase", "pre_dispatch")],
            );
        }
    };
    let on_lag = match headers
        .get("x-c2-topic-on-lag")
        .and_then(|v| v.to_str().ok())
    {
        Some("skip") => c2_wire::rpc::WireLagPolicy::Skip,
        Some("error") => c2_wire::rpc::WireLagPolicy::Error,
        _ => {
            return c2_error_response(
                StatusCode::BAD_REQUEST,
                c2_error::ErrorCode::ProtocolViolation,
                "invalid topic lag policy",
                [("dispatch_phase", "pre_dispatch")],
            );
        }
    };
    let stream_control = control.map(|Extension(control)| control);
    let route = match data_plane_route(
        &state,
        &expected,
        surface,
        origin_only,
        RouteLookup::Subscription,
    ) {
        Ok(route) => route,
        Err(response) => return response.into_response(),
    };
    if let Err(error) =
        validate_topic_body(transport, body, state.config().request_body_idle_timeout).await
    {
        return topic_error_response(error);
    }
    let options = c2_wire::rpc::WireSubscribeOptions { start, on_lag };
    let (permit, tracked) = match state.forwarding.admit_subscription() {
        Ok(value) => value,
        Err(error) => return forwarding_capacity_response(&route_name, error.to_string()),
    };
    if route.locality == Locality::Peer {
        return match require_send(super::topic_hub::subscribe_remote(
            state,
            route,
            expected,
            topic_name,
            options,
            metadata,
            permit,
            tracked,
            stream_control,
        ))
        .await
        {
            Ok(response) => response,
            Err(error) => topic_error_response(error),
        };
    }
    let (lease, binding, current) =
        match acquire_request_client_for_route(state.clone(), &route).await {
            RequestClient::Ready(ready) => {
                let ReadyRequestClient {
                    lease,
                    binding,
                    route,
                } = *ready;
                (lease, binding, route)
            }
            RequestClient::WatchUnavailable { route, reason } => {
                return phased_route_watch_unavailable_response(&route.name, reason);
            }
            RequestClient::NotFound => {
                return resource_not_found_response(&route_name);
            }
            RequestClient::RouteError(error) => {
                return ipc_route_error_response(&route_name, &error, true);
            }
            RequestClient::Unreachable => {
                return phased_resource_unavailable_response(
                    &route_name,
                    "relay upstream unavailable",
                    "pre_dispatch",
                );
            }
        };
    if let Err(error) = state.resolve_matching(&expected) {
        return route_resolution_error_response(surface, &route_name, error);
    }
    match require_send(super::topic_hub::subscribe(
        state,
        current,
        topic_name,
        options,
        metadata,
        lease,
        binding,
        permit,
        tracked,
        stream_control,
        origin_only,
        surface == ListenerSurface::IrohMesh && compression::accepts_zstd(&headers),
    ))
    .await
    {
        Ok(response) => response,
        Err(error) => topic_error_response(error),
    }
}

async fn validate_topic_body(
    transport: Option<Extension<TransportKind>>,
    mut body: Body,
    idle_timeout: Duration,
) -> Result<(), c2_error::C2Error> {
    if matches!(transport, Some(Extension(TransportKind::Http2))) {
        return tokio::time::timeout(idle_timeout, async {
            while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
                if !frame.is_ok_and(|frame| frame.data_ref().is_none_or(Bytes::is_empty)) {
                    return Err(c2_error::C2Error::new(
                        c2_error::ErrorCode::ProtocolViolation,
                        "topic request body must be empty",
                    ));
                }
                tokio::task::consume_budget().await;
            }
            Ok(())
        })
        .await
        .map_err(|_| request_body_timeout_error())?;
    }
    Ok(())
}

fn topic_error_response(mut error: c2_error::C2Error) -> Response {
    error
        .details
        .entry("dispatch_phase".into())
        .or_insert_with(|| "pre_dispatch".into());
    let status = match error.code {
        c2_error::ErrorCode::CallDeadlineExceeded => StatusCode::REQUEST_TIMEOUT,
        c2_error::ErrorCode::AdmissionDenied => StatusCode::FORBIDDEN,
        c2_error::ErrorCode::ProtocolViolation => StatusCode::BAD_REQUEST,
        c2_error::ErrorCode::ResourceNotFound => StatusCode::NOT_FOUND,
        c2_error::ErrorCode::ContractMismatch | c2_error::ErrorCode::RouteConflict => {
            StatusCode::CONFLICT
        }
        c2_error::ErrorCode::ResourceClosed
        | c2_error::ErrorCode::CallCancelled
        | c2_error::ErrorCode::CallCapacityExceeded => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    };
    control_error_response(status, error)
}

fn require_send<F: std::future::Future + Send>(future: F) -> F {
    future
}

#[derive(Clone, Copy)]
struct OriginOnly(bool);

fn origin_only_from_headers(
    surface: ListenerSurface,
    headers: &HeaderMap,
) -> Result<OriginOnly, Response> {
    if surface == ListenerSurface::IrohMesh {
        return Ok(OriginOnly(true));
    }
    use super::peer_forward::ORIGIN_ONLY_HEADER;
    match c2_http::http_wire::single_header(headers, ORIGIN_ONLY_HEADER) {
        None if !headers.contains_key(ORIGIN_ONLY_HEADER) => Ok(OriginOnly(false)),
        Some("1") if surface == ListenerSurface::LocalControl => Ok(OriginOnly(true)),
        _ => Err(c2_error_response(
            StatusCode::BAD_REQUEST,
            c2_error::ErrorCode::ProtocolViolation,
            "invalid relay origin header",
            [("dispatch_phase", "pre_dispatch")],
        )),
    }
}

/// Confirm a late joiner's topic head through an origin-only subscription.
async fn topic_confirm_handler(
    State(state): State<Arc<RelayState>>,
    Query(TopicQuery {
        route: route_name,
        topic: topic_name,
    }): Query<TopicQuery>,
    transport: Option<Extension<TransportKind>>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    use super::topic_hub::{closed_confirmation, confirmation_deadline};
    use super::topic_remote::{
        EXPECTED_REGISTRATION_HEADER, UPSTREAM_TOKEN_HEADER, registration_fingerprint,
        valid_fingerprint, valid_token,
    };
    use c2_error::{C2Error, ErrorCode};
    use c2_http::http_wire::{metadata_from_headers, single_header};

    if !identity_content_encoding(&headers) {
        return unsupported_content_encoding();
    }
    if !origin_only
        || (headers.contains_key(header::CONTENT_LENGTH)
            && single_header(&headers, "content-length") != Some("0"))
        || headers.contains_key(header::TRANSFER_ENCODING)
    {
        return topic_error_response(C2Error::new(
            ErrorCode::ProtocolViolation,
            "invalid topic confirmation headers",
        ));
    }
    let metadata = match metadata_from_headers(&headers) {
        Ok(metadata) => metadata,
        Err(error) => return topic_error_response(error),
    };
    let expected = match expected_crm_from_headers(&route_name, &headers) {
        Ok(expected) => expected,
        Err(response) => return response.into_response(),
    };
    let Some(registration) = single_header(&headers, EXPECTED_REGISTRATION_HEADER)
        .filter(|value| valid_fingerprint(value))
    else {
        return topic_error_response(C2Error::new(
            ErrorCode::ProtocolViolation,
            "invalid topic confirmation registration fingerprint",
        ));
    };
    let Some(token) =
        single_header(&headers, UPSTREAM_TOKEN_HEADER).filter(|value| valid_token(value))
    else {
        return topic_error_response(C2Error::new(
            ErrorCode::ProtocolViolation,
            "invalid topic confirmation upstream token",
        ));
    };
    let Some(route) = state.local_route(&route_name) else {
        if state.with_route_table(|table| !table.peer_name_holders(&route_name).is_empty()) {
            return origin_requires_local_route(&route_name);
        }
        return topic_error_response(closed_confirmation());
    };
    let (Some(instance), Some(route_uid)) = (&route.server_instance_id, &route.route_uid) else {
        return topic_error_response(closed_confirmation());
    };
    if registration_fingerprint(instance, route_uid) != registration {
        return topic_error_response(closed_confirmation());
    }
    let Some(confirmation) = state
        .topics
        .confirmation(instance, route_uid, &topic_name, token)
    else {
        return topic_error_response(closed_confirmation());
    };
    if !confirmation.is_live() {
        return topic_error_response(closed_confirmation());
    }
    if !route_matches_expected_crm(&route, &expected) {
        return phased_crm_contract_mismatch_response(&route_name);
    }
    if let Err(error) =
        validate_topic_body(transport, body, state.config().request_body_idle_timeout).await
    {
        return topic_error_response(error);
    }
    let Ok(_permit) = state.outcome_queries.try_acquire() else {
        return topic_error_response(C2Error::new(
            ErrorCode::CallCapacityExceeded,
            "all relay control slots are in use",
        ));
    };
    let deadline = match confirmation_deadline(state.config().control_timeout) {
        Ok(deadline) => deadline,
        Err(error) => return topic_error_response(error),
    };
    #[cfg(feature = "test-support")]
    {
        state
            .topic_confirms
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pause = state.topic_confirm_pause.lock().take();
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            if tokio::time::timeout_at(deadline.into(), release)
                .await
                .is_err()
            {
                return topic_error_response(super::topic_hub::confirmation_timeout());
            }
        }
    }
    let result = confirmation.confirm(&metadata, deadline).await;
    if !confirmation.is_live()
        || !state
            .local_route(&route_name)
            .is_some_and(|current| super::types::local_route_matches(&current, &route))
    {
        return topic_error_response(closed_confirmation());
    }
    match result {
        Ok(head_seq) => (
            StatusCode::OK,
            Json(serde_json::json!({ "head_seq": head_seq })),
        )
            .into_response(),
        Err(error) => topic_error_response(error),
    }
}

// Retain the transport body at the router boundary until its first read. This
// also covers extractors that reject without reading (for example Json's 415).
// Once reading starts, the handler owns the body, including any partial read.
struct UnreadRequestBody {
    unread: Arc<parking_lot::Mutex<Option<Body>>>,
    reading: Option<Body>,
}

impl HttpBody for UnreadRequestBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.reading.is_none() {
            this.reading = this.unread.lock().take();
        }
        Pin::new(this.reading.as_mut().expect("first read owns the body")).poll_frame(cx)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match &self.reading {
            Some(body) => body.size_hint(),
            None => self.unread.lock().as_ref().unwrap().size_hint(),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.reading {
            Some(body) => body.is_end_stream(),
            None => self.unread.lock().as_ref().unwrap().is_end_stream(),
        }
    }
}

async fn finish_unread_body_rejection(
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    // Parse once, retaining the result for the call handler's existing error
    // precedence. Invalid declarations cannot authorize transport disposal.
    let length = DeclaredBodyLength(content_length_from_headers(request.headers()));
    let expect = request.headers().contains_key(header::EXPECT);
    request.extensions_mut().insert(length);
    let surface = request
        .extensions()
        .get::<ListenerSurface>()
        .copied()
        .expect("router has a listener surface");
    let origin = origin_only_from_headers(surface, request.headers());
    let half_stream_rejection = matches!(
        request.extensions().get::<TransportKind>(),
        Some(TransportKind::Http2 | TransportKind::IrohHttp1)
    );
    let origin = match origin {
        Ok(origin) => origin,
        Err(response) if half_stream_rejection => return response,
        Err(response) => {
            return finish_early_rejection(
                expect,
                length.0.ok().flatten(),
                request.into_body(),
                response,
            )
            .await;
        }
    };
    request.extensions_mut().insert(origin);
    if half_stream_rejection {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let unread = Arc::new(parking_lot::Mutex::new(Some(body)));
    let body = Body::new(UnreadRequestBody {
        unread: unread.clone(),
        reading: None,
    });
    let response = next.run(Request::from_parts(parts, body)).await;
    let body = unread.lock().take();
    if (response.status().is_client_error() || response.status().is_server_error())
        && let Some(body) = body
    {
        return finish_early_rejection(expect, length.0.ok().flatten(), body, response).await;
    }
    response
}

// -- Control-plane handlers -----------------------------------------------

/// `POST /_register` — register a new upstream CRM.
///
/// Body: `{"name": "grid", "server_id": "...", "server_instance_id": "...", "address": "ipc://...", "max_payload_size": 17179869184, "crm_ns": "...", "crm_name": "...", "crm_ver": "...", "abi_hash": "...", "signature_hash": "..."}`
/// The CRM contract is attested against the upstream IPC handshake. Optional
/// claimed contract fields, when present, must match that handshake exactly.
/// Returns: 201 on success, 409 on duplicate, 502 on connection failure.
async fn handle_register(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    // Namespace is a domain hint, never an authorization credential. Reject
    // mismatches before owner preparation or any local endpoint is probed.
    match local_namespace_from_headers(&headers) {
        Ok(Some(namespace)) if namespace != state.endpoint_context().namespace_id() => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "LocalEndpointNamespaceMismatch",
                    "message": "resource and relay local endpoint namespaces differ",
                })),
            )
                .into_response();
        }
        Ok(None) if !state.is_default_endpoint_namespace() => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "LocalEndpointNamespaceRequired",
                    "message": "custom relay endpoint context requires the resource's local endpoint namespace",
                })),
            )
                .into_response();
        }
        Err(response) => return response,
        _ => {}
    }
    let name = match body.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing \"name\"").into_response(),
    };
    let address = match body.get("address").and_then(|v| v.as_str()) {
        Some(a) => a.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing \"address\"").into_response(),
    };
    let server_id = match body.get("server_id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing \"server_id\"").into_response(),
    };
    let server_instance_id = match body.get("server_instance_id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return (StatusCode::BAD_REQUEST, "Missing \"server_instance_id\"").into_response();
        }
    };
    let claimed_contract = match register_contract_claim_from_body(&name, &body) {
        Ok(claim) => claim,
        Err(response) => return response.into_response(),
    };
    let registration_token = match register_body_string_field(&body, "registration_token") {
        Ok(value) => value.map(str::to_string),
        Err(response) => return response.into_response(),
    };
    let prepare_only = match register_body_bool_field(&body, "prepare_only") {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    let max_payload_size = match register_body_u64_field(&body, "max_payload_size") {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    eprintln!(
        "[relay] Register request: name={name} server_id={server_id} server_instance_id={server_instance_id} address={address} prepare_only={prepare_only}"
    );
    if prepare_only && registration_token.is_none() {
        eprintln!(
            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=missing_registration_token"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "PendingRouteAttestationRequired",
                "message": "prepare_only registration requires registration_token",
            })),
        )
            .into_response();
    }

    if let Err(ControlError::InvalidServerInstanceId { reason }) =
        RouteAuthority::new(&state).validate_server_instance_id(&server_instance_id)
    {
        eprintln!(
            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
        );
        return (StatusCode::BAD_REQUEST, reason).into_response();
    }

    let replacement_candidate = match RouteAuthority::new(&state)
        .prepare_register(&name, &server_id, &server_instance_id, &address)
        .await
    {
        Ok(RegisterPreparation::Available { replacement }) => replacement,
        Ok(RegisterPreparation::SameOwner) => None,
        Ok(RegisterPreparation::DuplicateAlive { existing_address })
        | Err(ControlError::AddressMismatch { existing_address })
        | Err(ControlError::DuplicateRoute { existing_address }) => {
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=duplicate existing_address={existing_address}"
            );
            return duplicate_route_response(&state, &name, Some(&existing_address), None);
        }
        Err(ControlError::InvalidName { reason })
        | Err(ControlError::InvalidServerId { reason })
        | Err(ControlError::InvalidServerInstanceId { reason })
        | Err(ControlError::InvalidAddress { reason })
        | Err(ControlError::ContractMismatch { reason }) => {
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
            );
            return (StatusCode::BAD_REQUEST, reason).into_response();
        }
        Err(ControlError::PeerRouteHeld { registrations }) => {
            return duplicate_route_response(&state, &name, None, Some(registrations));
        }
        Err(ControlError::OwnerMismatch) | Err(ControlError::NotFound) => {
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=owner_not_replaceable"
            );
            return (StatusCode::CONFLICT, "Route owner is not replaceable").into_response();
        }
    };

    // Connect IPC client and attest the registered route contract.
    let (client, contract) = {
        let mut c = match connect_register_attestation_client(
            &address,
            state.endpoint_context(),
            &state.clients,
        )
        .await
        {
            Ok(client) => client,
            Err(e) => {
                eprintln!(
                    "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=connect_failed error={e}"
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"error": format!("Failed to connect upstream '{name}' at {address}: {e}")})),
                )
                    .into_response();
            }
        };
        let identity_matches = c.server_id() == Some(server_id.as_str())
            && c.server_instance_id() == Some(server_instance_id.as_str());
        if !identity_matches {
            close_client(c);
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} server_instance_id={server_instance_id} address={address} reason=identity_mismatch"
            );
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!("IPC server identity mismatch for upstream '{name}' at {address}"),
                })),
            )
                .into_response();
        }
        let contract = match claimed_contract.as_ref() {
            Some(claimed_contract) => match attest_ipc_route_contract(
                &c,
                ClaimedRouteContract {
                    expected: claimed_contract,
                    max_payload_size,
                },
            )
            .await
            {
                Ok(contract) => contract,
                Err(RouteAttestationError::ContractMismatch { reason }) => {
                    close_client(c);
                    eprintln!(
                        "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                    );
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": reason })),
                    )
                        .into_response();
                }
                Err(RouteAttestationError::NotFound) => {
                    if !prepare_only {
                        close_client(c);
                        eprintln!(
                            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=pending_route_not_committed"
                        );
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": "PendingRouteNotCommitted",
                                "message": format!("IPC upstream at {address} does not export committed route '{name}'"),
                            })),
                        )
                            .into_response();
                    }
                    let Some(registration_token) = registration_token.as_deref() else {
                        close_client(c);
                        eprintln!(
                            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=missing_registration_token"
                        );
                        return (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({
                                    "error": "PendingRouteAttestationRequired",
                                    "message": format!("IPC upstream at {address} does not export committed route '{name}' and no registration_token was provided"),
                                })),
                        )
                            .into_response();
                    };
                    match attest_ipc_pending_route_contract(
                        &mut c,
                        registration_token,
                        ClaimedRouteContract {
                            expected: claimed_contract,
                            max_payload_size,
                        },
                    )
                    .await
                    {
                        Ok(contract) => contract,
                        Err(RouteAttestationError::ContractMismatch { reason }) => {
                            close_client(c);
                            eprintln!(
                                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                            );
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({ "error": reason })),
                            )
                                .into_response();
                        }
                        Err(RouteAttestationError::NotFound) => {
                            close_client(c);
                            eprintln!(
                                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=pending_route_not_attested"
                            );
                            return (
                                    StatusCode::BAD_REQUEST,
                                    Json(serde_json::json!({
                                        "error": format!("IPC upstream at {address} does not attest pending route '{name}'"),
                                    })),
                                )
                                    .into_response();
                        }
                        Err(RouteAttestationError::UpstreamUnavailable { reason }) => {
                            close_client(c);
                            eprintln!(
                                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                            );
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(serde_json::json!({ "error": reason })),
                            )
                                .into_response();
                        }
                    }
                }
                Err(RouteAttestationError::UpstreamUnavailable { reason }) => {
                    close_client(c);
                    eprintln!(
                        "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                    );
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": reason })),
                    )
                        .into_response();
                }
            },
            None => match c.rebuild_route_catalog().await {
                Ok(()) => match read_ipc_route_contract(&c, &name).await {
                    Ok(contract) => contract,
                    Err(RouteAttestationError::NotFound) => {
                        close_client(c);
                        eprintln!(
                            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=route_not_exported"
                        );
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": format!("IPC upstream at {address} does not export route '{name}'"),
                            })),
                        )
                            .into_response();
                    }
                    Err(RouteAttestationError::ContractMismatch { reason }) => {
                        close_client(c);
                        eprintln!(
                            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                        );
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": reason })),
                        )
                            .into_response();
                    }
                    Err(RouteAttestationError::UpstreamUnavailable { reason }) => {
                        close_client(c);
                        eprintln!(
                            "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                        );
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(serde_json::json!({ "error": reason })),
                        )
                            .into_response();
                    }
                },
                Err(c2_ipc::IpcError::RouteNotFound(_)) => {
                    close_client(c);
                    eprintln!(
                        "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=route_not_exported"
                    );
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": format!("IPC upstream at {address} does not export route '{name}'"),
                        })),
                    )
                        .into_response();
                }
                Err(c2_ipc::IpcError::ContractMismatch(reason))
                | Err(c2_ipc::IpcError::Protocol(reason)) => {
                    close_client(c);
                    eprintln!(
                        "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
                    );
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": reason })),
                    )
                        .into_response();
                }
                Err(err) => {
                    close_client(c);
                    eprintln!(
                        "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=route_attestation_failed error={err}"
                    );
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({
                            "error": format!("Failed to attest upstream '{name}' at {address}: {err}"),
                        })),
                    )
                        .into_response();
                }
            },
        };
        if contract.max_payload_size != max_payload_size {
            close_client(c);
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=max_payload_size_mismatch claimed={max_payload_size} got={}",
                contract.max_payload_size
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!(
                        "IPC upstream route '{name}' max_payload_size mismatch: claimed {max_payload_size}, got {}",
                        contract.max_payload_size
                    ),
                })),
            )
                .into_response();
        }
        (c.into_shared(), contract)
    };

    if prepare_only {
        close_arc_client(&state, client);
        eprintln!(
            "[relay] Register prepared: name={name} server_id={server_id} server_instance_id={server_instance_id} address={address} crm={}/{}/{}",
            contract.crm_ns, contract.crm_name, contract.crm_ver,
        );
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "prepared",
                "name": name,
            })),
        )
            .into_response();
    }

    let replacement = match RouteAuthority::new(&state)
        .confirm_replacement_for_commit(replacement_candidate)
        .await
    {
        Ok(replacement) => replacement,
        Err(ControlError::DuplicateRoute { existing_address })
        | Err(ControlError::AddressMismatch { existing_address }) => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=duplicate existing_address={existing_address}"
            );
            return duplicate_route_response(&state, &name, Some(&existing_address), None);
        }
        Err(ControlError::PeerRouteHeld { registrations }) => {
            close_arc_client(&state, client);
            return duplicate_route_response(&state, &name, None, Some(registrations));
        }
        Err(ControlError::OwnerMismatch) | Err(ControlError::NotFound) => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason=owner_not_replaceable"
            );
            return (StatusCode::CONFLICT, "Route owner is not replaceable").into_response();
        }
        Err(ControlError::InvalidName { reason })
        | Err(ControlError::InvalidServerId { reason })
        | Err(ControlError::InvalidServerInstanceId { reason })
        | Err(ControlError::InvalidAddress { reason })
        | Err(ControlError::ContractMismatch { reason }) => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register rejected: name={name} server_id={server_id} address={address} reason={reason}"
            );
            return (StatusCode::BAD_REQUEST, reason).into_response();
        }
    };

    let entry = match state.commit_register_upstream(LocalRegistration {
        owner: LocalRouteOwner {
            name: name.clone(),
            server_id,
            server_instance_id,
            address,
        },
        contract,
        replacement,
    }) {
        RegisterCommitResult::Registered { entry } => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register committed: name={} server_id={} server_instance_id={} address={} crm={}/{}/{}",
                entry.name,
                entry.server_id.as_deref().unwrap_or(""),
                entry.server_instance_id.as_deref().unwrap_or(""),
                entry.ipc_address.as_deref().unwrap_or(""),
                entry.crm_ns,
                entry.crm_name,
                entry.crm_ver
            );
            #[cfg(test)]
            state.before_registration_watch_for_test().await;
            state.start_upstream_control(&entry);
            entry
        }
        RegisterCommitResult::SameOwner { entry } => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register same-owner: name={} server_id={} server_instance_id={} address={} crm={}/{}/{}",
                entry.name,
                entry.server_id.as_deref().unwrap_or(""),
                entry.server_instance_id.as_deref().unwrap_or(""),
                entry.ipc_address.as_deref().unwrap_or(""),
                entry.crm_ns,
                entry.crm_name,
                entry.crm_ver
            );
            #[cfg(test)]
            state.before_registration_watch_for_test().await;
            state.start_upstream_control(&entry);
            return (
                StatusCode::OK,
                Json(serde_json::json!({"registered": entry.name})),
            )
                .into_response();
        }
        RegisterCommitResult::Duplicate { existing_address }
        | RegisterCommitResult::ConflictingOwner { existing_address } => {
            close_arc_client(&state, client);
            eprintln!(
                "[relay] Register rejected: name={name} reason=duplicate existing_address={existing_address}"
            );
            return duplicate_route_response(&state, &name, Some(&existing_address), None);
        }
        RegisterCommitResult::PeerRouteHeld { registrations } => {
            close_arc_client(&state, client);
            return duplicate_route_response(&state, &name, None, Some(registrations));
        }
        RegisterCommitResult::Invalid { reason } => {
            close_arc_client(&state, client);
            eprintln!("[relay] Register rejected: name={name} reason={reason}");
            return (StatusCode::BAD_REQUEST, reason).into_response();
        }
    };

    broadcast_route_announce(&state, &entry);

    (
        StatusCode::CREATED,
        Json(serde_json::json!({"registered": name})),
    )
        .into_response()
}

fn close_arc_client(state: &RelayState, arc_client: Arc<IpcClient>) {
    state.clients.close(&arc_client);
}

fn close_client(client: crate::relay::client_lifecycle::ManagedClient) {
    drop(client);
}

/// Compare-remove an exact captured registration; no name-only Runtime teardown is accepted.
async fn handle_unregister(
    State(state): State<Arc<RelayState>>,
    Json(scope): Json<c2_http::client::RelayRegistrationScope>,
) -> Response {
    match RouteAuthority::new(&state).unregister_registration(&scope) {
        Ok(RegistrationWithdrawal::Removed {
            entry,
            removed_at,
            client,
        }) => {
            state.stop_upstream_control_if_owner_idle_for_route(&entry);
            if let Some(client) = client {
                close_arc_client(&state, client);
            }
            broadcast_route_withdraw(&state, &entry, removed_at);
            (
                StatusCode::OK,
                Json(serde_json::json!({"status": "removed"})),
            )
                .into_response()
        }
        Ok(RegistrationWithdrawal::AlreadyRemoved) => StatusCode::NO_CONTENT.into_response(),
        Ok(RegistrationWithdrawal::Superseded) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"status": "superseded"})),
        )
            .into_response(),
        Ok(RegistrationWithdrawal::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            format!("invalid registration withdrawal: {error:?}"),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ForceLeaveRequest {
    relay_id: String,
}

/// `POST /_admin/force-leave` — forget one unreachable relay in this relay's view.
async fn handle_admin_force_leave(
    State(state): State<Arc<RelayState>>,
    body: Result<Json<ForceLeaveRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    use crate::relay::route_table::ForceLeaveError;

    let Json(ForceLeaveRequest { relay_id }) = match body {
        Ok(body) => body,
        Err(error) => return (StatusCode::BAD_REQUEST, error.body_text()).into_response(),
    };
    match RouteAuthority::new(&state).force_leave_peer(&relay_id) {
        Ok(()) => {
            crate::relay::gossip::broadcast_force_leave(&state, relay_id.clone());
            (
                StatusCode::OK,
                Json(serde_json::json!({"force_left": relay_id})),
            )
                .into_response()
        }
        Err(ForceLeaveError::InvalidRelayId(reason)) => {
            (StatusCode::BAD_REQUEST, reason).into_response()
        }
        Err(ForceLeaveError::SelfRelay) => {
            (StatusCode::CONFLICT, "cannot force-leave this relay").into_response()
        }
        Err(ForceLeaveError::Alive) => {
            (StatusCode::CONFLICT, format!("relay {relay_id} is Alive")).into_response()
        }
        Err(ForceLeaveError::Unknown) => {
            (StatusCode::NOT_FOUND, format!("unknown relay {relay_id}")).into_response()
        }
    }
}

/// `POST /_admin/unregister` — explicit administrative name/server-id removal.
///
/// Body: `{"name": "grid", "server_id": "..."}`
/// Returns: 200 on success, 403 on owner mismatch, 404 on missing.
async fn handle_admin_unregister(
    State(state): State<Arc<RelayState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let name = match body.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing \"name\"").into_response(),
    };
    let server_id = match body.get("server_id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing \"server_id\"").into_response(),
    };
    eprintln!("[relay] Unregister request: name={name} server_id={server_id}");

    if let Err(ControlError::InvalidServerId { reason }) =
        RouteAuthority::new(&state).validate_server_id(&server_id)
    {
        eprintln!("[relay] Unregister rejected: name={name} server_id={server_id} reason={reason}");
        return (StatusCode::BAD_REQUEST, reason).into_response();
    }

    match state.unregister_upstream(&name, &server_id) {
        crate::relay::state::UnregisterResult::Removed {
            entry,
            removed_at,
            client,
        } => {
            // Close old client asynchronously
            if let Some(arc_client) = client {
                close_arc_client(&state, arc_client);
            }

            broadcast_route_withdraw(&state, &entry, removed_at);
            eprintln!(
                "[relay] Unregister removed: name={} server_id={} removed_at={removed_at}",
                entry.name,
                entry.server_id.as_deref().unwrap_or("")
            );

            (
                StatusCode::OK,
                Json(serde_json::json!({"unregistered": name})),
            )
                .into_response()
        }
        crate::relay::state::UnregisterResult::AlreadyRemoved => {
            eprintln!("[relay] Unregister already removed: name={name} server_id={server_id}");
            (
                StatusCode::OK,
                Json(serde_json::json!({"unregistered": name})),
            )
                .into_response()
        }
        crate::relay::state::UnregisterResult::OwnerMismatch => {
            eprintln!(
                "[relay] Unregister rejected: name={name} server_id={server_id} reason=owner_mismatch"
            );
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "OwnerMismatch",
                    "name": name,
                })),
            )
                .into_response()
        }
        crate::relay::state::UnregisterResult::NotFound => {
            eprintln!(
                "[relay] Unregister rejected: name={name} server_id={server_id} reason=not_found"
            );
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Route name not registered: '{name}'")})),
            )
                .into_response()
        }
    }
}

/// `GET /_routes` — list all registered routes.
///
/// Intentionally omits `server_id` and `ipc_address` even for LOCAL routes:
/// this endpoint is reachable by anyone who can hit the relay's HTTP port, and
/// owner identity plus local UDS path are private to this relay.
async fn handle_list_routes(State(state): State<Arc<RelayState>>) -> impl IntoResponse {
    let routes: Vec<serde_json::Value> = state.with_route_table(|table| {
        let conflicts = table.conflicts();
        table.list_routes().into_iter().map(|r| {
            let info = table.registration_info(&r);
            serde_json::json!({
                "name": r.name,
                "relay_id": r.relay_id,
                "address": r.address,
                "locality": match r.locality {
                    crate::relay::types::Locality::Local => "local",
                    crate::relay::types::Locality::Peer => "peer",
                },
                "crm_ns": r.crm_ns,
                "crm_name": r.crm_name,
                "crm_ver": r.crm_ver,
                "abi_hash": r.abi_hash,
                "signature_hash": r.signature_hash,
                "registered_at": r.registered_at,
                "relay_status": info.relay_status,
                "conflict": info.relay_status == PeerStatus::Alive && conflicts.contains_key(&r.name),
            })
        }).collect()
    });
    Json(serde_json::json!({"routes": routes}))
}

// -- Data-plane handlers --------------------------------------------------

/// `GET /health` — liveness check.
async fn handle_health(
    State(state): State<Arc<RelayState>>,
    Extension(surface): Extension<ListenerSurface>,
) -> impl IntoResponse {
    if surface == ListenerSurface::PublicEdge {
        return Json(serde_json::json!({"status": "ok"}));
    }
    let route_names = state.route_names();
    Json(serde_json::json!({
        "status": "ok",
        "routes": route_names,
    }))
}

/// `GET /_resolve/{name}` — resolve a complete expected CRM route contract.
async fn handle_resolve(
    Path(name): Path<String>,
    Query(query): Query<ResolveQuery>,
    State(state): State<Arc<RelayState>>,
    remote_addr: Option<Extension<ConnectInfo<SocketAddr>>>,
    Extension(surface): Extension<ListenerSurface>,
    headers: HeaderMap,
) -> Response {
    resolve_route(name, query, state, remote_addr, surface, headers)
}

async fn handle_resolve_query(
    Query(query): Query<FixedResolveQuery>,
    State(state): State<Arc<RelayState>>,
    remote_addr: Option<Extension<ConnectInfo<SocketAddr>>>,
    Extension(surface): Extension<ListenerSurface>,
    headers: HeaderMap,
) -> Response {
    resolve_route(
        query.route,
        query.contract,
        state,
        remote_addr,
        surface,
        headers,
    )
}

#[derive(serde::Deserialize)]
struct FixedResolveQuery {
    route: String,
    #[serde(flatten)]
    contract: ResolveQuery,
}

fn resolve_route(
    name: String,
    query: ResolveQuery,
    state: Arc<RelayState>,
    remote_addr: Option<Extension<ConnectInfo<SocketAddr>>>,
    surface: ListenerSurface,
    headers: HeaderMap,
) -> Response {
    #[cfg(feature = "test-support")]
    state
        .route_lookups
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if !valid_route_name(&name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "InvalidRouteName",
                "message": "route name must be non-empty, control-character-free, and fit the wire route-name limit",
            })),
        )
            .into_response();
    }
    let namespace = match local_namespace_from_headers(&headers) {
        Ok(namespace) => namespace,
        Err(response) => return response,
    };
    let compatible_namespace = match namespace {
        Some(namespace) => namespace == state.endpoint_context().namespace_id(),
        None => state.is_default_endpoint_namespace(),
    };
    let expose_ipc_address = surface == ListenerSurface::LocalControl
        && remote_addr.is_some_and(|Extension(ConnectInfo(addr))| addr.ip().is_loopback())
        && compatible_namespace;
    let expected_crm = match (
        &query.crm_ns,
        &query.crm_name,
        &query.crm_ver,
        &query.abi_hash,
        &query.signature_hash,
    ) {
        (Some(crm_ns), Some(crm_name), Some(crm_ver), Some(abi_hash), Some(signature_hash)) => {
            let expected = c2_contract::ExpectedRouteContract {
                route_name: name.clone(),
                crm_ns: crm_ns.clone(),
                crm_name: crm_name.clone(),
                crm_ver: crm_ver.clone(),
                abi_hash: abi_hash.clone(),
                signature_hash: signature_hash.clone(),
            };
            if let Err(err) = c2_contract::validate_expected_route_contract(&expected) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "InvalidCrmTag",
                        "message": err.to_string(),
                    })),
                )
                    .into_response();
            }
            expected
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "InvalidCrmTag",
                    "message": "crm_ns, crm_name, crm_ver, abi_hash, and signature_hash are required for relay resolve",
                })),
            )
                .into_response();
        }
    };
    let mut route = match state.resolve_entry_matching(&expected_crm) {
        Ok(Some(entry)) => {
            let mut route = entry.to_route_info();
            let config = state.config();
            match (surface, entry.locality) {
                (ListenerSurface::LocalControl, Locality::Local) => {
                    route.relay_url = Some(config.mesh_url());
                }
                (ListenerSurface::PublicEdge, Locality::Local)
                    if !config.advertise_url.is_empty() =>
                {
                    route.relay_url = Some(config.effective_advertise_url());
                }
                (_, Locality::Peer) if !proxies_peer_route(surface, &entry) => {}
                _ => {
                    route.relay_url = None;
                    route.proxy_via_anchor = true;
                }
            }
            route
        }
        Ok(None) => return resource_not_found_response(&name),
        Err(error) => return route_resolution_error_response(surface, &name, error),
    };
    if !expose_ipc_address {
        route.ipc_address = None;
        route.server_id = None;
        route.server_instance_id = None;
    }
    with_local_namespace_response(&state, Json([route]).into_response())
}

/// `GET /_peers` — list known peer relays with local transport diagnostics.
async fn handle_peers(State(state): State<Arc<RelayState>>) -> impl IntoResponse {
    Json(state.list_peer_views()).into_response()
}

/// `GET /_mesh` — the local endpoint's current mesh diagnostics.
async fn handle_mesh(State(state): State<Arc<RelayState>>) -> impl IntoResponse {
    Json(state.mesh_diagnostics())
}

pub(super) struct PreparedUnknownInput {
    pub(super) payload: SegmentedPayload,
    pub(super) upload: MemoryReservation,
    pub(super) download: MemoryReservation,
}

impl PreparedUnknownInput {
    fn len(&self) -> usize {
        self.payload.len()
    }
    #[cfg(test)]
    fn into_segments(self) -> Vec<BudgetedBuffer> {
        self.payload.into_segments()
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum CancelQueryCause {
    Consumer,
    Lifecycle,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelQuery {
    cause: Option<CancelQueryCause>,
}

async fn cancel_stream_call(
    State(state): State<Arc<RelayState>>,
    Path(token): Path<String>,
    Extension(surface): Extension<ListenerSurface>,
    query: Result<Query<CancelQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    if !identity_content_encoding(&headers) {
        return unsupported_content_encoding();
    }
    let cause = match query {
        Ok(Query(CancelQuery {
            cause: None | Some(CancelQueryCause::Consumer),
        })) => CancelCause::Consumer,
        Ok(Query(CancelQuery {
            cause: Some(CancelQueryCause::Lifecycle),
        })) if surface != ListenerSurface::PublicEdge => CancelCause::Lifecycle,
        _ => {
            return c2_error_response(
                StatusCode::BAD_REQUEST,
                c2_error::ErrorCode::ProtocolViolation,
                "invalid call cancellation cause",
                [("dispatch_phase", "pre_dispatch")],
            );
        }
    };
    if state.forwarding.cancel_stream(&token, cause) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

const REQUEST_BODY_IDLE: &str = "request body made no progress before its idle timeout";

fn request_body_timeout_error() -> c2_error::C2Error {
    c2_error::C2Error::new(c2_error::ErrorCode::CallDeadlineExceeded, REQUEST_BODY_IDLE)
        .with_details(BTreeMap::from([
            ("stage".into(), "request_body_read".into()),
            ("dispatch_phase".into(), "pre_dispatch".into()),
        ]))
}

pub(super) fn request_body_timeout_response(route_name: &str) -> Response {
    let mut error = request_body_timeout_error();
    error.details.insert("route".into(), route_name.into());
    control_error_response(StatusCode::REQUEST_TIMEOUT, error)
}

fn body_stream_io_error(error: axum::Error) -> io::Error {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(source) = current {
        if let Some(io_error) = source.downcast_ref::<io::Error>()
            && io_error.kind() == io::ErrorKind::TimedOut
        {
            return io::Error::new(io::ErrorKind::TimedOut, io_error.to_string());
        }
        current = source.source();
    }
    io::Error::other(error)
}

pub(super) async fn next_body_chunk(
    source: &mut BodyDataStream,
    idle_timeout: Option<Duration>,
) -> io::Result<Option<Bytes>> {
    let progress = async {
        while let Some(chunk) = source.next().await {
            let bytes = chunk.map_err(body_stream_io_error)?;
            if !bytes.is_empty() {
                return Ok(Some(bytes));
            }
            tokio::task::consume_budget().await;
        }
        Ok(None)
    };
    match idle_timeout {
        Some(timeout) => tokio::time::timeout(timeout, progress)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, REQUEST_BODY_IDLE))?,
        None => progress.await,
    }
}

pub(super) async fn drain_empty_body(body: Body) -> io::Result<()> {
    let mut source = body.into_data_stream();
    if next_body_chunk(&mut source, None).await?.is_some() {
        return Err(io::Error::other("body exceeds declared zero length"));
    }
    Ok(())
}

pub(super) async fn read_unknown_length_body(
    route_name: &str,
    body: Body,
    max_payload_size: u64,
    budget: &DomainBudget,
    cancelled: &CancellationToken,
    copy_cap: u64,
    idle_timeout: Duration,
) -> ResponseResult<Option<PreparedUnknownInput>> {
    read_unknown_length_body_inner(
        route_name,
        body,
        max_payload_size,
        budget,
        cancelled,
        copy_cap,
        idle_timeout,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_unknown_length_body_inner(
    route_name: &str,
    body: Body,
    max_payload_size: u64,
    budget: &DomainBudget,
    cancelled: &CancellationToken,
    copy_cap: u64,
    idle_timeout: Duration,
    compressed: bool,
) -> ResponseResult<Option<PreparedUnknownInput>> {
    let limit = UNKNOWN_LENGTH_BODY_LIMIT_BYTES.min(max_payload_size);
    let mut payload = SegmentedPayload::new();
    let mut buffers = None;
    let mut source = body.into_data_stream();
    // Compressed bodies enforce `idle_timeout` inside `DecodedBody` on raw
    // network reads so steady compressed progress does not time out while
    // assembling a plaintext slice.
    let read_timeout = (!compressed).then_some(idle_timeout);
    loop {
        let next = tokio::select! {
            biased;
            _ = cancelled.cancelled() => return Ok(None),
            next = next_body_chunk(&mut source, read_timeout) => next,
        };
        let chunk = match next {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                return Err(request_body_timeout_response(route_name).into());
            }
            Err(err) => {
                drop((payload, buffers));
                if compressed {
                    return Err(c2_error_response(
                        StatusCode::BAD_REQUEST,
                        c2_error::ErrorCode::ProtocolViolation,
                        err.to_string(),
                        [
                            ("route", route_name.to_string()),
                            ("dispatch_phase", "pre_dispatch".to_string()),
                        ],
                    )
                    .into());
                }
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error":"RequestBodyReadError", "route":route_name, "message":err.to_string()})),
                ).into_response()
                .into());
            }
        };
        let next_len = (payload.len() as u64).saturating_add(chunk.len() as u64);
        if next_len > max_payload_size {
            drop((payload, buffers));
            return Err(payload_too_large_response(route_name, next_len, max_payload_size).into());
        }
        if next_len > limit {
            drop((payload, buffers));
            return Err(unknown_length_too_large_response(route_name, limit, compressed).into());
        }
        if buffers.is_none() {
            let plan = SendBufferPlan::new(
                budget.snapshot().memory.limit_bytes,
                chunk.len() as u64,
                copy_cap,
                copy_cap,
            )
            .map_err(|error| forwarding_capacity_response(route_name, error.to_string()))?;
            let SendBuffers {
                input,
                upload,
                download,
            } = if compressed {
                try_send_buffers(budget, plan)
                    .map_err(|error| forwarding_capacity_response(route_name, error))?
            } else {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return Ok(None),
                    reservation = reserve_send_buffers(budget, plan, None) => reservation,
                }
                .map_err(|error| forwarding_capacity_response(route_name, error.to_string()))?
            };
            payload.push_reserved_chunk(&chunk, input);
            buffers = Some((upload, download));
        } else {
            // Neither sending area has been allocated or used yet. Give
            // growing input only the unused part it needs, retaining both
            // directions' minimum progress unit; never wait on these charges.
            let snapshot = budget.snapshot().memory;
            let mut deficit =
                (chunk.len() as u64).saturating_sub(snapshot.limit_bytes - snapshot.used_bytes);
            let (upload, download) = buffers
                .as_mut()
                .expect("first input admitted both directions");
            while deficit != 0 {
                let area = if upload.bytes() >= download.bytes() {
                    &mut *upload
                } else {
                    &mut *download
                };
                let refund = deficit.min(area.bytes().saturating_sub(1));
                if refund == 0 {
                    break;
                }
                drop(area.split_off(refund).expect("unused sending capacity"));
                deficit -= refund;
            }
            payload
                .push_chunk(&chunk, budget, None, "pre_dispatch")
                .await
                .map_err(|error| forwarding_capacity_response(route_name, error.to_string()))?;
        }
    }
    let (mut upload, mut download) = match buffers {
        Some(buffers) => buffers,
        None => {
            let plan =
                SendBufferPlan::new(budget.snapshot().memory.limit_bytes, 0, copy_cap, copy_cap)
                    .map_err(|error| forwarding_capacity_response(route_name, error.to_string()))?;
            let SendBuffers {
                input,
                upload,
                download,
            } = if compressed {
                try_send_buffers(budget, plan)
                    .map_err(|error| forwarding_capacity_response(route_name, error))?
            } else {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return Ok(None),
                    reservation = reserve_send_buffers(budget, plan, None) => reservation,
                }
                .map_err(|error| forwarding_capacity_response(route_name, error.to_string()))?
            };
            drop(input);
            (upload, download)
        }
    };
    // The full input length is now known. Widen the upload copy window when
    // capacity permits, without making that optimization part of admission.
    // Both directions already own at least one byte for forward progress.
    let additional = copy_cap
        .min(payload.len() as u64)
        .saturating_sub(upload.bytes());
    if additional != 0 {
        let snapshot = budget.snapshot().memory;
        let refund = additional
            .saturating_sub(snapshot.limit_bytes.saturating_sub(snapshot.used_bytes))
            .min(download.bytes().saturating_sub(1));
        drop(
            download
                .split_off(refund)
                .expect("unused receiving capacity"),
        );
        let snapshot = budget.snapshot().memory;
        let growth = additional.min(snapshot.limit_bytes.saturating_sub(snapshot.used_bytes));
        if growth != 0 {
            match upload.try_grow(growth) {
                Ok(())
                | Err(
                    PayloadBufferError::TooLarge { .. }
                    | PayloadBufferError::InsufficientCapacity { .. },
                ) => {}
                Err(error) => {
                    return Err(forwarding_capacity_response(route_name, error.to_string()).into());
                }
            }
        }
    }
    Ok(Some(PreparedUnknownInput {
        payload,
        upload,
        download,
    }))
}

fn try_send_buffers(budget: &DomainBudget, plan: SendBufferPlan) -> Result<SendBuffers, String> {
    let reservation = budget
        .try_reserve_memory(plan.max_total_bytes())
        .or_else(|_| budget.try_reserve_memory(plan.min_total_bytes()))
        .map_err(|error| error.to_string())?;
    plan.split(reservation).map_err(|error| error.to_string())
}

fn known_length_body_stream(
    body: Body,
    content_length: u64,
    idle_timeout: Option<Duration>,
) -> impl futures::Stream<Item = io::Result<Bytes>> + Send {
    futures::stream::try_unfold(
        (body.into_data_stream(), content_length),
        move |(mut source, remaining)| async move {
            if remaining == 0 {
                return Ok(None);
            }
            let Some(bytes) = next_body_chunk(&mut source, idle_timeout).await? else {
                return Ok(None);
            };
            let remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or_else(|| io::Error::other("request body exceeds Content-Length"))?;
            Ok(Some((bytes, (source, remaining))))
        },
    )
}

/// `GET /_probe/{name}` — verify that a route's local upstream is reachable.
async fn handle_probe(
    Path(route_name): Path<String>,
    State(state): State<Arc<RelayState>>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
) -> Response {
    probe_route(route_name, state, surface, origin_only, headers).await
}

async fn handle_probe_query(
    Query(query): Query<RouteQuery>,
    State(state): State<Arc<RelayState>>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
) -> Response {
    probe_route(query.route, state, surface, origin_only, headers).await
}

async fn probe_route(
    route_name: String,
    state: Arc<RelayState>,
    surface: ListenerSurface,
    origin_only: bool,
    headers: HeaderMap,
) -> Response {
    #[cfg(feature = "test-support")]
    state
        .route_lookups
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let response =
        handle_probe_in_context(route_name, state.clone(), surface, origin_only, headers).await;
    with_local_namespace_response(&state, response)
}

async fn handle_probe_in_context(
    route_name: String,
    state: Arc<RelayState>,
    surface: ListenerSurface,
    origin_only: bool,
    headers: HeaderMap,
) -> Response {
    let expected_crm = match expected_crm_from_headers(&route_name, &headers) {
        Ok(expected) => expected,
        Err(response) => return response.into_response(),
    };
    let advertised_route = match data_plane_route(
        &state,
        &expected_crm,
        surface,
        origin_only,
        RouteLookup::Probe,
    ) {
        Ok(route) => route,
        Err(response) => return response.into_response(),
    };
    #[cfg(test)]
    run_data_plane_after_precheck_hook(&state, &route_name);
    if advertised_route.locality == Locality::Peer {
        return peer_forward::forward_control(
            &state,
            &advertised_route,
            &headers,
            peer_forward::Control::Probe,
        )
        .await;
    }
    match acquire_request_client_for_route(state, &advertised_route).await {
        RequestClient::Ready(ready) => {
            let ReadyRequestClient { lease, .. } = *ready;
            drop(lease);
            StatusCode::OK.into_response()
        }
        RequestClient::WatchUnavailable { route, reason } => {
            route_watch_unavailable_response(&route.name, reason)
        }
        RequestClient::NotFound => probe_resource_not_found_response(&route_name),
        RequestClient::RouteError(error) => ipc_route_error_response(&route_name, &error, false),
        RequestClient::Unreachable => resource_unavailable_response(
            &route_name,
            format!("relay upstream unavailable: {route_name}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct RouteQuery {
    route: String,
}

#[derive(serde::Deserialize)]
struct UnaryQuery {
    route: String,
    method: String,
}

enum ForwardMode {
    Unary(Option<String>),
    Recover(String),
    Stream,
}

impl ForwardMode {
    fn path(&self) -> &'static str {
        match self {
            Self::Unary(Some(_)) => KEYED_PATH,
            Self::Recover(_) => RECOVER_PATH,
            Self::Unary(None) | Self::Stream => CALL_PATH,
        }
    }
}

fn call_id_from_headers(headers: &HeaderMap) -> ResponseResult<&str> {
    let mut values = headers.get_all(CALL_ID_HEADER).into_iter();
    if let Some(value) = values.next().and_then(|value| value.to_str().ok())
        && values.next().is_none()
        && c2_config::validate_call_id(value).is_ok()
    {
        return Ok(value);
    }
    Err((StatusCode::BAD_REQUEST, "expected one valid x-c2-call-id")
        .into_response()
        .into())
}

async fn keyed_call_handler(
    State(state): State<Arc<RelayState>>,
    Query(query): Query<UnaryQuery>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(length): Extension<DeclaredBodyLength>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    body: Body,
) -> ResponseResult<Response> {
    if !call_content_encoding_allowed(&headers, surface, false) {
        return Ok(unsupported_content_encoding());
    }
    let metadata = call_metadata(&headers)?;
    let call_id = call_id_from_headers(&headers)?.to_owned();
    Ok(admit_call(
        state,
        query.route,
        query.method,
        surface,
        origin_only,
        length,
        headers,
        body,
        ForwardMode::Unary(Some(call_id)),
        metadata,
    )
    .await)
}

async fn recover_call_handler(
    State(state): State<Arc<RelayState>>,
    Query(query): Query<UnaryQuery>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(length): Extension<DeclaredBodyLength>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    body: Body,
) -> ResponseResult<Response> {
    if !call_content_encoding_allowed(&headers, surface, true) {
        return Ok(unsupported_content_encoding());
    }
    let metadata = call_metadata(&headers)?;
    let call_id = call_id_from_headers(&headers)?.to_owned();
    Ok(admit_call(
        state,
        query.route,
        query.method,
        surface,
        origin_only,
        length,
        headers,
        body,
        ForwardMode::Recover(call_id),
        metadata,
    )
    .await)
}

async fn query_call_handler(
    State(state): State<Arc<RelayState>>,
    Query(query): Query<RouteQuery>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    request: Request,
) -> ResponseResult<Response> {
    if !identity_content_encoding(&headers) {
        return Ok(unsupported_content_encoding());
    }
    let metadata = call_metadata(&headers)?;
    let call_id = call_id_from_headers(&headers)?;
    let expected = expected_crm_from_headers(&query.route, &headers)?;
    let route = data_plane_route(&state, &expected, surface, origin_only, RouteLookup::Call)?;
    let _body = tokio::time::timeout(
        state.config().request_body_idle_timeout,
        Bytes::from_request(request, &state),
    )
    .await
    .map_err(|_| request_body_timeout_response(&query.route))?
    .map_err(IntoResponse::into_response)?;
    // The upstream IPC client separately limits its own control records.
    let Ok(_permit) = state.outcome_queries.try_acquire() else {
        return Ok(c2_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            c2_error::ErrorCode::CallCapacityExceeded,
            "all relay query slots are in use",
            [
                ("route", query.route),
                ("dispatch_phase", "pre_dispatch".into()),
            ],
        ));
    };
    if route.locality == Locality::Peer {
        return Ok(peer_forward::forward_control(
            &state,
            &route,
            &headers,
            peer_forward::Control::Outcome,
        )
        .await);
    }
    let deadline = c2_config::deadline_after(Instant::now(), state.config().control_timeout)
        .map_err(|error| {
            phased_resource_unavailable_response(
                &query.route,
                format!("relay outcome query deadline failed: {error}"),
                "pre_dispatch",
            )
        })?;
    let response = tokio::time::timeout_at(deadline.into(), async {
        match acquire_request_client_for_route(state.clone(), &route).await {
            RequestClient::Ready(ready) => match ready
                .lease
                .client()
                .query_call(
                    &ready.binding,
                    call_id,
                    deadline.saturating_duration_since(Instant::now()),
                    &metadata,
                )
                .await
            {
                Ok(outcome) => (
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(OutcomeJson::from(outcome)),
                )
                    .into_response(),
                Err(error) => ipc_route_error_response(&query.route, &error, true),
            },
            RequestClient::WatchUnavailable { route, reason } => {
                phased_route_watch_unavailable_response(&route.name, reason)
            }
            RequestClient::NotFound => resource_not_found_response(&query.route),
            RequestClient::RouteError(error) => {
                ipc_route_error_response(&query.route, &error, true)
            }
            RequestClient::Unreachable => phased_resource_unavailable_response(
                &query.route,
                "relay upstream unavailable",
                "pre_dispatch",
            ),
        }
    })
    .await
    .map_err(|_| {
        phased_resource_unavailable_response(
            &query.route,
            "relay outcome query timed out",
            "pre_dispatch",
        )
    })?;
    Ok(response)
}

/// Forward a route-bound CRM call to the upstream Host.
///
/// If the upstream was evicted by the idle sweeper, attempts a lazy
/// reconnect before returning 502.
async fn call_handler(
    State(state): State<Arc<RelayState>>,
    Query(UnaryQuery { route, method }): Query<UnaryQuery>,
    Extension(surface): Extension<ListenerSurface>,
    Extension(declared_length): Extension<DeclaredBodyLength>,
    Extension(OriginOnly(origin_only)): Extension<OriginOnly>,
    headers: HeaderMap,
    body: Body,
) -> ResponseResult<Response> {
    if !call_content_encoding_allowed(&headers, surface, false) {
        return Ok(unsupported_content_encoding());
    }
    let metadata = call_metadata(&headers)?;
    let mode = if headers
        .get(header::ACCEPT)
        .is_some_and(|value| value.as_bytes() == c2_http::stream_wire::MEDIA_TYPE.as_bytes())
    {
        ForwardMode::Stream
    } else {
        ForwardMode::Unary(None)
    };
    Ok(admit_call(
        state,
        route,
        method,
        surface,
        origin_only,
        declared_length,
        headers,
        body,
        mode,
        metadata,
    )
    .await)
}

#[allow(clippy::too_many_arguments)]
async fn admit_call(
    state: Arc<RelayState>,
    route_name: String,
    method_name: String,
    surface: ListenerSurface,
    origin_only: bool,
    declared_length: DeclaredBodyLength,
    headers: HeaderMap,
    body: Body,
    mode: ForwardMode,
    metadata: CallMetadata,
) -> Response {
    let compressed = match compression::parse_content_encoding(&headers) {
        Ok(ContentCoding::Identity) => false,
        Ok(ContentCoding::Zstd)
            if surface == ListenerSurface::IrohMesh && !matches!(mode, ForwardMode::Recover(_)) =>
        {
            true
        }
        _ => return unsupported_content_encoding(),
    };
    let decoded_length = if compressed {
        match compression::parse_decoded_length(&headers) {
            Ok(length) => length,
            Err(message) => {
                return c2_error_response(
                    StatusCode::BAD_REQUEST,
                    c2_error::ErrorCode::ProtocolViolation,
                    message,
                    [("dispatch_phase", "pre_dispatch")],
                );
            }
        }
    } else {
        None
    };
    let compress_response =
        surface == ListenerSurface::IrohMesh && compression::accepts_zstd(&headers);
    let expected_crm = match expected_crm_from_headers(&route_name, &headers) {
        Ok(expected) => expected,
        Err(response) => return response.into_response(),
    };
    let advertised_route = match data_plane_route(
        &state,
        &expected_crm,
        surface,
        origin_only,
        RouteLookup::Call,
    ) {
        Ok(route) => route,
        Err(response) => return response.into_response(),
    };
    let (declared_length, body) = if matches!(mode, ForwardMode::Recover(_)) {
        let empty = if matches!(declared_length.0, Ok(None | Some(0))) {
            match tokio::time::timeout(
                state.config().request_body_idle_timeout,
                axum::body::to_bytes(body, 0),
            )
            .await
            {
                Ok(result) => result.is_ok(),
                Err(_) => return request_body_timeout_response(&route_name),
            }
        } else {
            false
        };
        if !empty {
            return (StatusCode::BAD_REQUEST, "recovery requires an empty body").into_response();
        }
        (DeclaredBodyLength(Ok(Some(0))), Body::empty())
    } else {
        (declared_length, body)
    };
    let wire_length = match declared_length.0 {
        Ok(value) => value,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "InvalidContentLength", "message": message})),
            )
                .into_response();
        }
    };
    let content_length = if compressed {
        decoded_length
    } else {
        wire_length
    };
    if let Some(content_length) = content_length
        && content_length > advertised_route.max_payload_size
    {
        return payload_too_large_response(
            &route_name,
            content_length,
            advertised_route.max_payload_size,
        );
    }
    #[cfg(test)]
    run_data_plane_after_precheck_hook(&state, &route_name);
    let work_state = state.clone();
    let work_route_name = route_name.clone();
    // Keep the body in the HTTP handler until admission succeeds. A rejected
    // spawn leaves the unread transport body at the router boundary.
    let (body_tx, body_rx) = tokio::sync::oneshot::channel();
    let work = move |permit, cancelled| async move {
        let body = body_rx
            .await
            .expect("admitted forwarding input is sent before waiting");
        if advertised_route.locality == Locality::Peer {
            return peer_forward::forward_call(
                work_state,
                peer_forward::Call {
                    route: advertised_route,
                    path: mode.path(),
                    method: &method_name,
                    headers: &headers,
                    content_length,
                    body,
                    stream: matches!(mode, ForwardMode::Stream),
                },
                permit,
                cancelled,
            )
            .await;
        }
        forward_call(
            work_state,
            work_route_name,
            method_name,
            advertised_route,
            content_length,
            body,
            permit,
            cancelled,
            mode,
            metadata,
            compressed,
            compress_response,
        )
        .await
    };
    let waiter = match state.forwarding.spawn(work) {
        Ok(waiter) => waiter,
        Err(error) => {
            return forwarding_capacity_response(&route_name, error.to_string());
        }
    };
    // No await separates admission from this ownership handoff.
    body_tx
        .send(body)
        .expect("admitted forwarding task retains its input receiver");
    match waiter.await {
        Ok(response) => response,
        Err(_) => phased_resource_unavailable_response(
            &route_name,
            "relay forwarding transaction failed",
            "dispatch_uncertain",
        ),
    }
}

async fn finish_early_rejection(
    expect: bool,
    content_length: Option<u64>,
    mut body: Body,
    response: Response,
) -> Response {
    // Expect refusals must never poll Incoming: doing so sends 100 Continue.
    // Only a valid declared length permits disposal, including one above the
    // route's payload limit. Unknown or invalid lengths are never drained.
    if !expect && let Some(mut remaining) = content_length {
        // Hyper 1.x only tries one read after an unread Incoming is dropped,
        // then closes the read side. An eager sender can lose the final error
        // to a socket abort. Keep the receiver alive through bounded EOF instead.
        // This is transport disposal, with no allocation, decoding, IPC acquire
        // or forwarding permit. It belongs to this handler, never a spawned task.
        let _ = tokio::time::timeout(REJECTED_BODY_DRAIN_TIMEOUT, async {
            use axum::body::HttpBody;
            while let Some(frame) =
                std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
            {
                let Ok(frame) = frame else { break };
                if let Some(data) = frame.data_ref() {
                    let Ok(length) = u64::try_from(data.len()) else {
                        break;
                    };
                    let Some(rest) = remaining.checked_sub(length) else {
                        break;
                    };
                    remaining = rest;
                }
                drop(frame);
                // Also bound ready-only streams of empty frames/trailers: the
                // timeout must get polled and other connections must progress.
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
    // A source fault, excess bytes or timeout cannot replace the original refusal.
    response
}

pub(super) fn forwarding_capacity_response(
    _route_name: &str,
    _message: impl Into<String>,
) -> Response {
    // This fixed control reply has no owned payload buffer. It must remain
    // deliverable even when the memory budget is zero or a legitimate call
    // holds all of it. Forwarding-slot and memory-capacity refusals are both
    // pre-dispatch 503s: the call never reached the resource.
    const BODY: &[u8] = br#"{"version":1,"code":717,"name":"CallCapacityExceeded","message":"relay forwarding capacity exceeded","details":{"stage":"call_execution_admission","dispatch_phase":"pre_dispatch"}}"#;
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(Bytes::from_static(BODY)),
    )
        .into_response()
}

// This future belongs to the bounded native domain, never to the HTTP handler.
async fn forward_call(
    state: Arc<RelayState>,
    route_name: String,
    method_name: String,
    advertised_route: RouteEntry,
    content_length: Option<u64>,
    body: Body,
    permit: c2_mem::OperationPermit,
    cancelled: CancellationToken,
    mode: ForwardMode,
    metadata: CallMetadata,
    compressed: bool,
    compress_response: bool,
) -> Response {
    let server_stream = matches!(mode, ForwardMode::Stream);
    let keyed = matches!(mode, ForwardMode::Recover(_) | ForwardMode::Unary(Some(_)));
    let budget = state.forwarding.budget().clone();
    let copy_cap = c2_config::REMOTE_PAYLOAD_CHUNK_SIZE
        .min(c2_config::CHUNK_SIZE)
        .max(1);
    let idle_timeout = state.config().request_body_idle_timeout;
    let shutdown = state.forwarding.shutdown_token();
    let (input_len, chunks, upload, download): (
        _,
        futures::stream::BoxStream<'static, Result<Bytes, std::io::Error>>,
        _,
        _,
    ) = match content_length {
        Some(input_len) => {
            let plan = match SendBufferPlan::streaming(
                budget.snapshot().memory.limit_bytes,
                input_len.min(copy_cap),
                copy_cap,
            ) {
                Ok(plan) => plan,
                Err(error) => return forwarding_capacity_response(&route_name, error.to_string()),
            };
            let buffers = tokio::select! {
                biased;
                _ = cancelled.cancelled() => return StatusCode::NO_CONTENT.into_response(),
                _ = shutdown.cancelled(), if server_stream => return relay_shutdown_refusal(&route_name),
                buffers = reserve_send_buffers(&budget, plan, None) => buffers,
            };
            let SendBuffers {
                input,
                upload,
                download,
            } = match buffers {
                Ok(buffers) => buffers,
                Err(error) => return forwarding_capacity_response(&route_name, error.to_string()),
            };
            drop(input);
            let body = if compressed {
                let Some(guard) = compression::reserve_decoder(&budget) else {
                    return forwarding_capacity_response(&route_name, "zstd decoder capacity");
                };
                let body = match compression::decode_body(
                    body,
                    guard,
                    Some(input_len),
                    Some(idle_timeout),
                ) {
                    Ok(body) => body,
                    Err(error) => {
                        return forwarding_capacity_response(&route_name, error.to_string());
                    }
                };
                if input_len == 0 {
                    let verified = tokio::select! {
                        biased;
                        _ = cancelled.cancelled() => return StatusCode::NO_CONTENT.into_response(),
                        _ = shutdown.cancelled(), if server_stream => {
                            return relay_shutdown_refusal(&route_name);
                        }
                        result = drain_empty_body(body) => result,
                    };
                    match verified {
                        Ok(()) => Body::empty(),
                        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                            return request_body_timeout_response(&route_name);
                        }
                        Err(error) => {
                            return c2_error_response(
                                StatusCode::BAD_REQUEST,
                                c2_error::ErrorCode::ProtocolViolation,
                                error.to_string(),
                                [("dispatch_phase", "pre_dispatch")],
                            );
                        }
                    }
                } else {
                    body
                }
            } else {
                body
            };
            let chunks =
                known_length_body_stream(body, input_len, (!compressed).then_some(idle_timeout))
                    .boxed();
            (input_len, chunks, upload, download)
        }
        None => {
            let body = if compressed {
                let Some(guard) = compression::reserve_decoder(&budget) else {
                    return forwarding_capacity_response(&route_name, "zstd decoder capacity");
                };
                match compression::decode_body(body, guard, None, Some(idle_timeout)) {
                    Ok(body) => body,
                    Err(error) => {
                        return forwarding_capacity_response(&route_name, error.to_string());
                    }
                }
            } else {
                body
            };
            let prepared = tokio::select! {
                biased;
                _ = shutdown.cancelled(), if server_stream => return relay_shutdown_refusal(&route_name),
                prepared = read_unknown_length_body_inner(&route_name, body, advertised_route.max_payload_size, &budget, &cancelled, copy_cap, idle_timeout, compressed) => prepared,
            };
            let prepared = match prepared {
                Ok(Some(prepared)) => prepared,
                Ok(None) => return StatusCode::NO_CONTENT.into_response(),
                Err(response) => {
                    #[cfg(test)]
                    if response.0.status() == StatusCode::BAD_REQUEST {
                        state.forwarding.record_source_fault(true);
                    }
                    return response.into_response();
                }
            };
            let input_len = prepared.len() as u64;
            let chunks = futures::stream::iter(
                prepared
                    .payload
                    .into_segments()
                    .into_iter()
                    .map(|part| Ok::<_, std::io::Error>(Bytes::from_owner(part))),
            )
            .boxed();
            (input_len, chunks, prepared.upload, prepared.download)
        }
    };
    if cancelled.is_cancelled() {
        return StatusCode::NO_CONTENT.into_response();
    }
    if server_stream && shutdown.is_cancelled() {
        return relay_shutdown_refusal(&route_name);
    }
    let (lease, binding, current_route) =
        match acquire_request_client_for_route(state.clone(), &advertised_route).await {
            RequestClient::Ready(ready) => {
                let ReadyRequestClient {
                    lease,
                    binding,
                    route,
                } = *ready;
                (lease, binding, route)
            }
            RequestClient::WatchUnavailable { route, reason } => {
                drop((chunks, upload, download));
                return phased_route_watch_unavailable_response(&route.name, reason);
            }
            RequestClient::NotFound => {
                drop((chunks, upload, download));
                return resource_not_found_response(&route_name);
            }
            RequestClient::RouteError(error) => {
                drop((chunks, upload, download));
                return ipc_route_error_response(&route_name, &error, true);
            }
            RequestClient::Unreachable => {
                drop((chunks, upload, download));
                return phased_resource_unavailable_response(
                    &route_name,
                    format!("relay upstream unavailable: {route_name}"),
                    "pre_dispatch",
                );
            }
        };
    if input_len > current_route.max_payload_size {
        drop((chunks, upload, download));
        return payload_too_large_response(&route_name, input_len, current_route.max_payload_size);
    }
    let client = lease.client();
    if cancelled.is_cancelled() {
        return StatusCode::NO_CONTENT.into_response();
    }
    if server_stream && shutdown.is_cancelled() {
        drop((chunks, upload, download));
        return relay_shutdown_refusal(&route_name);
    }

    enum ForwardedResponse {
        Unary(c2_ipc::ResponseData),
        Stream(StreamUploadOutcome),
    }
    let width = usize::try_from(download.bytes()).expect("local copy window is addressable");
    let mut download = Some(download);
    let phase_and_source = |error: c2_ipc::IpcCallError| (error.phase(), error.into_source());
    let call_result = match mode {
        ForwardMode::Stream => match client
            .forward_stream_bound_sized_phased(
                &binding,
                &method_name,
                input_len,
                chunks,
                upload,
                &metadata,
            )
            .await
        {
            Ok(stream) => finish_stream_upload(stream, &mut download, &cancelled, &shutdown)
                .await
                .map(ForwardedResponse::Stream)
                .map_err(phase_and_source),
            Err(error) => Err(phase_and_source(error)),
        },
        ForwardMode::Unary(call_id) => client
            .forward_keyed_unary_bound_sized_phased(
                &binding,
                &method_name,
                call_id.as_deref(),
                input_len,
                chunks,
                upload,
                &metadata,
            )
            .await
            .map(ForwardedResponse::Unary)
            .map_err(phase_and_source),
        ForwardMode::Recover(call_id) => {
            drop((chunks, upload));
            client
                .forward_recover_bound_phased(&binding, &method_name, &call_id, &metadata)
                .await
                .map(ForwardedResponse::Unary)
                .map_err(phase_and_source)
        }
    };

    match call_result {
        // The unary permit and the upstream lease move into the response
        // body: they are held until the whole body has been transported or
        // the downstream drops it, never released when this handler returns.
        Ok(ForwardedResponse::Unary(result)) => {
            let response = super::streaming::unary_response(
                result,
                StatusCode::OK,
                download
                    .take()
                    .expect("unused unary download window")
                    .into_reusable_window(),
                permit,
                lease,
                state.forwarding.track_body(),
                width,
            );
            encode_unary_response(response, &budget, compress_response, &route_name)
        }
        Ok(ForwardedResponse::Stream(StreamUploadOutcome::Abandoned)) => {
            drop(download);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(ForwardedResponse::Stream(StreamUploadOutcome::Ready(stream))) => {
            match super::streaming::stream_response(
                state.clone(),
                stream,
                lease,
                permit,
                download
                    .take()
                    .expect("unused stream download window")
                    .into_reusable_window(),
                width,
            ) {
                Ok(response) => {
                    encode_stream_response(response, &budget, compress_response, &route_name)
                }
                Err(error) => phased_resource_unavailable_response(
                    &route_name,
                    format!("cannot create call cancellation token: {error}"),
                    "dispatch_uncertain",
                ),
            }
        }
        Err((phase, error)) => {
            #[cfg(test)]
            if matches!(&error, c2_ipc::IpcError::Io(source) if source.to_string().contains("request body stream error"))
            {
                match phase {
                    c2_ipc::TransportPhase::PreDispatch => {
                        state.forwarding.record_source_fault(false)
                    }
                    c2_ipc::TransportPhase::DispatchUncertain => {
                        state.forwarding.record_published_source_fault()
                    }
                }
            }
            match error {
                c2_ipc::IpcError::MethodNotFound { .. } if keyed => c2_error_response(
                    StatusCode::NOT_ACCEPTABLE,
                    c2_error::ErrorCode::UnsupportedCallMode,
                    "outcome operations require a declared unary method",
                    [("dispatch_phase", "pre_dispatch")],
                ),
                c2_ipc::IpcError::CallRejected(error) => {
                    drop(download);
                    let error = c2_ipc::IpcError::CallRejected(error);
                    if let Some(reason) = semantic_withdrawal_reason(&error) {
                        drop(lease);
                        remove_unreachable_route_for_error(
                            &state,
                            &advertised_route,
                            &error,
                            reason,
                        );
                    }
                    ipc_route_error_response(&route_name, &error, true)
                }
                c2_ipc::IpcError::LocalCallRejected(error)
                    if matches!(phase, c2_ipc::TransportPhase::PreDispatch)
                        && error.code == c2_error::ErrorCode::CallCapacityExceeded =>
                {
                    forwarding_capacity_response(&route_name, error.message)
                }
                c2_ipc::IpcError::CrmError(err_bytes) => super::streaming::unary_response(
                    c2_ipc::ResponseData::Inline(err_bytes),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    download
                        .take()
                        .expect("unused error download window")
                        .into_reusable_window(),
                    permit,
                    lease,
                    state.forwarding.track_body(),
                    width,
                ),
                c2_ipc::IpcError::Io(ref source)
                    if phase == c2_ipc::TransportPhase::PreDispatch
                        && source.kind() == io::ErrorKind::TimedOut
                        && source.to_string().contains(REQUEST_BODY_IDLE) =>
                {
                    request_body_timeout_response(&route_name)
                }
                c2_ipc::IpcError::Io(ref source)
                    if compressed
                        && phase == c2_ipc::TransportPhase::PreDispatch
                        && source.to_string().contains("request body stream error") =>
                {
                    c2_error_response(
                        StatusCode::BAD_REQUEST,
                        c2_error::ErrorCode::ProtocolViolation,
                        source.to_string(),
                        [("dispatch_phase", "pre_dispatch")],
                    )
                }
                error if matches!(phase, c2_ipc::TransportPhase::PreDispatch) => {
                    drop(download);
                    if let Some(reason) = semantic_withdrawal_reason(&error) {
                        drop(lease);
                        remove_unreachable_route_for_error(
                            &state,
                            &advertised_route,
                            &error,
                            reason,
                        );
                    }
                    ipc_route_error_response(&route_name, &error, true)
                }
                error
                    if matches!(
                        &error,
                        c2_ipc::IpcError::ResponseFailure(source)
                            if matches!(source.as_ref(), c2_ipc::IpcError::Chunk(c2_ipc::client::ChunkError::Capacity(_)))
                    ) && matches!(phase, c2_ipc::TransportPhase::DispatchUncertain) =>
                {
                    drop(download);
                    // Reply admission rejects only this RID; the receiver
                    // keeps serving other calls on the healthy connection.
                    // Dispatch already happened, so replay is still unsafe.
                    phased_resource_unavailable_response(
                        &route_name,
                        format!("relay error after possible dispatch: {error}"),
                        "dispatch_uncertain",
                    )
                }
                error => {
                    drop(download);
                    // The request may already have reached the service. Evict
                    // the failed transport, but never tell the client that
                    // replay is safe.
                    if let Some(old_client) = lease.evict_current_client() {
                        // The Relay native lifecycle retains this owner and
                        // observes confirmed cleanup beyond transaction completion.
                        state.clients.close(&old_client);
                    }
                    phased_resource_unavailable_response(
                        &route_name,
                        format!("relay error after possible dispatch: {error}"),
                        "dispatch_uncertain",
                    )
                }
            }
        }
    }
}

fn encode_unary_response(
    response: Response,
    budget: &DomainBudget,
    enabled: bool,
    route: &str,
) -> Response {
    if !enabled || response.status() != StatusCode::OK {
        return response;
    }
    let Ok(Some(length)) = content_length_from_headers(response.headers()) else {
        return response;
    };
    if length < compression::MIN_COMPRESS_BYTES {
        return response;
    }
    let Some(guard) = compression::reserve_encoder(budget) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let body = match compression::encode_body(body, guard, compression::Flow::Unary) {
        Ok(body) => body,
        Err(error) => {
            return phased_resource_unavailable_response(
                route,
                error.to_string(),
                "dispatch_uncertain",
            );
        }
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_ENCODING,
        header::HeaderValue::from_static(compression::ZSTD_ENCODING),
    );
    parts.headers.insert(
        header::VARY,
        header::HeaderValue::from_static("Accept-Encoding"),
    );
    parts.headers.insert(
        compression::DECODED_LENGTH_HEADER,
        header::HeaderValue::from_str(&length.to_string()).expect("length header"),
    );
    Response::from_parts(parts, body)
}

fn encode_stream_response(
    response: Response,
    budget: &DomainBudget,
    enabled: bool,
    route: &str,
) -> Response {
    if !enabled {
        return response;
    }
    let Some(guard) = compression::reserve_encoder(budget) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let body = match compression::encode_stream_body(body, guard) {
        Ok(body) => body,
        Err(error) => {
            return phased_resource_unavailable_response(
                route,
                error.to_string(),
                "dispatch_uncertain",
            );
        }
    };
    parts.headers.insert(
        header::CONTENT_ENCODING,
        header::HeaderValue::from_static(compression::ZSTD_ENCODING),
    );
    parts.headers.insert(
        header::VARY,
        header::HeaderValue::from_static("Accept-Encoding"),
    );
    Response::from_parts(parts, body)
}

pub(super) enum StreamUploadOutcome {
    Ready(c2_ipc::IpcForwardStream),
    Abandoned,
}

pub(super) async fn finish_stream_upload(
    mut stream: c2_ipc::IpcForwardStream,
    download: &mut Option<MemoryReservation>,
    cancelled: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<StreamUploadOutcome, c2_ipc::IpcCallError> {
    let control = stream.cancellation();
    let mut cancellation_sent = false;
    let uploaded = {
        let upload = stream.wait_uploaded();
        tokio::pin!(upload);
        let mut shutdown_sent = false;
        loop {
            tokio::select! {
                biased;
                _ = cancelled.cancelled(), if !cancellation_sent => {
                    cancellation_sent = true;
                    // Downstream waiter is gone; refund the unused download
                    // window before cancelling and awaiting blocked cleanup.
                    drop(download.take());
                    let _ = control.cancel(c2_wire::rpc::CancelCause::Consumer);
                }
                _ = shutdown.cancelled(), if !shutdown_sent => {
                    shutdown_sent = true;
                    let _ = control.cancel(c2_wire::rpc::CancelCause::Lifecycle);
                }
                result = &mut upload => break result,
            }
        }
    };
    match uploaded {
        Ok(()) if cancellation_sent => {
            drop(download.take());
            let _ = control.cancel(c2_wire::rpc::CancelCause::Consumer);
            let _ = stream.completion().await;
            Ok(StreamUploadOutcome::Abandoned)
        }
        Ok(()) => Ok(StreamUploadOutcome::Ready(stream)),
        Err(error)
            if cancellation_sent
                && matches!(
                    error.source_error(),
                    c2_ipc::IpcError::LocalCallRejected(local)
                        if local.code == c2_error::ErrorCode::CallCancelled
                ) =>
        {
            drop(download.take());
            let _ = control.cancel(c2_wire::rpc::CancelCause::Consumer);
            let _ = stream.completion().await;
            Ok(StreamUploadOutcome::Abandoned)
        }
        Err(error) => {
            drop(download.take());
            let _ = control.cancel(c2_wire::rpc::CancelCause::Consumer);
            let _ = stream.completion().await;
            Err(error)
        }
    }
}

pub(super) fn relay_shutdown_refusal(route: &str) -> Response {
    ipc_route_error_response(
        route,
        &c2_ipc::IpcError::CallRejected(c2_error::C2Error::new(
            c2_error::ErrorCode::CallCancelled,
            "server stream cancelled by relay shutdown",
        )),
        true,
    )
}

async fn acquire_request_client_for_route(
    state: Arc<RelayState>,
    route: &RouteEntry,
) -> RequestClient {
    let route_name = route.name.clone();
    match state.acquire_upstream_for_route(route).await {
        Ok((lease, binding, route)) => RequestClient::Ready(Box::new(ReadyRequestClient {
            lease,
            binding,
            route,
        })),
        Err(UpstreamAcquireError::NotFound) => RequestClient::NotFound,
        Err(UpstreamAcquireError::WatchUnavailable { route, reason }) => {
            RequestClient::WatchUnavailable {
                route: Box::new(route),
                reason,
            }
        }
        Err(UpstreamAcquireError::Unreachable {
            route,
            address,
            error,
        }) => {
            let error_kind = upstream_acquire_error_kind(&error);
            eprintln!(
                "[relay] Failed to acquire upstream '{route_name}' at {address} ({error_kind}): {error}"
            );
            if let Some(reason) = semantic_withdrawal_reason(&error) {
                remove_unreachable_route_for_error(&state, &route, &error, reason);
            }
            match error {
                error @ (c2_ipc::IpcError::RouteNotFound(_)
                | c2_ipc::IpcError::RouteRemoved { .. }
                | c2_ipc::IpcError::RouteClosed { .. }
                | c2_ipc::IpcError::ContractMismatch(_)
                | c2_ipc::IpcError::IdentityMismatch { .. }
                | c2_ipc::IpcError::Protocol(_)
                | c2_ipc::IpcError::ProtocolVersionMismatch { .. }
                | c2_ipc::IpcError::MethodNotFound { .. }) => RequestClient::RouteError(error),
                _ => RequestClient::Unreachable,
            }
        }
    }
}

fn ipc_route_error_response(
    route_name: &str,
    error: &c2_ipc::IpcError,
    business: bool,
) -> Response {
    use c2_error::{C2Error, ErrorCode};
    let semantic_error_response = |status, mut error: C2Error| {
        if error.code == ErrorCode::CallResultUnavailable {
            error.details.remove("dispatch_phase");
            error.details.remove("transport_phase");
            return (status, Body::from(error.to_wire_bytes())).into_response();
        }
        if business || error.code.is_host_control() {
            error
                .details
                .insert("dispatch_phase".into(), "pre_dispatch".into());
            if error.details.contains_key("transport_phase") {
                error
                    .details
                    .insert("transport_phase".into(), "pre_dispatch".into());
            }
        } else {
            error.details.remove("dispatch_phase");
            error.details.remove("transport_phase");
        }
        control_error_response(status, error)
    };

    match error {
        c2_ipc::IpcError::CallRejected(error) => {
            let status = match error.code {
                ErrorCode::AdmissionDenied => StatusCode::FORBIDDEN,
                ErrorCode::CallCancelled => StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::ProtocolViolation
                    if error
                        .details
                        .get("stage")
                        .is_some_and(|stage| stage == "call_metadata_validation") =>
                {
                    StatusCode::BAD_REQUEST
                }
                ErrorCode::ResourceNotFound => StatusCode::NOT_FOUND,
                ErrorCode::UnsupportedCallMode => StatusCode::NOT_ACCEPTABLE,
                ErrorCode::ResourceRemoved => StatusCode::GONE,
                ErrorCode::ContractMismatch
                | ErrorCode::IdentityMismatch
                | ErrorCode::CallIdConflict
                | ErrorCode::CallOutcomeUnknown => StatusCode::CONFLICT,
                ErrorCode::CallResultUnavailable => StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::ResourceClosed
                | ErrorCode::ResourceUnavailable
                | ErrorCode::CallCapacityExceeded => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_GATEWAY,
            };
            semantic_error_response(status, error.clone())
        }
        c2_ipc::IpcError::LocalCallRejected(error) => {
            semantic_error_response(StatusCode::SERVICE_UNAVAILABLE, error.clone())
        }
        c2_ipc::IpcError::RouteNotFound(route) => semantic_error_response(
            StatusCode::NOT_FOUND,
            C2Error::new(
                ErrorCode::ResourceNotFound,
                format!("route not found: {route}"),
            )
            .with_details(BTreeMap::from([("route".to_string(), route.clone())])),
        ),
        c2_ipc::IpcError::RouteRemoved { route_name } => semantic_error_response(
            StatusCode::GONE,
            C2Error::new(
                ErrorCode::ResourceRemoved,
                format!("route removed: {route_name}"),
            )
            .with_details(BTreeMap::from([("route".into(), route_name.clone())])),
        ),
        c2_ipc::IpcError::RouteClosed { route_name, reason } => semantic_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            C2Error::new(
                ErrorCode::ResourceClosed,
                format!("route closed: {route_name}"),
            )
            .with_details(BTreeMap::from([
                ("route".into(), route_name.clone()),
                ("reason".into(), reason.clone()),
            ])),
        ),
        c2_ipc::IpcError::ContractMismatch(message) => semantic_error_response(
            StatusCode::CONFLICT,
            C2Error::new(ErrorCode::ContractMismatch, message.clone()).with_details(
                BTreeMap::from([
                    ("route".to_string(), route_name.to_string()),
                    ("transport".to_string(), "ipc".to_string()),
                ]),
            ),
        ),
        c2_ipc::IpcError::IdentityMismatch {
            expected_server_id,
            expected_server_instance_id,
            actual_server_id,
            actual_server_instance_id,
        } => semantic_error_response(
            StatusCode::CONFLICT,
            C2Error::new(ErrorCode::IdentityMismatch, "IPC server identity mismatch").with_details(
                BTreeMap::from([
                    ("actual_server_id".to_string(), actual_server_id.clone()),
                    (
                        "actual_server_instance_id".to_string(),
                        actual_server_instance_id.clone(),
                    ),
                    ("expected_server_id".to_string(), expected_server_id.clone()),
                    (
                        "expected_server_instance_id".to_string(),
                        expected_server_instance_id.clone(),
                    ),
                    ("route".to_string(), route_name.to_string()),
                ]),
            ),
        ),
        c2_ipc::IpcError::MethodNotFound {
            route_name,
            method_name,
        } => semantic_error_response(
            StatusCode::BAD_GATEWAY,
            C2Error::new(
                ErrorCode::ProtocolViolation,
                format!("method is not present in the acquired route: {method_name}"),
            )
            .with_details(BTreeMap::from([
                ("method".to_string(), method_name.clone()),
                ("route".to_string(), route_name.clone()),
            ])),
        ),
        c2_ipc::IpcError::ProtocolVersionMismatch { local, peer } => semantic_error_response(
            StatusCode::BAD_GATEWAY,
            C2Error::new(ErrorCode::ProtocolViolation, error.to_string()).with_details(
                BTreeMap::from([
                    ("route".to_string(), route_name.to_string()),
                    ("transport".to_string(), "ipc".to_string()),
                    ("local_protocol_version".to_string(), local.to_string()),
                    ("peer_protocol_version".to_string(), peer.to_string()),
                ]),
            ),
        ),
        c2_ipc::IpcError::Protocol(message) => semantic_error_response(
            StatusCode::BAD_GATEWAY,
            C2Error::new(
                ErrorCode::ProtocolViolation,
                "IPC protocol validation failed",
            )
            .with_details(BTreeMap::from([
                ("reason".to_string(), message.clone()),
                ("route".to_string(), route_name.to_string()),
                ("transport".to_string(), "ipc".to_string()),
            ])),
        ),
        error if business => phased_resource_unavailable_response(
            route_name,
            format!("relay upstream unavailable before dispatch: {error}"),
            "pre_dispatch",
        ),
        error => resource_unavailable_response(
            route_name,
            format!("relay upstream unavailable before dispatch: {error}"),
        ),
    }
}

fn upstream_acquire_error_kind(error: &c2_ipc::IpcError) -> &'static str {
    match error {
        c2_ipc::IpcError::Io(_) | c2_ipc::IpcError::Connect(_) => "io",
        c2_ipc::IpcError::Config(_) => "config",
        c2_ipc::IpcError::Decode(_) => "decode",
        c2_ipc::IpcError::Protocol(_) => "protocol",
        c2_ipc::IpcError::ProtocolVersionMismatch { .. } => "protocol-version-mismatch",
        c2_ipc::IpcError::IdentityMismatch { .. } => "identity-mismatch",
        c2_ipc::IpcError::ContractMismatch(_) => "contract-mismatch",
        c2_ipc::IpcError::RouteNotFound(_) => "route-missing",
        c2_ipc::IpcError::RouteRemoved { .. } => "route-removed",
        c2_ipc::IpcError::RouteClosed { .. } => "route-closed",
        c2_ipc::IpcError::MethodNotFound { .. } => "method-missing",
        c2_ipc::IpcError::Shm(_) => "shm",
        c2_ipc::IpcError::Chunk(_) => "chunk",
        c2_ipc::IpcError::CrmError(_) => "crm-error",
        c2_ipc::IpcError::CallRejected(_) => "call-rejected",
        c2_ipc::IpcError::LocalCallRejected(_) => "local-call-rejected",
        c2_ipc::IpcError::Closed => "closed",
        c2_ipc::IpcError::Pool(_) => "pool",
        c2_ipc::IpcError::PoolRetired => "pool-retired",
        c2_ipc::IpcError::ResponseFailure(_) => "response-failure",
        c2_ipc::IpcError::ForkedProcess(_) => "forked-process",
    }
}

fn semantic_withdrawal_reason(error: &c2_ipc::IpcError) -> Option<&'static str> {
    match error {
        c2_ipc::IpcError::CallRejected(error) => match error.code {
            c2_error::ErrorCode::IdentityMismatch => Some("identity-mismatch"),
            c2_error::ErrorCode::ContractMismatch => Some("contract-mismatch"),
            c2_error::ErrorCode::ResourceNotFound => Some("route-missing"),
            c2_error::ErrorCode::ResourceRemoved => Some("route-removed"),
            c2_error::ErrorCode::ResourceClosed => Some("route-closed"),
            _ => None,
        },
        c2_ipc::IpcError::IdentityMismatch { .. } => Some("identity-mismatch"),
        c2_ipc::IpcError::ContractMismatch(_) => Some("contract-mismatch"),
        c2_ipc::IpcError::RouteNotFound(_) => Some("route-missing"),
        c2_ipc::IpcError::RouteRemoved { .. } => Some("route-removed"),
        c2_ipc::IpcError::RouteClosed { .. } => Some("route-closed"),
        _ => None,
    }
}

fn remove_unreachable_route_for_error(
    state: &Arc<RelayState>,
    route: &RouteEntry,
    error: &c2_ipc::IpcError,
    reason: &'static str,
) {
    if matches!(error, c2_ipc::IpcError::IdentityMismatch { .. })
        || matches!(error, c2_ipc::IpcError::CallRejected(rejection)
            if rejection.code == c2_error::ErrorCode::IdentityMismatch)
    {
        remove_unreachable_owner_endpoint_routes(state, route, reason);
    } else {
        remove_unreachable_route(state, route, reason);
    }
}

fn remove_unreachable_owner_endpoint_routes(
    state: &Arc<RelayState>,
    route: &RouteEntry,
    reason: &'static str,
) {
    let Some(endpoint) = UpstreamEndpointKey::from_route(route) else {
        remove_unreachable_route(state, route, reason);
        return;
    };
    let routes = state.local_routes_for_owner(&endpoint);
    if routes.is_empty() {
        remove_unreachable_route(state, route, reason);
        return;
    }
    for route in routes {
        remove_unreachable_route(state, &route, reason);
    }
}

fn remove_unreachable_route(state: &Arc<RelayState>, route: &RouteEntry, reason: &'static str) {
    if let Some((entry, removed_at, client)) =
        state.remove_unreachable_local_upstream_if_matches(route)
    {
        state.stop_upstream_control_if_owner_idle_for_route(&entry);
        if let Some(client) = client {
            close_arc_client(&state, client);
        }
        eprintln!(
            "{}",
            unreachable_route_removal_log_line(&entry, removed_at, reason)
        );
        broadcast_route_withdraw(state, &entry, removed_at);
    }
}

fn unreachable_route_removal_log_line(
    entry: &RouteEntry,
    removed_at: f64,
    reason: &'static str,
) -> String {
    format!(
        "[relay] Removed unreachable route: name={} server_id={} server_instance_id={} address={} removed_at={} reason={reason}",
        entry.name,
        entry.server_id.as_deref().unwrap_or(""),
        entry.server_instance_id.as_deref().unwrap_or(""),
        entry.ipc_address.as_deref().unwrap_or(""),
        removed_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use c2_server::{
        ConcurrencyMode, CrmCallback, CrmError, ResponseMeta, RouteBuildSpec, SchedulerLimits,
        Server, ServerIdentity, ServerIpcConfig,
    };
    use futures::StreamExt;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::relay::test_support::{
        NoopDisseminator, register_echo_route, reserve_echo_route, shutdown_live_server,
        start_live_server, start_live_server_with_identity_and_contracts,
        start_live_server_with_routes, test_state_for_client,
    };
    use crate::relay::types::{Locality, RouteEntry, RouteInfo};

    const TEST_CRM_NS: &str = "test.relay";
    const TEST_CRM_NAME: &str = "RelayGrid";
    const TEST_CRM_VER: &str = "0.1.0";
    const TEST_ABI_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const TEST_SIGNATURE_HASH: &str =
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    #[cfg(unix)]
    #[tokio::test]
    async fn register_connect_does_not_retry_protocol_version_mismatch() {
        use std::os::unix::fs::DirBuilderExt;
        use tokio::io::AsyncReadExt;

        struct TestRoot(std::path::PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = TestRoot(std::path::PathBuf::from(format!(
            "/tmp/c2-m4-{}-{suffix:x}",
            std::process::id(),
        )));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root.0)
            .unwrap();
        let context = c2_config::LocalEndpointContext::with_unix_root(&root.0).unwrap();
        let address = "ipc://version-mismatch";
        let mut listener =
            c2_local::LocalListener::bind(&context.endpoint(address).unwrap()).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            tokio::pin!(stopped);
            let mut accepted = 0;
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    stream = listener.accept() => {
                        let mut stream = stream.unwrap();
                        accepted += 1;
                        let mut hello = [0; 25];
                        stream.read_exact(&mut hello).await.unwrap();
                        let mut response = c2_wire::handshake::encode_version_preamble(
                            c2_wire::handshake::VersionPreambleKind::VersionMismatch,
                        );
                        response[21..].copy_from_slice(
                            &(c2_wire::handshake::HANDSHAKE_VERSION - 1).to_le_bytes(),
                        );
                        stream.write_all(&response).await.unwrap();
                    }
                }
            }
            listener.close();
            accepted
        });
        let state = namespace_test_state(context.clone());
        let clients = state.clients.clone();
        let observer = {
            let clients = clients.clone();
            tokio::spawn(async move { clients.run().await })
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            LOCAL_ENDPOINT_NAMESPACE_HEADER,
            context.namespace_id().parse().unwrap(),
        );
        let response = handle_register(
            State(state),
            headers,
            Json(serde_json::json!({
                "name": "grid",
                "server_id": "version-server",
                "server_instance_id": "version-instance",
                "address": address,
                "max_payload_size": 1024,
            })),
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        stop.send(()).unwrap();
        let accepted = peer.await.unwrap();
        clients.shutdown().await;
        observer.await.unwrap();
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("protocol version mismatch")
        );
        assert_eq!(accepted, 1, "version mismatch must terminate registration");
    }

    #[test]
    fn semantic_withdrawal_reason_separates_authority_from_transport() {
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::IdentityMismatch {
                expected_server_id: "expected".into(),
                expected_server_instance_id: "expected-instance".into(),
                actual_server_id: "actual".into(),
                actual_server_instance_id: "actual-instance".into(),
            }),
            Some("identity-mismatch")
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::ContractMismatch(
                "wrong contract".into()
            )),
            Some("contract-mismatch")
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::RouteNotFound("grid".into())),
            Some("route-missing")
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::RouteRemoved {
                route_name: "grid".into(),
            }),
            Some("route-removed")
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::RouteClosed {
                route_name: "grid".into(),
                reason: "shutdown".into(),
            }),
            Some("route-closed")
        );

        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
            None
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::Io(std::io::Error::from(
                std::io::ErrorKind::TimedOut,
            ))),
            None
        );
        assert_eq!(
            semantic_withdrawal_reason(&c2_ipc::IpcError::CallRejected(c2_error::C2Error::new(
                c2_error::ErrorCode::ResourceRemoved,
                "removed before callback",
            ))),
            Some("route-removed")
        );
    }

    #[tokio::test]
    async fn ipc_route_errors_preserve_exact_relay_semantics() {
        use c2_error::ErrorCode;

        let cases = [
            (
                c2_ipc::IpcError::RouteNotFound("grid".into()),
                StatusCode::NOT_FOUND,
                ErrorCode::ResourceNotFound,
            ),
            (
                c2_ipc::IpcError::RouteRemoved {
                    route_name: "grid".into(),
                },
                StatusCode::GONE,
                ErrorCode::ResourceRemoved,
            ),
            (
                c2_ipc::IpcError::RouteClosed {
                    route_name: "grid".into(),
                    reason: "shutdown".into(),
                },
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::ResourceClosed,
            ),
            (
                c2_ipc::IpcError::ContractMismatch("wrong contract".into()),
                StatusCode::CONFLICT,
                ErrorCode::ContractMismatch,
            ),
            (
                c2_ipc::IpcError::IdentityMismatch {
                    expected_server_id: "expected".into(),
                    expected_server_instance_id: "expected-instance".into(),
                    actual_server_id: "actual".into(),
                    actual_server_instance_id: "actual-instance".into(),
                },
                StatusCode::CONFLICT,
                ErrorCode::IdentityMismatch,
            ),
            (
                c2_ipc::IpcError::MethodNotFound {
                    route_name: "grid".into(),
                    method_name: "missing".into(),
                },
                StatusCode::BAD_GATEWAY,
                ErrorCode::ProtocolViolation,
            ),
            (
                c2_ipc::IpcError::ProtocolVersionMismatch {
                    local: 14,
                    peer: 15,
                },
                StatusCode::BAD_GATEWAY,
                ErrorCode::ProtocolViolation,
            ),
            (
                c2_ipc::IpcError::Protocol("malformed reply".into()),
                StatusCode::BAD_GATEWAY,
                ErrorCode::ProtocolViolation,
            ),
            (
                c2_ipc::IpcError::LocalCallRejected(c2_error::C2Error::new(
                    ErrorCode::CallCapacityExceeded,
                    "full",
                )),
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::CallCapacityExceeded,
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            for business in [false, true] {
                let response = ipc_route_error_response("grid", &error, business);
                assert_eq!(response.status(), expected_status, "error={error}");
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    body["code"],
                    u16::from(expected_code),
                    "unexpected code for error={error}"
                );
                assert_eq!(
                    body["name"],
                    expected_code.name(),
                    "unexpected name for error={error}"
                );
                if business {
                    assert_eq!(body["details"]["dispatch_phase"], "pre_dispatch");
                } else {
                    assert!(body["details"].get("dispatch_phase").is_none());
                    assert!(body["details"].get("transport_phase").is_none());
                }
                assert_ne!(
                    body["name"], "ResourceUnavailable",
                    "semantic error was flattened: {error}"
                );
            }
        }

        let response =
            ipc_route_error_response("grid", &c2_ipc::IpcError::Config("offline".into()), false);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["name"], "ResourceUnavailable");
        assert!(body["details"].get("dispatch_phase").is_none());

        let business_response =
            ipc_route_error_response("grid", &c2_ipc::IpcError::Config("offline".into()), true);
        assert_eq!(business_response.status(), StatusCode::BAD_GATEWAY);
        let business_body = to_bytes(business_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let business_body: serde_json::Value = serde_json::from_slice(&business_body).unwrap();
        assert_eq!(business_body["name"], "ResourceUnavailable");
        assert_eq!(business_body["details"]["dispatch_phase"], "pre_dispatch");
    }

    #[tokio::test]
    async fn confirmed_ipc_rejection_retains_canonical_error_and_phase() {
        use c2_error::{C2Error, ErrorCode};

        for (code, status) in [
            (ErrorCode::ResourceNotFound, StatusCode::NOT_FOUND),
            (ErrorCode::ResourceRemoved, StatusCode::GONE),
            (ErrorCode::ContractMismatch, StatusCode::CONFLICT),
            (ErrorCode::IdentityMismatch, StatusCode::CONFLICT),
            (ErrorCode::ResourceClosed, StatusCode::SERVICE_UNAVAILABLE),
            (
                ErrorCode::ResourceUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                ErrorCode::CallCapacityExceeded,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (ErrorCode::ProtocolViolation, StatusCode::BAD_GATEWAY),
        ] {
            let original = C2Error::new(code, format!("rejected: {}", code.name()))
                .with_details(BTreeMap::from([("source".into(), "server".into())]));
            for business in [false, true] {
                let response = ipc_route_error_response(
                    "grid",
                    &c2_ipc::IpcError::CallRejected(original.clone()),
                    business,
                );
                assert_eq!(response.status(), status, "code={code:?}");
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let envelope: c2_error::C2ErrorEnvelope = serde_json::from_slice(&body).unwrap();
                let projected = C2Error::from_envelope(envelope).unwrap();
                assert_eq!(projected.code, original.code);
                assert_eq!(projected.message, original.message);
                assert_eq!(projected.details["source"], "server");
                if business {
                    assert_eq!(projected.details["dispatch_phase"], "pre_dispatch");
                } else {
                    assert!(!projected.details.contains_key("dispatch_phase"));
                }
            }
        }
    }

    #[tokio::test]
    async fn ipc_rejection_overrides_nested_transport_phase_with_or_without_budget() {
        let error = c2_ipc::IpcError::LocalCallRejected(
            c2_error::C2Error::new(c2_error::ErrorCode::CallCapacityExceeded, "full").with_details(
                BTreeMap::from([("transport_phase".into(), "dispatch_uncertain".into())]),
            ),
        );
        for business in [false, true] {
            let response = ipc_route_error_response("grid", &error, business);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if business {
                assert_eq!(body["details"]["dispatch_phase"], "pre_dispatch");
                assert_eq!(body["details"]["transport_phase"], "pre_dispatch");
            } else {
                assert!(body["details"].get("dispatch_phase").is_none());
                assert!(body["details"].get("transport_phase").is_none());
            }
        }
    }

    #[test]
    fn unreachable_route_removal_log_names_route_and_reason() {
        let entry = RouteEntry {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            address: crate::relay::types::PeerAddress::http("http://relay-a:8080"),
            server_id: Some("server-grid".into()),
            server_instance_id: Some("server-grid-instance".into()),
            ipc_address: Some("ipc://grid".into()),
            crm_ns: TEST_CRM_NS.into(),
            crm_name: TEST_CRM_NAME.into(),
            crm_ver: TEST_CRM_VER.into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
            max_payload_size: 1024,
            route_uid: Some("grid-uid".into()),
            locality: Locality::Local,
            registered_at: 1.0,
        };

        let line = unreachable_route_removal_log_line(&entry, 2.0, "route-missing");

        assert!(line.contains("[relay] Removed unreachable route:"));
        assert!(line.contains("name=grid"));
        assert!(line.contains("server_id=server-grid"));
        assert!(line.contains("server_instance_id=server-grid-instance"));
        assert!(line.contains("address=ipc://grid"));
        assert!(line.contains("removed_at=2"));
        assert!(line.contains("reason=route-missing"));
    }

    #[test]
    fn identity_mismatch_withdraws_all_routes_on_owner_endpoint() {
        let state = test_state();
        let address = "ipc://identity-mismatch-owner";
        for route_name in ["manager", "builder"] {
            match test_commit_registration!(
                &state,
                route_name.into(),
                "server-grid".into(),
                "server-grid-instance".into(),
                address.into(),
                TEST_CRM_NS.into(),
                TEST_CRM_NAME.into(),
                TEST_CRM_VER.into(),
                TEST_ABI_HASH.into(),
                TEST_SIGNATURE_HASH.into(),
                1024,
                format!("{route_name}-uid"),
                None,
            ) {
                RegisterCommitResult::Registered { .. } => {}
                _ => panic!("unexpected registration result for {route_name}"),
            }
        }
        match test_commit_registration!(
            &state,
            "other-endpoint".into(),
            "server-grid".into(),
            "server-grid-other-instance".into(),
            "ipc://identity-mismatch-other-owner".into(),
            TEST_CRM_NS.into(),
            TEST_CRM_NAME.into(),
            TEST_CRM_VER.into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            1024,
            "other-endpoint-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected registration result for other endpoint"),
        }
        let route = state.local_route("manager").expect("manager route");
        let error = c2_ipc::IpcError::IdentityMismatch {
            expected_server_id: "server-grid".into(),
            expected_server_instance_id: "server-grid-instance".into(),
            actual_server_id: "server-grid-restarted".into(),
            actual_server_instance_id: "server-grid-restarted-instance".into(),
        };

        remove_unreachable_route_for_error(&state, &route, &error, "identity-mismatch");

        assert!(state.local_route("manager").is_none());
        assert!(
            state.local_route("builder").is_none(),
            "endpoint identity mismatch invalidates every local route owned by that endpoint"
        );
        assert!(
            state.local_route("other-endpoint").is_some(),
            "endpoint identity mismatch must not withdraw unrelated endpoints"
        );
    }

    #[test]
    fn closed_upstream_lookup_withdraws_the_matching_route() {
        let state = test_state();
        match test_commit_registration!(
            &state,
            "closed-upstream".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            "ipc://closed-upstream".into(),
            TEST_CRM_NS.into(),
            TEST_CRM_NAME.into(),
            TEST_CRM_VER.into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            1024,
            "closed-upstream-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected route registration result"),
        }
        let route = state
            .local_route("closed-upstream")
            .expect("advertised route");
        let error = c2_ipc::IpcError::RouteClosed {
            route_name: "closed-upstream".into(),
            reason: "Shutdown".into(),
        };
        let reason = semantic_withdrawal_reason(&error).expect("closed is authoritative");

        remove_unreachable_route_for_error(&state, &route, &error, reason);

        assert!(state.local_route("closed-upstream").is_none());
    }

    async fn wait_for_local_route_removed(state: &Arc<RelayState>, name: &str) {
        for _ in 0..40 {
            if state.local_route(name).is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for local route {name:?} to be removed");
    }

    struct RequestKindCallback;

    impl CrmCallback for RequestKindCallback {
        fn invoke(
            &self,
            _route_name: &str,
            _method_idx: u16,
            request: Vec<u8>,
            _response_pool: Arc<c2_server::ResponsePool>,
        ) -> Result<ResponseMeta, CrmError> {
            Ok(ResponseMeta::Inline(request))
        }
    }

    async fn start_request_kind_server(address: &str, server_id: &str) -> Arc<Server> {
        let server = Arc::new(
            Server::new_with_identity(
                address,
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: server_id.to_string(),
                    server_instance_id: format!("{server_id}-instance"),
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
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    method_names: vec!["ping".into()],
                    access_map: std::collections::HashMap::new(),
                    concurrency_mode: ConcurrencyMode::ReadParallel,
                    limits: SchedulerLimits::default(),
                },
                Arc::new(RequestKindCallback),
            )
            .unwrap();
        let reservation = server.reserve_route(route).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
        let run_server = server.clone();
        tokio::spawn(async move {
            let _ = run_server.run().await;
        });
        server
            .wait_until_responsive(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        server
    }

    struct MarkerCallback {
        marker: &'static [u8],
    }

    impl CrmCallback for MarkerCallback {
        fn invoke(
            &self,
            _route_name: &str,
            _method_idx: u16,
            _request: Vec<u8>,
            _response_pool: Arc<c2_server::ResponsePool>,
        ) -> Result<ResponseMeta, CrmError> {
            Ok(ResponseMeta::Inline(self.marker.to_vec()))
        }
    }

    async fn start_marker_server(
        address: &str,
        server_id: &str,
        server_instance_id: &str,
        route_name: &str,
        marker: &'static [u8],
    ) -> Arc<Server> {
        start_marker_server_in_context(
            &c2_config::LocalEndpointContext::default_for_platform().unwrap(),
            address,
            server_id,
            server_instance_id,
            route_name,
            marker,
        )
        .await
    }

    async fn start_marker_server_in_context(
        context: &c2_config::LocalEndpointContext,
        address: &str,
        server_id: &str,
        server_instance_id: &str,
        route_name: &str,
        marker: &'static [u8],
    ) -> Arc<Server> {
        start_callback_server_in_context(
            context,
            address,
            server_id,
            server_instance_id,
            route_name,
            Arc::new(MarkerCallback { marker }),
        )
        .await
    }

    async fn start_callback_server_in_context(
        context: &c2_config::LocalEndpointContext,
        address: &str,
        server_id: &str,
        server_instance_id: &str,
        route_name: &str,
        callback: Arc<dyn CrmCallback>,
    ) -> Arc<Server> {
        let server = Arc::new(
            Server::new_with_identity_and_endpoint(
                context.endpoint(address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: server_id.to_string(),
                    server_instance_id: server_instance_id.to_string(),
                },
            )
            .unwrap(),
        );
        let route = server
            .build_route(
                RouteBuildSpec {
                    name: route_name.into(),
                    crm_ns: "test.echo".into(),
                    crm_name: "Echo".into(),
                    crm_ver: "0.1.0".into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    method_names: vec!["ping".into()],
                    access_map: std::collections::HashMap::new(),
                    concurrency_mode: ConcurrencyMode::ReadParallel,
                    limits: SchedulerLimits::default(),
                },
                callback,
            )
            .unwrap();
        let reservation = server.reserve_route(route).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
        let run_server = server.clone();
        tokio::spawn(async move {
            let _ = run_server.run().await;
        });
        server
            .wait_until_responsive(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        server
    }

    fn namespace_test_state(context: c2_config::LocalEndpointContext) -> Arc<RelayState> {
        Arc::new(RelayState::new_with_context(
            Arc::new(crate::relay::RelayConfig::default()),
            Arc::new(crate::relay::test_support::NoopDisseminator),
            context,
        ))
    }

    fn install_namespace_test_route(state: &Arc<RelayState>) {
        assert!(matches!(
            test_commit_registration!(
                state,
                "grid".into(),
                "same-owner".into(),
                "same-instance".into(),
                "ipc://same-owner".into(),
                TEST_CRM_NS.into(),
                TEST_CRM_NAME.into(),
                TEST_CRM_VER.into(),
                TEST_ABI_HASH.into(),
                TEST_SIGNATURE_HASH.into(),
                1024,
                "grid-uid".into(),
                None,
            ),
            RegisterCommitResult::Registered { .. }
        ));
    }

    #[tokio::test]
    async fn compressed_unknown_length_uses_decoded_route_limit_before_acquisition() {
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = namespace_test_state(context);
        install_namespace_test_route(&state);
        let body = zstd::stream::encode_all(vec![42; 1025].as_slice(), 1).unwrap();
        let request = Request::post("/_c2/calls/call?route=grid&method=ping")
            .header(header::CONTENT_ENCODING, "zstd")
            .header("x-c2-expected-crm-ns", TEST_CRM_NS)
            .header("x-c2-expected-crm-name", TEST_CRM_NAME)
            .header("x-c2-expected-crm-ver", TEST_CRM_VER)
            .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
            .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
            .body(Body::from(body))
            .unwrap();
        let response = build_mesh_router(state.clone(), MeshLane::Data)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let error: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
        assert_eq!(state.domain_snapshot().memory.used_bytes, 0);
    }

    async fn namespace_resolve_response(
        state: Arc<RelayState>,
        namespace: Option<&str>,
    ) -> Response {
        let mut request = Request::builder().uri(format!(
            "/_resolve/grid?crm_ns={TEST_CRM_NS}&crm_name={TEST_CRM_NAME}&crm_ver={TEST_CRM_VER}&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
        ));
        if let Some(namespace) = namespace {
            request = request.header(LOCAL_ENDPOINT_NAMESPACE_HEADER, namespace);
        }
        let mut request = request.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))));
        build_local_router(state).oneshot(request).await.unwrap()
    }

    // This runs on Windows too: the default namespace is the current user SID,
    // not a made-up Unix root or an environment-selected pipe backend.
    #[tokio::test]
    async fn default_relay_namespace_keeps_legacy_loopback_resolution() {
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = namespace_test_state(context.clone());
        install_namespace_test_route(&state);
        let response = namespace_resolve_response(state.clone(), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[LOCAL_ENDPOINT_NAMESPACE_HEADER],
            context.namespace_id()
        );
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body[0]["ipc_address"], "ipc://same-owner");
        assert!(body[0].get("local_endpoint_namespace").is_none());
        let mismatch = "f".repeat(64);
        let response = namespace_resolve_response(state.clone(), Some(&mismatch)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert!(body[0]["ipc_address"].is_null());
        assert_eq!(body[0]["name"], "grid");
        assert!(state.local_route("grid").is_some());
        #[cfg(windows)]
        {
            assert_eq!(
                context.platform_kind(),
                c2_config::LocalEndpointNamespace::WindowsNamedPipe
            );
            assert!(context.unix_root().is_none());
            assert!(
                context
                    .endpoint("ipc://same-owner")
                    .unwrap()
                    .os_name()
                    .to_string_lossy()
                    .starts_with(r"\\.\pipe\c_two-")
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_relay_suppresses_ipc_for_legacy_and_other_namespace_clients() {
        let root = crate::relay::test_support::EndpointTestRoot::new();
        let context = root.context();
        let state = namespace_test_state(context.clone());
        install_namespace_test_route(&state);
        for namespace in [
            None,
            Some("f".repeat(64)),
            Some(context.namespace_id().to_owned()),
        ] {
            let response = namespace_resolve_response(state.clone(), namespace.as_deref()).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(
                !body[0]["ipc_address"].is_null(),
                namespace.as_deref() == Some(context.namespace_id())
            );
            assert_eq!(body[0]["name"], "grid");
            assert!(body[0].get("route_uid").is_none());
        }
    }

    #[tokio::test]
    async fn register_namespace_rejects_before_parsing_or_owner_preparation() {
        let state =
            namespace_test_state(c2_config::LocalEndpointContext::default_for_platform().unwrap());
        install_namespace_test_route(&state);
        for (namespace, status) in [
            ("f".repeat(64), StatusCode::CONFLICT),
            ("bad".into(), StatusCode::BAD_REQUEST),
        ] {
            let response = build_local_router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_register")
                        .header("content-type", "application/json")
                        .header(LOCAL_ENDPOINT_NAMESPACE_HEADER, namespace)
                        // Missing identity/address would fail parsing if the domain gate ran late.
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                state.local_route("grid").unwrap().route_uid.as_deref(),
                Some("grid-uid")
            );
        }
        let response = build_local_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .header(
                        LOCAL_ENDPOINT_NAMESPACE_HEADER,
                        state.endpoint_context().namespace_id(),
                    )
                    .header(
                        LOCAL_ENDPOINT_NAMESPACE_HEADER,
                        state.endpoint_context().namespace_id(),
                    )
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            state.local_route("grid").unwrap().route_uid.as_deref(),
            Some("grid-uid")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_register_requires_namespace_before_any_owner_probe() {
        let root = crate::relay::test_support::EndpointTestRoot::new();
        let state = namespace_test_state(root.context());
        install_namespace_test_route(&state);
        let response = build_local_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            state.local_route("grid").unwrap().route_uid.as_deref(),
            Some("grid-uid")
        );
        // Both missing and mismatched namespace checks precede route owner
        // preparation, which can itself open a captured owner's IPC endpoint.
        let source = source_between(
            include_str!("router.rs"),
            "async fn handle_register",
            "fn close_arc_client",
        )
        .unwrap();
        assert!(
            source.find("local_namespace_from_headers").unwrap()
                < source.find(".prepare_register(").unwrap()
        );
        assert!(
            source.find("local_namespace_from_headers").unwrap()
                < source.find("connect_register_attestation_client(").unwrap()
        );
    }

    #[tokio::test]
    async fn probe_namespace_metadata_is_frozen_even_when_route_is_absent() {
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = namespace_test_state(context.clone());
        let response = build_local_router(state)
            .oneshot(
                Request::builder()
                    .uri("/_probe/grid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.headers()[LOCAL_ENDPOINT_NAMESPACE_HEADER],
            context.namespace_id()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_namespace_captured_owner_probe_refuses_replacing_live_owner() {
        let root = crate::relay::test_support::EndpointTestRoot::new();
        let context = root.context();
        let address = "ipc://custom-captured-owner";
        let server = start_marker_server_in_context(
            &context,
            address,
            "custom-owner",
            "custom-instance",
            "grid",
            b"old",
        )
        .await;
        let state = namespace_test_state(context.clone());
        let response = build_local_router(state.clone()).oneshot(Request::builder()
            .method("POST").uri("/_register").header("content-type", "application/json")
            .header(LOCAL_ENDPOINT_NAMESPACE_HEADER, context.namespace_id())
            .body(Body::from(serde_json::json!({
                "name": "grid", "server_id": "custom-owner", "server_instance_id": "custom-instance",
                "address": address, "max_payload_size": ServerIpcConfig::default().max_payload_size,
            }).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        state.evict_connection("grid");
        let preparation = RouteAuthority::new(&state)
            .prepare_register(
                "grid",
                "replacement-owner",
                "replacement-instance",
                "ipc://replacement-owner",
            )
            .await;
        let preserved = matches!(preparation, Ok(RegisterPreparation::DuplicateAlive { existing_address }) if existing_address == address);
        shutdown_live_server(&server).await;
        assert!(
            preserved,
            "captured owner probe must check the live custom-root owner rather than treating an absent default-root endpoint as dead"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_roots_same_owner_keep_attestation_pool_watch_and_http_in_frozen_namespace() {
        use c2_http::client::{
            RelayAwareClientConfig, RelayAwareHttpClient, RelayControlClient, RelayRegistration,
            RelayResolvedTarget,
        };
        let roots = [
            crate::relay::test_support::EndpointTestRoot::new(),
            crate::relay::test_support::EndpointTestRoot::new(),
        ];
        let contexts = [roots[0].context(), roots[1].context()];
        let address = "ipc://same-owner";
        let servers = [
            start_marker_server_in_context(
                &contexts[0],
                address,
                "same-owner",
                "same-instance",
                "grid",
                b"root-a",
            )
            .await,
            start_marker_server_in_context(
                &contexts[1],
                address,
                "same-owner",
                "same-instance",
                "grid",
                b"root-b",
            )
            .await,
        ];
        let expected = c2_contract::ExpectedRouteContract {
            route_name: "grid".into(),
            crm_ns: "test.echo".into(),
            crm_name: "Echo".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: TEST_ABI_HASH.into(),
            signature_hash: TEST_SIGNATURE_HASH.into(),
        };
        let mut relay_tasks = Vec::new();
        let mut relay_states = Vec::new();
        let mut urls = Vec::new();
        for (index, context) in contexts.iter().enumerate() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(RelayState::new_with_context(
                Arc::new(crate::relay::RelayConfig {
                    relay_id: format!("relay-{index}"),
                    advertise_url: url.clone(),
                    ..crate::relay::RelayConfig::default()
                }),
                Arc::new(crate::relay::test_support::NoopDisseminator),
                context.clone(),
            ));
            let app = build_local_router(state.clone());
            relay_tasks.push(tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            }));
            let control = RelayControlClient::new(&url, false)
                .unwrap()
                .with_local_endpoint_context(context);
            let registration_expected = expected.clone();
            tokio::task::spawn_blocking(move || {
                control.register(RelayRegistration {
                    expected: &registration_expected,
                    server_id: "same-owner",
                    server_instance_id: "same-instance",
                    address,
                    max_payload_size: ServerIpcConfig::default().max_payload_size,
                })
            })
            .await
            .unwrap()
            .unwrap();
            relay_states.push(state);
            urls.push(url);
        }
        for index in 0..2 {
            let client = RelayAwareHttpClient::new(
                &urls[index],
                expected.clone(),
                &Default::default(),
                RelayAwareClientConfig::default(),
            )
            .unwrap()
            .with_local_endpoint_context(&contexts[index]);
            let RelayResolvedTarget::Ipc { candidate } = tokio::task::spawn_blocking(move || {
                client.resolve_target_with_deadline(c2_config::ConnectDeadline::default())
            })
            .await
            .unwrap()
            .unwrap() else {
                panic!("matching namespace must propose direct IPC")
            };
            let mut ipc =
                IpcClient::with_endpoint(contexts[index].endpoint(&candidate.address).unwrap())
                    .unwrap();
            ipc.connect().await.unwrap();
            assert_eq!(ipc.server_id(), Some(candidate.server_id.as_str()));
            assert_eq!(
                ipc.server_instance_id(),
                Some(candidate.server_instance_id.as_str())
            );
            let binding = ipc.acquire_route(&expected).await.unwrap();
            let response = ipc
                .call_bound(&binding, "ping", b"", &CallMetadata::empty())
                .await
                .unwrap();
            assert_eq!(
                response.into_owned_bytes().unwrap(),
                if index == 0 {
                    b"root-a".to_vec()
                } else {
                    b"root-b".to_vec()
                }
            );
            ipc.close().await;
            let wrong_client = RelayAwareHttpClient::new(
                &urls[index],
                expected.clone(),
                &Default::default(),
                RelayAwareClientConfig::default(),
            )
            .unwrap()
            .with_local_endpoint_context(&contexts[1 - index]);
            let (wrong_client, target) = tokio::task::spawn_blocking(move || {
                let target = wrong_client
                    .resolve_target_with_deadline(c2_config::ConnectDeadline::default());
                (wrong_client, target.unwrap())
            })
            .await
            .unwrap();
            assert!(matches!(target, RelayResolvedTarget::Http { .. }));
            assert_eq!(
                tokio::task::block_in_place(|| wrong_client.call(
                    "ping",
                    b"",
                    &CallMetadata::empty()
                ))
                .unwrap(),
                if index == 0 {
                    b"root-a".to_vec()
                } else {
                    b"root-b".to_vec()
                }
            );
            // Custom relay + legacy default client keeps the HTTP route.
            let legacy = RelayAwareHttpClient::new(
                &urls[index],
                expected.clone(),
                &Default::default(),
                RelayAwareClientConfig::default(),
            )
            .unwrap();
            assert!(matches!(
                tokio::task::spawn_blocking(move || {
                    legacy.resolve_target_with_deadline(c2_config::ConnectDeadline::default())
                })
                .await
                .unwrap()
                .unwrap(),
                RelayResolvedTarget::Http { .. }
            ));
            let route_before = relay_states[index].local_route("grid").unwrap();
            let wrong_registration = RelayControlClient::new(&urls[index], false)
                .unwrap()
                .with_local_endpoint_context(&contexts[1 - index]);
            let registration_expected = expected.clone();
            let result = tokio::task::spawn_blocking(move || {
                wrong_registration.register(RelayRegistration {
                    expected: &registration_expected,
                    server_id: "same-owner",
                    server_instance_id: "same-instance",
                    address,
                    max_payload_size: ServerIpcConfig::default().max_payload_size,
                })
            })
            .await
            .unwrap();
            assert!(matches!(
                result,
                Err(c2_http::client::HttpError::ServerError(409, _))
            ));
            assert_eq!(
                relay_states[index].local_route("grid").unwrap().route_uid,
                route_before.route_uid
            );
            // Force the data plane to reconnect in its captured namespace.
            relay_states[index].evict_connection("grid");
            assert_eq!(
                tokio::task::block_in_place(|| wrong_client.call(
                    "ping",
                    b"",
                    &CallMetadata::empty()
                ))
                .unwrap(),
                if index == 0 {
                    b"root-a".to_vec()
                } else {
                    b"root-b".to_vec()
                }
            );
        }
        // Native unregister publishes a semantic route removal while the
        // connection is live. Generic server disconnect alone is not evidence
        // authorizing withdrawal, so it must not be this fixture's trigger.
        let root_b_before = relay_states[1].local_route("grid").unwrap();
        assert!(servers[0].unregister_route("grid").await);
        wait_for_local_route_removed(&relay_states[0], "grid").await;
        let root_b_after = relay_states[1].local_route("grid").unwrap();
        assert_eq!(root_b_after.route_uid, root_b_before.route_uid);
        assert_eq!(
            root_b_after.server_instance_id,
            root_b_before.server_instance_id
        );
        assert!(servers[1].unregister_route("grid").await);
        wait_for_local_route_removed(&relay_states[1], "grid").await;
        assert!(relay_states[0].local_route("grid").is_none());
        shutdown_live_server(&servers[0]).await;
        shutdown_live_server(&servers[1]).await;
        for task in relay_tasks {
            task.abort();
        }
    }

    fn source_between<'a>(source: &'a str, start: &str, end: &str) -> Option<&'a str> {
        let start_idx = source.find(start)?;
        let after_start = &source[start_idx..];
        let end_idx = after_start.find(end)?;
        Some(&after_start[..end_idx])
    }

    #[test]
    fn http_register_final_confirmation_stays_after_candidate_attestation() {
        let source = include_str!("router.rs");
        let body = source_between(source, "async fn handle_register", "fn close_arc_client")
            .expect("handle_register body should be found");
        let prepare = body
            .find(".prepare_register(")
            .expect("HTTP registration must prepare replacement eligibility");
        let attest = body
            .find("attest_ipc_route_contract(")
            .expect("HTTP registration must attest claimed route contracts");
        let read = body
            .find("read_ipc_route_contract(")
            .expect("HTTP registration must read unclaimed route contracts");
        let confirm = body
            .find(".confirm_replacement_for_commit(")
            .expect("HTTP registration must perform final replacement confirmation");
        let commit = body
            .find(".commit_register_upstream(")
            .expect("HTTP registration must commit through RelayState");

        assert!(
            prepare < attest && prepare < read,
            "preliminary eligibility must run before candidate route attestation"
        );
        assert!(
            attest < confirm && read < confirm,
            "final replacement proof must be created after candidate route attestation"
        );
        assert!(
            confirm < commit,
            "relay commit must consume only post-attestation final proof"
        );
    }

    #[test]
    fn http_control_plane_logs_register_and_unregister_events() {
        let source = include_str!("router.rs");
        let register_body =
            source_between(source, "async fn handle_register", "fn close_arc_client")
                .expect("handle_register body should be found");
        let unregister_body = source_between(
            source,
            "async fn handle_admin_unregister",
            "async fn handle_list_routes",
        )
        .expect("handle_unregister body should be found");

        for expected in [
            "[relay] Register request:",
            "[relay] Register committed:",
            "[relay] Register same-owner:",
            "[relay] Register rejected:",
        ] {
            assert!(
                register_body.contains(expected),
                "HTTP register path must log diagnostic event: {expected}"
            );
        }
        for expected in [
            "[relay] Unregister request:",
            "[relay] Unregister removed:",
            "[relay] Unregister already removed:",
            "[relay] Unregister rejected:",
        ] {
            assert!(
                unregister_body.contains(expected),
                "HTTP unregister path must log diagnostic event: {expected}"
            );
        }
    }

    fn test_state() -> Arc<RelayState> {
        test_state_for_client()
    }

    #[tokio::test]
    async fn data_and_empty_control_endpoints_reject_unsupported_content_coding() {
        let state = test_state();
        let surfaces = [
            (build_local_router(state.clone()), true, true),
            (build_edge_router(state.clone()), false, true),
            (
                build_mesh_router(state.clone(), MeshLane::Data),
                false,
                true,
            ),
            (build_mesh_router(state, MeshLane::Control), true, false),
        ];
        let cases = [
            (
                "POST",
                "/_c2/calls/call?route=grid&method=ping",
                false,
                true,
            ),
            (
                "POST",
                "/_c2/calls/keyed?route=grid&method=ping",
                false,
                true,
            ),
            (
                "POST",
                "/_c2/calls/recover?route=grid&method=ping",
                false,
                true,
            ),
            (
                "POST",
                "/_c2/topics/subscribe?route=grid&topic=state",
                false,
                true,
            ),
            (
                "POST",
                "/_c2/topics/confirm?route=grid&topic=state",
                true,
                false,
            ),
            ("GET", "/_c2/calls/outcome?route=grid", true, false),
            (
                "DELETE",
                "/_calls/01234567890123456789012345678901",
                true,
                false,
            ),
        ];
        for (router, control, data) in surfaces {
            for (method, path, needs_control, needs_data) in cases {
                if needs_control && !control || needs_data && !data {
                    continue;
                }
                for coding in ["gzip", "identity, zstd", "duplicate"] {
                    let mut request = Request::builder().method(method).uri(path).header(
                        header::CONTENT_ENCODING,
                        if coding == "duplicate" {
                            "identity"
                        } else {
                            coding
                        },
                    );
                    if coding == "duplicate" {
                        request = request.header(header::CONTENT_ENCODING, "identity");
                    }
                    let response = router
                        .clone()
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    assert_eq!(
                        response.status(),
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "{method} {path} {coding}"
                    );
                    let error: serde_json::Value = serde_json::from_slice(
                        &to_bytes(response.into_body(), 4096).await.unwrap(),
                    )
                    .unwrap();
                    assert_eq!(error["name"], "ProtocolViolation");
                    assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
                }
            }
        }
        for router in [
            build_local_router(test_state()),
            build_edge_router(test_state()),
        ] {
            for path in [
                "/_c2/calls/call?route=grid&method=ping",
                "/_c2/calls/keyed?route=grid&method=ping",
                "/_c2/calls/recover?route=grid&method=ping",
            ] {
                let request = Request::post(path)
                    .header(header::CONTENT_ENCODING, "zstd")
                    .body(Body::empty())
                    .unwrap();
                assert_eq!(
                    router.clone().oneshot(request).await.unwrap().status(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE
                );
            }
        }
    }

    fn register_body(name: &str, server_id: &str, address: &str) -> Body {
        Body::from(
            serde_json::json!({
                "name": name,
                "server_id": server_id,
                "server_instance_id": format!("{server_id}-instance"),
                "address": address,
                "max_payload_size": ServerIpcConfig::default().max_payload_size,
            })
            .to_string(),
        )
    }

    async fn post_register(
        state: Arc<RelayState>,
        name: &str,
        server_id: &str,
        address: &str,
    ) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(register_body(name, server_id, address))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn post_register_json(state: Arc<RelayState>, body: serde_json::Value) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn post_register_with_crm(
        state: Arc<RelayState>,
        name: &str,
        server_id: &str,
        address: &str,
        crm_ns: &str,
        crm_name: &str,
        crm_ver: &str,
    ) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": name,
                            "server_id": server_id,
                            "server_instance_id": format!("{server_id}-instance"),
                            "address": address,
                            "crm_ns": crm_ns,
                            "crm_name": crm_name,
                            "crm_ver": crm_ver,
                            "abi_hash": TEST_ABI_HASH,
                            "signature_hash": TEST_SIGNATURE_HASH,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn post_register_with_crm_and_token(
        state: Arc<RelayState>,
        name: &str,
        server_id: &str,
        address: &str,
        registration_token: &str,
        crm: (&str, &str, &str),
    ) -> StatusCode {
        let (crm_ns, crm_name, crm_ver) = crm;
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": name,
                            "server_id": server_id,
                            "server_instance_id": format!("{server_id}-instance"),
                            "address": address,
                            "registration_token": registration_token,
                            "crm_ns": crm_ns,
                            "crm_name": crm_name,
                            "crm_ver": crm_ver,
                            "abi_hash": TEST_ABI_HASH,
                            "signature_hash": TEST_SIGNATURE_HASH,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    #[tokio::test]
    async fn register_rejects_incomplete_claimed_crm_tag_before_ipc_connect() {
        let state = Arc::new(RelayState::new(
            Arc::new(crate::relay::RelayConfig {
                relay_id: "test-relay".into(),
                ..Default::default()
            }),
            Arc::new(crate::relay::test_support::NoopDisseminator),
        ));

        let status = post_register_with_crm(
            state.clone(),
            "grid",
            "server-grid",
            "ipc://grid",
            "test.mesh",
            "",
            "0.1.0",
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(state.list_routes().is_empty());
    }

    async fn post_unregister(state: Arc<RelayState>, name: &str, server_id: &str) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_admin/unregister")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": name,
                            "server_id": server_id,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    fn add_expected_echo_headers(
        builder: axum::http::request::Builder,
    ) -> axum::http::request::Builder {
        builder
            .header("x-c2-expected-crm-ns", "test.echo")
            .header("x-c2-expected-crm-name", "Echo")
            .header("x-c2-expected-crm-ver", "0.1.0")
            .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
            .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
    }

    fn add_expected_crm_tag_headers(
        builder: axum::http::request::Builder,
        crm_ns: &str,
        crm_name: &str,
        crm_ver: &str,
    ) -> axum::http::request::Builder {
        builder
            .header("x-c2-expected-crm-ns", crm_ns)
            .header("x-c2-expected-crm-name", crm_name)
            .header("x-c2-expected-crm-ver", crm_ver)
            .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
            .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
    }

    #[tokio::test]
    async fn retired_business_paths_return_bare_not_found() {
        let app = build_local_router(test_state());
        for uri in [
            "/grid/ping",
            "/grid/_topics/state",
            "/grid/_topics/state/_confirm",
        ] {
            let response = app
                .clone()
                .oneshot(
                    add_expected_echo_headers(Request::builder().method("POST").uri(uri))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(
                to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn duplicate_call_metadata_is_rejected_on_every_call_endpoint() {
        let app = build_local_router(test_state());
        for (verb, path, accept) in [
            (
                "POST",
                format!("{CALL_PATH}?route=grid&method=ping"),
                "application/octet-stream",
            ),
            (
                "POST",
                format!("{CALL_PATH}?route=grid&method=ping"),
                c2_http::stream_wire::MEDIA_TYPE,
            ),
            (
                "POST",
                format!("{KEYED_PATH}?route=grid&method=ping"),
                "application/octet-stream",
            ),
            (
                "POST",
                format!("{RECOVER_PATH}?route=grid&method=ping"),
                "application/octet-stream",
            ),
            (
                "GET",
                format!("{OUTCOME_PATH}?route=grid"),
                "application/json",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    add_expected_echo_headers(Request::builder().method(verb).uri(path))
                        .header(CALL_ID_HEADER, "key")
                        .header(header::ACCEPT, accept)
                        .header("x-c2-meta-trace.id", "first")
                        .header("x-c2-meta-trace.id", "second")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = to_bytes(
                response.into_body(),
                c2_http::http_wire::MAX_CONTROL_ERROR_BYTES,
            )
            .await
            .unwrap();
            let error = c2_http::decode_control_error(400, &body).unwrap();
            assert_eq!(error.code, c2_error::ErrorCode::ProtocolViolation);
            assert_eq!(error.details["stage"], "call_metadata_validation");
            assert_eq!(error.details["dispatch_phase"], "pre_dispatch");
        }
    }

    #[tokio::test]
    async fn outcome_endpoints_check_actual_body_and_one_legal_call_id() {
        let app = build_local_router(test_state());
        for (verb, path) in [
            ("POST", format!("{KEYED_PATH}?route=grid&method=ping")),
            ("POST", format!("{RECOVER_PATH}?route=grid&method=ping")),
            ("GET", format!("{OUTCOME_PATH}?route=grid")),
        ] {
            let oversized = "a".repeat(129);
            for ids in [
                vec![],
                vec!["a", "b"],
                vec!["a,b"],
                vec!["bad/id"],
                vec![&oversized],
            ] {
                let mut request =
                    add_expected_echo_headers(Request::builder().method(verb).uri(&path));
                for id in ids {
                    request = request.header(CALL_ID_HEADER, id);
                }
                assert_eq!(
                    app.clone()
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::BAD_REQUEST,
                );
            }
        }
        // The contract and route pass precheck. Only reading the body can reject it.
        let app = build_edge_router(state_with_live_peer_route("grid", "http://127.0.0.1:9"));
        let recover = add_expected_echo_headers(
            Request::builder()
                .method("POST")
                .uri(format!("{RECOVER_PATH}?route=grid&method=ping")),
        )
        .header(CALL_ID_HEADER, "valid")
        .body(Body::from_stream(futures::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(b"unexpected"))
        })))
        .unwrap();
        let response = app.oneshot(recover).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            "recovery requires an empty body",
        );
    }

    #[tokio::test]
    async fn outcome_endpoints_preserve_host_errors_and_success_metadata() {
        use c2_error::{C2Error, ErrorCode};
        let state = test_state();
        let address = format!(
            "ipc://outcome-http-{}-{}",
            std::process::id(),
            unique_suffix()
        );
        let server_id = "outcome-http";
        let server = Arc::new(
            Server::new_with_identity(
                &address,
                ServerIpcConfig {
                    outcome_max_retained_bytes: Some(0),
                    ..Default::default()
                },
                ServerIdentity {
                    server_id: server_id.into(),
                    server_instance_id: "outcome-http-instance".into(),
                },
            )
            .unwrap(),
        );
        register_echo_route(&server, "grid").await;
        let server_task = tokio::spawn({
            let server = server.clone();
            async move { server.run().await }
        });
        server
            .wait_until_responsive(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            post_register(state.clone(), "grid", server_id, &address).await,
            StatusCode::CREATED
        );
        let app = build_local_router(state.clone());
        let send = |verb: &'static str,
                    path: &'static str,
                    route: &'static str,
                    id: &'static str,
                    bytes: &'static str| {
            let app = app.clone();
            async move {
                let query = if verb == "GET" { "" } else { "&method=ping" };
                let response = app
                    .oneshot(
                        add_expected_echo_headers(
                            Request::builder()
                                .method(verb)
                                .uri(format!("{path}?route={route}{query}")),
                        )
                        .header(CALL_ID_HEADER, id)
                        .body(Body::from(bytes))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                let (parts, body) = response.into_parts();
                (parts, to_bytes(body, 8192).await.unwrap())
            }
        };
        let (parts, body) = send("POST", KEYED_PATH, "grid", "key", "first").await;
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"echo");
        for (path, id, bytes, code) in [
            (KEYED_PATH, "key", "different", ErrorCode::CallIdConflict),
            (RECOVER_PATH, "miss", "", ErrorCode::CallOutcomeUnknown),
        ] {
            let (parts, body) = send("POST", path, "grid", id, bytes).await;
            assert_eq!(parts.status, StatusCode::CONFLICT);
            let error = C2Error::from_json_bytes(&body).unwrap();
            assert_eq!(error.code, code);
            assert_eq!(error.details["dispatch_phase"], "pre_dispatch");
        }
        let (parts, body) = send("POST", RECOVER_PATH, "grid", "key", "").await;
        assert_eq!(parts.status, StatusCode::INTERNAL_SERVER_ERROR);
        let error = C2Error::from_wire_bytes(&body).unwrap().unwrap();
        assert_eq!(error.code, ErrorCode::CallResultUnavailable);
        assert_eq!(error.details["outcome"], "succeeded");
        assert!(!error.details.contains_key("transport_phase"));
        assert!(!error.details.contains_key("dispatch_phase"));

        let (parts, body) = send("GET", OUTCOME_PATH, "grid", "key", "").await;
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(parts.headers[header::CACHE_CONTROL], "no-store");
        let outcome = c2_wire::rpc::WireCallOutcome::try_from(
            serde_json::from_slice::<OutcomeJson<'_>>(&body).unwrap(),
        )
        .unwrap();
        assert_eq!(
            outcome,
            c2_wire::rpc::WireCallOutcome::succeeded(
                "ping".into(),
                false,
                Some(c2_wire::rpc::WireResultUnavailableReason::NotRetained),
            )
        );
        let (parts, body) = send("GET", OUTCOME_PATH, "missing", "key", "").await;
        assert_eq!(parts.status, StatusCode::NOT_FOUND);
        assert_eq!(
            C2Error::from_json_bytes(&body).unwrap().code,
            ErrorCode::ResourceNotFound
        );

        shutdown_live_server(&server).await;
        server_task.await.unwrap().unwrap();
    }

    fn call_uri(route: &str, method: &str) -> String {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

        let route = utf8_percent_encode(route, NON_ALPHANUMERIC);
        let method = utf8_percent_encode(method, NON_ALPHANUMERIC);
        format!("{CALL_PATH}?route={route}&method={method}")
    }

    async fn post_call(state: Arc<RelayState>, name: &str, method: &str) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri(call_uri(name, method))
                        .header("content-type", "application/octet-stream"),
                )
                .body(Body::from(Vec::new()))
                .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn post_call_response(
        state: Arc<RelayState>,
        name: &str,
        method: &str,
    ) -> (StatusCode, Vec<u8>) {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri(call_uri(name, method))
                        .header("content-type", "application/octet-stream"),
                )
                .body(Body::from(Vec::new()))
                .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    async fn post_call_with_expected_crm_tag(
        state: Arc<RelayState>,
        name: &str,
        method: &str,
        crm_ns: &str,
        crm_name: &str,
        crm_ver: &str,
    ) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_crm_tag_headers(
                    Request::builder()
                        .method("POST")
                        .uri(call_uri(name, method))
                        .header("content-type", "application/octet-stream"),
                    crm_ns,
                    crm_name,
                    crm_ver,
                )
                .body(Body::from(Vec::new()))
                .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn get_probe(state: Arc<RelayState>, name: &str) -> StatusCode {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/_probe/{name}")),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn get_probe_response(state: Arc<RelayState>, name: &str) -> (StatusCode, Vec<u8>) {
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/_probe/{name}")),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    async fn get_resolve_without_query(state: Arc<RelayState>, name: &str) -> StatusCode {
        let app = build_local_router(state);
        let mut request = Request::builder()
            .method("GET")
            .uri(format!("/_resolve/{name}"))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            12345,
        )));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn get_resolve_with_crm_tag(
        state: Arc<RelayState>,
        name: &str,
        crm_ns: &str,
        crm_name: &str,
        crm_ver: &str,
    ) -> StatusCode {
        let app = build_local_router(state);
        let mut request = Request::builder()
            .method("GET")
            .uri(format!(
                "/_resolve/{name}?crm_ns={crm_ns}&crm_name={crm_name}&crm_ver={crm_ver}&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
            ))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            12345,
        )));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn get_resolve_with_query(state: Arc<RelayState>, name: &str, query: &str) -> StatusCode {
        let app = build_local_router(state);
        let mut request = Request::builder()
            .method("GET")
            .uri(format!("/_resolve/{name}?{query}"))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            12345,
        )));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    async fn get_resolve_uri(state: Arc<RelayState>, uri: &str) -> StatusCode {
        let app = build_local_router(state);
        let mut request = Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            12345,
        )));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    #[tokio::test]
    async fn resolve_requires_expected_contract_query() {
        let state = test_state();

        assert_eq!(
            get_resolve_without_query(state, "grid").await,
            StatusCode::BAD_REQUEST,
        );
    }

    #[tokio::test]
    async fn resolve_rejects_partial_crm_tag_query_instead_of_downgrading_to_name_only() {
        let state = test_state();

        assert_eq!(
            get_resolve_with_query(state, "grid", "crm_ns=test.echo&crm_ver=0.1.0").await,
            StatusCode::BAD_REQUEST,
        );
    }

    #[tokio::test]
    async fn resolve_rejects_control_character_route_name() {
        let state = test_state();

        assert_eq!(
            get_resolve_uri(state, "/_resolve/grid%00hidden").await,
            StatusCode::BAD_REQUEST,
        );
    }

    #[tokio::test]
    async fn resolve_rejects_control_character_crm_tag_query() {
        let state = test_state();

        assert_eq!(
            get_resolve_with_query(
                state,
                "grid",
                "crm_ns=test.echo&crm_name=Echo%00Hidden&crm_ver=0.1.0",
            )
            .await,
            StatusCode::BAD_REQUEST,
        );
    }

    #[tokio::test]
    async fn resolve_with_expected_contract_hides_name_match_with_wrong_crm_name() {
        let state = test_state();
        let address = format!(
            "ipc://relay_resolve_crm_name_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "OtherEcho", "0.1.0",)
                .await,
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "Echo", "0.1.0").await,
            StatusCode::OK,
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn resolve_with_expected_contract_hides_name_match_with_wrong_hash() {
        let state = test_state();
        let address = format!(
            "ipc://relay_resolve_hash_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            get_resolve_with_query(
                state.clone(),
                "grid",
                "crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210&signature_hash=abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            )
            .await,
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "Echo", "0.1.0").await,
            StatusCode::OK,
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_data_plane_requires_expected_contract_headers() {
        let state = test_state();
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_c2/calls/call?route=grid&method=ping")
                    .header("content-type", "application/octet-stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("expected CRM headers and hash headers are required"),
            "unexpected body: {body}"
        );
    }

    #[tokio::test]
    async fn relay_probe_requires_expected_contract_headers() {
        let state = test_state();
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/_probe/grid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("expected CRM headers and hash headers are required"),
            "unexpected body: {body}"
        );
    }

    #[tokio::test]
    async fn relay_probe_accepts_contract_without_retired_header() {
        let state = test_state();
        let address = format!(
            "ipc://relay_probe_missing_route_token_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED,
        );

        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(Request::builder().method("GET").uri("/_probe/grid"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_probe_ignores_retired_header_value() {
        let retired_header = "x-c2-route-uid";
        let state = test_state();
        let address = format!(
            "ipc://relay_probe_stale_external_token_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED,
        );

        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("GET")
                        .uri("/_probe/grid")
                        .header(retired_header, "stale-grid-route-uid"),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_probe_ignores_repeated_retired_header() {
        let retired_header = "x-c2-route-uid";
        let state = test_state();
        let address = format!(
            "ipc://relay_probe_repeated_route_token_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED,
        );
        let current_route = state.local_route("grid").expect("route registered");

        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("GET")
                        .uri("/_probe/grid")
                        .header(retired_header, current_route.route_uid.as_deref().unwrap())
                        .header(retired_header, current_route.route_uid.as_deref().unwrap()),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn data_plane_rejects_partial_expected_hash_headers_before_acquire() {
        let state = test_state();
        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_c2/calls/call?route=grid&method=ping")
                    .header("content-type", "application/octet-stream")
                    .header("x-c2-expected-crm-ns", "test.echo")
                    .header("x-c2-expected-crm-name", "Echo")
                    .header("x-c2-expected-crm-ver", "0.1.0")
                    .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("expected CRM headers and hash headers must be supplied together"),
            "unexpected body: {body}"
        );
    }

    async fn get_resolve_routes_from(
        state: Arc<RelayState>,
        name: &str,
        remote_addr: SocketAddr,
    ) -> (StatusCode, Vec<RouteInfo>) {
        let app = build_local_router(state);
        let mut request = Request::builder()
            .method("GET")
            .uri(format!(
                "/_resolve/{name}?crm_ns={TEST_CRM_NS}&crm_name={TEST_CRM_NAME}&crm_ver={TEST_CRM_VER}&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
            ))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(remote_addr));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let routes = if status == StatusCode::OK {
            serde_json::from_slice(&body).unwrap()
        } else {
            Vec::new()
        };
        (status, routes)
    }

    #[tokio::test]
    async fn resolve_exposes_ipc_address_only_to_loopback_clients() {
        let state = test_state();
        test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "inst-grid".into(),
            "ipc://grid".into(),
            TEST_CRM_NS.to_string(),
            TEST_CRM_NAME.to_string(),
            TEST_CRM_VER.to_string(),
            TEST_ABI_HASH.to_string(),
            TEST_SIGNATURE_HASH.to_string(),
            1024,
            "grid-server-grid-uid".into(),
            None,
        );

        let (status, routes) = get_resolve_routes_from(
            state.clone(),
            "grid",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(routes[0].ipc_address.as_deref(), Some("ipc://grid"));
        assert_eq!(routes[0].server_id.as_deref(), Some("server-grid"));
        assert_eq!(routes[0].server_instance_id.as_deref(), Some("inst-grid"));
        assert!(
            serde_json::to_value(&routes[0])
                .unwrap()
                .get("route_uid")
                .is_none()
        );

        let (status, routes) = get_resolve_routes_from(
            state,
            "grid",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 12345),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(routes[0].ipc_address, None);
        assert_eq!(routes[0].server_id, None);
        assert_eq!(routes[0].server_instance_id, None);
        assert!(
            serde_json::to_value(&routes[0])
                .unwrap()
                .get("route_uid")
                .is_none()
        );
    }

    #[tokio::test]
    async fn register_rejects_invalid_server_id_at_control_boundary() {
        let state = test_state();
        let too_long = "s".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);
        assert_eq!(
            post_register(state.clone(), "grid", " ", "ipc://grid").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_register(state.clone(), "grid", "bad/path", "ipc://grid").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_register(state, "grid", &too_long, "ipc://grid").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn register_rejects_invalid_server_instance_id_at_control_boundary() {
        let state = test_state();
        let too_long = "a".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);
        for server_instance_id in ["../bad", too_long.as_str()] {
            let app = build_local_router(state.clone());
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/_register")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "name": "grid",
                                "server_id": "server-grid",
                                "server_instance_id": server_instance_id,
                                "address": "ipc://grid",
                                "max_payload_size": ServerIpcConfig::default().max_payload_size,
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(String::from_utf8_lossy(&body).contains("server_instance_id"));
        }
    }

    #[tokio::test]
    async fn register_rejects_ipc_handshake_identity_mismatch() {
        let state = test_state();
        let address = format!(
            "ipc://relay_identity_mismatch_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-actual").await;

        assert_eq!(
            post_register(state, "grid", "server-claimed", &address).await,
            StatusCode::BAD_GATEWAY
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_upstream_that_does_not_export_route() {
        let state = test_state();
        let address = format!(
            "ipc://relay_missing_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_routes(&address, "server-grid", &["counter"]).await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::BAD_REQUEST
        );
        assert!(
            state.list_routes().is_empty(),
            "relay must not advertise a route that the upstream handshake did not export"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_claimed_contract_when_upstream_does_not_export_route() {
        let state = test_state();
        let address = format!(
            "ipc://relay_claimed_missing_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_routes(&address, "server-grid", &["counter"]).await;

        assert_eq!(
            post_register_with_crm(
                state.clone(),
                "grid",
                "server-grid",
                &address,
                TEST_CRM_NS,
                TEST_CRM_NAME,
                TEST_CRM_VER,
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert!(
            state.list_routes().is_empty(),
            "relay must not advertise caller-claimed CRM metadata for an unexported IPC route"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_publishing_server_attested_pending_route_with_token() {
        let state = test_state();
        let address = format!(
            "ipc://relay_pending_attested_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[],
        )
        .await;
        let reservation = reserve_echo_route(&server, "grid").await;
        let registration_token = reservation.registration_token().to_string();

        assert_eq!(
            post_register_with_crm_and_token(
                state.clone(),
                "grid",
                "server-grid",
                &address,
                &registration_token,
                ("test.echo", "Echo", "0.1.0"),
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert!(
            state.list_routes().is_empty(),
            "ordinary register must not publish pending routes even with a valid token"
        );

        server.abort_reserved_route(reservation).await;
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_prepare_with_pending_token_does_not_publish_route() {
        let state = test_state();
        let address = format!(
            "ipc://relay_pending_prepare_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[],
        )
        .await;
        let reservation = reserve_echo_route(&server, "grid").await;
        let registration_token = reservation.registration_token().to_string();

        let prepare_status = post_register_json(
            state.clone(),
            serde_json::json!({
                "name": "grid",
                "server_id": "server-grid",
                "server_instance_id": "server-grid-instance",
                "address": address,
                "registration_token": registration_token,
                "prepare_only": true,
                "max_payload_size": ServerIpcConfig::default().max_payload_size,
                "crm_ns": "test.echo",
                "crm_name": "Echo",
                "crm_ver": "0.1.0",
                "abi_hash": TEST_ABI_HASH,
                "signature_hash": TEST_SIGNATURE_HASH,
            }),
        )
        .await;
        assert_eq!(prepare_status, StatusCode::ACCEPTED);
        assert!(
            state.list_routes().is_empty(),
            "prepare-only registration must not publish relay-visible route state"
        );

        server.commit_reserved_route(reservation).await.unwrap();
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert!(state.local_route("grid").is_some());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_derives_crm_contract_from_ipc_handshake() {
        let state = test_state();
        let address = format!(
            "ipc://relay_register_contract_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );

        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.crm_ns, "test.echo");
        assert_eq!(route.crm_ver, "0.1.0");

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_non_string_contract_claim_fields() {
        let state = test_state();
        let address = format!(
            "ipc://relay_register_non_string_contract_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        let status = post_register_json(
            state.clone(),
            serde_json::json!({
                "name": "grid",
                "server_id": "server-grid",
                "server_instance_id": "server-grid-instance",
                "address": address,
                "crm_ns": 1,
                "crm_name": true,
                "crm_ver": ["0.1.0"],
                "abi_hash": {"value": TEST_ABI_HASH},
                "signature_hash": null,
            }),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            state.list_routes().is_empty(),
            "relay must not silently ignore malformed claimed CRM contract fields"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_claimed_crm_contract_mismatch() {
        let state = test_state();
        let address = format!(
            "ipc://relay_register_contract_mismatch_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register_with_crm(
                state.clone(),
                "grid",
                "server-grid",
                &address,
                "wrong.grid",
                "WrongGrid",
                "9.9.9",
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert!(
            state.list_routes().is_empty(),
            "relay must not advertise a route with caller-claimed CRM metadata that disagrees with the IPC handshake"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_same_owner_rejects_claimed_crm_contract_mismatch() {
        let state = test_state();
        let address = format!(
            "ipc://relay_register_same_owner_contract_mismatch_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post_register_with_crm(
                state.clone(),
                "grid",
                "server-grid",
                &address,
                "wrong.grid",
                "WrongGrid",
                "9.9.9",
            )
            .await,
            StatusCode::BAD_REQUEST
        );

        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.crm_ns, "test.echo");
        assert_eq!(route.crm_ver, "0.1.0");

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_same_owner_without_claim_reattests_ipc_contract() {
        let state = test_state();
        let address = format!(
            "ipc://relay_register_same_owner_unclaimed_contract_mismatch_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.to_string(),
            TEST_SIGNATURE_HASH.to_string(),
            1024,
            "grid-server-grid-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected initial registration result"),
        }
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[(
                "grid",
                "test.other",
                "OtherGrid",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::BAD_REQUEST
        );
        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.crm_ns, "test.echo");
        assert_eq!(route.crm_name, "Echo");

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn register_rejects_route_name_that_cannot_fit_wire_control() {
        let state = test_state();
        let long_name = "x".repeat(c2_contract::MAX_WIRE_TEXT_BYTES + 1);

        assert_eq!(
            post_register(state, &long_name, "server-grid", "ipc://grid").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn call_generic_io_unreachable_upstream_keeps_local_route() {
        let state = test_state();

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", "ipc://missing-grid").await,
            StatusCode::BAD_GATEWAY
        );

        test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "inst-grid".into(),
            "ipc://missing-grid".into(),
            TEST_CRM_NS.to_string(),
            TEST_CRM_NAME.to_string(),
            TEST_CRM_VER.to_string(),
            TEST_ABI_HASH.to_string(),
            TEST_SIGNATURE_HASH.to_string(),
            1024,
            "grid-missing-server-grid-uid".into(),
            None,
        );

        assert_eq!(
            post_call_with_expected_crm_tag(
                state.clone(),
                "grid",
                "step",
                TEST_CRM_NS,
                TEST_CRM_NAME,
                TEST_CRM_VER,
            )
            .await,
            StatusCode::BAD_GATEWAY
        );
        assert!(
            state.local_route("grid").is_some(),
            "generic IPC I/O errors must not withdraw a route"
        );
    }

    #[tokio::test]
    async fn call_route_missing_on_expected_owner_removes_local_route() {
        let state = test_state();
        let address = format!(
            "ipc://relay_route_missing_expected_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "inst-grid",
            &[(
                "other",
                TEST_CRM_NS,
                TEST_CRM_NAME,
                TEST_CRM_VER,
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "inst-grid".into(),
            address,
            TEST_CRM_NS.to_string(),
            TEST_CRM_NAME.to_string(),
            TEST_CRM_VER.to_string(),
            TEST_ABI_HASH.to_string(),
            TEST_SIGNATURE_HASH.to_string(),
            1024,
            "grid-route-missing-server-grid-uid".into(),
            None,
        );

        assert_eq!(
            post_call_with_expected_crm_tag(
                state.clone(),
                "grid",
                "step",
                TEST_CRM_NS,
                TEST_CRM_NAME,
                TEST_CRM_VER,
            )
            .await,
            StatusCode::NOT_FOUND
        );
        assert!(
            state.list_routes().is_empty(),
            "connected owner route-missing is semantic withdrawal evidence"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn unregister_rejects_invalid_server_id_at_control_boundary() {
        let state = test_state();
        assert_eq!(
            post_unregister(state.clone(), "grid", " ").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_unregister(state, "grid", "bad\\path").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn oversized_control_plane_body_is_rejected() {
        let state = test_state();
        let app = build_local_router(state);
        let oversized = serde_json::json!({
            "name": "grid",
            "server_id": "server-grid",
            "address": "ipc://grid",
            "padding": "x".repeat(2 * 1024 * 1024),
        })
        .to_string();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_register")
                    .header("content-type", "application/json")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn relay_rejects_oversized_expect_content_length_without_polling_body() {
        let state = test_state();
        state.with_route_table_mut(|rt| {
            assert!(rt.register_route(RouteEntry {
                name: "grid".into(),
                relay_id: "test-relay".into(),
                address: crate::relay::types::PeerAddress::http("http://localhost:9999"),
                server_id: Some("server-grid".into()),
                server_instance_id: Some("server-grid-instance".into()),
                ipc_address: Some("ipc://grid".into()),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 4,
                route_uid: Some("grid-oversized-uid".into()),
                locality: crate::relay::types::Locality::Local,
                registered_at: 1000.0,
            }));
        });
        let app = build_local_router(state);
        let stream = futures::stream::once(async {
            panic!("oversized relay request body should not be polled");
            #[allow(unreachable_code)]
            Ok::<Bytes, std::io::Error>(Bytes::new())
        });

        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/calls/call?route=grid&method=ping")
                        .header("content-type", "application/octet-stream")
                        .header("content-length", "5")
                        .header("expect", "100-continue"),
                )
                .body(Body::from_stream(stream))
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["code"], 717);
        assert_eq!(payload["name"], "CallCapacityExceeded");
        assert_eq!(payload["details"]["reason"], "PayloadTooLarge");
        assert_eq!(payload["details"]["content_length"], "5");
        assert_eq!(payload["details"]["max_payload_size"], "4");
        assert_eq!(payload["details"]["dispatch_phase"], "pre_dispatch");
    }

    #[tokio::test]
    async fn relay_rejects_invalid_content_length_without_polling_body() {
        let state = test_state();
        state.with_route_table_mut(|rt| {
            assert!(rt.register_route(RouteEntry {
                name: "grid".into(),
                relay_id: "test-relay".into(),
                address: crate::relay::types::PeerAddress::http("http://localhost:9999"),
                server_id: Some("server-grid".into()),
                server_instance_id: Some("server-grid-instance".into()),
                ipc_address: Some("ipc://grid".into()),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,
                route_uid: Some("grid-duplicate-content-length-uid".into()),
                locality: crate::relay::types::Locality::Local,
                registered_at: 1000.0,
            }));
        });
        let app = build_local_router(state);
        for values in [
            vec![axum::http::HeaderValue::from_static("5"); 2],
            vec![axum::http::HeaderValue::from_static("not-a-number")],
            vec![axum::http::HeaderValue::from_static("18446744073709551616")],
            vec![axum::http::HeaderValue::from_bytes(b"\xff").unwrap()],
        ] {
            let stream = futures::stream::once(async {
                panic!("invalid content-length request body should not be polled");
                #[allow(unreachable_code)]
                Ok::<Bytes, std::io::Error>(Bytes::new())
            });
            let mut request = add_expected_echo_headers(
                Request::builder()
                    .method("POST")
                    .uri("/_c2/calls/call?route=grid&method=ping"),
            );
            for value in values {
                request = request.header(header::CONTENT_LENGTH, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::from_stream(stream)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload["error"], "InvalidContentLength");
        }
    }

    #[tokio::test]
    async fn relay_rejects_large_unknown_length_body_with_small_bound() {
        let state = test_state();
        let address = format!(
            "ipc://relay_unknown_length_large_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_request_kind_server(&address, "server-grid").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );

        let stream = futures::stream::iter([
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'a'; 32 * 1024])),
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'b'; 32 * 1024])),
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"c")),
        ]);
        let app = build_local_router(state);
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/calls/call?route=grid&method=ping")
                        .header("content-type", "application/octet-stream"),
                )
                .body(Body::from_stream(stream))
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::LENGTH_REQUIRED);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "ContentLengthRequired");

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_large_payload_uses_canonical_shm_ipc_request_path() {
        let state = test_state();
        let address = format!(
            "ipc://relay_large_payload_chunked_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_request_kind_server(&address, "server-grid").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );

        let payload = vec![b'x'; c2_config::CHUNK_SIZE as usize + 1];
        let content_length = payload.len().to_string();
        let route = state.local_route("grid");
        let app = build_local_router(state.clone());
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/calls/call?route=grid&method=ping")
                        .header("content-type", "application/octet-stream")
                        .header("content-length", content_length),
                )
                .body(Body::from(payload.clone()))
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let mut frames = response.into_body().into_data_stream();
        let mut body = Vec::new();
        while let Some(frame) = frames.next().await {
            body.extend_from_slice(&frame.unwrap());
        }
        assert_eq!(body, payload);
        let (lease, _, _) = state
            .acquire_upstream_for_route(route.as_ref().unwrap())
            .await
            .unwrap_or_else(|_| panic!("route remains acquirable"));
        let pool = unsafe { lease.client().request_pool_for_test() }.unwrap();
        assert!(
            pool.read().segment_count() > 0,
            "large request used the real SHM pool"
        );
        drop(lease);

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_response_cursor_uses_charged_remote_payload_chunks() {
        let budget = crate::test_support::memory_only_budget(16);
        let pool = crate::relay::conn_pool::ConnectionPool::new();
        let endpoint =
            UpstreamEndpointKey::new("ipc://cursor", "server-grid", "server-grid-instance");
        pool.insert(
            endpoint.clone(),
            Arc::new(IpcClient::new(endpoint.address()).unwrap()),
        );
        let lease = pool
            .acquire_with(&endpoint, |_| async {
                unreachable!("cached endpoint expected")
            })
            .await
            .unwrap();
        let permit = budget.reserve_operation().unwrap();
        let response = super::super::streaming::unary_response(
            c2_ipc::ResponseData::Inline(b"abcdefg".to_vec()),
            StatusCode::OK,
            budget.try_reserve_memory(3).unwrap().into_reusable_window(),
            permit,
            lease,
            tokio_util::task::TaskTracker::new().token(),
            3,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "7");

        // Each slice refunds its window capacity when consumed, so the body
        // streams width-bounded chunks through a window far smaller than the
        // response and returns the whole reservation when the body ends.
        let mut stream = response.into_body().into_data_stream();
        let mut sizes = Vec::new();
        let mut observed = Vec::new();
        while let Some(next) = stream.next().await {
            let chunk = next.expect("body chunk");
            sizes.push(chunk.len());
            observed.extend_from_slice(&chunk);
        }

        assert_eq!(sizes, vec![3, 3, 1]);
        assert_eq!(observed, b"abcdefg");
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        assert_eq!(budget.snapshot().operations.used_operations, 0);
    }

    #[tokio::test]
    async fn call_with_expected_crm_tag_rejects_route_tag_mismatch_before_forwarding() {
        let state = test_state();
        let address = format!(
            "ipc://relay_call_wrong_crm_tag_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[(
                "grid",
                "test.other",
                "OtherEcho",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );

        let app = build_local_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_c2/calls/call?route=grid&method=ping")
                    .header("content-type", "application/octet-stream")
                    .header("x-c2-expected-crm-ns", "test.echo")
                    .header("x-c2-expected-crm-name", "Echo")
                    .header("x-c2-expected-crm-ver", "0.1.0")
                    .header("x-c2-expected-abi-hash", TEST_ABI_HASH)
                    .header("x-c2-expected-signature-hash", TEST_SIGNATURE_HASH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["version"], 1);
        assert_eq!(body["code"], 709);
        assert_eq!(body["name"], "ContractMismatch");
        assert_eq!(body["details"]["route"], "grid");

        shutdown_live_server(&server).await;
    }

    fn install_route_swap_after_precheck(
        state: Arc<RelayState>,
        route_name: &str,
        new_address: &str,
        crm_ns: &'static str,
        crm_name: &'static str,
        max_payload_size: u64,
    ) {
        let state_for_hook = state.clone();
        let route_for_hook = route_name.to_string();
        let new_address_for_hook = new_address.to_string();
        set_data_plane_after_precheck_hook(&state, route_name.to_string(), move || {
            if let crate::relay::state::UnregisterResult::Removed { client, .. } =
                state_for_hook.unregister_upstream(&route_for_hook, "server-old")
                && let Some(client) = client
            {
                tokio::spawn(async move { client.close_shared().await });
            }
            match test_commit_registration!(
                &state_for_hook,
                route_for_hook.clone(),
                "server-new".into(),
                "server-new-instance".into(),
                new_address_for_hook,
                crm_ns.into(),
                crm_name.into(),
                "0.1.0".into(),
                TEST_ABI_HASH.to_string(),
                TEST_SIGNATURE_HASH.to_string(),
                max_payload_size,
                format!("{route_for_hook}-server-new-uid"),
                None,
            ) {
                RegisterCommitResult::Registered { .. }
                | RegisterCommitResult::SameOwner { .. } => {}
                RegisterCommitResult::Duplicate { existing_address }
                | RegisterCommitResult::ConflictingOwner { existing_address } => {
                    panic!(
                        "failed to install replacement route in precheck hook: {existing_address}"
                    )
                }
                RegisterCommitResult::PeerRouteHeld { registrations } => {
                    panic!("unexpected peer-held name: {registrations}")
                }
                RegisterCommitResult::Invalid { reason } => {
                    panic!("failed to install replacement route in precheck hook: {reason}")
                }
            }
        });
    }

    #[tokio::test]
    async fn call_uses_current_registration_after_precheck() {
        let state = test_state();
        let suffix = unique_suffix();
        let route_name = format!("grid-token-toctou-call-{suffix}");
        let old_address = format!(
            "ipc://relay_call_token_old_{}_{}",
            std::process::id(),
            suffix
        );
        let new_address = format!(
            "ipc://relay_call_token_new_{}_{}",
            std::process::id(),
            suffix
        );
        let old_server = start_marker_server(
            &old_address,
            "server-old",
            "server-old-instance",
            &route_name,
            b"old-route",
        )
        .await;
        let new_server = start_marker_server(
            &new_address,
            "server-new",
            "server-new-instance",
            &route_name,
            b"new-route",
        )
        .await;

        assert_eq!(
            post_register(state.clone(), &route_name, "server-old", &old_address).await,
            StatusCode::CREATED
        );
        install_route_swap_after_precheck(
            state.clone(),
            &route_name,
            &new_address,
            "test.echo",
            "Echo",
            1024,
        );

        let (status, body) = post_call_response(state.clone(), &route_name, "ping").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"new-route");

        shutdown_live_server(&old_server).await;
        shutdown_live_server(&new_server).await;
    }

    // Gate 2: "没有在线注册时，调用在派发前失败，不进入任何资源".
    // A replaced registration's smaller limit is also decided before the sole OPEN.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_payload_limit_is_checked_before_dispatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountCalls(Arc<AtomicUsize>);
        impl CrmCallback for CountCalls {
            fn invoke(
                &self,
                _: &str,
                _: u16,
                _: Vec<u8>,
                _: Arc<c2_server::ResponsePool>,
            ) -> Result<ResponseMeta, CrmError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(ResponseMeta::Inline(Vec::new()))
            }
        }
        #[cfg(unix)]
        let root = crate::relay::test_support::EndpointTestRoot::new();
        #[cfg(unix)]
        let context = root.context();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        for known_length in [true, false] {
            let suffix = unique_suffix();
            let route = format!("payload-replacement-{suffix}");
            let old_address = format!("ipc://limit-old-{suffix}");
            let new_address = format!("ipc://limit-new-{suffix}");
            let calls = Arc::new(AtomicUsize::new(0));
            let old = start_callback_server_in_context(
                &context,
                &old_address,
                "server-old",
                "server-old-instance",
                &route,
                Arc::new(CountCalls(calls.clone())),
            )
            .await;
            let new = start_callback_server_in_context(
                &context,
                &new_address,
                "server-new",
                "server-new-instance",
                &route,
                Arc::new(CountCalls(calls.clone())),
            )
            .await;
            let state = namespace_test_state(context.clone());
            let clients = state.clients.clone();
            let observer = tokio::spawn(async move {
                clients.run().await;
            });
            // Test-owned registration attestation, without HTTP namespace-dependent setup.
            assert!(matches!(
                test_commit_registration!(
                    &state,
                    route.clone(),
                    "server-old".into(),
                    "server-old-instance".into(),
                    old_address,
                    "test.echo".into(),
                    "Echo".into(),
                    "0.1.0".into(),
                    TEST_ABI_HASH.into(),
                    TEST_SIGNATURE_HASH.into(),
                    1024,
                    format!("old-{suffix}"),
                    None
                ),
                RegisterCommitResult::Registered { .. }
            ));
            install_route_swap_after_precheck(
                state.clone(),
                &route,
                &new_address,
                "test.echo",
                "Echo",
                3,
            );
            let mut request = add_expected_echo_headers(
                Request::builder()
                    .method("POST")
                    .uri(call_uri(&route, "ping")),
            );
            let body = if known_length {
                request = request.header("content-length", 4);
                Body::from("data")
            } else {
                Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
                    Bytes::from_static(b"data"),
                )]))
            };
            let response = build_local_router(state.clone())
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            let error: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(error["code"], 717);
            assert_eq!(error["details"]["max_payload_size"], "3");
            assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "neither registration may run"
            );
            state.stop_upstream_controls().await;
            tokio::time::timeout(Duration::from_secs(5), state.clients.shutdown())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), observer)
                .await
                .unwrap()
                .unwrap();
            shutdown_live_server(&old).await;
            shutdown_live_server(&new).await;
        }
    }

    async fn mismatched_route_replacement_after_precheck(probe: bool) {
        let state = test_state();
        let suffix = unique_suffix();
        let route_name = format!("grid-toctou-{suffix}");
        let old_address = format!("ipc://relay_toctou_old_{}_{}", std::process::id(), suffix);
        let new_address = format!("ipc://relay_toctou_new_{}_{}", std::process::id(), suffix);
        let old_server = start_live_server_with_identity_and_contracts(
            &old_address,
            "server-old",
            "server-old-instance",
            &[(
                &route_name,
                "test.echo",
                "Echo",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;
        let new_server = start_live_server_with_identity_and_contracts(
            &new_address,
            "server-new",
            "server-new-instance",
            &[(
                &route_name,
                "test.other",
                "OtherEcho",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        assert_eq!(
            post_register(state.clone(), &route_name, "server-old", &old_address).await,
            StatusCode::CREATED
        );
        install_route_swap_after_precheck(
            state.clone(),
            &route_name,
            &new_address,
            "test.other",
            "OtherEcho",
            1024,
        );

        let (status, body) = if probe {
            get_probe_response(state.clone(), &route_name).await
        } else {
            post_call_response(state.clone(), &route_name, "ping").await
        };
        assert_eq!(status, StatusCode::CONFLICT);
        let error: c2_error::C2ErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.version, 1);
        assert_eq!(error.code, 709);
        assert_eq!(error.name, "ContractMismatch");
        assert_eq!(error.details["route"], route_name);

        shutdown_live_server(&old_server).await;
        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn call_rejects_contract_replacement_after_precheck() {
        mismatched_route_replacement_after_precheck(false).await;
    }

    #[tokio::test]
    async fn probe_rejects_contract_replacement_after_precheck() {
        mismatched_route_replacement_after_precheck(true).await;
    }

    #[tokio::test]
    async fn register_allows_replacement_when_idle_evicted_server_no_longer_serves_route() {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_route_removed_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let new_address = format!(
            "ipc://relay_route_replacement_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = start_live_server(&old_address, "server-old").await;
        register_echo_route(&old_server, "counter").await;
        let new_server = start_live_server(&new_address, "server-new").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        assert!(old_server.unregister_route("grid").await);

        assert_eq!(
            post_register(state.clone(), "grid", "server-new", &new_address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            state.get_address("grid").as_deref(),
            Some(new_address.as_str())
        );

        shutdown_live_server(&old_server).await;
        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn final_replacement_confirmation_rejects_silent_recovered_owner() {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_final_probe_old_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let candidate_address = format!(
            "ipc://relay_final_probe_candidate_{}_{}",
            std::process::id(),
            unique_suffix()
        );

        let old_server = start_live_server(&old_address, "server-old").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let preliminary = RouteAuthority::new(&state)
            .prepare_register(
                "grid",
                "server-new",
                "server-new-instance",
                &candidate_address,
            )
            .await
            .expect("preliminary replacement should be allowed");
        let replacement = match preliminary {
            RegisterPreparation::Available {
                replacement: Some(replacement),
            } => replacement,
            _ => panic!("expected replacement candidate"),
        };

        let recovered_old = start_live_server(&old_address, "server-old").await;
        let confirmed = RouteAuthority::new(&state)
            .confirm_replacement_for_commit(Some(replacement))
            .await;

        assert!(matches!(
            confirmed,
            Err(ControlError::DuplicateRoute { existing_address })
                if existing_address == old_address
        ));

        shutdown_live_server(&recovered_old).await;
    }

    #[tokio::test]
    async fn committed_unopened_owner_blocks_different_server_registration() {
        async fn register_in_context(
            state: Arc<RelayState>,
            body: serde_json::Value,
        ) -> StatusCode {
            build_local_router(state.clone())
                .oneshot(
                    Request::post("/_register")
                        .header("content-type", "application/json")
                        .header(
                            LOCAL_ENDPOINT_NAMESPACE_HEADER,
                            state.endpoint_context().namespace_id(),
                        )
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }

        #[cfg(unix)]
        let root = crate::relay::test_support::EndpointTestRoot::new();
        #[cfg(unix)]
        let context = root.context();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = namespace_test_state(context.clone());
        let old_address = format!(
            "ipc://relay_committed_unopened_old_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let new_address = format!(
            "ipc://relay_committed_unopened_new_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = Arc::new(
            Server::new_with_identity_and_endpoint(
                context.endpoint(&old_address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: "server-old".into(),
                    server_instance_id: "server-old-instance".into(),
                },
            )
            .unwrap(),
        );
        let running_old = old_server.clone();
        tokio::spawn(async move { running_old.run().await.unwrap() });
        old_server
            .wait_until_responsive(Duration::from_secs(2))
            .await
            .unwrap();
        let reservation = reserve_echo_route(&old_server, "grid").await;
        let admission = old_server
            .commit_reserved_route_closed(reservation)
            .await
            .unwrap();
        let new_server = Arc::new(
            Server::new_with_identity_and_endpoint(
                context.endpoint(&new_address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: "server-new".into(),
                    server_instance_id: "server-new-instance".into(),
                },
            )
            .unwrap(),
        );
        register_echo_route(&new_server, "grid").await;
        let running_new = new_server.clone();
        tokio::spawn(async move { running_new.run().await.unwrap() });
        new_server
            .wait_until_responsive(Duration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(
            register_in_context(
                state.clone(),
                serde_json::json!({
                    "name": "grid",
                    "server_id": "server-old",
                    "server_instance_id": "server-old-instance",
                    "address": old_address,
                    "max_payload_size": ServerIpcConfig::default().max_payload_size,
                    "crm_ns": "test.echo",
                    "crm_name": "Echo",
                    "crm_ver": "0.1.0",
                    "abi_hash": TEST_ABI_HASH,
                    "signature_hash": TEST_SIGNATURE_HASH,
                }),
            )
            .await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        assert_eq!(
            register_in_context(
                state.clone(),
                serde_json::json!({
                    "name": "grid",
                    "server_id": "server-new",
                    "server_instance_id": "server-new-instance",
                    "address": new_address,
                    "max_payload_size": ServerIpcConfig::default().max_payload_size,
                })
            )
            .await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            state.local_route("grid").unwrap().server_id.as_deref(),
            Some("server-old")
        );

        old_server.open_route_admission(admission).await.unwrap();
        shutdown_live_server(&old_server).await;
        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn stalled_owner_attestation_times_out_as_stale_without_preempting() {
        use crate::relay::RelayConfig;
        use crate::relay::test_support::NoopDisseminator;
        use tokio::io::AsyncReadExt;

        #[cfg(unix)]
        let root = crate::relay::test_support::EndpointTestRoot::new();
        #[cfg(unix)]
        let context = root.context();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = Arc::new(RelayState::new_with_context(
            Arc::new(RelayConfig {
                relay_id: "test-relay".into(),
                advertise_url: "http://test-relay:8080".into(),
                control_timeout: Duration::from_millis(150),
                ..Default::default()
            }),
            Arc::new(NoopDisseminator),
            context.clone(),
        ));
        let old_address = format!(
            "ipc://relay_stalled_probe_old_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let new_address = format!(
            "ipc://relay_stalled_probe_new_{}_{}",
            std::process::id(),
            unique_suffix()
        );

        let old_server = Arc::new(
            Server::new_with_identity_and_endpoint(
                context.endpoint(&old_address).unwrap(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: "server-old".into(),
                    server_instance_id: "server-old-instance".into(),
                },
            )
            .unwrap(),
        );
        register_echo_route(&old_server, "grid").await;
        let running_old = old_server.clone();
        tokio::spawn(async move { running_old.run().await.unwrap() });
        old_server
            .wait_until_responsive(Duration::from_secs(2))
            .await
            .unwrap();
        let response = build_local_router(state.clone())
            .oneshot(
                Request::post("/_register")
                    .header("content-type", "application/json")
                    .header(
                        LOCAL_ENDPOINT_NAMESPACE_HEADER,
                        state.endpoint_context().namespace_id(),
                    )
                    .body(Body::from(
                        serde_json::json!({
                            "name": "grid",
                            "server_id": "server-old",
                            "server_instance_id": "server-old-instance",
                            "address": old_address,
                            "max_payload_size": ServerIpcConfig::default().max_payload_size,
                            "crm_ns": "test.echo",
                            "crm_name": "Echo",
                            "crm_ver": "0.1.0",
                            "abi_hash": TEST_ABI_HASH,
                            "signature_hash": TEST_SIGNATURE_HASH,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        state.stop_upstream_controls().await;
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;

        let mut listener =
            c2_local::LocalListener::bind(&context.endpoint(&old_address).unwrap()).unwrap();
        let ctrl_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_ctrl_seen = Arc::clone(&ctrl_seen);
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let stalled_peer = tokio::spawn(async move {
            let mut held_streams = Vec::new();
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    accepted = listener.accept() => {
                        let mut stream = accepted.unwrap();
                        let ctrl_seen = Arc::clone(&peer_ctrl_seen);
                        let mut conn_stop = stop_rx.clone();
                        held_streams.push(tokio::spawn(async move {
                            let mut hello = [0u8; 25];
                            if stream.read_exact(&mut hello).await.is_err() {
                                return;
                            }
                            let accepted = c2_wire::handshake::encode_version_preamble(
                                c2_wire::handshake::VersionPreambleKind::Accepted,
                            );
                            if stream.write_all(&accepted).await.is_err() {
                                return;
                            }

                            let mut hdr = [0u8; c2_wire::frame::HEADER_SIZE];
                            if stream.read_exact(&mut hdr).await.is_err() {
                                return;
                            }
                            let total_len =
                                u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
                            let request_id = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
                            let mut body = vec![0u8; total_len - 12];
                            if stream.read_exact(&mut body).await.is_err() {
                                return;
                            }

                            let hs = c2_wire::handshake::encode_server_handshake::<&str, &str>(
                                0,
                                &[],
                                "",
                                &ServerIdentity {
                                    server_id: "server-old",
                                    server_instance_id: "server-old-instance",
                                },
                            )
                            .unwrap();
                            let ack = c2_wire::frame::encode_frame(
                                request_id,
                                c2_wire::flags::FLAG_HANDSHAKE | c2_wire::flags::FLAG_RESPONSE,
                                &hs,
                            );
                            if stream.write_all(&ack).await.is_err() {
                                return;
                            }

                            // Read the RouteLookup control frame header, then stall without replying.
                            let mut ctrl_hdr = [0u8; c2_wire::frame::HEADER_SIZE];
                            if stream.read_exact(&mut ctrl_hdr).await.is_ok() {
                                ctrl_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let _ = conn_stop.changed().await;
                            }
                        }));
                    }
                }
            }
            for task in held_streams {
                let _ = task.await;
            }
            listener.close();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            RouteAuthority::new(&state).prepare_register(
                "grid",
                "server-new",
                "server-new-instance",
                &new_address,
            ),
        )
        .await
        .expect("probe_captured_owner must bound stalled attestation by control_timeout")
        .expect("prepare_register should return DuplicateAlive for stalled owner");
        assert!(matches!(
            result,
            RegisterPreparation::DuplicateAlive { ref existing_address }
                if existing_address == &old_address
        ));
        assert_eq!(
            ctrl_seen.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "each Stale retry must have sent RouteLookup and timed out by control_timeout"
        );
        let _ = stop_tx.send(true);
        stalled_peer.await.unwrap();
    }

    #[tokio::test]
    async fn final_replacement_confirmation_allows_still_dead_owner() {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_final_probe_dead_old_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let candidate_address = format!(
            "ipc://relay_final_probe_dead_candidate_{}_{}",
            std::process::id(),
            unique_suffix()
        );

        let old_server = start_live_server(&old_address, "server-old").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let preliminary = RouteAuthority::new(&state)
            .prepare_register(
                "grid",
                "server-new",
                "server-new-instance",
                &candidate_address,
            )
            .await
            .expect("preliminary replacement should be allowed");
        let replacement = match preliminary {
            RegisterPreparation::Available {
                replacement: Some(replacement),
            } => replacement,
            _ => panic!("expected replacement candidate"),
        };

        let confirmed = RouteAuthority::new(&state)
            .confirm_replacement_for_commit(Some(replacement))
            .await
            .expect("dead owner should confirm replacement");

        assert!(confirmed.is_some());
    }

    #[tokio::test]
    async fn final_replacement_confirmation_rejects_silent_recovered_owner_from_command_preparation()
     {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_final_probe_command_old_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let candidate_address = format!(
            "ipc://relay_final_probe_command_candidate_{}_{}",
            std::process::id(),
            unique_suffix()
        );

        let old_server = start_live_server(&old_address, "server-old").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let replacement = RouteAuthority::new(&state)
            .prepare_candidate_registration("grid", "server-new", &candidate_address)
            .await
            .expect("preliminary command-loop replacement should be allowed")
            .expect("expected replacement candidate");

        let recovered_old = start_live_server(&old_address, "server-old").await;
        let confirmed = RouteAuthority::new(&state)
            .confirm_replacement_for_commit(Some(replacement))
            .await;

        assert!(matches!(
            confirmed,
            Err(ControlError::DuplicateRoute { existing_address })
                if existing_address == old_address
        ));

        shutdown_live_server(&recovered_old).await;
    }

    #[tokio::test]
    async fn probe_generic_io_unreachable_upstream_keeps_local_route() {
        let state = test_state();
        let stale_address = format!(
            "ipc://relay_probe_stale_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let stale_server = start_live_server(&stale_address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &stale_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&stale_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(
            get_probe(state.clone(), "grid").await,
            StatusCode::BAD_GATEWAY
        );
        assert!(state.local_route("grid").is_some());
        assert_eq!(
            get_probe(state.clone(), "grid").await,
            StatusCode::BAD_GATEWAY
        );
    }

    #[tokio::test]
    async fn probe_missing_upstream_route_removes_stale_local_route() {
        let state = test_state();
        let owner_address = format!(
            "ipc://relay_probe_missing_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        // The owner is alive and answers catalog lookups but never served this
        // route, so the authoritative lookup must answer never-found. The
        // local route is committed directly so the background control watch
        // cannot withdraw it first: the data-plane acquisition is the only
        // actor that observes the stale route.
        let owner_server =
            start_live_server_with_routes(&owner_address, "server-grid", &["other"]).await;

        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            owner_address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            1024,
            "grid-never-served-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected registration result for never-found stale route"),
        }

        let (status, body) = get_probe_response(state.clone(), "grid").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], 701);
        assert_eq!(body["name"], "ResourceNotFound");
        assert_eq!(body["message"], "route not found: grid");
        assert_eq!(body["details"]["route"], "grid");
        assert!(body["details"].get("dispatch_phase").is_none());
        assert!(body["details"].get("transport_phase").is_none());
        assert!(
            state.local_route("grid").is_none(),
            "never-found upstream route is semantic withdrawal evidence"
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "Echo", "0.1.0").await,
            StatusCode::NOT_FOUND
        );

        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            owner_address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            1024,
            "grid-never-served-uid-business".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected registration result for business POST check"),
        }
        let (post_status, post_body) = post_call_response(state.clone(), "grid", "ping").await;
        assert_eq!(post_status, StatusCode::NOT_FOUND);
        let post_body: serde_json::Value = serde_json::from_slice(&post_body).unwrap();
        assert_eq!(post_body["code"], 701);
        assert_eq!(post_body["details"]["dispatch_phase"], "pre_dispatch");

        shutdown_live_server(&owner_server).await;
    }

    #[tokio::test]
    async fn probe_catalog_missing_and_conflict_omit_dispatch_phase_while_resolve_and_post_keep_it()
    {
        let state = test_state();

        // 1. Route missing from relay catalog: probe 701 has no dispatch_phase;
        //    resolve 701 and business POST 701 both carry pre_dispatch.
        let (probe_status, probe_body) = get_probe_response(state.clone(), "missing-grid").await;
        assert_eq!(probe_status, StatusCode::NOT_FOUND);
        let probe_json: serde_json::Value = serde_json::from_slice(&probe_body).unwrap();
        assert_eq!(probe_json["code"], 701);
        assert!(probe_json["details"].get("dispatch_phase").is_none());

        let resolve_resp = build_local_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/_resolve/missing-grid?crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resolve_resp.status(), StatusCode::NOT_FOUND);
        let resolve_bytes = to_bytes(resolve_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let resolve_json: serde_json::Value = serde_json::from_slice(&resolve_bytes).unwrap();
        assert_eq!(resolve_json["code"], 701);
        assert_eq!(resolve_json["details"]["dispatch_phase"], "pre_dispatch");

        let (post_status, post_body) =
            post_call_response(state.clone(), "missing-grid", "ping").await;
        assert_eq!(post_status, StatusCode::NOT_FOUND);
        let post_json: serde_json::Value = serde_json::from_slice(&post_body).unwrap();
        assert_eq!(post_json["code"], 701);
        assert_eq!(post_json["details"]["dispatch_phase"], "pre_dispatch");

        // 2. Two live registrations in mesh conflict: probe 719 omits dispatch_phase;
        //    resolve 719 keeps pre_dispatch.
        state.register_peer(crate::relay::types::PeerInfo {
            relay_id: "peer-b".into(),
            address: crate::relay::types::PeerAddress::http("http://127.0.0.1:18082"),
            route_count: 1,
            last_heartbeat: std::time::Instant::now(),
            status: PeerStatus::Alive,
        });
        state.with_route_table_mut(|table| {
            assert!(table.register_route(RouteEntry {
                name: "conflict-grid".into(),
                relay_id: "test-relay".into(),
                address: crate::relay::types::PeerAddress::http("http://127.0.0.1:18081"),
                server_id: Some("srv-a".into()),
                server_instance_id: Some("srv-a-inst".into()),
                ipc_address: Some("ipc://srv-a".into()),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,
                route_uid: Some("uid-a".into()),
                locality: Locality::Local,
                registered_at: 1.0,
            }));
            assert!(table.register_route(RouteEntry {
                name: "conflict-grid".into(),
                relay_id: "peer-b".into(),
                address: crate::relay::types::PeerAddress::http("http://127.0.0.1:18082"),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,
                route_uid: None,
                locality: Locality::Peer,
                registered_at: 2.0,
            }));
        });

        let (conflict_probe_status, conflict_probe_body) =
            get_probe_response(state.clone(), "conflict-grid").await;
        assert_eq!(conflict_probe_status, StatusCode::CONFLICT);
        let conflict_probe_json: serde_json::Value =
            serde_json::from_slice(&conflict_probe_body).unwrap();
        assert_eq!(conflict_probe_json["code"], 719);
        assert!(
            conflict_probe_json["details"]
                .get("dispatch_phase")
                .is_none()
        );

        let topic = build_local_router(state.clone())
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/topics/subscribe?route=conflict-grid&topic=state"),
                )
                .header("accept", c2_http::topic_wire::MEDIA_TYPE)
                .header("x-c2-topic-start", "latest")
                .header("x-c2-topic-on-lag", "skip")
                .header("content-length", "0")
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(topic.status(), StatusCode::CONFLICT);
        let topic = to_bytes(topic.into_body(), usize::MAX).await.unwrap();
        let topic: serde_json::Value = serde_json::from_slice(&topic).unwrap();
        assert_eq!(topic["code"], 719);
        assert_eq!(topic["details"]["dispatch_phase"], "pre_dispatch");

        let conflict_resolve = build_local_router(state)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/_resolve/conflict-grid?crm_ns=test.echo&crm_name=Echo&crm_ver=0.1.0&abi_hash={TEST_ABI_HASH}&signature_hash={TEST_SIGNATURE_HASH}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict_resolve.status(), StatusCode::CONFLICT);
        let conflict_resolve_bytes = to_bytes(conflict_resolve.into_body(), usize::MAX)
            .await
            .unwrap();
        let conflict_resolve_json: serde_json::Value =
            serde_json::from_slice(&conflict_resolve_bytes).unwrap();
        assert_eq!(conflict_resolve_json["code"], 719);
        assert_eq!(
            conflict_resolve_json["details"]["dispatch_phase"],
            "pre_dispatch"
        );
    }

    fn state_with_live_peer_route(name: &str, relay_url: &str) -> Arc<RelayState> {
        let state = test_state();
        state.register_peer(crate::relay::types::PeerInfo {
            relay_id: "peer-origin".into(),
            address: crate::relay::types::PeerAddress::http(relay_url),
            route_count: 1,
            last_heartbeat: std::time::Instant::now(),
            status: PeerStatus::Alive,
        });
        state.with_route_table_mut(|table| {
            assert!(table.register_route(RouteEntry {
                name: name.into(),
                relay_id: "peer-origin".into(),
                address: crate::relay::types::PeerAddress::http(relay_url),
                server_id: None,
                server_instance_id: None,
                ipc_address: None,
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,
                route_uid: None,
                locality: Locality::Peer,
                registered_at: 1234.5,
            }))
        });
        state
    }

    async fn response_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn every_origin_surface_refuses_a_peer_call_without_dispatch() {
        let state = state_with_live_peer_route("remote-grid", "http://127.0.0.1:18083");
        for (method, path) in [
            ("GET", "/_probe?route=remote-grid"),
            ("GET", "/_probe/remote-grid"),
            ("GET", "/_c2/calls/outcome?route=remote-grid"),
            ("POST", "/_c2/calls/call?route=remote-grid&method=echo"),
            ("POST", "/_c2/calls/keyed?route=remote-grid&method=echo"),
            ("POST", "/_c2/calls/recover?route=remote-grid&method=echo"),
        ] {
            let lane = if method == "GET" {
                MeshLane::Control
            } else {
                MeshLane::Data
            };
            for (app, origin) in [
                (build_local_router(state.clone()), Some("1")),
                (build_mesh_router(state.clone(), lane), None),
                (build_mesh_router(state.clone(), lane), Some("invalid")),
            ] {
                let request =
                    add_expected_echo_headers(Request::builder().method(method).uri(path))
                        .header(CALL_ID_HEADER, "call")
                        .header(header::CONTENT_LENGTH, "0");
                let request = match origin {
                    Some(value) => request.header(peer_forward::ORIGIN_ONLY_HEADER, value),
                    None => request,
                };
                let response = app
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let (status, json) = response_json(response).await;
                assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
                assert_eq!(json["code"], 702, "{path}");
                assert_eq!(json["details"]["dispatch_phase"], "pre_dispatch", "{path}");
            }
        }
        assert_eq!(state.forwarding.snapshot().used_operations, 0);
    }

    #[tokio::test]
    async fn public_edge_rejects_inter_relay_controls() {
        use c2_error::ErrorCode;
        let state = test_state();
        let edge = build_edge_router(state.clone());
        let confirm = format!("{TOPIC_CONFIRM_PATH}?route=grid&topic=state");
        let request = || {
            add_expected_echo_headers(Request::post(&confirm))
                .header("x-c2-expected-registration", "0".repeat(64))
                .header("x-c2-topic-upstream-token", "0".repeat(32))
        };
        let response = edge
            .clone()
            .oneshot(request().body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        for (app, origin) in [
            (build_local_router(state.clone()), Some("1")),
            (build_mesh_router(state.clone(), MeshLane::Control), None),
        ] {
            let mut confirm = request();
            if let Some(origin) = origin {
                confirm = confirm.header(peer_forward::ORIGIN_ONLY_HEADER, origin);
            }
            let (status, body) = response_json(
                app.clone()
                    .oneshot(confirm.body(Body::empty()).unwrap())
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], ErrorCode::ResourceClosed as u32);

            let (token, cancellation) = state.forwarding.register_stream().unwrap();
            let cancel = || {
                Request::delete(format!("/_calls/{token}?cause=lifecycle"))
                    .body(Body::empty())
                    .unwrap()
            };
            let (status, body) = response_json(edge.clone().oneshot(cancel()).await.unwrap()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ErrorCode::ProtocolViolation as u32);
            assert_eq!(cancellation.cause(), None);
            assert_eq!(
                app.oneshot(cancel()).await.unwrap().status(),
                StatusCode::NO_CONTENT
            );
            assert_eq!(cancellation.cause(), Some(CancelCause::Lifecycle));
        }
        for value in ["1", "invalid"] {
            let request = Request::get("/health")
                .header(peer_forward::ORIGIN_ONLY_HEADER, value)
                .body(Body::empty())
                .unwrap();
            let (status, body) = response_json(edge.clone().oneshot(request).await.unwrap()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ErrorCode::ProtocolViolation as u32);
        }
    }

    #[tokio::test]
    async fn mesh_routers_mount_routes_only_on_their_assigned_lane() {
        let state = test_state();
        let (token, cancel) = state.forwarding.register_stream().unwrap();
        let cancellation_path = format!("/_calls/{token}");
        let control = build_mesh_router(state.clone(), MeshLane::Control);
        let data = build_mesh_router(state, MeshLane::Data);
        for (lane, method, path) in [
            (MeshLane::Data, "POST", CALL_PATH),
            (MeshLane::Data, "POST", KEYED_PATH),
            (MeshLane::Data, "POST", RECOVER_PATH),
            (MeshLane::Data, "POST", TOPIC_SUBSCRIBE_PATH),
            (MeshLane::Control, "POST", TOPIC_CONFIRM_PATH),
            (MeshLane::Control, "GET", OUTCOME_PATH),
            (MeshLane::Control, "GET", "/_probe"),
            (MeshLane::Control, "GET", "/health"),
            (MeshLane::Control, "GET", "/_peer/sync"),
            (MeshLane::Control, "POST", "/_peer/join"),
            (MeshLane::Control, "DELETE", &cancellation_path),
        ] {
            let request = || {
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap()
            };
            let (right, wrong) = match lane {
                MeshLane::Control => (&control, &data),
                MeshLane::Data => (&data, &control),
            };
            let response = wrong.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            let response = right.clone().oneshot(request()).await.unwrap();
            assert_ne!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
        assert_eq!(cancel.cause(), Some(CancelCause::Consumer));
    }

    #[tokio::test]
    async fn peer_call_rejects_bytes_after_a_zero_length_declaration() {
        let state = state_with_live_peer_route("remote-grid", "http://127.0.0.1:18083");
        let request = add_expected_echo_headers(
            Request::builder()
                .method("POST")
                .uri("/_c2/calls/call?route=remote-grid&method=echo"),
        )
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::from("undeclared"))
        .unwrap();
        let response = build_edge_router(state).oneshot(request).await.unwrap();
        let (status, json) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["code"], 713);
        assert_eq!(json["details"]["dispatch_phase"], "pre_dispatch");
    }

    #[tokio::test]
    async fn local_control_rejects_direct_http_peer_calls_while_public_edge_proxies_them() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = state_with_live_peer_route(
            "remote-grid",
            &format!("http://{}", listener.local_addr().unwrap()),
        );
        let source = Router::new().route("/_probe", get(|| async { StatusCode::OK }));
        let source_task = tokio::spawn(async { axum::serve(listener, source).await.unwrap() });
        let probe_req = || {
            add_expected_echo_headers(
                Request::builder()
                    .method("GET")
                    .uri("/_probe?route=remote-grid"),
            )
            .body(Body::empty())
            .unwrap()
        };
        let local_probe = build_local_router(state.clone())
            .oneshot(probe_req())
            .await
            .unwrap();
        assert_eq!(local_probe.status(), StatusCode::NOT_FOUND);
        let edge_probe = build_edge_router(state).oneshot(probe_req()).await.unwrap();
        assert_eq!(edge_probe.status(), StatusCode::OK);
        source_task.abort();
    }

    #[tokio::test]
    async fn cancellation_endpoint_parses_the_cause_before_marking_a_call() {
        let state = test_state();
        let (token, control) = state.forwarding.register_stream().unwrap();
        let app = build_local_router(state);
        for query in ["?cause=bad", "?cause=consumer&cause=lifecycle", "?cause="] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/_calls/{token}{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(control.cause(), None);
        }
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/_calls/{token}?cause=lifecycle"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(control.cause(), Some(CancelCause::Lifecycle));
    }

    #[tokio::test]
    async fn peer_stream_records_shutdown_before_the_origin_returns_its_token() {
        use c2_http::stream_wire::{self, HttpStreamStatus, HttpStreamTerminal};
        use tokio::sync::{Notify, oneshot};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = state_with_live_peer_route(
            "remote-grid",
            &format!("http://{}", listener.local_addr().unwrap()),
        );
        let entered = Arc::new(Notify::new());
        let release_headers = Arc::new(Notify::new());
        let acknowledged = Arc::new(Notify::new());
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let cancel_tx = parking_lot::Mutex::new(Some(cancel_tx));
        let terminal = stream_wire::encode_terminal(&HttpStreamTerminal {
            status: HttpStreamStatus::Failed,
            complete_items: Some(0),
            error: Some(
                c2_error::C2Error::new(
                    c2_error::ErrorCode::CallCancelled,
                    "relay lifecycle cancellation",
                )
                .with_details([("cause".into(), "relay_shutdown".into())].into()),
            ),
        })
        .unwrap();
        let origin_token = "0123456789abcdef0123456789abcdef";
        let source = Router::new()
            .route(
                CALL_PATH,
                post({
                    let entered = entered.clone();
                    let release_headers = release_headers.clone();
                    let acknowledged = acknowledged.clone();
                    let terminal = terminal.clone();
                    move || {
                        let entered = entered.clone();
                        let release_headers = release_headers.clone();
                        let acknowledged = acknowledged.clone();
                        let terminal = terminal.clone();
                        async move {
                            entered.notify_one();
                            release_headers.notified().await;
                            (
                                [
                                    (header::CONTENT_TYPE.as_str(), stream_wire::MEDIA_TYPE),
                                    ("x-c2-call-token", origin_token),
                                ],
                                Body::from_stream(futures::stream::once(async move {
                                    acknowledged.notified().await;
                                    Ok::<_, Infallible>(Bytes::from(terminal))
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/_calls/{token}",
                delete({
                    let cancel_tx = Arc::new(cancel_tx);
                    move |Path(token): Path<String>, request: Request<Body>| {
                        let acknowledged = acknowledged.clone();
                        let cancel_tx = cancel_tx.clone();
                        async move {
                            let cause = request.uri().query().unwrap_or_default().to_owned();
                            if let Some(cancel_tx) = cancel_tx.lock().take() {
                                let _ = cancel_tx.send((token, cause));
                            }
                            acknowledged.notify_one();
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let source_task = tokio::spawn(async { axum::serve(listener, source).await.unwrap() });
        let app = build_edge_router(state.clone());
        let request = add_expected_echo_headers(
            Request::builder()
                .method("POST")
                .uri("/_c2/calls/call?route=remote-grid&method=echo"),
        )
        .header(header::ACCEPT, stream_wire::MEDIA_TYPE)
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .unwrap();
        let call = tokio::spawn(app.oneshot(request));
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert_eq!(state.forwarding.snapshot().used_operations, 1);
        state.forwarding.close();
        release_headers.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_ne!(response.headers()["x-c2-call-token"], origin_token);
        assert_eq!(state.forwarding.snapshot().used_operations, 1);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), cancel_rx)
                .await
                .unwrap()
                .unwrap(),
            (origin_token.to_owned(), "cause=lifecycle".to_owned()),
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), to_bytes(response.into_body(), 4096))
                .await
                .unwrap()
                .unwrap(),
            terminal,
        );
        tokio::time::timeout(Duration::from_secs(5), state.forwarding.drain())
            .await
            .unwrap();
        assert_eq!(state.forwarding.snapshot().used_operations, 0);
        source_task.abort();
    }

    #[tokio::test]
    async fn truncated_peer_data_yields_failure_on_a_stream_record_boundary() {
        use c2_http::stream_wire::{self, HttpStreamRecordKind};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = state_with_live_peer_route(
            "remote-grid",
            &format!("http://{}", listener.local_addr().unwrap()),
        );
        let item = stream_wire::encode_item_begin(4);
        let mut truncated = item.to_vec();
        truncated.extend_from_slice(&stream_wire::encode_header(
            HttpStreamRecordKind::ItemData,
            4,
        ));
        truncated.extend_from_slice(b"ab");
        let source = Router::new().route(
            CALL_PATH,
            post(move || {
                let truncated = truncated.clone();
                async move {
                    (
                        [
                            (header::CONTENT_TYPE.as_str(), stream_wire::MEDIA_TYPE),
                            ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                        ],
                        truncated,
                    )
                }
            }),
        );
        let source_task = tokio::spawn(async { axum::serve(listener, source).await.unwrap() });
        let request = add_expected_echo_headers(
            Request::builder()
                .method("POST")
                .uri("/_c2/calls/call?route=remote-grid&method=echo"),
        )
        .header(header::ACCEPT, stream_wire::MEDIA_TYPE)
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .unwrap();
        let response = build_edge_router(state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let output = to_bytes(response.into_body(), 4096).await.unwrap();
        let (item_output, failure) = output.split_at(item.len());
        assert_eq!(item_output, item);
        let (header, body) = failure.split_at(stream_wire::RECORD_HEADER_LEN);
        let (kind, len) = stream_wire::decode_header(header.try_into().unwrap()).unwrap();
        assert_eq!(kind, HttpStreamRecordKind::Failure);
        assert_eq!(len, body.len() as u64);
        let error = stream_wire::decode_failure(body).unwrap();
        assert_eq!(error.code, c2_error::ErrorCode::ResourceUnavailable);
        assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
        source_task.abort();
    }

    #[tokio::test]
    async fn topic_anchor_isolates_existing_readers_when_source_refuses_its_token() {
        use c2_error::ErrorCode;
        use c2_http::topic_wire::{self, RecordKind};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let token = "0".repeat(32);
        let cancelled = CancellationToken::new();
        let source = Router::new()
            .route(
                TOPIC_SUBSCRIBE_PATH,
                post({
                    let cancelled = cancelled.clone();
                    let token = token.clone();
                    move || {
                        let cancelled = cancelled.clone();
                        let token = token.clone();
                        async move {
                            let stream = futures::stream::iter([Ok::<_, Infallible>(Bytes::from(
                                topic_wire::ready(1).unwrap(),
                            ))])
                            .chain(futures::stream::once(async move {
                                cancelled.cancelled().await;
                                Ok(Bytes::from(topic_wire::terminal(&topic_wire::Terminal {
                                    status: topic_wire::Status::Failed,
                                    complete_items: 0,
                                    error: c2_error::C2Error::new(
                                        ErrorCode::CallCancelled,
                                        "source received DELETE",
                                    ),
                                })))
                            }));
                            Response::builder()
                                .header(header::CONTENT_TYPE, topic_wire::MEDIA_TYPE)
                                .header("x-c2-topic-admission-required", "1")
                                .header("x-c2-topic-head-seq", "0")
                                .header("x-c2-topic-registration", "a".repeat(64))
                                .header("x-c2-call-token", token)
                                .body(Body::from_stream(stream))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                TOPIC_CONFIRM_PATH,
                post(move |headers: HeaderMap| {
                    let token = token.clone();
                    async move {
                        assert_eq!(headers["x-c2-topic-upstream-token"], token);
                        assert_eq!(headers["x-c2-meta-credential"], "late");
                        topic_error_response(super::super::topic_hub::closed_confirmation())
                    }
                }),
            )
            .route(
                "/_calls/{token}",
                delete({
                    let cancelled = cancelled.clone();
                    move || {
                        let cancelled = cancelled.clone();
                        async move {
                            cancelled.cancel();
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let source = tokio::spawn(async move { axum::serve(listener, source).await.unwrap() });
        let state = state_with_live_peer_route("remote-grid", &url);
        let subscribe = |credential: &str| {
            add_expected_echo_headers(
                Request::builder()
                    .method("POST")
                    .uri("/_c2/topics/subscribe?route=remote-grid&topic=state"),
            )
            .header(header::ACCEPT, topic_wire::MEDIA_TYPE)
            .header("x-c2-topic-start", "latest")
            .header("x-c2-topic-on-lag", "skip")
            .header("x-c2-meta-credential", credential)
            .body(Body::empty())
            .unwrap()
        };
        let first = build_local_router(state.clone())
            .oneshot(subscribe("first"))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let mut items = first.into_body().into_data_stream();
        assert_eq!(
            items.next().await.unwrap().unwrap(),
            topic_wire::ready(1).unwrap()
        );
        assert!(!cancelled.is_cancelled());

        let (status, refused) = response_json(
            build_local_router(state)
                .oneshot(subscribe("late"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused["code"], 707);
        let terminal = tokio::time::timeout(Duration::from_secs(5), items.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (header, payload) = terminal.split_at(topic_wire::RECORD_HEADER_LEN);
        assert_eq!(
            topic_wire::decode_header(header.try_into().unwrap())
                .unwrap()
                .0,
            RecordKind::Terminal
        );
        assert_eq!(
            topic_wire::decode_terminal(payload).unwrap().error.code,
            ErrorCode::ResourceClosed
        );
        tokio::time::timeout(Duration::from_secs(5), cancelled.cancelled())
            .await
            .unwrap();
        source.abort();
    }

    #[tokio::test]
    async fn origin_only_topic_request_for_a_remote_route_is_refused_pre_dispatch() {
        let state = state_with_live_peer_route("remote-grid", "http://127.0.0.1:18083");
        let topic = build_local_router(state.clone())
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/topics/subscribe?route=remote-grid&topic=state"),
                )
                .header("accept", c2_http::topic_wire::MEDIA_TYPE)
                .header("x-c2-topic-start", "latest")
                .header("x-c2-topic-on-lag", "skip")
                .header("x-c2-relay-origin-only", "1")
                .header("content-length", "0")
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let (status, json) = response_json(topic).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(json["code"], 702);
        assert_eq!(json["details"]["dispatch_phase"], "pre_dispatch");
        assert!(
            json["message"]
                .as_str()
                .is_some_and(|message| message.contains("local route")),
            "the refusal must name loop prevention: {json}"
        );
        // An invalid origin header value is a plain protocol violation.
        let topic = build_local_router(state)
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/topics/subscribe?route=remote-grid&topic=state"),
                )
                .header("accept", c2_http::topic_wire::MEDIA_TYPE)
                .header("x-c2-topic-start", "latest")
                .header("x-c2-topic-on-lag", "skip")
                .header("x-c2-relay-origin-only", "2")
                .header("content-length", "0")
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let (status, json) = response_json(topic).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["code"], 713);
    }

    #[tokio::test]
    async fn topic_requests_return_canonical_metadata_validation_errors() {
        let state = test_state();
        for path in [
            "/_c2/topics/subscribe?route=missing&topic=state",
            "/_c2/topics/confirm?route=missing&topic=state",
        ] {
            let request = add_expected_echo_headers(Request::builder().method("POST").uri(path))
                .header("accept", c2_http::topic_wire::MEDIA_TYPE)
                .header("x-c2-topic-start", "latest")
                .header("x-c2-topic-on-lag", "skip")
                .header("x-c2-relay-origin-only", "1")
                .header("x-c2-meta-credential", "first")
                .header("x-c2-meta-credential", "second")
                .header("content-length", "0")
                .body(Body::empty())
                .unwrap();
            let response = build_local_router(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            let (status, json) = response_json(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(json["code"], 713);
            assert_eq!(json["details"]["stage"], "call_metadata_validation");
            assert_eq!(json["details"]["dispatch_phase"], "pre_dispatch");
        }
    }

    #[tokio::test]
    async fn confirmation_rejects_unknown_scopes_and_duplicate_origin_headers() {
        let fingerprint =
            super::super::topic_remote::registration_fingerprint("srv-a-inst", "uid-a");
        let state = state_with_live_peer_route("remote-grid", "http://127.0.0.1:18083");
        state.with_route_table_mut(|table| {
            assert!(table.register_route(RouteEntry {
                name: "local-grid".into(),
                relay_id: "test-relay".into(),
                address: crate::relay::types::PeerAddress::http("http://127.0.0.1:18084"),
                server_id: Some("srv-a".into()),
                server_instance_id: Some("srv-a-inst".into()),
                ipc_address: Some("ipc://srv-a".into()),
                crm_ns: "test.echo".into(),
                crm_name: "Echo".into(),
                crm_ver: "0.1.0".into(),
                abi_hash: TEST_ABI_HASH.into(),
                signature_hash: TEST_SIGNATURE_HASH.into(),
                max_payload_size: 1024,
                route_uid: Some("uid-a".into()),
                locality: Locality::Local,
                registered_at: 1.0,
            }))
        });
        let request = |route: &str, registration: &str, origin_headers: &[&str]| {
            let mut request = add_expected_echo_headers(
                Request::builder()
                    .method("POST")
                    .uri(format!("/_c2/topics/confirm?route={route}&topic=state")),
            )
            .header("x-c2-expected-registration", registration)
            .header("x-c2-topic-upstream-token", "0".repeat(32))
            .header("content-length", "0");
            for &origin in origin_headers {
                request = request.header("x-c2-relay-origin-only", origin);
            }
            request.body(Body::empty()).unwrap()
        };
        for (route, registration, expected_status, code) in [
            (
                "remote-grid",
                fingerprint.as_str(),
                StatusCode::BAD_GATEWAY,
                702,
            ),
            (
                "gone-grid",
                fingerprint.as_str(),
                StatusCode::SERVICE_UNAVAILABLE,
                707,
            ),
            (
                "local-grid",
                &"0".repeat(64),
                StatusCode::SERVICE_UNAVAILABLE,
                707,
            ),
            (
                "local-grid",
                fingerprint.as_str(),
                StatusCode::SERVICE_UNAVAILABLE,
                707,
            ),
        ] {
            let response = build_local_router(state.clone())
                .oneshot(request(route, registration, &["1"]))
                .await
                .unwrap();
            let (status, json) = response_json(response).await;
            assert_eq!(status, expected_status);
            assert_eq!(json["code"], code);
            assert_eq!(json["details"]["dispatch_phase"], "pre_dispatch");
        }
        for origin in [&[][..], &["1", "1"][..]] {
            let response = build_local_router(state.clone())
                .oneshot(request("local-grid", &fingerprint, origin))
                .await
                .unwrap();
            let (status, json) = response_json(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(json["code"], 713);
        }

        let _permits = state
            .outcome_queries
            .try_acquire_many(
                state
                    .outcome_queries
                    .available_permits()
                    .try_into()
                    .unwrap(),
            )
            .unwrap();
        let response = build_local_router(state.clone())
            .oneshot(request("local-grid", &fingerprint, &["1"]))
            .await
            .unwrap();
        let (status, json) = response_json(response).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["code"], 707);
    }

    #[tokio::test]
    async fn probe_known_removed_upstream_route_removes_stale_local_route() {
        let state = test_state();
        let owner_address = format!(
            "ipc://relay_probe_removed_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let owner_server = start_live_server(&owner_address, "server-grid").await;

        // Capture the live route identity before removal. The server
        // The directory UID is used only to register the route with the relay.
        // Its later removal is reported publicly by route name.
        let mut attested = c2_ipc::IpcClient::new(&owner_address).unwrap();
        attested
            .connect()
            .await
            .expect("attestation client connects");
        let contract = attested
            .route_contract("grid")
            .expect("server exports grid");
        let table = attested
            .attest_route_for_registration(&contract)
            .await
            .unwrap();
        let route_uid = table.route_uid.clone();
        let max_payload_size = table.max_payload_size;
        attested.close().await;

        assert!(owner_server.unregister_route("grid").await);

        // An explicit unregister leaves a tombstone, so the authoritative
        // lookup answers known-removed (410), not never-found (404). The
        // local route is committed after the removal so the data-plane
        // acquisition deterministically observes the tombstone.
        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            owner_address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            max_payload_size,
            route_uid.clone(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected registration result for known-removed stale route"),
        }

        let (status, body) = get_probe_response(state.clone(), "grid").await;
        assert_eq!(status, StatusCode::GONE);
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], 708);
        assert_eq!(body["name"], "ResourceRemoved");
        assert_eq!(body["message"], "route removed: grid");
        assert_eq!(body["details"]["route"], "grid");
        assert!(body["details"].get("route_uid").is_none());
        assert!(
            state.local_route("grid").is_none(),
            "known-removed upstream route is semantic withdrawal evidence"
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "Echo", "0.1.0").await,
            StatusCode::NOT_FOUND
        );

        shutdown_live_server(&owner_server).await;
    }

    #[tokio::test]
    async fn probe_reconnect_rejects_same_route_name_with_different_server_instance_id() {
        let state = test_state();
        let address = format!(
            "ipc://relay_probe_wrong_instance_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let new_server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-restarted",
            &[(
                "grid",
                "test.echo",
                "Echo",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        wait_for_local_route_removed(&state, "grid").await;
        assert_eq!(
            get_probe(state.clone(), "grid").await,
            StatusCode::NOT_FOUND
        );
        assert!(state.local_route("grid").is_none());

        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn probe_reconnect_rejects_same_route_name_with_different_crm_tag() {
        let state = test_state();
        let address = format!(
            "ipc://relay_probe_wrong_crm_tag_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let new_server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[(
                "grid",
                "test.other",
                "OtherEcho",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;

        wait_for_local_route_removed(&state, "grid").await;
        assert_eq!(
            get_probe(state.clone(), "grid").await,
            StatusCode::NOT_FOUND
        );
        assert!(state.local_route("grid").is_none());

        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn call_known_removed_upstream_route_removes_stale_local_route() {
        let state = test_state();
        let owner_address = format!(
            "ipc://relay_call_removed_route_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let owner_server = start_live_server(&owner_address, "server-grid").await;

        let mut attested = c2_ipc::IpcClient::new(&owner_address).unwrap();
        attested
            .connect()
            .await
            .expect("attestation client connects");
        let contract = attested
            .route_contract("grid")
            .expect("server exports grid");
        let table = attested
            .attest_route_for_registration(&contract)
            .await
            .unwrap();
        let route_uid = table.route_uid.clone();
        let max_payload_size = table.max_payload_size;
        attested.close().await;

        assert!(owner_server.unregister_route("grid").await);

        // The explicit unregister leaves a tombstone, so the call acquisition
        // fails pre-dispatch with known-removed evidence and withdraws the
        // stale local route. Committing the local route after the removal
        // keeps the fixture independent of control-watch timing.
        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            owner_address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            max_payload_size,
            route_uid.clone(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected registration result for known-removed stale route"),
        }

        // The canonical ResourceRemoved envelope is also the no-dispatch
        // proof: a dispatched call would have returned 200 with the echo body.
        let (status, body) = post_call_response(state.clone(), "grid", "ping").await;
        assert_eq!(status, StatusCode::GONE);
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], 708);
        assert_eq!(body["name"], "ResourceRemoved");
        assert_eq!(body["message"], "route removed: grid");
        assert_eq!(body["details"]["route"], "grid");
        assert!(body["details"].get("route_uid").is_none());
        assert!(
            state.local_route("grid").is_none(),
            "known-removed upstream route is semantic withdrawal evidence"
        );
        assert_eq!(
            get_resolve_with_crm_tag(state.clone(), "grid", "test.echo", "Echo", "0.1.0").await,
            StatusCode::NOT_FOUND
        );

        shutdown_live_server(&owner_server).await;
    }

    #[tokio::test]
    async fn register_rejects_different_address_when_idle_evicted_owner_is_alive() {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_old_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let new_address = format!(
            "ipc://relay_new_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = start_live_server(&old_address, "server-old").await;
        let new_server = start_live_server(&new_address, "server-new").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");

        assert_eq!(
            post_register(state.clone(), "grid", "server-new", &new_address).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            state.get_address("grid").as_deref(),
            Some(old_address.as_str())
        );

        shutdown_live_server(&old_server).await;
        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn register_allows_different_address_when_idle_evicted_owner_is_dead() {
        let state = test_state();
        let old_address = format!(
            "ipc://relay_dead_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let new_address = format!(
            "ipc://relay_replacement_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let old_server = start_live_server(&old_address, "server-old").await;
        let new_server = start_live_server(&new_address, "server-new").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-old", &old_address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");
        shutdown_live_server(&old_server).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-new", &new_address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            state.get_address("grid").as_deref(),
            Some(new_address.as_str())
        );

        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn concurrent_calls_after_idle_eviction_do_not_report_unreachable() {
        let state = test_state();
        let address = format!(
            "ipc://relay_concurrent_reconnect_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        state.evict_connection("grid");

        let app = build_local_router(state.clone());
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let app = app.clone();
            tasks.push(tokio::spawn(async move {
                let response = app
                    .oneshot(
                        add_expected_echo_headers(
                            Request::builder()
                                .method("POST")
                                .uri("/_c2/calls/call?route=grid&method=ping")
                                .header("content-type", "application/octet-stream"),
                        )
                        .body(Body::from(Vec::new()))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                response.status()
            }));
        }

        let mut statuses = Vec::new();
        for task in tasks {
            statuses.push(task.await.unwrap());
        }

        assert!(
            statuses.iter().all(|status| *status == StatusCode::OK),
            "all concurrent requests should succeed after one task reconnects, got {statuses:?}"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_late_route_survives_existing_endpoint_and_idle_eviction() {
        let state = test_state();
        let address = format!(
            "ipc://relay_late_route_idle_reconnect_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_routes(&address, "server-grid", &["manager"]).await;

        assert_eq!(
            post_register(state.clone(), "manager", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post_call(state.clone(), "manager", "ping").await,
            StatusCode::OK
        );

        register_echo_route(&server, "builder").await;
        assert_eq!(
            post_register(state.clone(), "builder", "server-grid", &address).await,
            StatusCode::CREATED
        );

        assert_eq!(
            post_call(state.clone(), "builder", "ping").await,
            StatusCode::OK,
            "existing endpoint connection must authoritative-acquire routes registered after handshake"
        );

        state.evict_connection("builder");
        assert_eq!(
            post_call(state.clone(), "builder", "ping").await,
            StatusCode::OK,
            "idle-evicted endpoint must reconnect and keep late route usable"
        );
        assert!(state.local_route("manager").is_some());
        assert!(state.local_route("builder").is_some());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_upstream_stale_snapshot_acquires_current_route_by_name() {
        let state = test_state_for_client();
        let address = format!(
            "ipc://relay_upstream_live_route_refresh_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server_with_routes(&address, "server-grid", &["manager"]).await;

        let mut stale_client = state
            .clients
            .manage(|| c2_ipc::IpcClient::new(&address))
            .expect("stale snapshot client admission");
        stale_client.connect().await.expect("stale client connects");
        assert!(stale_client.has_route("manager"));
        assert!(!stale_client.has_route("builder"));

        match test_commit_registration!(
            &state,
            "builder".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            ServerIpcConfig::default().max_payload_size,
            "builder-server-grid-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            RegisterCommitResult::SameOwner { .. } => panic!("unexpected same-owner result"),
            RegisterCommitResult::Duplicate { existing_address }
            | RegisterCommitResult::ConflictingOwner { existing_address } => {
                panic!("unexpected duplicate route at {existing_address}")
            }
            RegisterCommitResult::PeerRouteHeld { registrations } => {
                panic!("unexpected peer-held name: {registrations}")
            }
            RegisterCommitResult::Invalid { reason } => {
                panic!("unexpected invalid route in test: {reason}")
            }
        }
        state.reconnect("builder", stale_client.into_shared());
        register_echo_route(&server, "builder").await;

        let app = build_local_router(state.clone());
        let response = app
            .oneshot(
                add_expected_echo_headers(
                    Request::builder()
                        .method("POST")
                        .uri("/_c2/calls/call?route=builder&method=ping")
                        .header("content-type", "application/octet-stream"),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"echo");
        assert!(state.local_route("builder").is_some());

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_upstream_watch_removes_local_route_without_data_plane_call() {
        let state = test_state_for_client();
        let address = format!(
            "ipc://relay_upstream_watch_remove_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert!(state.local_route("grid").is_some());

        assert!(server.unregister_route("grid").await);

        wait_for_local_route_removed(&state, "grid").await;

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn relay_watch_unavailability_refuses_calls_before_dispatch() {
        #[cfg(unix)]
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let context = c2_config::LocalEndpointContext::with_unix_root(root.path()).unwrap();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = Arc::new(RelayState::new_with_context(
            Arc::new(crate::relay::RelayConfig::default()),
            Arc::new(NoopDisseminator),
            context.clone(),
        ));
        let address = format!(
            "ipc://relay_watch_unavailable_cached_probe_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let endpoint = context.endpoint(&address).unwrap();
        let server = Arc::new(
            Server::new_with_identity_and_endpoint(
                endpoint.clone(),
                ServerIpcConfig::default(),
                ServerIdentity {
                    server_id: "server-grid".into(),
                    server_instance_id: "server-grid-instance".into(),
                },
            )
            .unwrap(),
        );
        register_echo_route(&server, "grid").await;
        let running = server.clone();
        tokio::spawn(async move { running.run().await.unwrap() });
        server
            .wait_until_responsive(Duration::from_secs(2))
            .await
            .unwrap();

        let mut attested = c2_ipc::IpcClient::with_endpoint(endpoint.clone()).unwrap();
        attested
            .connect()
            .await
            .expect("attestation client connects");
        let contract = attested
            .route_contract("grid")
            .expect("server exports grid");
        let table = attested
            .attest_route_for_registration(&contract)
            .await
            .unwrap();
        attested.close().await;

        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.into(),
            TEST_SIGNATURE_HASH.into(),
            table.max_payload_size,
            table.route_uid.clone(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            RegisterCommitResult::SameOwner { .. } => panic!("unexpected same-owner result"),
            RegisterCommitResult::Duplicate { existing_address }
            | RegisterCommitResult::ConflictingOwner { existing_address } => {
                panic!("unexpected duplicate route at {existing_address}")
            }
            RegisterCommitResult::PeerRouteHeld { registrations } => {
                panic!("unexpected peer-held name: {registrations}")
            }
            RegisterCommitResult::Invalid { reason } => {
                panic!("unexpected invalid route in test: {reason}")
            }
        }

        let mut stale_data_client = state
            .clients
            .manage(|| c2_ipc::IpcClient::with_endpoint(endpoint))
            .expect("stale data client admission");
        stale_data_client
            .connect()
            .await
            .expect("stale data-plane client connects");
        stale_data_client.close().await;
        let stale_data_client = stale_data_client.into_shared();
        state.reconnect("grid", stale_data_client.clone());

        let route = state.local_route("grid").expect("relay route registered");
        let key = crate::relay::upstream_control::owner_key_for_route(&route)
            .expect("local route has owner key");
        state.mark_upstream_control_watch_unavailable(&key, "watch stream closed");

        let (status, body) = get_probe_response(state.clone(), "grid").await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let probe: c2_error::C2ErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            probe.code,
            c2_error::ErrorCode::RouteWatchUnavailable as u16
        );
        assert!(!probe.details.contains_key("dispatch_phase"));

        for accept in ["application/octet-stream", c2_http::stream_wire::MEDIA_TYPE] {
            // The preceding refusal evicted the closed carrier.
            state.reconnect("grid", stale_data_client.clone());
            let response = build_local_router(state.clone())
                .oneshot(
                    add_expected_echo_headers(
                        Request::builder()
                            .method("POST")
                            .uri("/_c2/calls/call?route=grid&method=ping")
                            .header(header::ACCEPT, accept)
                            .header(header::CONTENT_TYPE, "application/octet-stream"),
                    )
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let refusal: c2_error::C2ErrorEnvelope = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                refusal.code,
                c2_error::ErrorCode::RouteWatchUnavailable as u16
            );
            assert_eq!(refusal.details["dispatch_phase"], "pre_dispatch");
        }
        assert!(
            state.local_route("grid").is_some(),
            "watch unavailability alone must not withdraw the route"
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn concurrent_register_different_addresses_keeps_single_owner() {
        let state = test_state();
        let first_address = format!(
            "ipc://relay_race_first_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let second_address = format!(
            "ipc://relay_race_second_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let first_server = start_live_server(&first_address, "server-first").await;
        let second_server = start_live_server(&second_address, "server-second").await;

        let first = {
            let state = state.clone();
            let first_address = first_address.clone();
            tokio::spawn(async move {
                post_register(state, "grid", "server-first", &first_address).await
            })
        };
        let second = {
            let state = state.clone();
            let second_address = second_address.clone();
            tokio::spawn(async move {
                post_register(state, "grid", "server-second", &second_address).await
            })
        };

        let statuses = vec![first.await.unwrap(), second.await.unwrap()];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::CREATED)
                .count(),
            1,
            "exactly one registration should create the route, got {statuses:?}"
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::CONFLICT)
                .count(),
            1,
            "exactly one registration should be rejected as duplicate, got {statuses:?}"
        );

        let final_address = state.get_address("grid").expect("route should exist");
        assert!(
            final_address == first_address || final_address == second_address,
            "final route owner should be one of the racing addresses, got {final_address}"
        );

        shutdown_live_server(&first_server).await;
        shutdown_live_server(&second_server).await;
    }

    #[tokio::test]
    async fn unregister_rejects_wrong_server_id_without_removing_route() {
        let state = test_state();
        let address = format!(
            "ipc://relay_unregister_owner_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );

        assert_eq!(
            post_unregister(state.clone(), "grid", "server-other").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(state.get_address("grid").as_deref(), Some(address.as_str()));

        assert_eq!(
            post_unregister(state.clone(), "grid", "server-grid").await,
            StatusCode::OK
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn unregister_is_idempotent_after_success_for_same_server_id() {
        let state = test_state();
        let address = format!(
            "ipc://relay_unregister_idempotent_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post_unregister(state.clone(), "grid", "server-grid").await,
            StatusCode::OK
        );
        assert_eq!(
            post_unregister(state.clone(), "grid", "server-grid").await,
            StatusCode::OK
        );

        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn unregister_tombstone_does_not_authorize_different_server_id() {
        let state = test_state();
        let address = format!(
            "ipc://relay_unregister_wrong_idempotent_{}_{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-grid").await;

        assert_eq!(
            post_register(state.clone(), "grid", "server-grid", &address).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post_unregister(state.clone(), "grid", "server-grid").await,
            StatusCode::OK
        );
        assert_eq!(
            post_unregister(state.clone(), "grid", "server-other").await,
            StatusCode::NOT_FOUND
        );

        shutdown_live_server(&server).await;
    }

    fn unique_suffix() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
    async fn post_registration_withdrawal(
        state: Arc<RelayState>,
        scope: &c2_http::client::RelayRegistrationScope,
    ) -> StatusCode {
        let response = build_local_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_unregister")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(scope).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        status
    }

    fn captured_scope(
        entry: &crate::relay::types::RouteEntry,
    ) -> c2_http::client::RelayRegistrationScope {
        c2_http::client::RelayRegistrationScope {
            name: entry.name.clone(),
            server_id: entry.server_id.clone().unwrap(),
            server_instance_id: entry.server_instance_id.clone().unwrap(),
            route_uid: entry.route_uid.clone().expect("local UID"),
        }
    }

    #[tokio::test]
    async fn captured_registration_withdrawal_cannot_remove_new_uid_in_same_server_instance() {
        let state = test_state();
        let address = format!(
            "ipc://scope-withdraw-{}-{}",
            std::process::id(),
            unique_suffix()
        );
        let server = start_live_server(&address, "server-scope").await;
        assert_eq!(
            post_register(state.clone(), "grid", "server-scope", &address).await,
            StatusCode::CREATED
        );
        let old = captured_scope(&state.route_table_write().local_route("grid").unwrap());
        assert!(server.unregister_route("grid").await);
        crate::relay::test_support::register_echo_route(&server, "grid").await;
        assert!(matches!(
            post_register(state.clone(), "grid", "server-scope", &address).await,
            StatusCode::CREATED | StatusCode::OK
        ));
        let new = captured_scope(&state.route_table_write().local_route("grid").unwrap());
        assert_eq!(old.server_instance_id, new.server_instance_id);
        assert_ne!(old.route_uid, new.route_uid);
        assert_eq!(
            post_registration_withdrawal(state.clone(), &old).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            state
                .route_table_write()
                .local_route("grid")
                .unwrap()
                .route_uid,
            Some(new.route_uid.clone())
        );
        let mut wrong_instance = new.clone();
        wrong_instance.server_instance_id.push_str("-old");
        assert_eq!(
            post_registration_withdrawal(state.clone(), &wrong_instance).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            post_registration_withdrawal(state.clone(), &new).await,
            StatusCode::OK
        );
        assert_eq!(
            post_registration_withdrawal(state.clone(), &new).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            post_registration_withdrawal(state.clone(), &old).await,
            StatusCode::NOT_FOUND
        );
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn ordinary_registration_withdrawal_refuses_name_only_body() {
        let response = build_local_router(test_state())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_unregister")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"grid","server_id":"server-grid"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[cfg(test)]
mod forwarding_admission_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct BodyDrop(Arc<AtomicBool>);

    impl Drop for BodyDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn assert_capacity_response(response: Response) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["code"], 717);
        assert_eq!(error["details"]["stage"], "call_execution_admission");
        assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
        assert_eq!(error["message"], "relay forwarding capacity exceeded");
    }

    #[tokio::test]
    async fn rejected_body_expect_and_unknown_length_are_never_polled() {
        for (expect, length) in [(true, Some(4)), (false, None)] {
            let body = Body::from_stream(futures::stream::once(async {
                panic!("ineligible rejected body must not be polled");
                #[allow(unreachable_code)]
                Ok::<Bytes, std::io::Error>(Bytes::new())
            }));
            let response = finish_early_rejection(
                expect,
                length,
                body,
                forwarding_capacity_response("grid", "original refusal"),
            )
            .await;
            assert_capacity_response(response).await;
        }
    }

    #[tokio::test]
    async fn rejected_body_excess_short_and_source_fault_preserve_error() {
        for ending in ["excess", "fault", "short"] {
            let polls = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let owner = BodyDrop(dropped.clone());
            let observed = polls.clone();
            let body = Body::from_stream(futures::stream::poll_fn(move |_| {
                let _keep_owner = &owner;
                let poll = observed.fetch_add(1, Ordering::SeqCst);
                let item = match poll {
                    0 => Some(Ok(Bytes::from_static(b"abc"))),
                    1 if ending == "fault" => Some(Err(std::io::Error::other("body source fault"))),
                    1 if ending == "short" => None,
                    1 => Some(Ok(Bytes::from_static(b"de"))),
                    _ => panic!("must stop at the first fault or byte-bound violation"),
                };
                std::task::Poll::Ready(item)
            }));
            let response = finish_early_rejection(
                false,
                Some(4),
                body,
                (StatusCode::NOT_FOUND, "original refusal").into_response(),
            )
            .await;
            assert_eq!(polls.load(Ordering::SeqCst), 2);
            assert!(dropped.load(Ordering::SeqCst));
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
                "original refusal"
            );
        }
    }

    #[tokio::test]
    async fn rejected_body_pending_and_ready_empty_streams_have_total_deadline() {
        for always_ready in [false, true] {
            let dropped = Arc::new(AtomicBool::new(false));
            let owner = BodyDrop(dropped.clone());
            let body = Body::from_stream(futures::stream::poll_fn(move |_| {
                let _keep_owner = &owner;
                if always_ready {
                    std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(Bytes::new())))
                } else {
                    std::task::Poll::Pending
                }
            }));
            let response = tokio::time::timeout(
                REJECTED_BODY_DRAIN_TIMEOUT + Duration::from_secs(1),
                finish_early_rejection(
                    false,
                    Some(4),
                    body,
                    forwarding_capacity_response("grid", "original refusal"),
                ),
            )
            .await
            .expect("rejected transport cleanup must terminate");
            assert!(dropped.load(Ordering::SeqCst));
            assert_capacity_response(response).await;
        }
    }

    #[tokio::test]
    async fn rejected_body_cleanup_cancellation_drops_owner_without_background_task() {
        let dropped = Arc::new(AtomicBool::new(false));
        let owner = BodyDrop(dropped.clone());
        let body = Body::from_stream(futures::stream::poll_fn(move |_| {
            let _keep_owner = &owner;
            std::task::Poll::Pending::<Option<Result<Bytes, std::io::Error>>>
        }));
        let mut cleanup = Box::pin(finish_early_rejection(
            false,
            Some(4),
            body,
            forwarding_capacity_response("grid", "original refusal"),
        ));
        assert!(futures::poll!(&mut cleanup).is_pending());
        assert!(!dropped.load(Ordering::SeqCst));
        drop(cleanup);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn unknown_length_growth_above_b_rejects_and_refunds() {
        let budget = crate::test_support::memory_only_budget(5);
        let cancelled = CancellationToken::new();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"def")),
        ]));
        let response = read_unknown_length_body(
            "grid",
            body,
            100,
            &budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        )
        .await
        .err()
        .expect("growth must reject")
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(error["details"]["dispatch_phase"], "pre_dispatch");
        assert_eq!(budget.snapshot().memory.peak_bytes, 5);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn unknown_length_growth_can_reuse_unused_sending_capacity() {
        let budget = crate::test_support::memory_only_budget(1024);
        let cancelled = CancellationToken::new();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from(vec![1; 100])),
            Ok(Bytes::from(vec![2; 100])),
        ]));
        let prepared = read_unknown_length_body(
            "grid",
            body,
            1000,
            &budget,
            &cancelled,
            1024,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(prepared.len(), 200);
        assert!(prepared.upload.bytes() > 0);
        assert!(prepared.download.bytes() > 0);
        assert!(budget.snapshot().memory.peak_bytes <= 1024);
        assert_eq!(budget.snapshot().memory.rejected_allocations, 0);
        drop(prepared);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn unknown_length_two_chunks_admit_at_input_plus_two_window_minima() {
        let budget = crate::test_support::memory_only_budget(4);
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"a")),
            Ok(Bytes::from_static(b"b")),
        ]));
        let prepared = read_unknown_length_body(
            "grid",
            body,
            2,
            &budget,
            &CancellationToken::new(),
            2,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        )
        .await
        .expect("unknown length must admit the same two bytes")
        .expect("body read was not cancelled");
        assert_eq!(prepared.len(), 2);
        assert_eq!(prepared.upload.bytes(), 1);
        assert_eq!(prepared.download.bytes(), 1);
        assert_eq!(budget.snapshot().memory.used_bytes, 4);
        drop(prepared);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn unknown_length_source_fault_stays_body_error_and_refunds_owner() {
        let budget = crate::test_support::memory_only_budget(1024);
        let cancelled = CancellationToken::new();
        let body = Body::from_stream(futures::stream::iter([
            Ok(Bytes::from_static(b"abc")),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "real source failure",
            )),
        ]));
        let response = read_unknown_length_body(
            "grid",
            body,
            100,
            &budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        )
        .await
        .err()
        .expect("source fault must reject")
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        // Three retained input bytes and one byte per forwarding window.
        assert_eq!(budget.snapshot().memory.peak_bytes, 5);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        let error: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(error["error"], "RequestBodyReadError");
        drop(response);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn unknown_length_segments_fit_input_and_sending_budget() {
        let budget = crate::test_support::memory_only_budget(7);
        let cancelled = CancellationToken::new();
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::new()),
            Ok(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"de")),
        ]));
        let input = tokio::time::timeout(
            Duration::from_secs(1),
            read_unknown_length_body(
                "grid",
                body,
                5,
                &budget,
                &cancelled,
                1,
                crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
            ),
        )
        .await
        .expect("segments must not wait for a second full-size allocation")
        .unwrap()
        .unwrap();
        assert_eq!(input.len(), 5);
        let segments = input.into_segments();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].as_ref(), b"abc");
        assert_eq!(segments[1].as_ref(), b"de");
        assert_eq!(budget.snapshot().memory.peak_bytes, 7);
        assert_eq!(budget.snapshot().memory.used_bytes, 5);
        drop(segments);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);

        let error_budget = crate::test_support::memory_only_budget(1024);
        let response = read_unknown_length_body(
            "grid",
            Body::from("abcdef"),
            5,
            &error_budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        )
        .await
        .err()
        .expect("payload limit must reject")
        .into_response();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        drop(response);
        assert_eq!(error_budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn unknown_length_first_segment_wait_cancels_without_dispatch() {
        let budget = crate::test_support::memory_only_budget(5);
        let held = budget.try_reserve_memory(5).unwrap();
        let cancelled = CancellationToken::new();
        let mut read = Box::pin(read_unknown_length_body(
            "grid",
            Body::from("abc"),
            5,
            &budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        ));
        assert!(futures::poll!(&mut read).is_pending());
        assert_eq!(budget.snapshot().memory.used_bytes, 5);
        cancelled.cancel();
        assert!(read.await.unwrap().is_none());
        assert_eq!(budget.snapshot().memory.used_bytes, 5);
        assert_eq!(budget.snapshot().memory.rejected_allocations, 0);
        drop(held);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn concurrent_partial_unknown_uploads_do_not_wait_on_each_others_growth() {
        let budget = crate::test_support::memory_only_budget(10);
        let cancelled = CancellationToken::new();
        let (resume_a, paused_a) = tokio::sync::oneshot::channel::<()>();
        let (resume_b, paused_b) = tokio::sync::oneshot::channel::<()>();
        let body_a = Body::from_stream(
            futures::stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"abc")) })
                .chain(futures::stream::once(async move {
                    paused_a.await.unwrap();
                    Ok(Bytes::from_static(b"d"))
                })),
        );
        let body_b = Body::from_stream(
            futures::stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"abc")) })
                .chain(futures::stream::once(async move {
                    paused_b.await.unwrap();
                    Ok(Bytes::from_static(b"d"))
                })),
        );
        let mut read_a = Box::pin(read_unknown_length_body(
            "grid",
            body_a,
            6,
            &budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        ));
        let mut read_b = Box::pin(read_unknown_length_body(
            "grid",
            body_b,
            6,
            &budget,
            &cancelled,
            1,
            crate::relay::DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
        ));
        assert!(futures::poll!(&mut read_a).is_pending());
        assert!(futures::poll!(&mut read_b).is_pending());
        assert_eq!(budget.snapshot().memory.used_bytes, 10);

        resume_a.send(()).unwrap();
        let rejected = tokio::time::timeout(Duration::from_secs(1), &mut read_a)
            .await
            .expect("later segment must reject immediately when both partials fill B")
            .err()
            .expect("later segment must reject")
            .into_response();
        assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(budget.snapshot().memory.used_bytes, 5);

        resume_b.send(()).unwrap();
        let accepted = read_b.await.unwrap().unwrap();
        assert_eq!(accepted.len(), 4);
        assert_eq!(budget.snapshot().memory.used_bytes, 6);
        drop(accepted);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn empty_chunks_are_not_request_body_progress() {
        let body = Body::from_stream(futures::stream::repeat_with(|| {
            Ok::<_, io::Error>(Bytes::new())
        }));
        let mut stream = Box::pin(known_length_body_stream(
            body,
            1,
            Some(Duration::from_millis(100)),
        ));
        let result = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap();
        assert_eq!(result.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn known_length_stream_stops_at_final_byte_and_rejects_overrun() {
        for (length, final_size) in [(5, Some(2)), (4, None)] {
            let body = Body::from_stream(
                futures::stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(b"abc")),
                    Ok(Bytes::from_static(b"de")),
                ])
                .chain(futures::stream::pending()),
            );
            let mut stream = Box::pin(known_length_body_stream(
                body,
                length,
                Some(Duration::from_millis(150)),
            ));
            assert_eq!(stream.next().await.unwrap().unwrap(), "abc");
            let next = stream.next().await.unwrap();
            if let Some(size) = final_size {
                assert_eq!(next.unwrap().len(), size);
                assert!(stream.next().await.is_none());
            } else {
                assert!(
                    next.unwrap_err()
                        .to_string()
                        .contains("exceeds Content-Length")
                );
            }
        }
    }

    #[tokio::test]
    async fn control_json_keeps_code_and_phase_when_details_exceed_the_limit() {
        use c2_error::{C2Error, ErrorCode};

        let error =
            C2Error::new(ErrorCode::AdmissionDenied, "denied").with_details(BTreeMap::from([
                ("dispatch_phase".into(), "pre_dispatch".into()),
                ("reason".into(), "policy".into()),
                (
                    "detail".repeat(MAX_CONTROL_ERROR_BYTES),
                    "é".repeat(MAX_CONTROL_ERROR_BYTES),
                ),
            ]));
        let response = control_error_response(StatusCode::FORBIDDEN, error);
        let body = axum::body::to_bytes(response.into_body(), MAX_CONTROL_ERROR_BYTES)
            .await
            .unwrap();
        let projected = c2_http::decode_control_error(403, &body).unwrap();
        assert_eq!(projected.code, ErrorCode::AdmissionDenied);
        assert_eq!(projected.details["dispatch_phase"], "pre_dispatch");
        assert_eq!(projected.details["reason"], "policy");
        assert_eq!(projected.details["truncated"], "true");
    }

    #[tokio::test]
    async fn control_error_preserves_dispatch_uncertainty() {
        let response = phased_resource_unavailable_response(
            "grid",
            "upstream failed after dispatch",
            "dispatch_uncertain",
        );
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["code"], 702);
        assert_eq!(envelope["details"]["dispatch_phase"], "dispatch_uncertain");
        assert!(c2_http::decode_control_error(502, &bytes).is_none());
    }
}
