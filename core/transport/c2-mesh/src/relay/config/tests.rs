use super::*;
use c2_config::{ConfigSources, EnvFilePolicy, EnvMap};
use std::fs;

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
    EnvCatalog::load_with_keys(sources(entries), RELAY_ENV_KEYS).unwrap()
}

#[test]
fn portmapper_requires_a_bridge_and_respects_overrides() {
    let bridge = [
        (RELAY_BRIDGE, "https://127.0.0.1:8443?quic=off"),
        (RELAY_BRIDGE_TOKEN, "fixture-bridge-token"),
        (
            RELAY_CLUSTER_SECRET,
            "fixture-cluster-secret-0123456789abcdef",
        ),
    ];
    let resolve = |entries: &[(&str, &str)], disable_portmapper| {
        resolve_relay_server(
            RelayConfigOverrides {
                disable_portmapper,
                ..Default::default()
            },
            &catalog(entries),
        )
    };
    let standalone = resolve(&[], None).unwrap();
    assert!(!standalone.disable_portmapper);
    assert!(!standalone.effective_portmapper_enabled());
    let standalone = resolve(&[(RELAY_DISABLE_PORTMAPPER, "1")], None).unwrap();
    assert!(standalone.disable_portmapper);
    assert!(!standalone.effective_portmapper_enabled());
    assert!(
        resolve(&bridge, None)
            .unwrap()
            .effective_portmapper_enabled()
    );

    let mut disabled = bridge.to_vec();
    disabled.push((RELAY_DISABLE_PORTMAPPER, "1"));
    assert!(
        !resolve(&disabled, None)
            .unwrap()
            .effective_portmapper_enabled()
    );
    assert!(
        resolve(&disabled, Some(false))
            .unwrap()
            .effective_portmapper_enabled()
    );
    assert!(
        !resolve(&bridge, Some(true))
            .unwrap()
            .effective_portmapper_enabled()
    );
    assert!(resolve(&[(RELAY_DISABLE_PORTMAPPER, "maybe")], None).is_err());
}

#[test]
fn relay_and_client_share_one_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.env");
    fs::write(
        &path,
        "C2_IPC_ROOT=/tmp/c2-captured
C2_RELAY_ANCHOR_ADDRESS=http://anchor:8080
C2_MEMORY_BUDGET_BYTES=10485760
C2_FILE_SPILL_BUDGET_BYTES=98765
C2_CALL_MAX_OUTSTANDING=12
C2_MAX_PAYLOAD_SIZE=123456
C2_MAX_EXECUTION_WORKERS=100
C2_RELAY_BIND=127.0.0.1:9000
C2_RELAY_ID=relay-a
C2_RELAY_ADVERTISE_URL=http://relay-a:9000
C2_RELAY_SEEDS=\"http://relay-b:9000, http://relay-c:9000\"
C2_RELAY_USE_PROXY=yes
",
    )
    .unwrap();
    let catalog = EnvCatalog::load_with_keys(
        ConfigSources {
            env_file: EnvFilePolicy::FromC2EnvFile,
            process_env: EnvMap::from([
                ("C2_ENV_FILE".into(), path.into_os_string()),
                ("C2_FILE_SPILL_BUDGET_BYTES".into(), "54321".into()),
            ]),
        },
        RELAY_ENV_KEYS,
    )
    .unwrap();
    fs::remove_file(dir.path().join("runtime.env")).unwrap();

    let domain = ConfigResolver::resolve_domain_limits(&Default::default(), &catalog).unwrap();
    assert_eq!(
        domain,
        DomainLimits {
            memory_budget_bytes: 10485760,
            file_spill_budget_bytes: 54321,
            max_outstanding_calls: 12,
        }
    );
    let relay = resolve_relay_server(Default::default(), &catalog).unwrap();
    assert_eq!(relay.domain_limits, domain);
    assert_eq!(relay.bind, "127.0.0.1:9000");
    assert_eq!(relay.relay_id, "relay-a");
    assert_eq!(relay.effective_advertise_url(), "http://relay-a:9000");
    assert_eq!(relay.seeds, ["http://relay-b:9000", "http://relay-c:9000"]);
    assert!(relay.use_proxy);
    assert!(
        !ConfigResolver::resolve_relay_client(Some(false), &catalog)
            .unwrap()
            .use_proxy
    );
    assert_eq!(
        ConfigResolver::resolve_relay_anchor_address(&catalog)
            .unwrap()
            .as_deref(),
        Some("http://anchor:8080")
    );
}

