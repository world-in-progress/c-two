//! Configuration for the private iroh bridge.

use std::{fmt, net::SocketAddr, path::PathBuf};

use c2_config::{ConfigError, EnvCatalog};

pub const DEFAULT_BRIDGE_QUIC_PORT: u16 = 7842;

#[derive(Clone)]
pub struct BridgeConfig {
    pub bind: String,
    pub quic_bind: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub token: Option<String>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8443".into(),
            quic_bind: Some(format!("0.0.0.0:{DEFAULT_BRIDGE_QUIC_PORT}")),
            tls_cert: None,
            tls_key: None,
            state_dir: None,
            token: None,
        }
    }
}

impl fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeConfig")
            .field("bind", &self.bind)
            .field("quic_bind", &self.quic_bind)
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("state_dir", &self.state_dir)
            .field("token", &self.token.as_ref().map_or("auto", |_| "explicit"))
            .finish()
    }
}

impl BridgeConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.validated_listen_addresses().map(|_| ())
    }

    pub fn validated_listen_addresses(&self) -> Result<(SocketAddr, Option<SocketAddr>), String> {
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err("--tls-cert and --tls-key must be set together".into());
        }
        if self
            .token
            .as_deref()
            .is_some_and(|value| !valid_token(value))
        {
            return Err("--token must contain printable ASCII without whitespace".into());
        }
        let bind = self
            .bind
            .parse()
            .map_err(|_| "invalid bridge --bind address or port")?;
        let quic_bind = self
            .quic_bind
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| "invalid bridge --quic-bind address or port")?;
        Ok((bind, quic_bind))
    }
}

pub(crate) fn valid_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

const BRIDGE_BIND: &str = "C2_BRIDGE_BIND";
const BRIDGE_QUIC_BIND: &str = "C2_BRIDGE_QUIC_BIND";
const BRIDGE_TLS_CERT: &str = "C2_BRIDGE_TLS_CERT";
const BRIDGE_TLS_KEY: &str = "C2_BRIDGE_TLS_KEY";
const BRIDGE_STATE_DIR: &str = "C2_BRIDGE_STATE_DIR";
const BRIDGE_TOKEN: &str = "C2_BRIDGE_TOKEN";

pub const BRIDGE_ENV_KEYS: &[&str] = &[
    BRIDGE_BIND,
    BRIDGE_QUIC_BIND,
    BRIDGE_TLS_CERT,
    BRIDGE_TLS_KEY,
    BRIDGE_STATE_DIR,
    BRIDGE_TOKEN,
];

#[derive(Clone, Default)]
pub struct BridgeConfigOverrides {
    pub bind: Option<String>,
    pub quic_bind: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub token: Option<String>,
}

pub fn resolve_bridge(
    overrides: BridgeConfigOverrides,
    catalog: &EnvCatalog,
) -> Result<BridgeConfig, ConfigError> {
    let defaults = BridgeConfig::default();
    let config = BridgeConfig {
        bind: catalog
            .raw_or(BRIDGE_BIND, overrides.bind)?
            .unwrap_or(defaults.bind),
        quic_bind: catalog
            .raw_or(BRIDGE_QUIC_BIND, overrides.quic_bind)?
            .or(defaults.quic_bind)
            .filter(|value| !value.eq_ignore_ascii_case("off")),
        tls_cert: catalog.path_or(BRIDGE_TLS_CERT, overrides.tls_cert)?,
        tls_key: catalog.path_or(BRIDGE_TLS_KEY, overrides.tls_key)?,
        state_dir: catalog.path_or(BRIDGE_STATE_DIR, overrides.state_dir)?,
        token: catalog.raw_or(BRIDGE_TOKEN, overrides.token)?,
    };
    config.validate().map_err(ConfigError::new)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use c2_config::ConfigSources;

    fn sources(entries: &[(&str, &str)]) -> ConfigSources {
        ConfigSources {
            process_env: entries
                .iter()
                .map(|&(key, value)| (key.into(), value.into()))
                .collect(),
            ..ConfigSources::empty()
        }
    }

    fn catalog(entries: &[(&str, &str)]) -> EnvCatalog {
        EnvCatalog::load_with_keys(sources(entries), BRIDGE_ENV_KEYS).unwrap()
    }

    #[test]
    fn bridge_overrides_resolve_and_reject_invalid_credentials_or_listeners() {
        let variables = catalog(&[
            (BRIDGE_BIND, "127.0.0.1:9443"),
            (BRIDGE_QUIC_BIND, "OfF"),
            (BRIDGE_TOKEN, "secret-token"),
        ]);
        let config = resolve_bridge(
            BridgeConfigOverrides {
                bind: Some("127.0.0.1:0".into()),
                ..Default::default()
            },
            &variables,
        )
        .unwrap();
        assert_eq!(config.bind, "127.0.0.1:0");
        assert_eq!(config.quic_bind, None);
        assert_eq!(config.token.as_deref(), Some("secret-token"));
        assert!(!format!("{config:?}").contains("secret-token"));

        for (key, value) in [
            (BRIDGE_BIND, "127.0.0.1:65536"),
            (BRIDGE_QUIC_BIND, "127.0.0.1:65536"),
            (BRIDGE_TLS_CERT, "only-cert.pem"),
            (BRIDGE_TLS_KEY, "only-key.pem"),
            (BRIDGE_TOKEN, ""),
            (BRIDGE_TOKEN, "secret token"),
            (BRIDGE_TOKEN, "secret\n"),
        ] {
            assert!(
                resolve_bridge(Default::default(), &catalog(&[(key, value)])).is_err(),
                "{key}"
            );
        }
    }
}
