//! Relay server configuration.

use c2_config::{
    ConfigError, ConfigResolver, DomainLimits, DomainLimitsOverrides, EnvCatalog, deadline_after,
    nonempty, validate_timeout,
};

use crate::bridge::{DEFAULT_BRIDGE_QUIC_PORT, valid_token};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const RELAY_ANTI_ENTROPY_INTERVAL: Duration = Duration::from_secs(60);
pub const MIN_CLUSTER_SECRET_LEN: usize = 32;

pub const EDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const EDGE_MAX_HEADER_LIST_SIZE: u32 = 64 * 1024;
pub const DEFAULT_RELAY_EDGE_MAX_CONNECTIONS: usize = 512;
pub const DEFAULT_RELAY_EDGE_MAX_CONCURRENT_STREAMS: u32 = 128;
pub const DEFAULT_RELAY_EDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_RELAY_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

fn valid_cluster_secret(value: &str) -> bool {
    value.len() >= MIN_CLUSTER_SECRET_LEN && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayEdgeTlsMode {
    ExplicitCert,
    AutoSelfSigned,
    Plaintext,
}

/// Configuration for the relay server.
#[derive(Clone)]
pub struct RelayConfig {
    /// Capacity shared by this relay's data plane.
    pub domain_limits: DomainLimits,
    /// Loopback control listen address.
    pub bind: String,
    /// Optional business and discovery listener.
    pub edge_bind: Option<String>,
    pub edge_max_connections: usize,
    pub edge_max_concurrent_streams: u32,
    pub edge_idle_timeout: Duration,
    pub request_body_idle_timeout: Duration,
    /// Wait for a synchronous business control request.
    pub control_timeout: Duration,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub tls_auto: bool,
    pub tls_san: Vec<String>,
    pub state_dir: Option<PathBuf>,
    pub insecure_plaintext: bool,
    /// Stable relay identifier. Default: "{hostname}_{pid}_{uuid8}".
    pub relay_id: String,
    /// A configured identity takes precedence over the persistent endpoint identity.
    pub relay_id_explicit: bool,
    pub bridge: Option<String>,
    pub disable_portmapper: bool,
    pub bridge_token: Option<String>,
    pub cluster_secret: Option<String>,
    /// Publicly reachable URL of this relay (e.g. "http://node1:8080").
    /// May name an external reverse proxy.
    pub advertise_url: String,
    /// Seed relay URLs for mesh bootstrap. Empty = standalone mode.
    pub seeds: Vec<String>,
    /// Heartbeat interval for peer liveness. 0 = disabled.
    pub heartbeat_interval: Duration,
    /// Consecutive heartbeat misses before marking peer Dead.
    pub heartbeat_miss_threshold: u32,
    /// Dead-peer health probe interval.
    pub dead_peer_probe_interval: Duration,
    /// Seed retry interval when no peers available.
    pub seed_retry_interval: Duration,
    /// Whether relay HTTP clients should honor system HTTP proxy variables.
    pub use_proxy: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            domain_limits: DomainLimits::default(),
            bind: "127.0.0.1:8080".into(),
            edge_bind: None,
            edge_max_connections: DEFAULT_RELAY_EDGE_MAX_CONNECTIONS,
            edge_max_concurrent_streams: DEFAULT_RELAY_EDGE_MAX_CONCURRENT_STREAMS,
            edge_idle_timeout: DEFAULT_RELAY_EDGE_IDLE_TIMEOUT,
            request_body_idle_timeout: DEFAULT_RELAY_REQUEST_BODY_IDLE_TIMEOUT,
            control_timeout: DEFAULT_RELAY_CONTROL_TIMEOUT,
            tls_cert: None,
            tls_key: None,
            tls_auto: false,
            tls_san: Vec::new(),
            state_dir: None,
            insecure_plaintext: false,
            relay_id: Self::generate_relay_id(),
            relay_id_explicit: false,
            bridge: None,
            disable_portmapper: false,
            bridge_token: None,
            cluster_secret: None,
            advertise_url: String::new(),
            seeds: Vec::new(),
            heartbeat_interval: Duration::from_secs(5),
            heartbeat_miss_threshold: 3,
            dead_peer_probe_interval: Duration::from_secs(30),
            seed_retry_interval: Duration::from_secs(10),
            use_proxy: false,
        }
    }
}

