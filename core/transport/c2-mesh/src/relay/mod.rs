//! C-Two HTTP relay server — bridges HTTP requests to IPC.

#[cfg(test)]
macro_rules! test_commit_registration {
    (
        $state:expr,
        $name:expr,
        $server_id:expr,
        $server_instance_id:expr,
        $address:expr,
        $crm_ns:expr,
        $crm_name:expr,
        $crm_ver:expr,
        $abi_hash:expr,
        $signature_hash:expr,
        $max_payload_size:expr,
        $route_uid:expr,
        $replacement:expr $(,)?
    ) => {{
        ($state).commit_register_upstream($crate::relay::authority::LocalRegistration {
            owner: $crate::relay::authority::LocalRouteOwner {
                name: $name,
                server_id: $server_id,
                server_instance_id: $server_instance_id,
                address: $address,
            },
            contract: $crate::relay::authority::AttestedRouteContract {
                crm_ns: $crm_ns,
                crm_name: $crm_name,
                crm_ver: $crm_ver,
                abi_hash: $abi_hash,
                signature_hash: $signature_hash,
                max_payload_size: $max_payload_size,
                route_uid: $route_uid,
            },
            replacement: $replacement,
            intent: None,
        })
    }};
}

#[cfg(test)]
mod admission_tests;
pub use authority::{UpstreamTarget, UpstreamTargets};
pub(crate) mod authority;
pub(crate) mod background;
pub(crate) mod client_lifecycle;
#[cfg(test)]
mod client_lifecycle_tests;
mod compression;
mod config;
pub(crate) mod conn_pool;
pub(crate) mod disseminator;
#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod force_leave_tests;
pub(crate) mod forwarding;
#[cfg(test)]
mod forwarding_tests;
pub(crate) mod gossip;
pub mod iroh_transport;
#[cfg(test)]
mod memory_tests;
#[cfg(test)]
mod mesh_forward_tests;
#[cfg(test)]
mod mesh_stream_tests;
pub(crate) mod peer;
pub(crate) mod peer_client;
pub(crate) mod peer_forward;
pub(crate) mod peer_handlers;
#[cfg(test)]
mod route_identity_tests;
pub(crate) mod route_table;
pub(crate) mod router;
pub mod server;
pub(crate) mod state;
pub(crate) mod stream_control;
#[cfg(test)]
mod stream_tests;
pub(crate) mod streaming;
#[cfg(test)]
pub(crate) mod test_support;
mod tls;
pub(crate) mod topic_hub;
pub(crate) mod topic_remote;
mod transport;
pub(crate) mod types;
pub(crate) mod upstream_control;
pub(crate) mod url;

pub use config::{
    DEFAULT_RELAY_EDGE_IDLE_TIMEOUT, DEFAULT_RELAY_EDGE_MAX_CONCURRENT_STREAMS,
    DEFAULT_RELAY_EDGE_MAX_CONNECTIONS, DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
    EDGE_HANDSHAKE_TIMEOUT, EDGE_MAX_HEADER_LIST_SIZE, IrohSeedAddr, MIN_CLUSTER_SECRET_LEN,
    RELAY_ANTI_ENTROPY_INTERVAL, RELAY_ENV_KEYS, RelayBridgeSpec, RelayConfig,
    RelayConfigOverrides, RelayEdgeTlsMode, resolve_relay_server, validate_relay_id,
};
pub use server::{RelayControlError, RelayServer, RelayServerOptions, RelayShutdownReceipt};
pub use types::{
    IrohPeerAddr, LocalPeerView, PeerAddress, PeerConnectionDiagnostics, PeerConnectionLane,
    PeerConnectionSide, PeerPathDiagnostics, PeerPathKind,
};
