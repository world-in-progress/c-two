use anyhow::{Result, anyhow};
use c2_config::{ConfigResolver, ConfigSources, EnvCatalog, ResolvedRelayClientConfig};
use c2_http::{MeshDiagnostics, PeerAddress, PeerConnectionDiagnostics};
use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutesResponse {
    routes: Vec<RouteRecord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
// Deserialize every endpoint field so a partial route cannot appear valid.
#[allow(dead_code)]
struct RouteRecord {
    name: String,
    relay_id: String,
    #[serde(deserialize_with = "deserialize_peer_address")]
    address: PeerAddress,
    locality: RouteLocality,
    crm_ns: String,
    crm_name: String,
    crm_ver: String,
    abi_hash: String,
    signature_hash: String,
    registered_at: f64,
    relay_status: PeerStatus,
    conflict: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RouteLocality {
    Local,
    Peer,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct PeerRecord {
    relay_id: String,
    #[serde(deserialize_with = "deserialize_peer_address")]
    address: PeerAddress,
    route_count: u32,
    status: PeerStatus,
    #[serde(default)]
    connections: Vec<PeerConnectionDiagnostics>,
}

fn deserialize_peer_address<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<PeerAddress, D::Error> {
    let address = PeerAddress::deserialize(deserializer)?;
    if !address.is_valid() {
        return Err(serde::de::Error::custom("invalid mesh address"));
    }
    Ok(address)
}

#[derive(Deserialize)]
enum PeerStatus {
    Alive,
    Suspect,
    Dead,
}

impl PeerStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Alive => "Alive",
            Self::Suspect => "Suspect",
            Self::Dead => "Dead",
        }
    }
}

#[derive(Debug, Args)]
pub struct RegistryArgs {
    #[command(subcommand)]
    pub command: RegistryCommand,
}

#[derive(Debug, Subcommand)]
pub enum RegistryCommand {
    /// List all registered routes on a relay.
    ListRoutes(RelayOnly),
    /// List known peer relays.
    Peers(RelayOnly),
    /// Inspect the relay's local mesh endpoint.
    Mesh(RelayOnly),
    /// Force an unreachable relay to leave the mesh.
    ForceLeave(ForceLeaveArgs),
}

#[derive(Debug, Args)]
pub struct ForceLeaveArgs {
    pub relay_id: String,
    /// Relay HTTP address.
    #[arg(long, short = 'r')]
    pub relay: String,
}

#[derive(Deserialize)]
struct ForceLeaveResponse {
    force_left: String,
}

#[derive(Debug, Args)]
pub struct RelayOnly {
    /// Relay HTTP address.
    #[arg(long, short = 'r')]
    pub relay: String,
}

pub fn run(args: RegistryArgs) -> Result<()> {
    match args.command {
        RegistryCommand::ListRoutes(args) => list_routes(&args.relay),
        RegistryCommand::Peers(args) => peers(&args.relay),
        RegistryCommand::Mesh(args) => mesh(&args.relay),
        RegistryCommand::ForceLeave(args) => force_leave(&args.relay, &args.relay_id),
    }
}