impl fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayConfig")
            .field("bind", &self.bind)
            .field("edge_bind", &self.edge_bind)
            .field("relay_id", &self.relay_id)
            .field("advertise_url", &self.advertise_url)
            .field("seeds", &self.seeds)
            .field("iroh_enabled", &self.iroh_enabled())
            .finish_non_exhaustive()
    }
}

impl RelayConfig {
    pub fn effective_edge_handshake_timeout(&self) -> Duration {
        self.edge_idle_timeout.min(EDGE_HANDSHAKE_TIMEOUT)
    }

    pub fn effective_portmapper_enabled(&self) -> bool {
        self.bridge.is_some() && !self.disable_portmapper
    }

    pub fn iroh_enabled(&self) -> bool {
        self.bridge.is_some()
            || self.cluster_secret.is_some()
            || self.seeds.iter().any(|seed| seed.starts_with("iroh://"))
    }

    pub fn derive_iroh_relay_id(endpoint_id: &[u8; 32]) -> String {
        format!("iroh-{}", hex::encode(&endpoint_id[..8]))
    }

    fn validate_iroh(&self) -> Result<Option<RelayBridgeSpec>, String> {
        let bridge = self
            .bridge
            .as_deref()
            .map(RelayBridgeSpec::parse)
            .transpose()?;
        if bridge.is_some() {
            if !self.bridge_token.as_deref().is_some_and(valid_token) {
                return Err(
                    "--bridge requires --bridge-token with printable ASCII and no whitespace"
                        .into(),
                );
            }
        } else if self.bridge_token.is_some() {
            return Err("--bridge-token requires --bridge".into());
        }
        if self.iroh_enabled()
            && self
                .cluster_secret
                .as_deref()
                .is_none_or(|value| !valid_cluster_secret(value))
        {
            return Err(format!(
                "iroh requires --cluster-secret with at least {MIN_CLUSTER_SECRET_LEN} printable ASCII characters and no whitespace"
            ));
        }
        if self.bridge_token.is_some() && self.bridge_token == self.cluster_secret {
            return Err("--cluster-secret and --bridge-token must differ".into());
        }
        if self.iroh_enabled() {
            for seed in &self.seeds {
                if !seed.starts_with("iroh://") {
                    return Err("iroh relays require iroh:// --seeds".into());
                }
                if IrohSeedAddr::parse(seed)?.direct_addr.is_none() && self.bridge.is_none() {
                    return Err("iroh seeds without --bridge require a direct @<SocketAddr>".into());
                }
            }
        }
        Ok(bridge)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_bridge_spec().map(|_| ())
    }

