//! Language-neutral route contract validation and descriptor hashing.

use std::fmt;
use thiserror::Error;

mod admission;
mod descriptor;
mod release;

pub use admission::{
    ContractLimitMetric, MAX_CONTRACT_JSON_VALUES, MAX_CONTRACT_METHODS,
    MAX_CONTRACT_NESTED_FASTDB_BYTES, MAX_CONTRACT_NESTING_DEPTH, MAX_CONTRACT_SOURCE_BYTES,
    MAX_CONTRACT_TOPICS,
};
pub use descriptor::{
    BindingDirection, ContractFingerprints, MethodAccess, MethodMode, NestedFastDbSpec,
    ValidatedContractDescriptor, ValidatedMethodDescriptor, ValidatedTopicDescriptor,
    canonical_json, contract_descriptor_sha256_hex, derive_contract_fingerprints_json, lower_hex,
    validate_portable_contract_descriptor_json,
};
pub use release::{
    CONTRACT_RELEASE_REF_SCHEMA, ContractDescriptorDigest, ContractRelease, ContractReleaseRef,
    ContractReleaseRefField,
};

pub const MAX_WIRE_TEXT_BYTES: usize = u8::MAX as usize;
pub const CONTRACT_HASH_HEX_BYTES: usize = 64;
pub const PORTABLE_CONTRACT_SCHEMA: &str = "c-two.contract.v2";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExpectedRouteContract {
    route_name: String,
    crm_ns: String,
    crm_name: String,
    crm_ver: String,
    abi_hash: String,
    signature_hash: String,
}

impl ExpectedRouteContract {
    pub fn new(
        route_name: impl Into<String>,
        crm_ns: impl Into<String>,
        crm_name: impl Into<String>,
        crm_ver: impl Into<String>,
        abi_hash: impl Into<String>,
        signature_hash: impl Into<String>,
    ) -> Result<Self, ContractError> {
        let expected = Self {
            route_name: route_name.into(),
            crm_ns: crm_ns.into(),
            crm_name: crm_name.into(),
            crm_ver: crm_ver.into(),
            abi_hash: abi_hash.into(),
            signature_hash: signature_hash.into(),
        };
        validate_call_route_key("route name", &expected.route_name)?;
        validate_crm_tag(&expected.crm_ns, &expected.crm_name, &expected.crm_ver)?;
        validate_contract_hash("abi_hash", &expected.abi_hash)?;
        validate_contract_hash("signature_hash", &expected.signature_hash)?;
        Ok(expected)
    }

    pub fn with_route_name(&self, route_name: impl Into<String>) -> Result<Self, ContractError> {
        let route_name = route_name.into();
        validate_call_route_key("route name", &route_name)?;
        Ok(Self {
            route_name,
            ..self.clone()
        })
    }

    pub fn route_name(&self) -> &str {
        &self.route_name
    }

    pub fn crm_ns(&self) -> &str {
        &self.crm_ns
    }

    pub fn crm_name(&self) -> &str {
        &self.crm_name
    }

    pub fn crm_ver(&self) -> &str {
        &self.crm_ver
    }

    pub fn abi_hash(&self) -> &str {
        &self.abi_hash
    }

