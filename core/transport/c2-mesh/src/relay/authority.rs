//! Route control-plane authority.
//!
//! All mutating route operations flow through this module so owner checks,
//! peer ownership checks, and route-table updates stay in one state machine.

use std::sync::Arc;

use c2_config::{LocalEndpoint, LocalEndpointContext};
use c2_contract::{ExpectedRouteContract, MAX_WIRE_TEXT_BYTES};
use c2_ipc::IpcClient;
use tokio_util::sync::CancellationToken;

use crate::relay::conn_pool::{CachedClient, OwnerToken};
use crate::relay::peer::{PeerSender, ValidatedDigestDiffEntry};
use crate::relay::route_table::{
    ForceLeaveError, valid_route_name, validate_server_instance_id_value,
};
use crate::relay::state::RelayState;
use crate::relay::state::expected_contract_for_route;
use crate::relay::types::{Locality, RouteEntry, UpstreamEndpointKey, local_route_matches};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlError {
    InvalidName { reason: String },
    InvalidServerId { reason: String },
    InvalidServerInstanceId { reason: String },
    InvalidAddress { reason: String },
    ContractMismatch { reason: String },
    AddressMismatch { existing_address: String },
    DuplicateRoute { existing_address: String },
    PeerRouteHeld { registrations: String },
    OwnerMismatch,
    NotFound,
    IntentPaused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RouteAttestationError {
    ContractMismatch { reason: String },
    UpstreamUnavailable { reason: String },
    NotFound,
    PendingNotAttested,
    ProtocolVersionMismatch { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttestedRouteContract {
    pub route_uid: String,
    pub crm_ns: String,
    pub crm_name: String,
    pub crm_ver: String,
    pub abi_hash: String,
    pub signature_hash: String,
    pub max_payload_size: u64,
}

impl AttestedRouteContract {
    fn expected(&self, name: &str) -> Result<ExpectedRouteContract, c2_contract::ContractError> {
        ExpectedRouteContract::new(
            name,
            self.crm_ns.clone(),
            self.crm_name.clone(),
            self.crm_ver.clone(),
            self.abi_hash.clone(),
            self.signature_hash.clone(),
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ClaimedRouteContract<'a> {
    pub expected: &'a ExpectedRouteContract,
    pub max_payload_size: u64,
}

pub(crate) struct LocalRouteOwner {
    pub name: String,
    pub server_id: String,
    pub server_instance_id: String,
    pub address: String,
}

pub(crate) struct LocalRegistration {
    pub owner: LocalRouteOwner,
    pub contract: AttestedRouteContract,
    pub replacement: Option<OwnerReplacement>,
    pub intent: Option<CancellationToken>,
}

/// A local upstream target validated against the relay's endpoint context.
#[derive(Clone)]
pub struct UpstreamTarget {
    pub(super) name: String,
    pub(super) server_id: String,
    endpoint: LocalEndpoint,
}

impl UpstreamTarget {
    pub fn new(
        context: &LocalEndpointContext,
        name: String,
        server_id: String,
        address: &str,
    ) -> Result<Self, String> {
        Self::validate(context, name, server_id, address).map_err(|error| error.to_string())
    }

    pub(super) fn validate(
        context: &LocalEndpointContext,
        name: String,
        server_id: String,
        address: &str,
    ) -> Result<Self, ControlError> {
        validate_route_name(&name)?;
        validate_server_id(&server_id)?;
        let endpoint = context
            .endpoint(address)
            .map_err(|err| ControlError::InvalidAddress {
                reason: err.to_string(),
            })?;
        Ok(Self {
            name,
            server_id,
            endpoint,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn server_id(&self) -> &str {
        &self.server_id
    }
    pub fn address(&self) -> &str {
        self.endpoint.address()
    }
    pub(super) fn context(&self) -> &LocalEndpointContext {
        self.endpoint.context()
    }
}

/// The statically validated upstream arguments for one relay.
pub struct UpstreamTargets(pub(super) Vec<UpstreamTarget>);

impl UpstreamTargets {
    pub fn new(
        context: &LocalEndpointContext,
        specs: Vec<(String, String, String)>,
    ) -> Result<Self, String> {
        let targets = specs
            .into_iter()
            .map(|(name, server_id, address)| {
                UpstreamTarget::new(context, name.clone(), server_id, &address)
                    .map_err(|error| format!("Invalid --upstream {name:?}: {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut names = std::collections::HashSet::new();
        for target in &targets {
            if !names.insert(target.name()) {
                return Err(format!(
                    "Duplicate --upstream route name {:?}",
                    target.name()
                ));
            }
        }
        Ok(Self(targets))
    }

    pub fn iter(&self) -> impl Iterator<Item = &UpstreamTarget> {
        self.0.iter()
    }
}

fn validate_route_name(name: &str) -> Result<(), ControlError> {
    if !valid_route_name(name) {
        return Err(ControlError::InvalidName {
            reason: format!(
                "name must be non-empty, control-character-free, and no more than {MAX_WIRE_TEXT_BYTES} bytes"
            ),
        });
    }
    Ok(())
}

fn validate_server_id(server_id: &str) -> Result<(), ControlError> {
    c2_config::validate_server_id(server_id)
        .map_err(|reason| ControlError::InvalidServerId { reason })?;
    if server_id.len() > MAX_WIRE_TEXT_BYTES {
        return Err(ControlError::InvalidServerId {
            reason: format!("server_id cannot exceed {MAX_WIRE_TEXT_BYTES} bytes"),
        });
    }
    Ok(())
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName { reason }
            | Self::InvalidServerId { reason }
            | Self::InvalidServerInstanceId { reason }
            | Self::InvalidAddress { reason }
            | Self::ContractMismatch { reason } => f.write_str(reason),
            other => write!(f, "{other:?}"),
        }
    }
}

fn existing_contract_mismatch_reason(
    existing: &RouteEntry,
    claimed: &ClaimedRouteContract<'_>,
) -> Option<String> {
    let expected = claimed.expected;
    if existing.crm_ns != expected.crm_ns()
        || existing.crm_name != expected.crm_name()
        || existing.crm_ver != expected.crm_ver()
        || existing.abi_hash != expected.abi_hash()
        || existing.signature_hash != expected.signature_hash()
        || existing.max_payload_size != claimed.max_payload_size
    {
        return Some(format!(
            "CRM contract mismatch for route '{}': existing {}/{}/{} hashes={}/{} max_payload_size={}, got {}/{}/{} hashes={}/{} max_payload_size={}",
            expected.route_name(),
            existing.crm_ns,
            existing.crm_name,
            existing.crm_ver,
            existing.abi_hash,
            existing.signature_hash,
            existing.max_payload_size,
            expected.crm_ns(),
            expected.crm_name(),
            expected.crm_ver(),
            expected.abi_hash(),
            expected.signature_hash(),
            claimed.max_payload_size
        ));
    }
    None
}

fn attestation_error_from_ipc(route_name: &str, err: c2_ipc::IpcError) -> RouteAttestationError {
    match err {
        c2_ipc::IpcError::RouteNotFound(_)
        | c2_ipc::IpcError::RouteRemoved { .. }
        | c2_ipc::IpcError::RouteClosed { .. } => RouteAttestationError::NotFound,
        c2_ipc::IpcError::ContractMismatch(reason) | c2_ipc::IpcError::Protocol(reason) => {
            RouteAttestationError::ContractMismatch { reason }
        }
        err @ c2_ipc::IpcError::ProtocolVersionMismatch { .. } => {
            RouteAttestationError::ProtocolVersionMismatch {
                reason: err.to_string(),
            }
        }
        c2_ipc::IpcError::Decode(err) => RouteAttestationError::ContractMismatch {
            reason: err.to_string(),
        },
        err => RouteAttestationError::UpstreamUnavailable {
            reason: format!("IPC upstream route '{route_name}' acquisition failed: {err}"),
        },
    }
}

pub(crate) async fn read_ipc_route_contract(
    client: &IpcClient,
    route_name: &str,
) -> Result<AttestedRouteContract, RouteAttestationError> {
    let contract = match client.route_contract(route_name) {
        Some(Ok(contract)) => contract,
        Some(Err(err)) => {
            return Err(RouteAttestationError::ContractMismatch {
                reason: format!(
                    "IPC upstream route '{route_name}' advertised an invalid CRM contract: {err}"
                ),
            });
        }
        None => return Err(RouteAttestationError::NotFound),
    };
    let binding = client
        .attest_route_for_registration(&contract)
        .await
        .map_err(|err| attestation_error_from_ipc(route_name, err))?;
    if binding.state != c2_wire::route_catalog_control::RouteStateWire::Ready {
        return Err(RouteAttestationError::NotFound);
    }
    Ok(AttestedRouteContract {
        route_uid: binding.route_uid,
        crm_ns: contract.crm_ns().to_owned(),
        crm_name: contract.crm_name().to_owned(),
        crm_ver: contract.crm_ver().to_owned(),
        abi_hash: contract.abi_hash().to_owned(),
        signature_hash: contract.signature_hash().to_owned(),
        max_payload_size: binding.max_payload_size,
    })
}

pub(crate) async fn attest_ipc_route_contract(
    client: &IpcClient,
    claimed: ClaimedRouteContract<'_>,
) -> Result<AttestedRouteContract, RouteAttestationError> {
    let route_name = claimed.expected.route_name();
    let binding = client
        .attest_route_for_registration(claimed.expected)
        .await
        .map_err(|err| attestation_error_from_ipc(route_name, err))?;
    let max_payload_size = binding.max_payload_size;
    check_max_payload_size(route_name, claimed.max_payload_size, max_payload_size)?;
    Ok(AttestedRouteContract {
        route_uid: binding.route_uid,
        crm_ns: claimed.expected.crm_ns().to_owned(),
        crm_name: claimed.expected.crm_name().to_owned(),
        crm_ver: claimed.expected.crm_ver().to_owned(),
        abi_hash: claimed.expected.abi_hash().to_owned(),
        signature_hash: claimed.expected.signature_hash().to_owned(),
        max_payload_size,
    })
}

pub(crate) async fn attest_ipc_pending_route_contract(
    client: &mut IpcClient,
    registration_token: &str,
    claimed: ClaimedRouteContract<'_>,
) -> Result<AttestedRouteContract, RouteAttestationError> {
    let route_name = claimed.expected.route_name();
    let contract = match client
        .acquire_pending_route_attestation(route_name, registration_token)
        .await
    {
        Ok(attested) => attested,
        Err(c2_ipc::IpcError::RouteNotFound(_)) => {
            return Err(RouteAttestationError::PendingNotAttested);
        }
        Err(err) => {
            return Err(attestation_error_from_ipc(route_name, err));
        }
    };
    let max_payload_size = contract.max_payload_size;
    let expected = ExpectedRouteContract::new(
        contract.route_name.clone(),
        contract.crm_ns.clone(),
        contract.crm_name.clone(),
        contract.crm_ver.clone(),
        contract.abi_hash.clone(),
        contract.signature_hash.clone(),
    )
    .map_err(|err| RouteAttestationError::ContractMismatch {
        reason: err.to_string(),
    })?;
    if claimed.expected != &expected {
        return Err(RouteAttestationError::ContractMismatch {
            reason: format!(
                "IPC upstream pending route '{route_name}' CRM contract mismatch: claimed {}/{}/{} hashes={}/{}, got {}/{}/{} hashes={}/{}",
                claimed.expected.crm_ns(),
                claimed.expected.crm_name(),
                claimed.expected.crm_ver(),
                claimed.expected.abi_hash(),
                claimed.expected.signature_hash(),
                contract.crm_ns,
                contract.crm_name,
                contract.crm_ver,
                contract.abi_hash,
                contract.signature_hash,
            ),
        });
    }
    check_max_payload_size(route_name, claimed.max_payload_size, max_payload_size)?;
    Ok(AttestedRouteContract {
        route_uid: contract.route_uid,
        crm_ns: contract.crm_ns,
        crm_name: contract.crm_name,
        crm_ver: contract.crm_ver,
        abi_hash: contract.abi_hash,
        signature_hash: contract.signature_hash,
        max_payload_size,
    })
}

#[derive(Clone)]
pub(crate) enum RegisterPreflight {
    Available {
        replacement: Option<Box<OwnerReplacementCandidate>>,
    },
    SameOwner,
}

pub(crate) enum RegisterPreparation {
    Available {
        replacement: Option<Box<OwnerReplacementCandidate>>,
    },
    SameOwner,
    DuplicateAlive {
        existing_address: String,
    },
}

#[derive(Clone)]
pub(crate) struct OwnerReplacement(OwnerReplacementCandidate);

#[derive(Clone)]
pub(crate) struct OwnerReplacementCandidate {
    entry: RouteEntry,
    token: OwnerToken,
}

impl OwnerReplacementCandidate {
    fn address(&self) -> &str {
        self.entry
            .ipc_address
            .as_deref()
            .expect("local registration address")
    }
}

pub(crate) enum RegisterLocalResult {
    Registered { entry: RouteEntry },
    SameOwner { entry: RouteEntry },
}

pub(crate) enum UnregisterLocalResult {
    Unregistered {
        entry: RouteEntry,
        removed_at: f64,
        client: Option<Arc<IpcClient>>,
    },
    AlreadyUnregistered,
}

pub(crate) enum RegistrationWithdrawal {
    Removed {
        entry: RouteEntry,
        removed_at: f64,
        client: Option<Arc<IpcClient>>,
    },
    NoChange,
}

pub(crate) enum RegistrationSource<'a> {
    Anchor {
        server_instance_id: &'a str,
        claimed: Option<ClaimedRouteContract<'a>>,
        max_payload_size: u64,
        prepare_token: Option<&'a str>,
    },
    Direct,
    Intent {
        cancel: &'a CancellationToken,
    },
}

pub(crate) enum RegistrationResult {
    Prepared,
    Registered,
    SameOwner,
}

#[derive(Debug)]
pub(crate) enum RegistrationError {
    Control(ControlError),
    Connect(c2_ipc::IpcError),
    IdentityMismatch,
    Attestation(RouteAttestationError),
}

impl From<ControlError> for RegistrationError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

impl From<RouteAttestationError> for RegistrationError {
    fn from(error: RouteAttestationError) -> Self {
        Self::Attestation(error)
    }
}

fn check_max_payload_size(
    name: &str,
    claimed: u64,
    attested: u64,
) -> Result<(), RouteAttestationError> {
    if claimed != attested {
        return Err(RouteAttestationError::ContractMismatch {
            reason: format!(
                "IPC upstream route '{name}' max_payload_size mismatch: claimed {claimed}, got {attested}"
            ),
        });
    }
    Ok(())
}

pub(crate) async fn execute_registration(
    state: &Arc<RelayState>,
    target: &UpstreamTarget,
    source: RegistrationSource<'_>,
) -> Result<RegistrationResult, RegistrationError> {
    let authority = RouteAuthority::new(state);
    let anchor_instance = match source {
        RegistrationSource::Anchor {
            server_instance_id, ..
        } => {
            validate_server_instance_id_value(server_instance_id)
                .map_err(|reason| ControlError::InvalidServerInstanceId { reason })?;
            Some(server_instance_id)
        }
        _ => None,
    };
    let replacement = match authority
        .prepare_registration(target, anchor_instance)
        .await?
    {
        RegisterPreparation::Available { replacement } => replacement,
        RegisterPreparation::SameOwner => None,
        RegisterPreparation::DuplicateAlive { existing_address } => {
            return Err(ControlError::DuplicateRoute { existing_address }.into());
        }
    };
    let mut client = crate::relay::server::connect_register_attestation_client(
        &target.endpoint,
        &state.clients,
        !matches!(source, RegistrationSource::Intent { .. }),
    )
    .await
    .map_err(RegistrationError::Connect)?;

    let instance = client
        .server_instance_id()
        .ok_or(RegistrationError::IdentityMismatch)?;
    if client.server_id() != Some(target.server_id())
        || anchor_instance.is_some_and(|expected| expected != instance)
    {
        return Err(RegistrationError::IdentityMismatch);
    }
    let server_instance_id = instance.to_owned();
    let contract = match source {
        RegistrationSource::Anchor {
            claimed: Some(claimed),
            prepare_token,
            ..
        } => {
            match (
                attest_ipc_route_contract(&client, claimed).await,
                prepare_token,
            ) {
                (Err(RouteAttestationError::NotFound), Some(token)) => {
                    attest_ipc_pending_route_contract(&mut client, token, claimed).await?
                }
                (result, _) => result?,
            }
        }
        _ => {
            client
                .rebuild_route_catalog()
                .await
                .map_err(|err| attestation_error_from_ipc(target.name(), err))?;
            let contract = read_ipc_route_contract(&client, target.name()).await?;
            if let RegistrationSource::Anchor {
                max_payload_size, ..
            } = source
            {
                check_max_payload_size(target.name(), max_payload_size, contract.max_payload_size)?;
            }
            contract
        }
    };
    drop(client);

    if matches!(
        source,
        RegistrationSource::Anchor {
            prepare_token: Some(_),
            ..
        }
    ) {
        return Ok(RegistrationResult::Prepared);
    }

    let intent = match source {
        RegistrationSource::Intent { cancel } => Some(cancel.clone()),
        _ => None,
    };

    // Attest the candidate first, then confirm the previously captured owner.
    let replacement = authority
        .confirm_replacement_for_commit(replacement)
        .await?;
    let result = authority.register_local(LocalRegistration {
        owner: LocalRouteOwner {
            name: target.name.clone(),
            server_id: target.server_id.clone(),
            server_instance_id,
            address: target.address().to_owned(),
        },
        contract,
        replacement,
        intent,
    })?;
    let (entry, inserted) = match result {
        RegisterLocalResult::Registered { ref entry } => (entry, true),
        RegisterLocalResult::SameOwner { ref entry } => (entry, false),
    };
    let status = if inserted { "committed" } else { "same-owner" };
    if inserted || !matches!(source, RegistrationSource::Intent { .. }) {
        eprintln!(
            "[relay] Register {status}: name={} server_id={} server_instance_id={} address={} crm={}/{}/{}",
            entry.name,
            target.server_id(),
            entry.server_instance_id.as_deref().unwrap_or(""),
            target.address(),
            entry.crm_ns,
            entry.crm_name,
            entry.crm_ver,
        );
    }
    #[cfg(test)]
    state.before_registration_watch_for_test().await;
    state.start_upstream_control(entry);
    if inserted {
        crate::relay::gossip::broadcast_route_announce(state, entry);
    }
    Ok(match result {
        RegisterLocalResult::Registered { .. } => RegistrationResult::Registered,
        RegisterLocalResult::SameOwner { .. } => RegistrationResult::SameOwner,
    })
}

pub(crate) struct RouteAuthority<'a> {
    state: &'a RelayState,
}

impl<'a> RouteAuthority<'a> {
    pub(crate) fn new(state: &'a RelayState) -> Self {
        Self { state }
    }

    pub(crate) fn validate_relay_id(&self, relay_id: &str) -> Result<(), ControlError> {
        crate::relay::validate_relay_id(relay_id).map_err(|_| ControlError::OwnerMismatch)
    }

    pub(crate) fn validate_crm_tag(
        &self,
        crm_ns: &str,
        crm_name: &str,
        crm_ver: &str,
    ) -> Result<(), ControlError> {
        c2_contract::validate_crm_tag(crm_ns, crm_name, crm_ver).map_err(|err| {
            ControlError::ContractMismatch {
                reason: err.to_string(),
            }
        })
    }

    pub(crate) fn check_peer_name(
        table: &crate::relay::route_table::RouteTable,
        name: &str,
    ) -> Result<(), ControlError> {
        let holders = table.peer_name_holders(name);
        if holders.is_empty() {
            Ok(())
        } else {
            Err(ControlError::PeerRouteHeld {
                registrations: serde_json::to_string(&holders)
                    .expect("registration metadata serializes"),
            })
        }
    }

    #[cfg(test)]
    pub(crate) fn register_local_preflight(
        &self,
        name: &str,
        server_id: &str,
        server_instance_id: &str,
        address: &str,
    ) -> Result<RegisterPreflight, ControlError> {
        let target = self.target(name, server_id, address)?;
        self.registration_preflight(&target, Some(server_instance_id))
    }

    #[cfg(test)]
    fn target(
        &self,
        name: &str,
        server_id: &str,
        address: &str,
    ) -> Result<UpstreamTarget, ControlError> {
        UpstreamTarget::validate(
            self.state.endpoint_context(),
            name.into(),
            server_id.into(),
            address,
        )
    }

    fn registration_preflight(
        &self,
        target: &UpstreamTarget,
        server_instance_id: Option<&str>,
    ) -> Result<RegisterPreflight, ControlError> {
        let name = target.name();
        let server_id = target.server_id();
        let address = target.address();
        let existing = self.state.with_route_table(|table| {
            Self::check_peer_name(table, name)?;
            Ok(table.local_route(name))
        })?;
        let Some(existing) = existing else {
            return Ok(RegisterPreflight::Available { replacement: None });
        };

        let existing_address = existing.ipc_address.clone().unwrap_or_default();
        let existing_server_id = existing.server_id.as_deref().unwrap_or_default();
        let existing_server_instance_id =
            existing.server_instance_id.as_deref().unwrap_or_default();
        if existing_server_id == server_id {
            if existing_address == address {
                if Some(existing_server_instance_id) == server_instance_id {
                    return Ok(RegisterPreflight::SameOwner);
                }
                return Ok(RegisterPreflight::Available { replacement: None });
            }
            return Err(ControlError::AddressMismatch { existing_address });
        }

        let replacement = self.different_owner_replacement(&existing)?;
        Ok(RegisterPreflight::Available {
            replacement: Some(Box::new(replacement)),
        })
    }

    #[cfg(test)]
    pub(crate) async fn prepare_register(
        &self,
        name: &str,
        server_id: &str,
        server_instance_id: &str,
        address: &str,
    ) -> Result<RegisterPreparation, ControlError> {
        let target = self.target(name, server_id, address)?;
        self.prepare_registration(&target, Some(server_instance_id))
            .await
    }

    async fn prepare_registration(
        &self,
        target: &UpstreamTarget,
        server_instance_id: Option<&str>,
    ) -> Result<RegisterPreparation, ControlError> {
        let mut last_stale_owner = None;
        for _ in 0..3 {
            match self.registration_preflight(target, server_instance_id)? {
                RegisterPreflight::Available { replacement: None } => {
                    return Ok(RegisterPreparation::Available { replacement: None });
                }
                RegisterPreflight::SameOwner => return Ok(RegisterPreparation::SameOwner),
                RegisterPreflight::Available {
                    replacement: Some(replacement),
                } => match self.probe_captured_owner(&replacement).await {
                    OwnerProbe::Alive => {
                        return Ok(RegisterPreparation::DuplicateAlive {
                            existing_address: replacement.address().to_owned(),
                        });
                    }
                    OwnerProbe::Gone => {
                        return Ok(RegisterPreparation::Available {
                            replacement: Some(replacement),
                        });
                    }
                    OwnerProbe::Stale => {
                        last_stale_owner = Some(replacement.address().to_owned());
                    }
                },
            }
        }
        Ok(RegisterPreparation::DuplicateAlive {
            existing_address: last_stale_owner.unwrap_or_else(|| "<unknown>".to_string()),
        })
    }

    pub(crate) async fn confirm_replacement_for_commit(
        &self,
        replacement: Option<Box<OwnerReplacementCandidate>>,
    ) -> Result<Option<OwnerReplacement>, ControlError> {
        let Some(replacement) = replacement else {
            return Ok(None);
        };

        match self.probe_captured_owner(&replacement).await {
            OwnerProbe::Gone => Ok(Some(OwnerReplacement(*replacement))),
            OwnerProbe::Alive | OwnerProbe::Stale => Err(ControlError::DuplicateRoute {
                existing_address: replacement.address().to_owned(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn validate_test_registration(
        &self,
        registration: &LocalRegistration,
    ) -> Result<(), ControlError> {
        let owner = &registration.owner;
        self.target(&owner.name, &owner.server_id, &owner.address)?;
        validate_server_instance_id_value(&owner.server_instance_id)
            .map_err(|reason| ControlError::InvalidServerInstanceId { reason })?;
        let contract = &registration.contract;
        contract
            .expected(&owner.name)
            .map_err(|err| ControlError::ContractMismatch {
                reason: err.to_string(),
            },
        )?;
        c2_contract::validate_call_route_key("route_uid", &contract.route_uid).map_err(|err| {
            ControlError::ContractMismatch {
                reason: err.to_string(),
            }
        })?;
        if contract.max_payload_size == 0 {
            return Err(ControlError::ContractMismatch {
                reason: "max_payload_size must be > 0".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn register_local(
        &self,
        registration: LocalRegistration,
    ) -> Result<RegisterLocalResult, ControlError> {
        let LocalRegistration {
            owner:
                LocalRouteOwner {
                    name,
                    server_id,
                    server_instance_id,
                    address,
                },
            contract,
            replacement,
            intent,
        } = registration;
        let mut route_table = self.state.route_table_write();
        if intent.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(ControlError::IntentPaused);
        }
        if intent.is_some()
            && let Some(previous) = route_table.intent_expected_contract(&name)
        {
            let current =
                contract
                    .expected(&name)
                    .map_err(|err| ControlError::ContractMismatch {
                        reason: err.to_string(),
                    })?;
            if current != previous {
                return Err(ControlError::ContractMismatch {
                    reason: format!(
                        "CRM contract changed for upstream '{name}' (previous {previous:?}, got {current:?})"
                    ),
                });
            }
        }
        let AttestedRouteContract {
            route_uid,
            crm_ns,
            crm_name,
            crm_ver,
            abi_hash,
            signature_hash,
            max_payload_size,
        } = contract;
        Self::check_peer_name(&route_table, &name)?;

        let mut old_endpoint_for_cleanup = None;
        if let Some(existing) = route_table.local_route(&name) {
            let existing_address = existing.ipc_address.clone().unwrap_or_default();
            let existing_server_id = existing.server_id.clone().unwrap_or_default();
            let existing_server_instance_id =
                existing.server_instance_id.clone().unwrap_or_default();
            let existing_endpoint =
                UpstreamEndpointKey::from_route(&existing).ok_or(ControlError::OwnerMismatch)?;
            if intent.is_some()
                && existing_server_id == server_id
                && (existing_server_instance_id != server_instance_id
                    || existing.route_uid.as_deref() != Some(route_uid.as_str()))
            {
                return Err(ControlError::DuplicateRoute { existing_address });
            }
            if existing_server_id == server_id {
                if existing_address == address {
                    if existing_server_instance_id == server_instance_id {
                        let expected = ExpectedRouteContract::new(
                            name.clone(),
                            crm_ns.clone(),
                            crm_name.clone(),
                            crm_ver.clone(),
                            abi_hash.clone(),
                            signature_hash.clone(),
                        )
                        .map_err(|err| ControlError::ContractMismatch {
                            reason: err.to_string(),
                        })?;
                        if let Some(reason) = existing_contract_mismatch_reason(
                            &existing,
                            &ClaimedRouteContract {
                                expected: &expected,
                                max_payload_size,
                            },
                        ) {
                            return Err(ControlError::ContractMismatch { reason });
                        }
                        if existing.route_uid.as_deref() == Some(route_uid.as_str()) {
                            if intent.is_some() {
                                route_table.record_opened_intent_contract(&existing);
                            } else if let Some(token) =
                                self.state.owner_token_for_endpoint(&existing_endpoint)
                            {
                                self.state
                                    .renew_owner_lease_for_endpoint(&existing_endpoint, &token);
                            }
                            return Ok(RegisterLocalResult::SameOwner { entry: existing });
                        }
                    } else {
                        old_endpoint_for_cleanup = Some(existing_endpoint.clone());
                    }
                } else {
                    return Err(ControlError::AddressMismatch { existing_address });
                }
            } else {
                let valid_replacement = replacement.as_ref().is_some_and(|proof| {
                    local_route_matches(&existing, &proof.0.entry)
                        && self
                            .state
                            .validate_replaceable_owner_token(&existing_endpoint, &proof.0.token)
                            .is_ok()
                });
                if !valid_replacement {
                    return Err(ControlError::DuplicateRoute { existing_address });
                }
                old_endpoint_for_cleanup = Some(existing_endpoint);
            }
        }

        let entry = RouteEntry {
            name: name.clone(),
            relay_id: self.state.relay_id().to_string(),
            address: self.state.local_peer_address(),
            server_id: Some(server_id),
            server_instance_id: Some(server_instance_id),
            ipc_address: Some(address.clone()),
            crm_ns,
            crm_name,
            crm_ver,
            abi_hash,
            signature_hash,
            max_payload_size,
            route_uid: Some(route_uid),

            locality: Locality::Local,
            registered_at: route_table.next_local_timestamp(),
        };
        let new_endpoint = UpstreamEndpointKey::from_route(&entry).expect("local route owner");
        self.state.insert_owner_slot(&entry);
        route_table.register_prevalidated_route(entry.clone());
        if intent.is_some() {
            route_table.record_opened_intent_contract(&entry);
        } else {
            route_table.wake_upstream_intent(&entry.name);
        }
        drop(route_table);
        if let Some(old_endpoint) = old_endpoint_for_cleanup
            && old_endpoint != new_endpoint
            && let Some(client) = self
                .state
                .remove_connection_if_endpoint_unused(&old_endpoint)
        {
            self.state.clients.close(&client);
        }
        Ok(RegisterLocalResult::Registered { entry })
    }

    fn different_owner_replacement(
        &self,
        existing: &RouteEntry,
    ) -> Result<OwnerReplacementCandidate, ControlError> {
        let name = existing.name.as_str();
        let existing_address = existing.ipc_address.clone().unwrap_or_default();
        match self.state.connection_lookup(name) {
            CachedClient::Ready { endpoint, .. } => Err(ControlError::DuplicateRoute {
                existing_address: endpoint.address().to_string(),
            }),
            CachedClient::OwnerOnly { endpoint }
            | CachedClient::Evicted { endpoint }
            | CachedClient::Disconnected { endpoint } => {
                let Some(token) = self.state.owner_token(name) else {
                    return Err(ControlError::DuplicateRoute {
                        existing_address: endpoint.address().to_string(),
                    });
                };
                Ok(OwnerReplacementCandidate {
                    entry: existing.clone(),
                    token,
                })
            }
            CachedClient::Missing => Err(ControlError::DuplicateRoute { existing_address }),
        }
    }

    pub(crate) fn unregister_registration(
        &self,
        scope: &c2_http::client::RelayRegistrationScope,
    ) -> Result<RegistrationWithdrawal, ControlError> {
        validate_route_name(&scope.name)?;
        validate_server_id(&scope.server_id)?;
        validate_server_instance_id_value(&scope.server_instance_id)
            .map_err(|reason| ControlError::InvalidServerInstanceId { reason })?;
        if !valid_route_name(&scope.route_uid) {
            return Err(ControlError::ContractMismatch {
                reason: "registration must include a bounded route_uid".into(),
            });
        }
        let (entry, removed_at, client) = {
            let mut table = self.state.route_table_write();
            let Some(existing) = table.local_route(&scope.name) else {
                return Ok(RegistrationWithdrawal::NoChange);
            };
            if existing.server_id.as_deref() != Some(scope.server_id.as_str())
                || existing.server_instance_id.as_deref() != Some(scope.server_instance_id.as_str())
                || existing.route_uid.as_deref() != Some(scope.route_uid.as_str())
            {
                return Ok(RegistrationWithdrawal::NoChange);
            }
            let (entry, removed_at) = table.withdraw_local_route(&existing);
            let Some(entry) = entry else {
                return Ok(RegistrationWithdrawal::NoChange);
            };
            let client = UpstreamEndpointKey::from_route(&entry).and_then(|key| {
                if table.has_local_route_for_endpoint(&key) {
                    None
                } else {
                    self.state.remove_connection_for_withdraw(&key)
                }
            });
            (entry, removed_at, client)
        };
        Ok(RegistrationWithdrawal::Removed {
            entry,
            removed_at,
            client,
        })
    }

    pub(crate) fn unregister_local(
        &self,
        name: String,
        server_id: String,
    ) -> Result<UnregisterLocalResult, ControlError> {
        validate_route_name(&name)?;
        validate_server_id(&server_id)?;

        let (entry, removed_at) = {
            let mut route_table = self.state.route_table_write();
            let Some(existing) = route_table.local_route(&name) else {
                if route_table.local_tombstone_matches_server(&name, &server_id) {
                    route_table.pause_upstream_intent(&name, &server_id);
                    return Ok(UnregisterLocalResult::AlreadyUnregistered);
                }
                return Err(ControlError::NotFound);
            };
            if existing.server_id.as_deref() != Some(server_id.as_str()) {
                return Err(ControlError::OwnerMismatch);
            }
            let (entry, removed_at) = route_table.withdraw_local_route(&existing);
            if entry.is_some() {
                route_table.pause_upstream_intent(&name, &server_id);
            }
            (entry, removed_at)
        };
        let Some(entry) = entry else {
            return Err(ControlError::NotFound);
        };
        let client = UpstreamEndpointKey::from_route(&entry)
            .as_ref()
            .and_then(|key| self.state.remove_connection_if_endpoint_unused(key));
        Ok(UnregisterLocalResult::Unregistered {
            entry,
            removed_at,
            client,
        })
    }

    pub(crate) fn apply_digest_diff(
        &self,
        sender: PeerSender<'_>,
        diff: ValidatedDigestDiffEntry,
    ) -> Result<(), ControlError> {
        match diff {
            ValidatedDigestDiffEntry::Active(entry) => self.announce_peer(sender, entry),
            ValidatedDigestDiffEntry::Deleted {
                name,
                relay_id,
                removed_at,
            } => self.withdraw_peer(sender, name, relay_id, removed_at),
        }
    }

    pub(crate) fn announce_peer(
        &self,
        sender: PeerSender<'_>,
        mut entry: RouteEntry,
    ) -> Result<(), ControlError> {
        validate_route_name(&entry.name)?;
        self.validate_relay_id(sender.relay_id)?;
        self.validate_relay_id(&entry.relay_id)?;
        self.validate_crm_tag(&entry.crm_ns, &entry.crm_name, &entry.crm_ver)?;
        c2_contract::validate_contract_hash("abi_hash", &entry.abi_hash).map_err(|err| {
            ControlError::ContractMismatch {
                reason: err.to_string(),
            }
        })?;
        c2_contract::validate_contract_hash("signature_hash", &entry.signature_hash).map_err(
            |err| ControlError::ContractMismatch {
                reason: err.to_string(),
            },
        )?;
        if !entry.registered_at.is_finite() {
            return Err(ControlError::ContractMismatch {
                reason: "route registered_at must be finite".to_string(),
            });
        }
        let mut route_table = self.state.route_table_write();
        if sender.relay_id != entry.relay_id || !route_table.matches_sender(sender, true) {
            return Err(ControlError::OwnerMismatch);
        }
        let peer_address = route_table
            .get_peer(&entry.relay_id)
            .map(|peer| peer.address.clone())
            .ok_or(ControlError::OwnerMismatch)?;
        entry.address = peer_address;
        entry.server_id = None;
        entry.server_instance_id = None;
        entry.ipc_address = None;
        entry.locality = Locality::Peer;
        route_table.register_route(entry);
        Ok(())
    }

    pub(crate) fn withdraw_peer(
        &self,
        sender: PeerSender<'_>,
        name: String,
        relay_id: String,
        removed_at: f64,
    ) -> Result<(), ControlError> {
        validate_route_name(&name)?;
        self.validate_relay_id(sender.relay_id)?;
        self.validate_relay_id(&relay_id)?;
        let mut table = self.state.route_table_write();
        if sender.relay_id != relay_id || !table.matches_sender(sender, true) {
            return Err(ControlError::OwnerMismatch);
        }
        table.unregister_route_with_tombstone(&name, &relay_id, removed_at);
        Ok(())
    }

    pub(crate) fn force_leave_peer(&self, relay_id: &str) -> Result<(), ForceLeaveError> {
        crate::relay::validate_relay_id(relay_id).map_err(ForceLeaveError::InvalidRelayId)?;
        let mut table = self.state.route_table_write();
        let peer = table.force_leave_peer(relay_id)?;
        let revoked = self.state.detach_peer_transport(&peer);
        drop(table);
        revoked.close();
        Ok(())
    }

    /// IDs and sender/target distinction were checked by the peer wire boundary.
    pub(crate) fn force_leave_from_peer(&self, sender: PeerSender<'_>, relay_id: &str) -> bool {
        let mut table = self.state.route_table_write();
        if !table.matches_sender(sender, true) {
            return false;
        }
        let Ok(peer) = table.force_leave_peer(relay_id) else {
            return false;
        };
        let revoked = self.state.detach_peer_transport(&peer);
        drop(table);
        revoked.close();
        true
    }

    async fn probe_captured_owner(&self, replacement: &OwnerReplacementCandidate) -> OwnerProbe {
        let endpoint = match self
            .state
            .endpoint_context()
            .endpoint(replacement.address())
        {
            Ok(endpoint) => endpoint,
            Err(_) => return OwnerProbe::Stale,
        };
        let Ok(mut client) = self
            .state
            .clients
            .manage(|| IpcClient::with_endpoint(endpoint))
        else {
            // Local lifecycle or client-construction failure is not evidence
            // that the captured upstream owner is dead.
            return OwnerProbe::Stale;
        };
        match client.connect().await {
            Ok(()) => {
                let identity_matches = client.server_id() == replacement.entry.server_id.as_deref()
                    && client.server_instance_id()
                        == replacement.entry.server_instance_id.as_deref();
                if !identity_matches {
                    return OwnerProbe::Gone;
                }
                let expected = expected_contract_for_route(&replacement.entry);
                let route_probe = tokio::time::timeout(
                    self.state.config().control_timeout,
                    client.attest_route_for_registration(&expected),
                )
                .await;
                drop(client);
                match route_probe {
                    Ok(Ok(_)) => {
                        if self
                            .state
                            .matches_owner_token(&replacement.entry.name, &replacement.token)
                        {
                            OwnerProbe::Alive
                        } else {
                            OwnerProbe::Stale
                        }
                    }
                    Ok(
                        Err(c2_ipc::IpcError::RouteNotFound(_))
                        | Err(c2_ipc::IpcError::RouteRemoved { .. })
                        | Err(c2_ipc::IpcError::RouteClosed { .. })
                        | Err(c2_ipc::IpcError::ContractMismatch(_)),
                    ) => OwnerProbe::Gone,
                    Ok(Err(_)) | Err(_) => OwnerProbe::Stale,
                }
            }
            Err(c2_ipc::IpcError::Connect(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                OwnerProbe::Gone
            }
            Err(_) => OwnerProbe::Stale,
        }
    }
}

enum OwnerProbe {
    Alive,
    Gone,
    Stale,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::relay::RelayConfig;

    use crate::relay::peer::PeerEnvelope;
    use crate::relay::types::{PeerAddress, PeerInfo, PeerSnapshot, PeerStatus};

    struct NullDisseminator;

    impl crate::relay::disseminator::Disseminator for NullDisseminator {
        fn broadcast(
            &self,
            _envelope: PeerEnvelope,
            _peers: &[PeerSnapshot],
        ) -> Option<tokio::task::JoinHandle<()>> {
            None
        }
    }

    fn test_state() -> RelayState {
        RelayState::new(
            Arc::new(RelayConfig {
                relay_id: "relay-a".into(),
                advertise_url: "http://relay-a:8080".into(),
                ..Default::default()
            }),
            Arc::new(NullDisseminator),
        )
    }

    #[test]
    fn endpoint_validation_preserves_platform_default_logical_addresses() {
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        let state = RelayState::new_with_context(
            Arc::new(RelayConfig::default()),
            Arc::new(NullDisseminator),
            context,
        );
        let authority = RouteAuthority::new(&state);
        authority.target("grid", "server", "ipc://worker").unwrap();
        for address in ["worker", "http://worker", "ipc://", "ipc://../worker"] {
            assert!(
                matches!(
                    authority.target("grid", "server", address),
                    Err(ControlError::InvalidAddress { .. })
                ),
                "{address}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_validation_preserves_a_long_captured_directory_without_opening_it() {
        // Logical validation is pure. Directory opening and short socket
        // argument validation belong to the local transport at the IO boundary.
        let root = std::path::PathBuf::from(format!("/tmp/{}", "目录 with spaces/".repeat(32)));
        let context = c2_config::LocalEndpointContext::with_unix_root(&root).unwrap();
        let state = RelayState::new_with_context(
            Arc::new(RelayConfig::default()),
            Arc::new(NullDisseminator),
            context,
        );
        let default = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        default.endpoint("ipc://worker").unwrap();
        RouteAuthority::new(&state)
            .target("grid", "server", "ipc://worker")
            .unwrap();
    }

    fn peer_route(name: &str, relay_id: &str) -> RouteEntry {
        RouteEntry {
            name: name.into(),
            relay_id: relay_id.into(),
            address: PeerAddress::http(format!("http://{relay_id}:8080")),
            server_id: None,
            server_instance_id: None,
            ipc_address: None,
            crm_ns: "test.ns".into(),
            crm_name: "Grid".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            signature_hash: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .into(),
            max_payload_size: 1024,
            route_uid: None,
            locality: Locality::Peer,
            registered_at: 1000.0,
        }
    }

    #[test]
    fn authority_rejects_invalid_relay_id_before_peer_route_mutation() {
        let state = test_state();
        state.register_peer(PeerInfo {
            relay_id: "bad/relay".into(),
            address: PeerAddress::http("http://bad-relay:8080"),
            route_count: 0,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Alive,
        });

        let result = RouteAuthority::new(&state).announce_peer(
            PeerSender::http("bad/relay"),
            peer_route("grid", "bad/relay"),
        );

        match result {
            Err(ControlError::OwnerMismatch) => {}
            other => panic!(
                "expected invalid relay id to be rejected before mutation, got {:?}",
                other.err()
            ),
        }
        assert!(state.list_routes().is_empty());
    }
}
