//! Private iroh relay for address discovery and encrypted packet forwarding.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

mod config;

pub(crate) use config::valid_token;
pub use config::{
    BRIDGE_ENV_KEYS, BridgeConfig, BridgeConfigOverrides, DEFAULT_BRIDGE_QUIC_PORT, resolve_bridge,
};
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig, Server,
    ServerConfig, TlsConfig,
};
use parking_lot::Mutex;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};

use crate::private_state::{
    constant_time_eq, persistent_hex32, persistent_tls_identity, state_dir,
};

const AUTH_WARN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct AuthWarnLimiter {
    last_warning: Option<Instant>,
    suppressed: u64,
}

impl AuthWarnLimiter {
    fn record(&mut self, now: Instant) -> Option<u64> {
        if self
            .last_warning
            .is_some_and(|last| now.duration_since(last) < AUTH_WARN_INTERVAL)
        {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.last_warning = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

struct BridgeAccessControl {
    token_digest: [u8; 32],
    auth_warnings: Mutex<AuthWarnLimiter>,
}

impl std::fmt::Debug for BridgeAccessControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeAccessControl")
            .finish_non_exhaustive()
    }
}

impl AccessControl for BridgeAccessControl {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let reason = match request.auth_token() {
            Some(token)
                if constant_time_eq(
                    &Sha256::digest(token.as_bytes()).into(),
                    &self.token_digest,
                ) =>
            {
                return Access::Allow;
            }
            Some(_) => "invalid bridge token",
            None => "missing bridge token",
        };
        let warning = self.auth_warnings.lock().record(Instant::now());
        if let Some(suppressed) = warning {
            tracing::warn!(reason, suppressed, "bridge connection denied");
        }
        Access::Deny {
            reason: Some(reason.into()),
        }
    }
}

pub struct BridgeServer {
    server: Server,
    leaf_sha256: [u8; 32],
    token_path: Option<PathBuf>,
    self_signed: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BridgeMetricsSnapshot {
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub send_packets_sent: u64,
    pub send_packets_recv: u64,
    pub send_packets_dropped: u64,
    pub send_packets_dropped_recipient_queue: u64,
    pub accepts: u64,
    pub disconnects: u64,
}

impl BridgeServer {
    pub async fn start(config: BridgeConfig) -> Result<Self, String> {
        let (bind, quic_bind) = config.validated_listen_addresses()?;
        let self_signed = config.tls_cert.is_none();
        let state = (self_signed || config.token.is_none())
            .then(|| state_dir(config.state_dir.as_deref(), ".c4-bridge"))
            .transpose()?;
        let (cert_path, key_path) = if let (Some(cert), Some(key)) =
            (config.tls_cert, config.tls_key)
        {
            (cert, key)
        } else {
            let mut names = BTreeSet::from(["localhost".into(), "127.0.0.1".into(), "::1".into()]);
            if !bind.ip().is_unspecified() {
                names.insert(bind.ip().to_string());
            }
            persistent_tls_identity(
                state.as_deref().expect("automatic certificate state"),
                "bridge",
                names.into_iter().collect(),
            )?
        };
        let (token_digest, token_path) = match config.token {
            Some(token) => (Sha256::digest(token.as_bytes()).into(), None),
            None => {
                let dir = state.as_deref().expect("automatic token state");
                let token = hex::encode(persistent_hex32(dir, "bridge-token")?);
                (
                    Sha256::digest(token.as_bytes()).into(),
                    Some(dir.join("bridge-token")),
                )
            }
        };

        let certs = CertificateDer::pem_file_iter(&cert_path)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| format!("read bridge certificate {}: {error}", cert_path.display()))?;
        let leaf = certs.first().ok_or("bridge certificate chain is empty")?;
        let leaf_sha256 = Sha256::digest(leaf.as_ref()).into();
        let key = PrivateKeyDer::from_pem_file(&key_path)
            .map_err(|error| format!("read bridge private key {}: {error}", key_path.display()))?;
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| format!("invalid bridge TLS identity: {error}"))?;