#[test]
fn relay_server_resolves_edge_settings_and_rejects_conflicting_modes() {
    let resolve = |entries| resolve_relay_server(Default::default(), &catalog(entries));
    let automatic = resolve(&[
        (RELAY_EDGE_BIND, "[::]:8443"),
        (RELAY_TLS_AUTO, "yes"),
        (RELAY_TLS_SAN, "relay.example, 192.0.2.1"),
        (RELAY_STATE_DIR, "edge-state"),
    ])
    .unwrap();
    assert_eq!(
        automatic.edge_tls_mode().unwrap(),
        Some(RelayEdgeTlsMode::AutoSelfSigned)
    );
    assert_eq!(automatic.tls_san, ["relay.example", "192.0.2.1"]);
    assert_eq!(automatic.state_dir, Some(PathBuf::from("edge-state")));
    assert_eq!(automatic.effective_advertise_url(), "https://[::1]:8443");

    let explicit = resolve(&[
        (RELAY_EDGE_BIND, "localhost:8443"),
        (RELAY_TLS_CERT, "cert.pem"),
        (RELAY_TLS_KEY, "key.pem"),
    ])
    .unwrap();
    assert_eq!(
        explicit.edge_tls_mode().unwrap(),
        Some(RelayEdgeTlsMode::ExplicitCert)
    );
    assert_eq!(explicit.tls_cert, Some(PathBuf::from("cert.pem")));
    assert_eq!(explicit.tls_key, Some(PathBuf::from("key.pem")));

    for options in [
        &[(RELAY_BIND, "0.0.0.0:8080")][..],
        &[(RELAY_TLS_AUTO, "true")][..],
        &[(RELAY_INSECURE_PLAINTEXT, "yes")][..],
        &[(RELAY_TLS_SAN, "relay.example")][..],
        &[(RELAY_STATE_DIR, "edge-state")][..],
        &[
            (RELAY_EDGE_BIND, "localhost:8443"),
            (RELAY_TLS_CERT, "cert.pem"),
        ][..],
        &[
            (RELAY_EDGE_BIND, "localhost:8443"),
            (RELAY_TLS_AUTO, "true"),
            (RELAY_INSECURE_PLAINTEXT, "true"),
        ][..],
        &[(RELAY_ADVERTISE_URL, "http://0.0.0.0:8080")][..],
    ] {
        assert!(resolve(options).is_err(), "{options:?}");
    }
}

#[test]
fn iroh_relay_resolver_keeps_cluster_and_bridge_credentials_separate() {
    let bridge = "https://bridge.example.org?quic=off";
    fn resolve(vars: &[(&str, &str)]) -> Result<RelayConfig, ConfigError> {
        resolve_relay_server(Default::default(), &catalog(vars))
    }
    for vars in [
        &[(RELAY_BRIDGE, bridge)][..],
        &[(RELAY_BRIDGE_TOKEN, "bridge-only")],
        &[(RELAY_BRIDGE, bridge), (RELAY_BRIDGE_TOKEN, "bridge-only")],
        &[
            (RELAY_BRIDGE, bridge),
            (RELAY_BRIDGE_TOKEN, "same-mesh-secret-0123456789abcdef"),
            (RELAY_CLUSTER_SECRET, "same-mesh-secret-0123456789abcdef"),
        ],
        &[
            (RELAY_BRIDGE, bridge),
            (RELAY_BRIDGE_TOKEN, " bad "),
            (
                RELAY_CLUSTER_SECRET,
                "cluster-secret-fixture-0123456789abcdef",
            ),
        ],
        &[(RELAY_CLUSTER_SECRET, "")],
    ] {
        assert!(resolve(vars).is_err());
    }
    let seed = format!("iroh://{}", "ab".repeat(32));
    assert!(
        resolve(&[
            (RELAY_SEEDS, &seed),
            (
                RELAY_CLUSTER_SECRET,
                "private-cluster-fixture-0123456789abcdef"
            )
        ])
        .is_err()
    );
    let direct = format!("{seed}@127.0.0.1:9443");
    let config = resolve(&[
        (RELAY_SEEDS, &direct),
        (
            RELAY_CLUSTER_SECRET,
            "private-cluster-fixture-0123456789abcdef",
        ),
        (RELAY_STATE_DIR, "state"),
    ])
    .unwrap();
    assert!(config.iroh_enabled());
    assert!(!config.relay_id_explicit);
    let config = resolve(&[
        (RELAY_BRIDGE, bridge),
        (RELAY_BRIDGE_TOKEN, "bridge-only"),
        (
            RELAY_CLUSTER_SECRET,
            "private-cluster-fixture-0123456789abcdef",
        ),
        (RELAY_SEEDS, &seed),
        (RELAY_ID, "explicit"),
    ])
    .unwrap();
    assert!(config.relay_id_explicit);
    let debug = format!("{config:?}");
    assert!(!debug.contains("bridge-only"));
    assert!(!debug.contains("private-cluster-fixture-0123456789abcdef"));
    assert!(validate_relay_id(&RelayConfig::derive_iroh_relay_id(&[0x12; 32])).is_ok());
}