    /// Validate startup settings and retain the parsed bridge URL for the endpoint.
    pub fn validate_with_bridge_spec(&self) -> Result<Option<RelayBridgeSpec>, String> {
        validate_relay_id(&self.relay_id)?;
        if !listener_address(&self.bind).is_some_and(|addr| addr.ip().is_loopback()) {
            return Err(
                "--bind requires a loopback address and port; use --edge-bind for external traffic"
                    .into(),
            );
        }
        let bridge = self.validate_iroh()?;
        self.edge_tls_mode()?;
        if self.edge_max_connections == 0 {
            return Err("--edge-max-connections must be positive".into());
        }
        if self.edge_max_concurrent_streams == 0 {
            return Err("--edge-max-concurrent-streams must be positive".into());
        }
        for (flag, timeout) in [
            ("--edge-idle-timeout-secs", self.edge_idle_timeout),
            (
                "--request-body-idle-timeout-secs",
                self.request_body_idle_timeout,
            ),
        ] {
            if timeout.is_zero() || validate_timeout(timeout).is_err() {
                return Err(format!("{flag} must be a positive timeout in range"));
            }
        }
        if self.control_timeout.is_zero()
            || deadline_after(Instant::now(), self.control_timeout).is_err()
        {
            return Err("--control-timeout-secs must be a positive timeout in range".into());
        }
        if !self.advertise_url.is_empty() {
            let valid = url::Url::parse(&self.advertise_url)
                .ok()
                .is_some_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.host().is_some_and(|host| match host {
                            url::Host::Ipv4(ip) => !ip.is_unspecified(),
                            url::Host::Ipv6(ip) => !ip.is_unspecified(),
                            url::Host::Domain(_) => true,
                        })
                });
            if !valid {
                return Err("advertise_url must be an http(s) URL with a dialable host".into());
            }
        }
        self.domain_limits
            .validate()
            .map_err(|error| error.to_string())?;
        Ok(bridge)
    }

    pub fn generate_relay_id() -> String {
        let host = gethostname::gethostname().to_string_lossy().to_string();
        let pid = std::process::id();
        let uuid = uuid::Uuid::new_v4();
        Self::build_generated_relay_id(&host, pid, &uuid.to_string()[..8])
    }

    fn build_generated_relay_id(host: &str, pid: u32, suffix: &str) -> String {
        let tail = format!("_{pid}_{suffix}");

        let mut host = host
            .trim()
            .chars()
            .map(|ch| {
                if ch.is_control() || ch == '/' || ch == '\\' {
                    '_'
                } else {
                    ch
                }
            })
            .collect::<String>();
        if host.is_empty() || host == "." || host == ".." {
            host = "relay".to_string();
        }

        let max_host_bytes = 255usize.saturating_sub(tail.len()).max(1);
        if host.len() > max_host_bytes {
            let mut end = max_host_bytes;
            while !host.is_char_boundary(end) {
                end -= 1;
            }
            host.truncate(end);
            host = host.trim().to_string();
            if host.is_empty() || host == "." || host == ".." {
                host = "relay".to_string();
            }
        }

        format!("{host}{tail}")
    }

    /// Resolve the edge transport after validating mutually exclusive options.
    pub fn edge_tls_mode(&self) -> Result<Option<RelayEdgeTlsMode>, String> {
        use RelayEdgeTlsMode::*;
        let has_cert = self.tls_cert.is_some();
        if has_cert != self.tls_key.is_some() {
            return Err("--tls-cert and --tls-key must be set together".into());
        }
        if [has_cert, self.tls_auto, self.insecure_plaintext]
            .into_iter()
            .filter(|enabled| *enabled)
            .count()
            > 1
        {
            return Err(
                "--tls-cert/--tls-key, --tls-auto and --insecure-plaintext are mutually exclusive"
                    .into(),
            );
        }
        let Some(bind) = &self.edge_bind else {
            if has_cert
                || self.tls_auto
                || self.insecure_plaintext
                || !self.tls_san.is_empty()
                || (self.state_dir.is_some() && !self.iroh_enabled())
            {
                return Err("edge TLS settings require --edge-bind".into());
            }
            return Ok(None);
        };
        let addr = listener_address(bind).ok_or("invalid --edge-bind address or port")?;
        let mode = if has_cert {
            ExplicitCert
        } else if self.tls_auto || (!addr.ip().is_loopback() && !self.insecure_plaintext) {
            AutoSelfSigned
        } else {
            Plaintext
        };
        Ok(Some(mode))
    }

    pub fn local_bind_addr(&self) -> Option<SocketAddr> {
        listener_address(&self.bind)
    }

    pub fn edge_bind_addr(&self) -> Option<SocketAddr> {
        self.edge_bind.as_deref().and_then(listener_address)
    }

    /// An explicit external URL can name the front of a reverse proxy.
    pub fn effective_advertise_url(&self) -> String {
        if !self.advertise_url.is_empty() {
            return self.advertise_url.clone();
        }
        let Some(mut addr) = self.edge_bind_addr() else {
            return format!("http://{}", self.bind);
        };
        if addr.ip().is_unspecified() {
            // A wildcard socket is reachable through the matching loopback.
            addr.set_ip(if addr.is_ipv4() {
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            });
        }
        let scheme = match self.edge_tls_mode() {
            Ok(Some(RelayEdgeTlsMode::ExplicitCert | RelayEdgeTlsMode::AutoSelfSigned)) => "https",
            _ => "http",
        };
        format!("{scheme}://{addr}")
    }

    /// Base URL used by HTTP mesh peers.
    pub fn mesh_url(&self) -> String {
        if self.edge_bind.is_none() {
            self.effective_advertise_url()
        } else {
            format!("http://{}", self.bind)
        }
    }
}