    pub fn signature_hash(&self) -> &str {
        &self.signature_hash
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractFingerprintField {
    AbiHash,
    SignatureHash,
}

impl fmt::Display for ContractFingerprintField {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::AbiHash => "abi_hash",
            Self::SignatureHash => "signature_hash",
        })
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ContractError {
    #[error("{field} cannot be empty")]
    Empty { field: &'static str },
    #[error("{field} cannot exceed {max} bytes: {actual}")]
    TooLong {
        field: &'static str,
        max: usize,
        actual: usize,
    },
    #[error("{field} cannot contain leading or trailing whitespace")]
    SurroundingWhitespace { field: &'static str },
    #[error("{field} cannot contain control characters")]
    ControlCharacter { field: &'static str },
    #[error("{field} cannot contain path or tag separators")]
    Separator { field: &'static str },
    #[error("{field} must be exactly 64 lowercase hex bytes")]
    InvalidHash { field: &'static str },
    #[error("contract descriptor must be valid JSON: {0}")]
    InvalidJson(String),
    #[error(
        "contract admission limit exceeded for {metric:?} at {path}: limit={limit}, observed={observed}"
    )]
    LimitExceeded {
        metric: ContractLimitMetric,
        limit: u64,
        observed: u64,
        path: String,
    },
    #[error("contract descriptor invalid at {path}: {message}")]
    InvalidDescriptor { path: String, message: String },
    #[error("contract fingerprint mismatch at {field}: expected {expected:?}, got {actual:?}")]
    FingerprintMismatch {
        field: ContractFingerprintField,
        expected: String,
        actual: String,
    },
    #[error("contract release reference must be valid JSON: {0}")]
    InvalidReleaseRefJson(String),
    #[error("contract release reference invalid at {path}: {message}")]
    InvalidReleaseRef { path: String, message: String },
    #[error(
        "contract release reference mismatch at {field}: expected {expected:?}, got {actual:?}"
    )]
    ReleaseRefMismatch {
        field: ContractReleaseRefField,
        expected: String,
        actual: String,
    },
}

pub fn validate_call_route_key(field: &'static str, value: &str) -> Result<(), ContractError> {
    validate_route_text_field(field, value)
}

pub fn validate_contract_text_field(field: &'static str, value: &str) -> Result<(), ContractError> {
    if value.is_empty() {
        return Err(ContractError::Empty { field });
    }
    validate_wire_len(field, value)?;
    if value.trim() != value {
        return Err(ContractError::SurroundingWhitespace { field });
    }
    if value.chars().any(char::is_control) {
        return Err(ContractError::ControlCharacter { field });
    }
    if value.contains('/') || value.contains('\\') {
        return Err(ContractError::Separator { field });
    }
    Ok(())
}

fn validate_route_text_field(field: &'static str, value: &str) -> Result<(), ContractError> {
    if value.is_empty() {
        return Err(ContractError::Empty { field });
    }
    validate_wire_len(field, value)?;
    if value.trim() != value {
        return Err(ContractError::SurroundingWhitespace { field });
    }
    if value.chars().any(char::is_control) {
        return Err(ContractError::ControlCharacter { field });
    }
    if value.contains('\\') {
        return Err(ContractError::Separator { field });
    }
    Ok(())
}

pub fn validate_crm_tag(crm_ns: &str, crm_name: &str, crm_ver: &str) -> Result<(), ContractError> {
    validate_contract_text_field("crm namespace", crm_ns)?;
    validate_contract_text_field("crm name", crm_name)?;
    validate_contract_text_field("crm version", crm_ver)?;
    Ok(())
}

pub fn validate_contract_hash(field: &'static str, value: &str) -> Result<(), ContractError> {
    if value.len() != CONTRACT_HASH_HEX_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(ContractError::InvalidHash { field });
    }
    Ok(())
}

fn validate_wire_len(field: &'static str, value: &str) -> Result<(), ContractError> {
    let actual = value.len();
    if actual > MAX_WIRE_TEXT_BYTES {
        return Err(ContractError::TooLong {
            field,
            max: MAX_WIRE_TEXT_BYTES,
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_hash_shape() {
        validate_contract_hash(
            "abi_hash",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        assert!(validate_contract_hash("abi_hash", "").is_err());
        assert!(
            validate_contract_hash(
                "abi_hash",
                "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
            )
            .is_err()
        );
    }

    #[test]
    fn route_name_allows_forward_slash_but_rejects_backslash() {
        validate_call_route_key("route name", "toodle/grid/0").unwrap();
        assert!(validate_call_route_key("route name", "bad\\route").is_err());
    }

    #[test]
    fn descriptor_hash_canonicalizes_object_order() {
        let left =
            contract_descriptor_sha256_hex(br#"{"b":2,"a":{"y":1,"x":[true,null]}}"#).unwrap();
        let right =
            contract_descriptor_sha256_hex(br#"{"a":{"x":[true,null],"y":1},"b":2}"#).unwrap();
        assert_eq!(left, right);
        assert_eq!(left.len(), 64);
    }
}