#[test]
fn malformed_env_entries_do_not_echo_mesh_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("relay.env");
    std::fs::write(&path, "C2_RELAY_CLUSTER_SECRET=private-secret unexpected\n").unwrap();
    let error = EnvCatalog::load_with_keys(
        ConfigSources {
            env_file: EnvFilePolicy::Path(path),
            process_env: EnvMap::new(),
        },
        RELAY_ENV_KEYS,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("failed to parse env file"));
    assert!(!error.contains("private-secret"));
}

#[test]
fn relay_admission_settings_follow_source_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("relay.env");
    fs::write(
        &path,
        "C2_RELAY_EDGE_MAX_CONNECTIONS=3\nC2_RELAY_EDGE_IDLE_TIMEOUT_SECS=0.25\n",
    )
    .unwrap();
    let catalog = EnvCatalog::load_with_keys(
        ConfigSources {
            env_file: EnvFilePolicy::Path(path),
            process_env: sources(&[
                (RELAY_EDGE_MAX_CONNECTIONS, "5"),
                (RELAY_EDGE_MAX_CONCURRENT_STREAMS, "6"),
            ])
            .process_env,
        },
        RELAY_ENV_KEYS,
    )
    .unwrap();
    let config = resolve_relay_server(
        RelayConfigOverrides {
            edge_max_concurrent_streams: Some(1),
            ..Default::default()
        },
        &catalog,
    )
    .unwrap();
    assert_eq!(config.edge_max_connections, 5);
    assert_eq!(config.edge_max_concurrent_streams, 1);
    assert_eq!(config.edge_idle_timeout, Duration::from_millis(250));
    assert_eq!(
        config.effective_edge_handshake_timeout(),
        Duration::from_millis(250)
    );
    assert_eq!(config.request_body_idle_timeout, Duration::from_secs(30));
    assert_eq!(config.control_timeout, Duration::from_secs(30));
    assert_eq!(
        RelayConfig::default().effective_edge_handshake_timeout(),
        Duration::from_secs(10)
    );
}

#[test]
fn relay_admission_settings_reject_invalid_and_zero_values() {
    for key in [
        RELAY_EDGE_MAX_CONNECTIONS,
        RELAY_EDGE_MAX_CONCURRENT_STREAMS,
        RELAY_EDGE_IDLE_TIMEOUT_SECS,
        RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS,
        RELAY_CONTROL_TIMEOUT_SECS,
    ] {
        for value in ["0", "-1", "NaN", "inf", "invalid", "1e30"] {
            assert!(
                resolve_relay_server(Default::default(), &catalog(&[(key, value)])).is_err(),
                "{key} accepted {value}"
            );
        }
    }
    for config in [
        RelayConfig {
            edge_max_connections: 0,
            ..Default::default()
        },
        RelayConfig {
            edge_max_concurrent_streams: 0,
            ..Default::default()
        },
        RelayConfig {
            edge_idle_timeout: Duration::ZERO,
            ..Default::default()
        },
        RelayConfig {
            request_body_idle_timeout: Duration::MAX,
            ..Default::default()
        },
        RelayConfig {
            control_timeout: Duration::ZERO,
            ..Default::default()
        },
        RelayConfig {
            control_timeout: Duration::MAX,
            ..Default::default()
        },
    ] {
        assert!(config.validate().is_err());
    }
}

#[test]
fn relay_control_timeout_checks_the_clock_range_and_nanosecond_rounding() {
    assert!(
        resolve_relay_server(
            Default::default(),
            &catalog(&[(RELAY_CONTROL_TIMEOUT_SECS, "1e-10")]),
        )
        .is_err()
    );

    // This duration fits the portable range but may overflow when added to
    // the current clock reading. Windows has a wider native Instant.
    let control_timeout = Duration::new(i64::MAX as u64, 999_999_999);
    let config = RelayConfig {
        control_timeout,
        ..Default::default()
    };
    assert_eq!(
        config.validate().is_ok(),
        std::time::Instant::now()
            .checked_add(control_timeout)
            .is_some()
    );
}
