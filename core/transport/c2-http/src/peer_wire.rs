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

/// Selected transport path category for an active iroh connection.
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
    let value = f64::deserialize(deserializer)?;
    if !value.is_finite() || value < 0.0 {
        return Err(serde::de::Error::custom(
            "expected finite non-negative number",
        ));
    }
    Ok(value)
}

/// Selected path statistics sampled from a live iroh connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerPathDiagnostics {
    pub path_id: u32,
    pub kind: PeerPathKind,
    #[serde(deserialize_with = "deserialize_non_negative_f64")]
    pub rtt_ms: f64,
    pub cwnd_bytes: u64,
    pub current_mtu: u16,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub sent_bytes: u64,
}

/// Read-only diagnostics for one live admitted iroh connection to a peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConnectionDiagnostics {
    pub lane: PeerConnectionLane,
    pub connection_id: usize,
    pub side: PeerConnectionSide,
    #[serde(default)]
    pub selected_path: Option<PeerPathDiagnostics>,
}