fn listener_address(value: &str) -> Option<SocketAddr> {
    value.parse().ok().or_else(|| {
        let (host, port) = value.rsplit_once(':')?;
        if !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        Some(SocketAddr::from((
            [127, 0, 0, 1],
            port.parse::<u16>().ok()?,
        )))
    })
}

pub fn validate_relay_id(relay_id: &str) -> Result<(), String> {
    if relay_id.is_empty() {
        return Err("relay_id cannot be empty".into());
    }
    if relay_id.trim() != relay_id {
        return Err("relay_id cannot contain leading or trailing whitespace".into());
    }
    if relay_id == "." || relay_id == ".." || relay_id.contains('/') || relay_id.contains('\\') {
        return Err("relay_id cannot contain path separators".into());
    }
    if relay_id.chars().any(char::is_control) {
        return Err("relay_id cannot contain control characters".into());
    }
    if relay_id.len() > 255 {
        return Err("relay_id cannot exceed 255 bytes".to_string());
    }
    Ok(())
}

#[derive(Clone, Default)]
pub struct RelayConfigOverrides {
    pub bind: Option<String>,
    pub edge_max_connections: Option<usize>,
    pub edge_max_concurrent_streams: Option<u32>,
    pub edge_idle_timeout_secs: Option<f64>,
    pub request_body_idle_timeout_secs: Option<f64>,
    pub control_timeout_secs: Option<f64>,
    pub edge_bind: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub tls_auto: Option<bool>,
    pub tls_san: Option<Vec<String>>,
    pub state_dir: Option<PathBuf>,
    pub insecure_plaintext: Option<bool>,
    pub relay_id: Option<String>,
    pub bridge: Option<String>,
    pub disable_portmapper: Option<bool>,
    pub bridge_token: Option<String>,
    pub cluster_secret: Option<String>,
    pub advertise_url: Option<String>,
    pub seeds: Option<Vec<String>>,
    pub use_proxy: Option<bool>,
    pub domain_limits: DomainLimitsOverrides,
}

impl fmt::Debug for RelayConfigOverrides {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayConfigOverrides")
            .field("bind", &self.bind)
            .field("edge_bind", &self.edge_bind)
            .field("relay_id", &self.relay_id)
            .field("bridge_token_set", &self.bridge_token.is_some())
            .field("cluster_secret_set", &self.cluster_secret.is_some())
            .finish_non_exhaustive()
    }
}

