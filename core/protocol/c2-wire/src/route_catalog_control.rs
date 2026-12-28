use std::collections::BTreeSet;

use c2_error::{C2ErrorEnvelope, ERROR_WIRE_VERSION, ErrorCode};
use serde::{Deserialize, Serialize};

use crate::msg_type::MsgType;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteContractWire {
    pub route_name: String,
    pub crm_ns: String,
    pub crm_name: String,
    pub crm_ver: String,
    pub abi_hash: String,
    pub signature_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub enum RouteStateWire {
    Ready,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub enum RouteStateReasonWire {
    RegisterCommitted,
    ExplicitUnregister,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteMethodWire {
    pub name: String,
    pub index: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRecordWire {
    pub route_name: String,
    pub route_uid: String,
    pub owner_server_id: String,
    pub owner_server_instance_id: String,
    pub contract: RouteContractWire,
    pub methods: Vec<RouteMethodWire>,
    pub max_payload_size: u64,
    pub state: RouteStateWire,
    pub state_reason: RouteStateReasonWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RouteSelector {
    All,
    RouteName { route_name: String },
    Contract { expected: RouteContractWire },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteListRequest {
    pub selector: RouteSelector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteListResponse {
    pub routes: Vec<RouteRecordWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteLookupRequest {
    pub expected: RouteContractWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RouteLookupResponse {
    Ready {
        current: RouteRecordWire,
    },
    NotFound {
        route_name: String,
    },
    Removed {
        route_name: String,
    },
    Closed {
        route_name: String,
        reason: RouteStateReasonWire,
    },
    ContractMismatch {
        current: RouteRecordWire,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteNack {
    pub error: C2ErrorEnvelope,
}

pub fn encode_route_list_request(request: &RouteListRequest) -> Result<Vec<u8>, String> {
    encode_json_payload(MsgType::RouteList, request)
}

pub fn decode_route_list_request(payload: &[u8]) -> Result<RouteListRequest, String> {
    let body = split_tag(payload, MsgType::RouteList)?;
    let request: RouteListRequest = serde_json::from_slice(body).map_err(|err| err.to_string())?;
    validate_route_list_request(&request)?;
    Ok(request)
}

pub fn encode_route_list_response(response: &RouteListResponse) -> Result<Vec<u8>, String> {
    encode_json_payload(MsgType::RouteListAck, response)
}

pub fn decode_route_list_response(payload: &[u8]) -> Result<RouteListResponse, String> {
    let body = split_tag(payload, MsgType::RouteListAck)?;
    let response: RouteListResponse =
        serde_json::from_slice(body).map_err(|err| err.to_string())?;
    validate_route_list_response(&response)?;
    Ok(response)
}

pub fn encode_route_lookup_request(request: &RouteLookupRequest) -> Result<Vec<u8>, String> {
    encode_json_payload(MsgType::RouteLookup, request)
}

pub fn decode_route_lookup_request(payload: &[u8]) -> Result<RouteLookupRequest, String> {
    let body = split_tag(payload, MsgType::RouteLookup)?;
    let request: RouteLookupRequest =
        serde_json::from_slice(body).map_err(|err| err.to_string())?;
    validate_route_lookup_request(&request)?;
    Ok(request)
}

pub fn encode_route_lookup_response(response: &RouteLookupResponse) -> Result<Vec<u8>, String> {
    encode_json_payload(MsgType::RouteLookupAck, response)
}

pub fn decode_route_lookup_response(payload: &[u8]) -> Result<RouteLookupResponse, String> {
    let body = split_tag(payload, MsgType::RouteLookupAck)?;
    let response: RouteLookupResponse =
        serde_json::from_slice(body).map_err(|err| err.to_string())?;
    validate_route_lookup_response(&response)?;
    Ok(response)
}

pub fn encode_route_nack(nack: &RouteNack) -> Result<Vec<u8>, String> {
    encode_json_payload(MsgType::RouteNack, nack)
}

pub fn decode_route_nack(payload: &[u8]) -> Result<RouteNack, String> {
    let body = split_tag(payload, MsgType::RouteNack)?;
    let error = C2ErrorEnvelope::from_wrapped_json_bytes(body, "error")
        .map_err(|err| err.to_string())?;
    let nack = RouteNack { error };
    validate_route_nack(&nack)?;
    Ok(nack)
}

fn encode_json_payload<T: Serialize>(tag: MsgType, value: &T) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    let mut payload = Vec::with_capacity(1 + json.len());
    payload.push(tag.as_byte());
    payload.extend_from_slice(&json);
    Ok(payload)
}

fn split_tag(payload: &[u8], expected: MsgType) -> Result<&[u8], String> {
    let (tag, body) = payload
        .split_first()
        .ok_or_else(|| "route catalog control payload is empty".to_string())?;
    if *tag != expected.as_byte() {
        return Err("route catalog control payload tag mismatch".to_string());
    }
    Ok(body)
}

fn validate_route_list_request(request: &RouteListRequest) -> Result<(), String> {
    validate_selector(&request.selector)
}

fn validate_route_list_response(response: &RouteListResponse) -> Result<(), String> {
    let mut route_names = BTreeSet::new();
    let mut route_uids = BTreeSet::new();
    for route in &response.routes {
        validate_route_record(route)?;
        if !route_names.insert(route.route_name.as_str()) {
            return Err(format!(
                "duplicate route_name in route list: {}",
                route.route_name
            ));
        }
        if !route_uids.insert(route.route_uid.as_str()) {
            return Err(format!(
                "duplicate route_uid in route list: {}",
                route.route_uid
            ));
        }
    }
    Ok(())
}

fn validate_route_lookup_request(request: &RouteLookupRequest) -> Result<(), String> {
    validate_contract(&request.expected)?;
    Ok(())
}

fn validate_route_lookup_response(response: &RouteLookupResponse) -> Result<(), String> {
    match response {
        RouteLookupResponse::Ready { current }
        | RouteLookupResponse::ContractMismatch { current } => validate_route_record(current),
        RouteLookupResponse::NotFound { route_name } => validate_route_name(route_name),
        RouteLookupResponse::Removed { route_name }
        | RouteLookupResponse::Closed { route_name, .. } => validate_route_name(route_name),
    }
}

fn validate_route_nack(nack: &RouteNack) -> Result<(), String> {
    validate_error_envelope(&nack.error)
}

fn validate_selector(selector: &RouteSelector) -> Result<(), String> {
    match selector {
        RouteSelector::All => Ok(()),
        RouteSelector::RouteName { route_name } => validate_route_name(route_name),
        RouteSelector::Contract { expected } => validate_contract(expected),
    }
}

fn validate_route_record(record: &RouteRecordWire) -> Result<(), String> {
    validate_route_uid(&record.route_uid)?;
    c2_config::validate_server_id(&record.owner_server_id)?;
    c2_config::validate_server_id(&record.owner_server_instance_id)?;
    validate_contract(&record.contract)?;
    if record.contract.route_name != record.route_name {
        return Err("route record contract route_name must match route_name".to_string());
    }
    if record.max_payload_size == 0 {
        return Err("max_payload_size must be > 0".to_string());
    }
    if record.methods.len() > crate::handshake::MAX_METHODS {
        return Err(format!(
            "method count is too large: {} > {}",
            record.methods.len(),
            crate::handshake::MAX_METHODS
        ));
    }
    let mut names = BTreeSet::new();
    let mut indexes = BTreeSet::new();
    for method in &record.methods {
        if method.name.is_empty() {
            return Err("method name must not be empty".to_string());
        }
        if method.name.len() > u8::MAX as usize {
            return Err(format!(
                "method name is too long: {} bytes > 255",
                method.name.len()
            ));
        }
        if !names.insert(method.name.as_str()) {
            return Err(format!("duplicate method name: {}", method.name));
        }
        if !indexes.insert(method.index) {
            return Err(format!("duplicate method index: {}", method.index));
        }
    }
    Ok(())
}

fn validate_contract(contract: &RouteContractWire) -> Result<(), String> {
    validate_route_name(&contract.route_name)?;
    c2_contract::validate_crm_tag(&contract.crm_ns, &contract.crm_name, &contract.crm_ver)
        .map_err(|err| err.to_string())?;
    c2_contract::validate_contract_hash("abi_hash", &contract.abi_hash)
        .map_err(|err| err.to_string())?;
    c2_contract::validate_contract_hash("signature_hash", &contract.signature_hash)
        .map_err(|err| err.to_string())
}

fn validate_route_name(route_name: &str) -> Result<(), String> {
    c2_contract::validate_call_route_key("route_name", route_name).map_err(|err| err.to_string())
}

fn validate_route_uid(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("route_uid must not be empty".to_string());
    }
    if value.len() > c2_contract::MAX_WIRE_TEXT_BYTES {
        return Err(format!(
            "route_uid is too long: {} bytes > {}",
            value.len(),
            c2_contract::MAX_WIRE_TEXT_BYTES
        ));
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'/' || b == b'\\')
    {
        return Err("route_uid contains an invalid character".to_string());
    }
    Ok(())
}

fn validate_error_envelope(error: &C2ErrorEnvelope) -> Result<(), String> {
    if error.version != ERROR_WIRE_VERSION {
        return Err(format!(
            "unsupported C2 error envelope version {}",
            error.version
        ));
    }
    let code = ErrorCode::try_from(error.code)
        .map_err(|_| format!("unknown C2 error code {}", error.code))?;
    if error.name != code.name() {
        return Err(format!(
            "C2 error envelope name mismatch for code {}: expected {}, got {}",
            error.code,
            code.name(),
            error.name
        ));
    }
    Ok(())
}

#[cfg(test)]
mod state_tests {
    use super::*;
    #[test]
    fn route_states_and_reasons_only_accept_produced_values() {
        for state in ["ready", "closed"] {
            assert!(serde_json::from_value::<RouteStateWire>(serde_json::json!(state)).is_ok());
        }
        for state in ["pending", "draining", "removed"] {
            assert!(serde_json::from_value::<RouteStateWire>(serde_json::json!(state)).is_err());
        }
        for reason in ["register_committed", "explicit_unregister", "shutdown"] {
            assert!(
                serde_json::from_value::<RouteStateReasonWire>(serde_json::json!(reason)).is_ok()
            );
        }
        for reason in [
            "register_prepared",
            "contract_mismatch",
            "protocol_violation",
        ] {
            assert!(
                serde_json::from_value::<RouteStateReasonWire>(serde_json::json!(reason)).is_err()
            );
        }
        assert!(serde_json::from_value::<RouteStateReasonWire>(serde_json::Value::Null).is_err());
    }

    #[test]
    fn route_nack_enforces_canonical_envelope_depth_and_number_bounds() {
        let make_nack = |ext: &str| {
            let mut raw = vec![MsgType::RouteNack.as_byte()];
            raw.extend_from_slice(
                format!(
                    r#"{{"error":{{"version":1,"code":709,"name":"ContractMismatch","message":"m","details":{{}},"ext":{ext}}}}}"#,
                )
                .as_bytes(),
            );
            raw
        };
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(decode_route_nack(&make_nack(&nested(126))).is_ok());
        assert!(decode_route_nack(&make_nack(&nested(127))).is_err());
        assert!(decode_route_nack(&make_nack("17976931348623158e292")).is_ok());
        assert!(decode_route_nack(&make_nack("179769313486231581e291")).is_err());
        assert!(decode_route_nack(&make_nack("179769313486231590e291")).is_err());
    }
}