fn force_leave(relay: &str, relay_id: &str) -> Result<()> {
    let url = format!("{}/_admin/force-leave", relay.trim_end_matches('/'));
    let client = registry_http_client()?;
    let response = client
        .post(&url)
        .json(&serde_json::json!({"relay_id": relay_id}))
        .send()
        .map_err(|e| anyhow!("request failed for {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let reason = response
            .text()
            .map_err(|e| anyhow!("failed to read rejection from {url}: {e}"))?;
        return Err(anyhow!("relay returned HTTP {status} for {url}: {reason}"));
    }
    let result = response
        .json::<ForceLeaveResponse>()
        .map_err(|e| anyhow!("invalid JSON from {url}: {e}"))?;
    if result.force_left != relay_id {
        return Err(anyhow!(
            "unexpected force-left relay from {url}: {}",
            result.force_left
        ));
    }
    println!("Force-left {relay_id}.");
    Ok(())
}

fn get_json<T: DeserializeOwned>(relay: &str, path: &str) -> Result<T> {
    let url = format!(
        "{}/{}",
        relay.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let client = registry_http_client()?;
    let response = client
        .get(&url)
        .send()
        .map_err(|e| anyhow!("request failed for {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("relay returned HTTP {status} for {url}"));
    }
    response
        .json::<T>()
        .map_err(|e| anyhow!("invalid JSON from {url}: {e}"))
}

fn registry_http_client() -> Result<reqwest::blocking::Client> {
    let policy = resolve_relay_client(ConfigSources::from_process())?;
    let builder = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(c2_http::relay_tls_config(&policy.tls_trust)?);
    let builder = if policy.use_proxy {
        builder
    } else {
        builder.no_proxy()
    };
    builder
        .build()
        .map_err(|e| anyhow!("failed to build HTTP client: {e}"))
}

fn resolve_relay_client(sources: ConfigSources) -> Result<ResolvedRelayClientConfig> {
    let catalog = EnvCatalog::load(sources)?;
    Ok(ConfigResolver::resolve_relay_client(None, &catalog)?)
}

fn list_routes(relay: &str) -> Result<()> {
    let RoutesResponse { routes } = get_json(relay, "/_routes")?;
    if routes.is_empty() {
        println!("No routes registered.");
        return Ok(());
    }
    for route in routes {
        println!(
            "{} ({}, {}) - registered_at={} - {}{}",
            route.name,
            route.relay_id,
            route.address.display_target(),
            route.registered_at,
            route.relay_status.as_str(),
            if route.conflict {
                " - route conflict"
            } else {
                ""
            }
        );
    }
    Ok(())
}

fn peers(relay: &str) -> Result<()> {
    let peers: Vec<PeerRecord> = get_json(relay, "/_peers")?;
    if peers.is_empty() {
        println!("No peers known.");
        return Ok(());
    }
    for peer in peers {
        println!(
            "{} ({}) - {}",
            peer.relay_id,
            peer.address.display_target(),
            peer.status.as_str()
        );
        for conn in peer.connections {
            println!(
                "  {}#{} ({})",
                conn.lane.as_str(),
                conn.connection_id,
                conn.side.as_str()
            );
            if conn.paths.is_empty() {
                println!("    No open paths.");
            }
            for path in conn.paths {
                println!(
                    "    {} {} path={} rtt={:.2}ms cwnd={}B mtu={}B sent={}B/{} packets lost={}B/{} packets congestion_events={} spurious_congestion_events={}",
                    if path.selected { "selected" } else { "standby" },
                    path.kind.as_str(),
                    path.path_id,
                    path.rtt_ms,
                    path.cwnd_bytes,
                    path.current_mtu,
                    path.sent_bytes,
                    path.sent_packets,
                    path.lost_bytes,
                    path.lost_packets,
                    path.congestion_events,
                    path.spurious_congestion_events,
                );
            }
            let stats = conn.stats;
            println!(
                "    QUIC sent={}B/{} packets lost={}B/{} packets UDP tx={}B/{} datagrams rx={}B/{} datagrams",
                stats.sent_bytes,
                stats.sent_packets,
                stats.lost_bytes,
                stats.lost_packets,
                stats.udp_tx_bytes,
                stats.udp_tx_datagrams,
                stats.udp_rx_bytes,
                stats.udp_rx_datagrams,
            );
            for (frame, tx, rx) in [
                ("add_address", stats.add_address_tx, stats.add_address_rx),
                (
                    "remove_address",
                    stats.remove_address_tx,
                    stats.remove_address_rx,
                ),
                ("reach_out", stats.reach_out_tx, stats.reach_out_rx),
                (
                    "path_challenge",
                    stats.path_challenge_tx,
                    stats.path_challenge_rx,
                ),
                (
                    "path_response",
                    stats.path_response_tx,
                    stats.path_response_rx,
                ),
                ("path_abandon", stats.path_abandon_tx, stats.path_abandon_rx),
                ("max_data", stats.max_data_tx, stats.max_data_rx),
                ("data_blocked", stats.data_blocked_tx, stats.data_blocked_rx),
                (
                    "stream_data_blocked",
                    stats.stream_data_blocked_tx,
                    stats.stream_data_blocked_rx,
                ),
            ] {
                if tx != 0 || rx != 0 {
                    println!("    {frame} tx={tx} rx={rx}");
                }
            }
        }
    }
    Ok(())
}

fn mesh(relay: &str) -> Result<()> {
    let mesh: MeshDiagnostics = get_json(relay, "/_mesh")?;
    if !mesh.enabled {
        println!("Mesh disabled.");
        return Ok(());
    }
    println!("Mesh enabled");
    println!(
        "  Endpoint ID {}",
        mesh.endpoint_id.as_deref().unwrap_or("unknown")
    );
    println!(
        "  Port mapping {}",
        if mesh.portmapper_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    for (label, addrs) in [
        ("Bound sockets", mesh.bound_sockets),
        ("Direct addresses", mesh.direct_addrs),
    ] {
        let values = if addrs.is_empty() {
            "none".into()
        } else {
            addrs.join(", ")
        };
        println!("  {label} {values}");
    }
    for home in mesh.home_relays {
        let status = if home.connected {
            "connected"
        } else {
            "disconnected"
        };
        println!("  Home relay {} ({status})", home.url);
        if let Some(reason) = home.auth_denied_reason {
            println!("    Authentication denied ({reason})");
        }
        if let Some(error) = home.last_error {
            println!("    Last error {error}");
        }
    }
    if let Some(report) = mesh.net_report {
        let mapping = |varies| match varies {
            Some(true) => "varies by destination",
            Some(false) => "stable across destinations",
            None => "unknown",
        };
        println!("  Network report");
        println!(
            "    IPv4 UDP={} global={} mapping={}",
            report.udp_v4,
            report.global_v4.as_deref().unwrap_or("unknown"),
            mapping(report.mapping_varies_by_dest_ipv4),
        );
        println!(
            "    IPv6 UDP={} global={} mapping={}",
            report.udp_v6,
            report.global_v6.as_deref().unwrap_or("unknown"),
            mapping(report.mapping_varies_by_dest_ipv6),
        );
        println!(
            "    Preferred relay {}",
            report.preferred_relay.as_deref().unwrap_or("none")
        );
        let ms = |latency: Option<f64>| {
            latency.map_or_else(|| "unavailable".into(), |value| format!("{value:.2}ms"))
        };
        for latency in report.relay_latencies {
            println!(
                "    {} IPv4={} IPv6={} HTTPS={}",
                latency.url,
                ms(latency.ipv4_ms),
                ms(latency.ipv6_ms),
                ms(latency.https_ms)
            );
        }
    } else {
        println!("  Network report unavailable");
    }
    if let Some(metrics) = mesh.socket_metrics {
        println!("  Socket counters");
        println!(
            "    holepunch_attempts={} paths_direct={} paths_relay={} update_direct_addrs={} actor_tick_portmap_changed={}",
            metrics.holepunch_attempts,
            metrics.paths_direct,
            metrics.paths_relay,
            metrics.update_direct_addrs,
            metrics.actor_tick_portmap_changed,
        );
        println!(
            "    send_relay={} send_relay_queue_full={} recv_data_relay={}",
            metrics.send_relay, metrics.send_relay_queue_full, metrics.recv_data_relay,
        );
        println!(
            "    relay_conns_success={} relay_conns_failed={} relay_conns_closed={} relay_conns_ratelimited={}",
            metrics.relay_conns_success,
            metrics.relay_conns_failed,
            metrics.relay_conns_closed,
            metrics.relay_conns_ratelimited,
        );
    } else {
        println!("  Socket counters unavailable");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_policy_uses_env_file() {
        let tempdir = tempfile::tempdir().unwrap();
        let env_file = tempdir.path().join(".env");
        std::fs::write(&env_file, "C2_RELAY_USE_PROXY=1\n").unwrap();

        let policy = resolve_relay_client(ConfigSources {
            env_file: c2_config::EnvFilePolicy::Path(env_file),
            process_env: Default::default(),
        })
        .unwrap();

        assert!(policy.use_proxy);
    }

    #[test]
    fn proxy_policy_ignores_relay_server_env() {
        let policy = resolve_relay_client(ConfigSources {
            env_file: c2_config::EnvFilePolicy::Disabled,
            process_env: [
                ("C2_RELAY_USE_PROXY".to_string(), "1".into()),
                ("C2_MEMORY_BUDGET_BYTES".to_string(), "not-a-number".into()),
            ]
            .into_iter()
            .collect(),
        })
        .unwrap();

        assert!(policy.use_proxy);
    }
}