/// Trust policy for a relay HTTPS connection.
const RELAY_BIND: &str = "C2_RELAY_BIND";
const RELAY_EDGE_BIND: &str = "C2_RELAY_EDGE_BIND";
const RELAY_EDGE_MAX_CONNECTIONS: &str = "C2_RELAY_EDGE_MAX_CONNECTIONS";
const RELAY_EDGE_MAX_CONCURRENT_STREAMS: &str = "C2_RELAY_EDGE_MAX_CONCURRENT_STREAMS";
const RELAY_EDGE_IDLE_TIMEOUT_SECS: &str = "C2_RELAY_EDGE_IDLE_TIMEOUT_SECS";
const RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS: &str = "C2_RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS";
const RELAY_CONTROL_TIMEOUT_SECS: &str = "C2_RELAY_CONTROL_TIMEOUT_SECS";
const RELAY_TLS_CERT: &str = "C2_RELAY_TLS_CERT";
const RELAY_TLS_KEY: &str = "C2_RELAY_TLS_KEY";
const RELAY_TLS_AUTO: &str = "C2_RELAY_TLS_AUTO";
const RELAY_TLS_SAN: &str = "C2_RELAY_TLS_SAN";
const RELAY_STATE_DIR: &str = "C2_RELAY_STATE_DIR";
const RELAY_INSECURE_PLAINTEXT: &str = "C2_RELAY_INSECURE_PLAINTEXT";
const RELAY_ID: &str = "C2_RELAY_ID";
const RELAY_ADVERTISE_URL: &str = "C2_RELAY_ADVERTISE_URL";
const RELAY_SEEDS: &str = "C2_RELAY_SEEDS";
const RELAY_BRIDGE: &str = "C2_RELAY_BRIDGE";
const RELAY_DISABLE_PORTMAPPER: &str = "C2_RELAY_DISABLE_PORTMAPPER";
const RELAY_BRIDGE_TOKEN: &str = "C2_RELAY_BRIDGE_TOKEN";
const RELAY_CLUSTER_SECRET: &str = "C2_RELAY_CLUSTER_SECRET";

pub const RELAY_ENV_KEYS: &[&str] = &[
    RELAY_BIND,
    RELAY_EDGE_BIND,
    RELAY_EDGE_MAX_CONNECTIONS,
    RELAY_EDGE_MAX_CONCURRENT_STREAMS,
    RELAY_EDGE_IDLE_TIMEOUT_SECS,
    RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS,
    RELAY_CONTROL_TIMEOUT_SECS,
    RELAY_TLS_CERT,
    RELAY_TLS_KEY,
    RELAY_TLS_AUTO,
    RELAY_TLS_SAN,
    RELAY_STATE_DIR,
    RELAY_INSECURE_PLAINTEXT,
    RELAY_ID,
    RELAY_ADVERTISE_URL,
    RELAY_SEEDS,
    RELAY_BRIDGE,
    RELAY_DISABLE_PORTMAPPER,
    RELAY_BRIDGE_TOKEN,
    RELAY_CLUSTER_SECRET,
];

