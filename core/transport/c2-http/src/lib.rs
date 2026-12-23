//! C-Two HTTP client and wire codecs.

mod error;
pub use error::HttpError;

pub mod client;
pub mod http_wire;
pub use http_wire::{
    CALL_PATH, KEYED_PATH, OUTCOME_PATH, RECOVER_PATH, TOPIC_CONFIRM_PATH, TOPIC_SUBSCRIBE_PATH,
    decode_control_error,
};

pub mod outcome_wire;
pub mod payload;
pub mod peer_wire;
pub use peer_wire::{
    IrohPeerAddr, MeshDiagnostics, MeshHomeRelayStatus, MeshNetReport, MeshRelayLatency,
    MeshSocketMetrics, PeerAddress, PeerConnectionDiagnostics, PeerConnectionLane,
    PeerConnectionSide, PeerConnectionStats, PeerPathDiagnostics, PeerPathKind,
};
pub mod send_budget;
pub mod stream_wire;
pub mod topic_wire;

pub mod tls;
pub use tls::{relay_client_builder, relay_tls_config};

/// Validate a relay base URL before opening a business or control path.
pub fn valid_relay_url(url: &str) -> bool {
    parse_relay_url(url).is_some()
}

fn parse_relay_url(url: &str) -> Option<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(parsed)
}
