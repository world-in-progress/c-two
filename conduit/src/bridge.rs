use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Result, anyhow};
use c2_config::{ConfigSources, EnvCatalog};
use c2_mesh::bridge::{
    BRIDGE_ENV_KEYS, BridgeConfigOverrides, BridgeMetricsSnapshot, BridgeServer, resolve_bridge,
};
use clap::Args;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tracing_subscriber::EnvFilter;

const DROP_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

fn default_bridge_log_filter() -> EnvFilter {
    EnvFilter::new("info,iroh_relay::server::http_server=off,iroh_relay::protos::streams=off")
}

fn packet_drop_delta(
    previous: BridgeMetricsSnapshot,
    current: BridgeMetricsSnapshot,
) -> Option<(u64, u64)> {
    let dropped = current
        .send_packets_dropped
        .saturating_sub(previous.send_packets_dropped);
    let recipient_queue = current
        .send_packets_dropped_recipient_queue
        .saturating_sub(previous.send_packets_dropped_recipient_queue);
    (dropped != 0 || recipient_queue != 0).then_some((dropped, recipient_queue))
}

#[derive(Args)]
pub struct BridgeArgs {
    /// HTTPS relay listen address.
    #[arg(long)]
    bind: Option<String>,
    /// QUIC address discovery listen address, or off.
    #[arg(long)]
    quic_bind: Option<String>,
    /// PEM certificate chain. Requires --tls-key.
    #[arg(long)]
    tls_cert: Option<PathBuf>,
    /// PEM private key. Requires --tls-cert.
    #[arg(long)]
    tls_key: Option<PathBuf>,
    /// Private state directory for the generated certificate, key and token.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Bridge admission token. Generated and saved if omitted.
    #[arg(long)]
    token: Option<String>,
    /// Print resolved settings without starting the bridge.
    #[arg(long)]
    dry_run: bool,
}

pub fn run(args: BridgeArgs) -> Result<()> {
    let config = resolve_bridge(
        BridgeConfigOverrides {
            bind: args.bind,
            quic_bind: args.quic_bind,
            tls_cert: args.tls_cert,
            tls_key: args.tls_key,
            state_dir: args.state_dir,
            token: args.token,
        },
        &EnvCatalog::load_with_keys(
            ConfigSources::from_process_with_keys(BRIDGE_ENV_KEYS),
            BRIDGE_ENV_KEYS,
        )?,
    )?;
    if args.dry_run {
        println!("bind={}", config.bind);
        println!("quic_bind={}", config.quic_bind.as_deref().unwrap_or("off"));
        for (key, path) in [
            ("tls_cert", config.tls_cert.as_ref()),
            ("tls_key", config.tls_key.as_ref()),
        ] {
            if let Some(path) = path {
                println!("{key}={}", path.display());
            }
        }
        if let Some(dir) = &config.state_dir {
            println!("state_dir={}", dir.display());
        } else {
            println!("state_dir=~/.c4-bridge");
        }
        println!(
            "token={}",
            if config.token.is_some() {
                "explicit"
            } else {
                "auto"
            }
        );
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| default_bridge_log_filter()),
        )
        .init();

    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    ctrlc::set_handler(move || {
        let _ = tx.try_send(());
    })?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut bridge = BridgeServer::start(config)
                .await
                .map_err(|error| anyhow!("failed to start bridge: {error}"))?;
            println!("C-Two bridge HTTPS bound to {}", bridge.https_addr());
            if let Some(addr) = bridge.quic_addr() {
                println!("C-Two bridge QUIC address discovery bound to {addr}");
            }
            println!("--bridge '{}'", bridge.bridge_url_template());
            let hex: String = bridge
                .leaf_sha256()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            println!("C-Two bridge certificate sha256:{hex}");
            if let Some(path) = bridge.token_path() {
                println!(
                    "Bridge token stored in {} (owner-only file)",
                    path.display()
                );
            } else {
                println!("Bridge token: using configured value");
            }
            println!("Press Ctrl+C to stop.");
            io::stdout().flush()?;
            let mut previous = bridge.metrics_snapshot();
            let mut sample = interval_at(Instant::now() + DROP_SAMPLE_INTERVAL, DROP_SAMPLE_INTERVAL);
            sample.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    result = bridge.wait() => return result.map_err(anyhow::Error::msg),
                    _ = rx.recv() => return bridge.stop().await.map_err(anyhow::Error::msg),
                    _ = sample.tick() => {
                        let current = bridge.metrics_snapshot();
                        if let Some((dropped, recipient_queue)) = packet_drop_delta(previous, current) {
                            tracing::warn!(
                                send_packets_dropped_delta = dropped,
                                send_packets_dropped = current.send_packets_dropped,
                                send_packets_dropped_recipient_queue_delta = recipient_queue,
                                send_packets_dropped_recipient_queue = current.send_packets_dropped_recipient_queue,
                                "bridge dropped packets"
                            );
                        }
                        previous = current;
                    }
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_drop_delta_reports_each_counter_only_when_it_increases() {
        let previous = BridgeMetricsSnapshot {
            send_packets_dropped: 4,
            send_packets_dropped_recipient_queue: 9,
            ..Default::default()
        };
        let mut current = BridgeMetricsSnapshot {
            bytes_recv: 1200,
            ..previous
        };
        assert_eq!(packet_drop_delta(previous, current), None);
        current.send_packets_dropped = 7;
        assert_eq!(packet_drop_delta(previous, current), Some((3, 0)));
        current.send_packets_dropped = 4;
        current.send_packets_dropped_recipient_queue = 11;
        assert_eq!(packet_drop_delta(previous, current), Some((0, 2)));
        current.send_packets_dropped = 7;
        assert_eq!(packet_drop_delta(previous, current), Some((3, 2)));
        assert_eq!(packet_drop_delta(current, current), None);
        assert_eq!(
            packet_drop_delta(current, BridgeMetricsSnapshot::default()),
            None
        );
    }

    #[test]
    fn default_bridge_log_filter_keeps_c2_diagnostics_and_suppresses_noisy_targets() {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(default_bridge_log_filter())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            use tracing::Level;

            assert!(tracing::enabled!(target: "c2_mesh::bridge", Level::INFO));
            assert!(tracing::enabled!(target: "c2_mesh::bridge", Level::WARN));
            assert!(!tracing::enabled!(target: "c2_mesh::bridge", Level::DEBUG));
            assert!(!tracing::enabled!(target: "iroh_relay::server::http_server", Level::ERROR));
            assert!(!tracing::enabled!(target: "iroh_relay::protos::streams", Level::ERROR));
        });
    }
}