pub fn resolve_relay_server(
    overrides: RelayConfigOverrides,
    catalog: &EnvCatalog,
) -> Result<RelayConfig, ConfigError> {
    let text = |explicit: Option<String>, key| match explicit.as_deref().and_then(nonempty) {
        Some(value) => Ok(Some(value.to_owned())),
        None => Ok::<_, ConfigError>(catalog.text(key)?.map(str::to_owned)),
    };
    let defaults = RelayConfig::default();
    let bind = text(overrides.bind, RELAY_BIND)?.unwrap_or(defaults.bind);
    let relay_id = text(overrides.relay_id, RELAY_ID)?;
    let advertise_url = text(overrides.advertise_url, RELAY_ADVERTISE_URL)?.unwrap_or_default();
    let seeds = match overrides.seeds {
        Some(seeds) => seeds,
        None => catalog
            .text(RELAY_SEEDS)?
            .into_iter()
            .flat_map(|value| value.split(',').filter_map(nonempty).map(str::to_owned))
            .collect(),
    };
    let config = RelayConfig {
        bind,
        edge_bind: text(overrides.edge_bind, RELAY_EDGE_BIND)?,
        edge_max_connections: catalog
            .integer(RELAY_EDGE_MAX_CONNECTIONS, overrides.edge_max_connections)?
            .unwrap_or(defaults.edge_max_connections),
        edge_max_concurrent_streams: catalog
            .integer(
                RELAY_EDGE_MAX_CONCURRENT_STREAMS,
                overrides.edge_max_concurrent_streams,
            )?
            .unwrap_or(defaults.edge_max_concurrent_streams),
        edge_idle_timeout: catalog
            .positive_timeout(
                RELAY_EDGE_IDLE_TIMEOUT_SECS,
                overrides.edge_idle_timeout_secs,
            )?
            .unwrap_or(defaults.edge_idle_timeout),
        request_body_idle_timeout: catalog
            .positive_timeout(
                RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS,
                overrides.request_body_idle_timeout_secs,
            )?
            .unwrap_or(defaults.request_body_idle_timeout),
        control_timeout: catalog
            .positive_timeout(RELAY_CONTROL_TIMEOUT_SECS, overrides.control_timeout_secs)?
            .unwrap_or(defaults.control_timeout),
        tls_cert: catalog.path_or(RELAY_TLS_CERT, overrides.tls_cert)?,
        tls_key: catalog.path_or(RELAY_TLS_KEY, overrides.tls_key)?,
        tls_auto: catalog.bool_or(RELAY_TLS_AUTO, overrides.tls_auto)?,
        tls_san: match overrides.tls_san {
            Some(names) => names,
            None => catalog
                .text(RELAY_TLS_SAN)?
                .into_iter()
                .flat_map(|names| names.split(',').filter_map(nonempty).map(str::to_owned))
                .collect(),
        },
        state_dir: catalog.path_or(RELAY_STATE_DIR, overrides.state_dir)?,
        insecure_plaintext: catalog
            .bool_or(RELAY_INSECURE_PLAINTEXT, overrides.insecure_plaintext)?,
        relay_id_explicit: relay_id.is_some(),
        relay_id: relay_id.unwrap_or(defaults.relay_id),
        bridge: catalog.raw_or(RELAY_BRIDGE, overrides.bridge)?,
        disable_portmapper: catalog
            .bool_or(RELAY_DISABLE_PORTMAPPER, overrides.disable_portmapper)?,
        bridge_token: catalog.raw_or(RELAY_BRIDGE_TOKEN, overrides.bridge_token)?,
        cluster_secret: catalog.raw_or(RELAY_CLUSTER_SECRET, overrides.cluster_secret)?,
        advertise_url,
        seeds,
        use_proxy: ConfigResolver::resolve_relay_use_proxy(overrides.use_proxy, catalog)?,
        domain_limits: ConfigResolver::resolve_domain_limits(&overrides.domain_limits, catalog)?,
        ..defaults
    };
    config.validate().map_err(ConfigError::new)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_id_rejects_path_like_or_control_values() {
        for value in [
            "",
            "../escape",
            "bad/name",
            "bad\\name",
            ".",
            "..",
            " leading",
            "trailing ",
            "bad\nrelay",
        ] {
            assert!(
                validate_relay_id(value).is_err(),
                "relay_id should be rejected: {value:?}"
            );
        }
        let too_long = "x".repeat(256);
        assert!(validate_relay_id(&too_long).is_err());
    }

    #[test]
    fn relay_id_accepts_generated_style_values() {
        validate_relay_id("host_1234_abcd1234").unwrap();
        validate_relay_id("relay-a").unwrap();
    }

    #[test]
    fn relay_config_rejects_invalid_relay_id() {
        let config = RelayConfig {
            relay_id: "bad\nrelay".to_string(),
            ..RelayConfig::default()
        };

        let err = config
            .validate()
            .expect_err("relay config should reject invalid relay_id");

        assert!(err.contains("relay_id"));
    }

    #[test]
    fn generated_relay_id_truncates_long_hostname_to_valid_id() {
        let host = "h".repeat(300);
        let relay_id = RelayConfig::build_generated_relay_id(&host, 1234, "abcd1234");

        assert!(relay_id.ends_with("_1234_abcd1234"));
        assert!(relay_id.len() <= 255);
        validate_relay_id(&relay_id).unwrap();
    }

    #[test]
    fn generated_relay_id_sanitizes_invalid_hostname_characters() {
        let relay_id = RelayConfig::build_generated_relay_id("bad/host\n", 1234, "abcd1234");

        assert!(!relay_id.contains('/'));
        assert!(!relay_id.contains('\n'));
        validate_relay_id(&relay_id).unwrap();
    }

    #[test]
    fn iroh_rejects_weak_cluster_secrets() {
        let valid = "a".repeat(MIN_CLUSTER_SECRET_LEN);
        let mut config = RelayConfig {
            bridge: Some("https://bridge.example.org?quic=off".into()),
            bridge_token: Some("bridge-only".into()),
            ..RelayConfig::default()
        };
        for invalid in [
            None,
            Some("a".into()),
            Some("a".repeat(MIN_CLUSTER_SECRET_LEN - 1)),
            Some(format!("{valid} ")),
            Some(format!("{valid}\n")),
            Some(format!("{valid}\t")),
            Some(format!("{valid}é")),
        ] {
            config.cluster_secret = invalid;
            let error = config.validate().unwrap_err();
            assert!(error.contains("at least 32 printable ASCII characters and no whitespace"));
        }
        config.cluster_secret = Some(valid);
        config.validate().unwrap();
    }

    #[test]
    fn iroh_relay_rejects_http_seeds() {
        let config = RelayConfig {
            cluster_secret: Some("mesh-secret-fixture-0123456789abcdef".into()),
            seeds: vec!["http://127.0.0.1:8081".into()],
            ..RelayConfig::default()
        };

        let err = config
            .validate()
            .expect_err("iroh relay should reject http:// seeds");
        assert!(err.contains("iroh://"));
    }
}

