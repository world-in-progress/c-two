use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

pub const MAX_DIRECT_ADDRS: usize = 16;

/// An authenticated mesh endpoint and its advertised connection hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IrohPeerAddr {
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_addrs: Vec<String>,
}

/// The address advertised for a relay in the mesh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerAddress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<IrohPeerAddr>,
}

impl PeerAddress {
    pub fn http(url: impl Into<String>) -> Self {
        Self {
            http_url: Some(url.into()),
            iroh: None,
        }
    }

    pub fn is_valid(&self) -> bool {
        (self.http_url.is_some() || self.iroh.is_some())
            && self.http_url.as_deref().is_none_or(crate::valid_relay_url)
            && self.iroh.as_ref().is_none_or(|address| {
                address.endpoint_id.len() == 64
                    && address
                        .endpoint_id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && address
                        .bridge_url
                        .as_deref()
                        .is_none_or(crate::valid_relay_url)
                    && address.direct_addrs.len() <= MAX_DIRECT_ADDRS
                    && address
                        .direct_addrs
                        .iter()
                        .all(|value| value.parse::<SocketAddr>().is_ok())
            })
    }

    pub fn display_target(&self) -> String {
        self.http_url.clone().unwrap_or_else(|| {
            format!(
                "iroh://{}",
                self.iroh
                    .as_ref()
                    .expect("validated peer address")
                    .endpoint_id
            )
        })
    }
}

/// Logical mesh lane of an active iroh connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerConnectionLane {
    Control,
    Data,
}

impl PeerConnectionLane {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Data => "data",
        }
    }
}

/// Whether this relay initiated or accepted an active iroh connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerConnectionSide {
    Initiator,
    Responder,
}

impl PeerConnectionSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initiator => "initiator",
            Self::Responder => "responder",
        }
    }
}

/// Transport path category for an active mesh connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerPathKind {
    DirectIpv4,
    DirectIpv6,
    Bridge,
    Other,
}

impl PeerPathKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DirectIpv4 => "direct_ipv4",
            Self::DirectIpv6 => "direct_ipv6",
            Self::Bridge => "bridge",
            Self::Other => "other",
        }
    }
}

fn deserialize_non_negative_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    validate_non_negative(f64::deserialize(deserializer)?)
}

fn deserialize_optional_non_negative_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<f64>::deserialize(deserializer)?
        .map(validate_non_negative)
        .transpose()
}

fn validate_non_negative<E: serde::de::Error>(value: f64) -> Result<f64, E> {
    if !value.is_finite() || value < 0.0 {
        return Err(E::custom("expected finite non-negative number"));
    }
    Ok(value)
}

/// Statistics for an open path on a live mesh connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerPathDiagnostics {
    pub path_id: u32,
    pub kind: PeerPathKind,
    pub selected: bool,
    #[serde(deserialize_with = "deserialize_non_negative_f64")]
    pub rtt_ms: f64,
    pub cwnd_bytes: u64,
    pub current_mtu: u16,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub sent_bytes: u64,
    pub lost_bytes: u64,
    pub congestion_events: u64,
    pub spurious_congestion_events: u64,
}

/// QUIC counters for a connection, including its previously closed paths.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConnectionStats {
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub sent_bytes: u64,
    pub lost_bytes: u64,
    pub udp_tx_datagrams: u64,
    pub udp_rx_datagrams: u64,
    pub udp_tx_bytes: u64,
    pub udp_rx_bytes: u64,
    pub add_address_tx: u64,
    pub add_address_rx: u64,
    pub remove_address_tx: u64,
    pub remove_address_rx: u64,
    pub reach_out_tx: u64,
    pub reach_out_rx: u64,
    pub path_challenge_tx: u64,
    pub path_challenge_rx: u64,
    pub path_response_tx: u64,
    pub path_response_rx: u64,
    pub path_abandon_tx: u64,
    pub path_abandon_rx: u64,
    pub max_data_tx: u64,
    pub max_data_rx: u64,
    pub data_blocked_tx: u64,
    pub data_blocked_rx: u64,
    pub stream_data_blocked_tx: u64,
    pub stream_data_blocked_rx: u64,
}

/// Read-only diagnostics for one live admitted iroh connection to a peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConnectionDiagnostics {
    pub lane: PeerConnectionLane,
    pub connection_id: usize,
    pub side: PeerConnectionSide,
    #[serde(default)]
    pub paths: Vec<PeerPathDiagnostics>,
    pub stats: PeerConnectionStats,
}

impl PeerConnectionDiagnostics {
    pub fn selected_path(&self) -> Option<&PeerPathDiagnostics> {
        self.paths.iter().find(|path| path.selected)
    }
}

/// Local relay's current mesh state, as served by the control listener.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshDiagnostics {
    pub enabled: bool,
    pub endpoint_id: Option<String>,
    pub portmapper_enabled: bool,
    pub bound_sockets: Vec<String>,
    pub direct_addrs: Vec<String>,
    pub home_relays: Vec<MeshHomeRelayStatus>,
    pub net_report: Option<MeshNetReport>,
    pub socket_metrics: Option<MeshSocketMetrics>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshHomeRelayStatus {
    pub url: String,
    pub connected: bool,
    pub last_error: Option<String>,
    pub auth_denied_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshRelayLatency {
    pub url: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_negative_f64")]
    pub ipv4_ms: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_non_negative_f64")]
    pub ipv6_ms: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_non_negative_f64")]
    pub https_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshNetReport {
    pub udp_v4: bool,
    pub udp_v6: bool,
    pub global_v4: Option<String>,
    pub global_v6: Option<String>,
    pub mapping_varies_by_dest_ipv4: Option<bool>,
    pub mapping_varies_by_dest_ipv6: Option<bool>,
    pub preferred_relay: Option<String>,
    pub relay_latencies: Vec<MeshRelayLatency>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshSocketMetrics {
    pub holepunch_attempts: u64,
    pub paths_direct: u64,
    pub paths_relay: u64,
    pub send_relay: u64,
    pub send_relay_queue_full: u64,
    pub recv_data_relay: u64,
    pub relay_conns_success: u64,
    pub relay_conns_failed: u64,
    pub relay_conns_closed: u64,
    pub relay_conns_ratelimited: u64,
    pub actor_tick_portmap_changed: u64,
    pub update_direct_addrs: u64,
}

#[cfg(test)]
mod tests {
    use super::MeshRelayLatency;
    use serde::Deserialize;
    use serde::de::value::{Error, F64Deserializer};

    #[test]
    fn mesh_relay_latency_accepts_only_finite_non_negative_samples() {
        let latency: MeshRelayLatency = serde_json::from_str(
            r#"{"url":"https://bridge.example/","ipv4_ms":0,"ipv6_ms":null,"https_ms":1.25}"#,
        )
        .unwrap();
        assert_eq!(latency.ipv4_ms, Some(0.0));
        assert_eq!(latency.ipv6_ms, None);
        assert_eq!(latency.https_ms, Some(1.25));

        for field in ["ipv4_ms", "ipv6_ms", "https_ms"] {
            let mut wire = serde_json::to_value(&latency).unwrap();
            wire[field] = (-1.0).into();
            assert!(MeshRelayLatency::deserialize(wire).is_err(), "{field}");
        }
        for sample in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let value = F64Deserializer::<Error>::new(sample);
            assert!(super::deserialize_non_negative_f64(value).is_err());
        }
    }
}