        let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(TlsConfig::new(bind, CertConfig::Manual { server_config }));
        relay.access = Arc::new(BridgeAccessControl {
            token_digest,
            auth_warnings: Mutex::default(),
        });
        let mut cfg = ServerConfig::default();
        cfg.relay = Some(relay);
        cfg.quic = quic_bind.map(QuicConfig::new);
        let server = Server::spawn(cfg)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            server,
            leaf_sha256,
            token_path,
            self_signed,
        })
    }

    pub fn https_addr(&self) -> SocketAddr {
        self.server.https_addr().expect("HTTPS bridge listener")
    }

    pub fn quic_addr(&self) -> Option<SocketAddr> {
        self.server.quic_addr()
    }

    pub fn leaf_sha256(&self) -> [u8; 32] {
        self.leaf_sha256
    }

    pub fn metrics_snapshot(&self) -> BridgeMetricsSnapshot {
        let metrics = &self.server.metrics().server;
        BridgeMetricsSnapshot {
            bytes_sent: metrics.bytes_sent.get(),
            bytes_recv: metrics.bytes_recv.get(),
            send_packets_sent: metrics.send_packets_sent.get(),
            send_packets_recv: metrics.send_packets_recv.get(),
            send_packets_dropped: metrics.send_packets_dropped.get(),
            send_packets_dropped_recipient_queue: metrics
                .send_packets_dropped_recipient_queue
                .get(),
            accepts: metrics.accepts.get(),
            disconnects: metrics.disconnects.get(),
        }
    }

    /// Path to the owner-only token file when using a generated token.
    pub fn token_path(&self) -> Option<&Path> {
        self.token_path.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn read_token_for_test(&self) -> String {
        std::fs::read_to_string(self.token_path().expect("automatic bridge token")).unwrap()
    }

    pub fn bridge_url_template(&self) -> String {
        let addr = self.https_addr();
        let mut url = if addr.ip().is_unspecified() {
            format!("https://<HOST>:{}", addr.port())
        } else {
            format!("https://{addr}")
        };
        if self.self_signed {
            url.push_str(&format!("?pin={}", hex::encode(self.leaf_sha256)));
        }
        let quic = match self.quic_addr().map(|addr| addr.port()) {
            Some(DEFAULT_BRIDGE_QUIC_PORT) => return url,
            Some(port) => port.to_string(),
            None => "off".into(),
        };
        url.push(if self.self_signed { '&' } else { '?' });
        url.push_str(&format!("quic={quic}"));
        url
    }

    pub async fn wait(&mut self) -> Result<(), String> {
        self.server
            .join()
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    pub async fn stop(self) -> Result<(), String> {
        self.server
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::RelayBridgeSpec;
    use c2_config::RelayTlsTrust;
    use futures::StreamExt;
    use iroh::{
        Endpoint, NetReportConfig, RelayMode, Watcher,
        endpoint::{PortmapperConfig, presets},
    };
    use iroh_relay::tls::CaTlsConfig;
    use tokio::time::timeout;

    fn bridge_config(parent: &Path) -> BridgeConfig {
        BridgeConfig {
            bind: "127.0.0.1:0".into(),
            quic_bind: None,
            state_dir: Some(parent.join("bridge")),
            ..BridgeConfig::default()
        }
    }

    #[test]
    fn bridge_auth_warnings_aggregate_within_five_seconds() {
        let mut limiter = AuthWarnLimiter::default();
        let now = Instant::now();
        assert_eq!(limiter.record(now), Some(0));
        assert_eq!(limiter.record(now + Duration::from_secs(1)), None);
        assert_eq!(limiter.record(now + Duration::from_millis(4999)), None);
        assert_eq!(limiter.record(now + Duration::from_secs(5)), Some(2));
        assert_eq!(limiter.record(now + Duration::from_secs(10)), Some(0));
    }

    #[tokio::test]
    async fn bridge_persists_identity_and_starts_without_quic() {
        let parent = tempfile::tempdir().unwrap();
        let config = bridge_config(parent.path());
        let bridge = BridgeServer::start(config.clone()).await.unwrap();
        let expected_pin = bridge.leaf_sha256();
        let token_path = parent.path().join("bridge").join("bridge-token");
        assert_eq!(bridge.token_path(), Some(token_path.as_path()));
        let token = bridge.read_token_for_test();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(bridge.quic_addr(), None);
        assert!(bridge.server.http_addr().unwrap().ip().is_loopback());
        bridge.stop().await.unwrap();

        let bridge = BridgeServer::start(config).await.unwrap();
        assert_eq!(bridge.leaf_sha256(), expected_pin);
        assert_eq!(bridge.token_path(), Some(token_path.as_path()));
        assert!(bridge.read_token_for_test() == token);
        let spec = RelayBridgeSpec::parse(&bridge.bridge_url_template()).unwrap();
        assert_eq!(spec.cert_sha256(), Some(expected_pin));
        assert_eq!(spec.quic_port(), None);
        bridge.stop().await.unwrap();
    }

    #[tokio::test]
    async fn bridge_with_explicit_token_has_no_token_path() {
        let parent = tempfile::tempdir().unwrap();
        let mut config = bridge_config(parent.path());
        config.token = Some("configured-bridge-test-token".into());
        let state = config.state_dir.clone().unwrap();
        let bridge = BridgeServer::start(config).await.unwrap();
        assert_eq!(bridge.token_path(), None);
        assert!(!state.join("bridge-token").exists());
        bridge.stop().await.unwrap();
    }

    #[tokio::test]
    async fn bridge_metrics_distinguish_packet_drop_counters() {
        let parent = tempfile::tempdir().unwrap();
        let bridge = BridgeServer::start(bridge_config(parent.path()))
            .await
            .unwrap();
        assert_eq!(bridge.metrics_snapshot(), BridgeMetricsSnapshot::default());
        let metrics = &bridge.server.metrics().server;
        metrics.send_packets_dropped.inc_by(2);
        metrics.send_packets_dropped_recipient_queue.inc_by(5);
        assert_eq!(
            bridge.metrics_snapshot(),
            BridgeMetricsSnapshot {
                send_packets_dropped: 2,
                send_packets_dropped_recipient_queue: 5,
                ..BridgeMetricsSnapshot::default()
            }
        );
        bridge.stop().await.unwrap();
    }

    #[tokio::test]
    async fn bridge_accepts_only_its_token_over_pinned_tls() {
        let parent = tempfile::tempdir().unwrap();
        let bridge = BridgeServer::start(bridge_config(parent.path()))
            .await
            .unwrap();
        let spec = RelayBridgeSpec::parse(&bridge.bridge_url_template()).unwrap();
        let expected_pin = spec.cert_sha256().unwrap();
        let token = bridge.read_token_for_test();
        let mut net_report = NetReportConfig::default();
        net_report.captive_portal_check = false;
        for candidate in [None, Some("wrong-token"), Some(token.as_str())] {
            let mut relay = iroh::RelayConfig::new(spec.base_url().parse().unwrap(), None);
            if let Some(candidate) = candidate {
                relay = relay.with_auth_token(candidate);
            }
            let ep = Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .portmapper_config(PortmapperConfig::Disabled)
                .net_report_config(net_report.clone())
                .relay_mode(RelayMode::Custom(relay.into()))
                .ca_tls_config(CaTlsConfig::custom_server_cert_verifier(Arc::new(
                    move |provider| {
                        c2_http::tls::relay_server_cert_verifier(
                            &RelayTlsTrust::CertSha256(expected_pin),
                            provider,
                        )
                        .map_err(std::io::Error::other)
                    },
                )))
                .bind()
                .await
                .unwrap();
            if candidate == Some(token.as_str()) {
                timeout(Duration::from_secs(10), ep.online()).await.unwrap();
            } else {
                let reason = if candidate.is_some() {
                    "invalid bridge token"
                } else {
                    "missing bridge token"
                };
                let mut status = ep.home_relay_status().stream();
                timeout(Duration::from_secs(10), async {
                    while let Some(relays) = status.next().await {
                        assert!(!relays.iter().any(|relay| relay.is_connected()));
                        if relays
                            .iter()
                            .any(|relay| relay.auth_denied_reason() == Some(reason))
                        {
                            return;
                        }
                    }
                    panic!("relay status ended before token denial");
                })
                .await
                .unwrap();
            }
            ep.close().await;
        }
        bridge.stop().await.unwrap();
    }
}