fn lower_hex_32(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).ok()?;
    Some(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayBridgeSpec {
    base_url: String,
    cert_sha256: Option<[u8; 32]>,
    quic_port: Option<u16>,
}

impl RelayBridgeSpec {
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || {
            "--bridge requires https://host[:port][?pin=<64-lower-hex>&quic=<port|off>]".to_owned()
        };
        let rest = value.strip_prefix("https://").ok_or_else(invalid)?;
        if value.contains(['#', '\\']) || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid());
        }
        let (base, query) = rest
            .split_once('?')
            .map_or((rest, None), |(base, query)| (base, Some(query)));
        let authority = base.strip_suffix('/').unwrap_or(base);
        if authority.is_empty() || authority.contains(['/', '@', '*']) || authority.ends_with(':') {
            return Err(invalid());
        }
        let url = url::Url::parse(value).map_err(|_| invalid())?;
        let dialable = match url.host() {
            Some(url::Host::Ipv4(ip)) => !ip.is_unspecified(),
            Some(url::Host::Ipv6(ip)) => {
                !ip.is_unspecified()
                    && ip
                        .to_ipv4_mapped()
                        .is_none_or(|mapped| !mapped.is_unspecified())
            }
            Some(url::Host::Domain(host)) => {
                let host = host.strip_suffix('.').unwrap_or(host);
                host.len() <= 253
                    && host.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
            }
            None => false,
        };
        if !dialable || url.port() == Some(0) {
            return Err(invalid());
        }

        let mut cert_sha256 = None;
        let mut quic = None;
        if let Some(query) = query {
            for parameter in query.split('&') {
                match parameter.split_once('=') {
                    Some(("pin", pin)) if cert_sha256.is_none() => {
                        cert_sha256 = Some(
                            lower_hex_32(pin)
                                .ok_or("--bridge pin must be 64 lowercase hex digits")?,
                        );
                    }
                    Some(("quic", port)) if quic.is_none() => {
                        quic = Some(match port {
                            "off" => None,
                            port => Some(
                                port.parse::<u16>()
                                    .ok()
                                    .filter(|p| *p != 0 && port.bytes().all(|b| b.is_ascii_digit()))
                                    .ok_or("--bridge quic must be off or a port in 1..=65535")?,
                            ),
                        });
                    }
                    _ => return Err(invalid()),
                }
            }
        }

        Ok(Self {
            base_url: url.origin().ascii_serialization(),
            cert_sha256,
            quic_port: quic.unwrap_or(Some(DEFAULT_BRIDGE_QUIC_PORT)),
        })
    }

    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    pub fn cert_sha256(&self) -> Option<[u8; 32]> {
        self.cert_sha256
    }

    pub fn quic_port(&self) -> Option<u16> {
        self.quic_port
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrohSeedAddr {
    pub endpoint_id: [u8; 32],
    pub direct_addr: Option<SocketAddr>,
}

impl IrohSeedAddr {
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid =
            || "iroh seed requires iroh://<64-lower-hex-endpoint-id>[@<SocketAddr>]".to_owned();
        let value = value.strip_prefix("iroh://").ok_or_else(invalid)?;
        let (id, addr) = value
            .split_once('@')
            .map_or((value, None), |(id, addr)| (id, Some(addr)));
        let endpoint_id = lower_hex_32(id).ok_or_else(invalid)?;
        let direct_addr = addr.map(str::parse).transpose().map_err(|_| invalid())?;
        Ok(Self {
            endpoint_id,
            direct_addr,
        })
    }
}

#[cfg(test)]
mod bridge_spec_tests {
    use super::*;

    #[test]
    fn bridge_url_keeps_only_normalized_origin_and_exposes_validated_parameters() {
        let hex = "ab".repeat(32);
        let parsed =
            RelayBridgeSpec::parse(&format!("https://[::1]:8443/?pin={hex}&quic=65535")).unwrap();
        assert_eq!(parsed.base_url(), "https://[::1]:8443");
        assert_eq!(parsed.cert_sha256(), Some([0xab; 32]));
        assert_eq!(parsed.quic_port(), Some(65535));
        assert_eq!(
            RelayBridgeSpec::parse("https://example.org")
                .unwrap()
                .quic_port(),
            Some(7842)
        );
        assert_eq!(
            RelayBridgeSpec::parse("https://example.org?quic=off")
                .unwrap()
                .quic_port(),
            None
        );
        for value in [
            "http://example.org",
            "https://",
            "https:///example.org",
            "https://0.0.0.0",
            "https://[::]",
            "https://[::ffff:0.0.0.0]",
            "https://.",
            "https://a..example.org",
            "https://*.example.org",
            "https://example.org:65536",
            "https://example.org:0",
            "https://@example.org",
            "https://user@example.org",
            "https://example.org/#",
            "https://example.org/path/..",
            "https://example.org?pin=",
            "https://example.org?unknown=a",
            "https://example.org?quic=off&quic=1",
            "https://example.org?quic=0",
            "https://example.org?quic=+1",
            "https://example.org?quic=65536",
            "https://example.org?quic=off&",
        ] {
            assert!(RelayBridgeSpec::parse(value).is_err(), "{value}");
        }
        assert!(
            RelayBridgeSpec::parse(&format!("https://example.org?pin={hex}&pin={hex}")).is_err()
        );
        assert!(
            RelayBridgeSpec::parse(&format!("https://example.org?pin={}", hex.to_uppercase()))
                .is_err()
        );
    }

    #[test]
    fn seed_syntax_preserves_binary_identity_and_direct_hint() {
        let hex = "ab".repeat(32);
        let parsed = IrohSeedAddr::parse(&format!("iroh://{hex}@[::1]:1234")).unwrap();
        assert_eq!(parsed.endpoint_id, [0xab; 32]);
        assert_eq!(parsed.direct_addr, Some("[::1]:1234".parse().unwrap()));
        assert_eq!(
            IrohSeedAddr::parse(&format!("iroh://{hex}"))
                .unwrap()
                .direct_addr,
            None
        );
        for value in [
            format!("iroh://{}", hex.to_uppercase()),
            format!("iroh://{hex}@"),
            format!("iroh://{hex}@localhost:9"),
            format!("iroh://{hex}@127.0.0.1:65536"),
            format!("iroh://{hex}/"),
        ] {
            assert!(IrohSeedAddr::parse(&value).is_err(), "{value}");
        }
    }
}

#[cfg(test)]
#[path = "config/tests.rs"]
mod tests_resolver;
