//! End-to-end mesh connections over direct QUIC or a private iroh bridge.

mod session;
pub(super) use session::JoinCleanup;
use session::{AdmittedConnection, ConnectionUse, PeerSession};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use crate::relay::{RelayBridgeSpec, RelayConfig};
use axum::{Router, body::Body};
use c2_config::RelayTlsTrust;
use c2_http::{
    MeshDiagnostics, MeshHomeRelayStatus, MeshNetReport, MeshRelayLatency, MeshSocketMetrics,
    PeerConnectionStats,
};
use http::{Request, Response};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, NetReportConfig, RelayMode, SecretKey, TransportAddr,
    Watcher,
    endpoint::{
        AfterHandshakeOutcome, BeforeConnectOutcome, Connection, ConnectionError, EndpointHooks,
        PortmapperConfig, QuicTransportConfig, Side, StoppedError, VarInt, WeakConnectionHandle,
        presets,
    },
    unstable_net_report::{NetReport, Probe},
};
use iroh_relay::{RelayQuicConfig, tls::CaTlsConfig};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::{sync::OnceCell, task::JoinSet, time::timeout};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{
    peer_client::PeerRequestError,
    transport::IrohQuicBiStream,
    types::{
        PeerConnectionDiagnostics, PeerConnectionLane, PeerConnectionSide, PeerPathDiagnostics,
        PeerPathKind, sorted_direct_addrs,
    },
};
use crate::private_state::{constant_time_eq, persistent_hex32, state_dir};
use c2_http::tls::relay_server_cert_verifier;

pub const MESH_AUTH_ALPN: &[u8] = b"c2/mesh-auth/12";
pub const MESH_CTRL_ALPN: &[u8] = b"c2/mesh-ctrl/12";
pub const MESH_DATA_ALPN: &[u8] = b"c2/mesh-data/12";
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_GRANT_TTL: Duration = Duration::from_secs(60);
const MAX_AUTH_GRANTS: usize = 1024;
const AUTH_WARN_INTERVAL: Duration = Duration::from_secs(5);
const AUTH_OK: VarInt = VarInt::from_u32(0);
const AUTH_DENIED: VarInt = VarInt::from_u32(403);
const AUTH_DENIED_REASON: &[u8] = b"unauthenticated mesh peer";
const AUTH_REVOKED: &str = "mesh peer revoked during authentication";
const MESH_STREAM_RECEIVE_WINDOW_MIN: u64 = 4096;
const MESH_STREAM_RECEIVE_WINDOW_MAX: u64 = 4 * 1024 * 1024;
const MESH_CONNECTION_WINDOW_MAX: u64 = 32 * 1024 * 1024;

type MeshError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeshLane {
    Control,
    Data,
}

impl MeshLane {
    fn alpn(self) -> &'static [u8] {
        match self {
            Self::Control => MESH_CTRL_ALPN,
            Self::Data => MESH_DATA_ALPN,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AuthenticatedIrohPeer {
    pub endpoint_id: EndpointId,
    pub connection_id: usize,
}

// This HTTP response-only hint lets the joining side stop reusing its
// control lane before the QUIC close arrives.
pub(super) const RETIRE_CONTROL: &str = "x-c2-mesh-retire-control";

#[derive(Default)]
struct Lane {
    dial: Arc<tokio::sync::Mutex<()>>,
    cached: Option<Connection>,
    joined: bool,
}

type ActiveConnections = HashMap<EndpointId, HashMap<usize, AdmittedConnection>>;

pub struct IrohMeshTransport {
    endpoint: Arc<Endpoint>,
    auth: Arc<MeshAuth>,
    portmapper_enabled: bool,
    #[cfg(test)]
    pause_dial: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<Connection>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    close_before_open: Mutex<Option<usize>>,
}

#[derive(Default)]
pub(super) struct RevokedPeerConnections(Vec<Connection>);

impl RevokedPeerConnections {
    pub(super) fn close(self) {
        for conn in self.0 {
            conn.close(AUTH_DENIED, b"mesh peer revoked");
        }
    }
}

pub(super) struct PeerConnectionSnapshot {
    endpoint_id: EndpointId,
    instance_id: Option<String>,
    // A stable connection ID is only unique for the lifetime of its allocation.
    // Retain weak handles so the join cannot mistake a reused ID for an old lane.
    connections: HashMap<usize, WeakConnectionHandle>,
}

#[derive(Default)]
pub(super) struct RestartedPeerConnections(Vec<Connection>);

impl RestartedPeerConnections {
    pub(super) fn close(self) {
        for conn in self.0 {
            conn.close(AUTH_OK, b"mesh peer restarted");
        }
    }
}

pub(super) struct PreparedIrohRequest {
    sender: SendRequest<Body>,
    request: Request<Body>,
    driver: AbortOnDropHandle<()>,
    join_lane: Option<Box<(Arc<MeshAuth>, Connection)>>,
}

impl PreparedIrohRequest {
    pub(super) fn dispatch(
        mut self,
    ) -> impl Future<Output = Result<Response<Body>, PeerRequestError>> {
        let response = self.sender.try_send_request(self.request);
        let driver = self.driver;
        async move {
            let response = response.await.map_err(|error| {
                if error.message().is_some() {
                    PeerRequestError::before_dispatch(error.error())
                } else {
                    PeerRequestError::after_dispatch(error.error())
                }
            })?;
            if let Some(join) = self.join_lane
                && response.status() == http::StatusCode::OK
            {
                let (auth, conn) = *join;
                auth.join_accepted(&conn, response.headers().contains_key(RETIRE_CONTROL));
            }
            Ok(response.map(|body| {
                Body::new(MeshResponseBody {
                    body,
                    _driver: driver,
                })
            }))
        }
    }
}

impl IrohMeshTransport {
    pub(super) fn load_identity(config: &RelayConfig) -> Result<SecretKey, String> {
        let dir = state_dir(config.state_dir.as_deref(), ".c4-relay")?;
        let key = persistent_hex32(&dir, "mesh-key.ed25519")?;
        Ok(SecretKey::from_bytes(&key))
    }

    pub(super) async fn bind_with(
        config: &RelayConfig,
        key: SecretKey,
        bridge: Option<RelayBridgeSpec>,
        #[cfg(test)] relay_only: bool,
    ) -> Result<Self, MeshError> {
        let secret = config
            .cluster_secret
            .as_ref()
            .expect("validated mesh secret");
        let auth = Arc::new(MeshAuth::new(secret.as_bytes()));
        let transport = mesh_transport_config(config.domain_limits.memory_budget_bytes);
        let portmapper_enabled = bridge.is_some() && !config.disable_portmapper;
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(
                [MESH_AUTH_ALPN, MESH_CTRL_ALPN, MESH_DATA_ALPN]
                    .map(<[u8]>::to_vec)
                    .to_vec(),
            )
            .hooks(AuthHook(auth.clone()))
            .portmapper_config(if portmapper_enabled {
                PortmapperConfig::default()
            } else {
                PortmapperConfig::Disabled
            })
            .net_report_config(mesh_net_report_config())
            .transport_config(transport);
        if let Some(spec) = bridge {
            let trust = spec
                .cert_sha256()
                .map_or(RelayTlsTrust::SystemDefault, RelayTlsTrust::CertSha256);
            builder = builder.ca_tls_config(CaTlsConfig::custom_server_cert_verifier(Arc::new(
                move |provider| {
                    relay_server_cert_verifier(&trust, provider).map_err(std::io::Error::other)
                },
            )));
            let bridge = iroh::RelayConfig::new(
                spec.base_url().parse()?,
                spec.quic_port().map(RelayQuicConfig::new),
            )
            .with_auth_token(
                config
                    .bridge_token
                    .as_ref()
                    .expect("validated bridge token"),
            );
            builder = builder.relay_mode(RelayMode::Custom(bridge.into()));
        } else {
            builder = builder.relay_mode(RelayMode::Disabled);
        }
        #[cfg(test)]
        if relay_only {
            builder = builder.clear_ip_transports();
        }
        #[cfg(test)]
        let loopback_only = !relay_only;
        // The c4 subprocess fixture opts in to a private loopback UDP listener.
        #[cfg(all(not(test), feature = "test-support"))]
        let loopback_only = config.disable_portmapper
            && std::env::var_os("C2_TEST_MESH_LOOPBACK").is_some_and(|value| value == "1");
        #[cfg(any(test, feature = "test-support"))]
        if loopback_only {
            builder = builder
                .clear_ip_transports()
                .bind_addr(SocketAddr::from(([127, 0, 0, 1], 0)))
                .expect("IPv4 loopback socket");
        }
        let endpoint = Arc::new(builder.bind().await?);
        auth.endpoint
            .set(Arc::downgrade(&endpoint))
            .expect("new auth hook");
        Ok(Self {
            endpoint,
            auth,
            portmapper_enabled,
            #[cfg(test)]
            pause_dial: Mutex::default(),
            #[cfg(test)]
            close_before_open: Mutex::default(),
        })
    }

    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn mesh_diagnostics(&self) -> MeshDiagnostics {
        let endpoint = &self.endpoint;
        let mut bound_sockets = endpoint.bound_sockets();
        bound_sockets.sort_unstable();
        let mut home_relays: Vec<_> = endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .map(|status| MeshHomeRelayStatus {
                url: status.url().to_string(),
                connected: status.is_connected(),
                last_error: status.last_error().map(ToString::to_string),
                auth_denied_reason: status.auth_denied_reason().map(str::to_owned),
            })
            .collect();
        home_relays.sort_unstable_by(|a, b| a.url.cmp(&b.url));
        let socket = &endpoint.metrics().socket;
        MeshDiagnostics {
            enabled: true,
            endpoint_id: Some(hex::encode(endpoint.id().as_bytes())),
            portmapper_enabled: self.portmapper_enabled,
            bound_sockets: bound_sockets
                .into_iter()
                .map(|addr| addr.to_string())
                .collect(),
            direct_addrs: sorted_direct_addrs(endpoint.addr().ip_addrs().copied())
                .into_iter()
                .map(|addr| addr.to_string())
                .collect(),
            home_relays,
            net_report: endpoint.net_report().get().map(mesh_net_report),
            socket_metrics: Some(MeshSocketMetrics {
                holepunch_attempts: socket.holepunch_attempts.get(),
                paths_direct: socket.paths_direct.get(),
                paths_relay: socket.paths_relay.get(),
                send_relay: socket.send_relay.get(),
                send_relay_queue_full: socket.send_relay_queue_full.get(),
                recv_data_relay: socket.recv_data_relay.get(),
                relay_conns_success: socket.relay_conns_success.get(),
                relay_conns_failed: socket.relay_conns_failed.get(),
                relay_conns_closed: socket.relay_conns_closed.get(),
                relay_conns_ratelimited: socket.relay_conns_ratelimited.get(),
                actor_tick_portmap_changed: socket.actor_tick_portmap_changed.get(),
                update_direct_addrs: socket.update_direct_addrs.get(),
            }),
        }
    }

    pub(super) fn detach_peer(&self, endpoint_id: EndpointId) -> RevokedPeerConnections {
        // Membership removal takes this lock under the route-table write lock.
        // Authentication and admission share it with revocation.
        let mut state = self.auth.state.lock();
        state.grants.remove(&endpoint_id);
        state.in_flight_auth.remove(&endpoint_id);
        let connections = state
            .connections
            .remove(&endpoint_id)
            .into_iter()
            .flat_map(HashMap::into_values)
            .filter_map(|conn| conn.handle.upgrade())
            .collect();
        self.auth.attempts.lock().remove(&endpoint_id);
        if let Some(session) = state.sessions.remove(&endpoint_id) {
            session.superseded.cancel();
        }
        state.lanes.remove(&(endpoint_id, MeshLane::Control));
        state.lanes.remove(&(endpoint_id, MeshLane::Data));
        RevokedPeerConnections(connections)
    }

    #[cfg(test)]
    fn revoke_peer(&self, endpoint_id: EndpointId) {
        self.detach_peer(endpoint_id).close();
    }

    pub(super) fn is_peer_connection_active(&self, peer: AuthenticatedIrohPeer) -> bool {
        self.auth.is_peer_connection_active(peer)
    }

    /// Sample read-only diagnostics from live admitted inbound and outbound
    /// connections for one peer without dialing or holding internal locks while
    /// reading QUIC path statistics.
    pub(super) fn peer_connection_diagnostics(
        &self,
        endpoint_id: EndpointId,
    ) -> Vec<PeerConnectionDiagnostics> {
        let handles: Vec<WeakConnectionHandle> = {
            let state = self.auth.state.lock();
            state
                .connections
                .get(&endpoint_id)
                .map(|conns| conns.values().map(|entry| entry.handle.clone()).collect())
                .unwrap_or_default()
        };
        let mut diagnostics = Vec::with_capacity(handles.len());
        for handle in handles {
            let Some(conn) = handle.upgrade() else {
                continue;
            };
            if conn.close_reason().is_some() {
                continue;
            }
            let lane = match conn.alpn() {
                MESH_CTRL_ALPN => PeerConnectionLane::Control,
                MESH_DATA_ALPN => PeerConnectionLane::Data,
                _ => continue,
            };
            let side = match conn.side() {
                Side::Client => PeerConnectionSide::Initiator,
                Side::Server => PeerConnectionSide::Responder,
            };
            let mut paths: Vec<_> = conn
                .paths()
                .into_iter()
                .map(|path| {
                    let stats = path.stats();
                    let kind = match path.remote_addr() {
                        TransportAddr::Ip(SocketAddr::V4(_)) => PeerPathKind::DirectIpv4,
                        TransportAddr::Ip(SocketAddr::V6(_)) => PeerPathKind::DirectIpv6,
                        TransportAddr::Relay(_) => PeerPathKind::Bridge,
                        _ => PeerPathKind::Other,
                    };
                    let path_id = path
                        .id()
                        .to_string()
                        .parse::<u32>()
                        .expect("noq PathId formats as u32");
                    PeerPathDiagnostics {
                        path_id,
                        kind,
                        selected: path.is_selected(),
                        rtt_ms: stats.rtt.as_secs_f64() * 1000.0,
                        cwnd_bytes: stats.cwnd,
                        current_mtu: stats.current_mtu,
                        sent_packets: stats.sent_packets,
                        lost_packets: stats.lost_packets,
                        sent_bytes: stats.sent_bytes,
                        lost_bytes: stats.lost_bytes,
                        congestion_events: stats.congestion_events,
                        spurious_congestion_events: stats.spurious_congestion_events,
                    }
                })
                .collect();
            paths.sort_unstable_by_key(|path| path.path_id);
            let stats = conn.stats();
            diagnostics.push(PeerConnectionDiagnostics {
                lane,
                connection_id: conn.stable_id(),
                side,
                paths,
                stats: PeerConnectionStats {
                    sent_packets: stats.sent_packets,
                    lost_packets: stats.lost_packets,
                    sent_bytes: stats.sent_bytes,
                    lost_bytes: stats.lost_bytes,
                    udp_tx_datagrams: stats.udp_tx.datagrams,
                    udp_rx_datagrams: stats.udp_rx.datagrams,
                    udp_tx_bytes: stats.udp_tx.bytes,
                    udp_rx_bytes: stats.udp_rx.bytes,
                    add_address_tx: stats.frame_tx.add_address,
                    add_address_rx: stats.frame_rx.add_address,
                    remove_address_tx: stats.frame_tx.remove_address,
                    remove_address_rx: stats.frame_rx.remove_address,
                    reach_out_tx: stats.frame_tx.reach_out,
                    reach_out_rx: stats.frame_rx.reach_out,
                    path_challenge_tx: stats.frame_tx.path_challenge,
                    path_challenge_rx: stats.frame_rx.path_challenge,
                    path_response_tx: stats.frame_tx.path_response,
                    path_response_rx: stats.frame_rx.path_response,
                    path_abandon_tx: stats.frame_tx.path_abandon,
                    path_abandon_rx: stats.frame_rx.path_abandon,
                    max_data_tx: stats.frame_tx.max_data,
                    max_data_rx: stats.frame_rx.max_data,
                    data_blocked_tx: stats.frame_tx.data_blocked,
                    data_blocked_rx: stats.frame_rx.data_blocked,
                    stream_data_blocked_tx: stats.frame_tx.stream_data_blocked,
                    stream_data_blocked_rx: stats.frame_rx.stream_data_blocked,
                },
            });
        }
        diagnostics.sort_by_key(|entry| (entry.lane, entry.connection_id));
        diagnostics
    }

    async fn connection(
        &self,
        lane: MeshLane,
        addr: &EndpointAddr,
    ) -> Result<ConnectionUse, MeshError> {
        let key = (addr.id, lane);
        let (generation, superseded, resetting, dial) = {
            let mut state = self.auth.state.lock();
            let session = state.sessions.entry(addr.id).or_default();
            (
                session.generation,
                session.superseded.clone(),
                session.resetting.clone(),
                state.lanes.entry(key).or_default().dial.clone(),
            )
        };
        let stale = "mesh connection superseded before dispatch";
        let _dial = tokio::select! {
            biased;
            _ = superseded.cancelled() => return Err(stale.into()),
            guard = async {
                if let Some(ready) = resetting { ready.cancelled().await; }
                dial.lock().await
            } => guard,
        };
        {
            let mut state = self.auth.state.lock();
            if superseded.is_cancelled() {
                return Err(stale.into());
            }
            let slot = state
                .lanes
                .get(&key)
                .filter(|slot| Arc::ptr_eq(&slot.dial, &dial))
                .ok_or(stale)?;
            if let Some(conn) = slot.cached.clone()
                && conn.close_reason().is_none()
            {
                return ConnectionUse::acquire(&self.auth, &mut state, conn, true)
                    .ok_or_else(|| stale.into());
            }
        }
        let conn = tokio::select! {
            biased;
            _ = superseded.cancelled() => return Err(stale.into()),
            result = self.endpoint.connect(addr.clone(), lane.alpn()) => result?,
        };
        #[cfg(test)]
        {
            let pause = self.pause_dial.lock().take();
            if let Some((entered, resume)) = pause {
                entered.send(conn.clone()).unwrap();
                resume.await.unwrap();
            }
        }
        let mut state = self.auth.state.lock();
        if !state
            .sessions
            .get(&addr.id)
            .is_some_and(|s| s.generation == generation)
            || !state
                .lanes
                .get(&key)
                .is_some_and(|slot| Arc::ptr_eq(&slot.dial, &dial))
        {
            drop(state);
            conn.close(AUTH_OK, b"superseded mesh dial");
            return Err(stale.into());
        }
        let lease = ConnectionUse::acquire(&self.auth, &mut state, conn, false).ok_or(stale)?;
        let slot = state.lanes.get_mut(&key).unwrap();
        slot.cached = Some(lease.conn.clone());
        slot.joined = false;
        Ok(lease)
    }

    /// Open a lane stream and set up HTTP without submitting the request.
    pub(super) async fn prepare_request(
        &self,
        lane: MeshLane,
        remote_addr: &EndpointAddr,
        mut request: Request<Body>,
    ) -> Result<PreparedIrohRequest, PeerRequestError> {
        let mut conn = self
            .connection(lane, remote_addr)
            .await
            .map_err(PeerRequestError::before_dispatch)?;
        #[cfg(test)]
        if self
            .close_before_open
            .lock()
            .take_if(|id| *id == conn.stable_id())
            .is_some()
        {
            conn.close(AUTH_OK, b"closed before open");
        }
        // No HTTP request has been submitted. Only retry a provably closed
        // cache hit, once, and never evict a concurrently published replacement.
        let (send, recv) = match conn.open_bi().await {
            Err(_) if conn.cached && conn.close_reason().is_some() => {
                self.auth.evict(conn.peer(), lane);
                conn = self
                    .connection(lane, remote_addr)
                    .await
                    .map_err(PeerRequestError::before_dispatch)?;
                conn.open_bi()
                    .await
                    .map_err(PeerRequestError::before_dispatch)?
            }
            result => result.map_err(PeerRequestError::before_dispatch)?,
        };
        request
            .headers_mut()
            .entry(http::header::HOST)
            .or_insert(http::HeaderValue::from_static("mesh"));
        let (mut sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(
            IrohQuicBiStream::new(send, recv, None),
        ))
        .await
        .map_err(PeerRequestError::before_dispatch)?;
        let join_lane = (lane == MeshLane::Control && request.uri().path() == "/_peer/join")
            .then(|| Box::new((self.auth.clone(), conn.conn.clone())));
        let driver = AbortOnDropHandle::new(tokio::spawn(async move {
            // Keep the QUIC connection live for the entire response even if
            // the transport removes its cached lane.
            let _conn = conn;
            let _ = driver.await;
        }));
        sender
            .ready()
            .await
            .map_err(PeerRequestError::before_dispatch)?;
        Ok(PreparedIrohRequest {
            sender,
            request,
            driver,
            join_lane,
        })
    }

    #[cfg(test)]
    async fn send_request(
        &self,
        lane: MeshLane,
        remote_addr: &EndpointAddr,
        request: Request<Body>,
    ) -> Result<Response<Body>, PeerRequestError> {
        self.prepare_request(lane, remote_addr, request)
            .await?
            .dispatch()
            .await
    }

    pub(super) async fn serve(&self, control: Router, data: Router, stop: CancellationToken) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = connections.join_next(), if !connections.is_empty() => {}
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break; };
                    let (control, data, auth, stop) =
                        (control.clone(), data.clone(), self.auth.clone(), stop.clone());
                    connections.spawn(async move {
                        let connection = tokio::select! {
                            _ = stop.cancelled() => return,
                            result = incoming => match result {
                                Ok(conn) => conn,
                                Err(_) => return,
                            },
                        };
                        match connection.alpn() {
                            MESH_AUTH_ALPN => auth.serve_auth(&connection).await,
                            MESH_CTRL_ALPN => serve_connection(connection, control, auth).await,
                            MESH_DATA_ALPN => serve_connection(connection, data, auth).await,
                            _ => unreachable!("mesh ALPNs are fixed at bind time"),
                        }
                    });
                }
            }
        }
        self.endpoint.close().await;
        connections.join_all().await;
        let mut state = self.auth.state.lock();
        for session in state.sessions.values() {
            session.superseded.cancel();
        }
        state.lanes.clear();
    }
}

fn mesh_quic_windows(memory_budget_bytes: u64) -> (u32, u64) {
    // Scale per-stream receive credit from the role memory budget (with a small
    // floor for control/refusal traffic when business capacity is zero), capped
    // at 4 MiB so Cubic slow-start bursts stay safely below noq-proto's
    // 1024-gap stream reassembly limit, while keeping 8x connection headroom.
    let stream_window = (memory_budget_bytes / 16).clamp(
        MESH_STREAM_RECEIVE_WINDOW_MIN,
        MESH_STREAM_RECEIVE_WINDOW_MAX,
    ) as u32;
    let conn_window = (u64::from(stream_window) * 8).min(MESH_CONNECTION_WINDOW_MAX);
    (stream_window, conn_window)
}

fn mesh_transport_config(memory_budget_bytes: u64) -> QuicTransportConfig {
    let (stream_window, conn_window) = mesh_quic_windows(memory_budget_bytes);
    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(stream_window))
        .receive_window(VarInt::try_from(conn_window).expect("bounded mesh receive window"))
        .send_window(conn_window)
        .build()
}

fn mesh_net_report_config() -> NetReportConfig {
    let mut config = NetReportConfig::default();
    config.captive_portal_check = false;
    config
}

fn mesh_net_report(report: NetReport) -> MeshNetReport {
    let mut relay_latencies = BTreeMap::new();
    for (probe, url, latency) in report.relay_latency.iter() {
        let url = url.as_str();
        let relay = relay_latencies
            .entry(url)
            .or_insert_with(|| MeshRelayLatency {
                url: url.to_owned(),
                ipv4_ms: None,
                ipv6_ms: None,
                https_ms: None,
            });
        let ms = Some(latency.as_secs_f64() * 1000.0);
        match probe {
            Probe::QadIpv4 => relay.ipv4_ms = ms,
            Probe::QadIpv6 => relay.ipv6_ms = ms,
            Probe::Https => relay.https_ms = ms,
            _ => {}
        }
    }
    MeshNetReport {
        udp_v4: report.udp_v4,
        udp_v6: report.udp_v6,
        global_v4: report.global_v4.map(|addr| addr.to_string()),
        global_v6: report.global_v6.map(|addr| addr.to_string()),
        mapping_varies_by_dest_ipv4: report.mapping_varies_by_dest_ipv4,
        mapping_varies_by_dest_ipv6: report.mapping_varies_by_dest_ipv6,
        preferred_relay: report.preferred_relay.map(|url| url.to_string()),
        relay_latencies: relay_latencies.into_values().collect(),
    }
}

struct MeshResponseBody {
    body: Incoming,
    // Dropping the response also drops the QUIC stream, even while Hyper's
    // driver is waiting for network data and has nothing to write.
    _driver: AbortOnDropHandle<()>,
}

impl http_body::Body for MeshResponseBody {
    type Data = bytes::Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

async fn serve_connection(connection: Connection, app: Router, auth: Arc<MeshAuth>) {
    let peer = AuthenticatedIrohPeer {
        endpoint_id: connection.remote_id(),
        connection_id: connection.stable_id(),
    };
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            _ = streams.join_next(), if !streams.is_empty() => {}
            stream = connection.accept_bi() => {
                let Ok((send, recv)) = stream else { break; };
                let lease = if connection.alpn() == MESH_DATA_ALPN {
                    let Some(lease) = ConnectionUse::acquire(&auth, &mut auth.state.lock(), connection.clone(), false) else {
                        continue;
                    };
                    Some(lease)
                } else {
                    None
                };
                let app = app.clone();
                streams.spawn(async move {
                    IrohQuicBiStream::serve(send, recv, app, peer, lease.is_some()).await;
                    drop(lease);
                });
            }
        }
    }
    streams.join_all().await;
}

#[derive(Clone)]
struct AuthHook(Arc<MeshAuth>);

impl fmt::Debug for AuthHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeshAuth").finish_non_exhaustive()
    }
}

impl EndpointHooks for AuthHook {
    async fn before_connect(&self, addr: &EndpointAddr, alpn: &[u8]) -> BeforeConnectOutcome {
        if alpn == MESH_AUTH_ALPN || self.0.authenticate(addr).await {
            BeforeConnectOutcome::Accept
        } else {
            BeforeConnectOutcome::Reject
        }
    }

    async fn after_handshake(&self, conn: &Connection) -> AfterHandshakeOutcome {
        if conn.alpn() == MESH_AUTH_ALPN || self.0.admit(conn) {
            AfterHandshakeOutcome::Accept
        } else {
            let warning = self.0.admission_warnings.lock().record(Instant::now());
            if let Some(suppressed) = warning {
                tracing::warn!(remote_id = %conn.remote_id(), alpn = %String::from_utf8_lossy(conn.alpn()),
                    suppressed, "mesh connection denied without a valid grant");
            }
            AfterHandshakeOutcome::Reject {
                error_code: AUTH_DENIED,
                reason: AUTH_DENIED_REASON.to_vec(),
            }
        }
    }
}

struct MeshAuth {
    endpoint: OnceLock<Weak<Endpoint>>,
    key: HmacSha256,
    state: Mutex<MeshAuthState>,
    auth_warnings: Mutex<AuthWarnLimiter>,
    proof_delivery_warnings: Mutex<AuthWarnLimiter>,
    admission_warnings: Mutex<AuthWarnLimiter>,
    attempts: Mutex<HashMap<EndpointId, Arc<OnceCell<bool>>>>,
    #[cfg(test)]
    pause_after_nonce: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

#[derive(Default)]
struct MeshAuthState {
    grants: HashMap<EndpointId, Instant>,
    connections: ActiveConnections,
    sessions: HashMap<EndpointId, PeerSession>,
    lanes: HashMap<(EndpointId, MeshLane), Lane>,
    in_flight_auth: HashMap<EndpointId, HashSet<u64>>,
    next_auth_id: u64,
}

impl MeshAuthState {
    fn has_valid_grant(&mut self, peer: EndpointId) -> bool {
        let now = Instant::now();
        self.grants.retain(|_, expires| *expires > now);
        self.grants.contains_key(&peer)
    }
}

struct AuthAttemptGuard<'a> {
    state: &'a Mutex<MeshAuthState>,
    peer: EndpointId,
    id: u64,
}

impl Drop for AuthAttemptGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            state.in_flight_auth.entry(self.peer)
        {
            entry.get_mut().remove(&self.id);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

struct AuthConnGuard {
    conn: Connection,
    accepted: bool,
}

impl AuthConnGuard {
    fn new(conn: Connection) -> Self {
        Self {
            conn,
            accepted: false,
        }
    }

    fn accept(mut self) {
        self.accepted = true;
    }
}

impl Drop for AuthConnGuard {
    fn drop(&mut self) {
        if self.accepted {
            self.conn.close(AUTH_OK, b"");
        } else {
            self.conn.close(AUTH_DENIED, AUTH_DENIED_REASON);
        }
    }
}

fn responder_proof_delivered(stopped: Result<Option<VarInt>, StoppedError>) -> bool {
    match stopped {
        Ok(None) => true,
        Ok(Some(_)) => false,
        Err(StoppedError::ConnectionLost(ConnectionError::ApplicationClosed(close))) => {
            close.error_code == AUTH_OK
        }
        Err(_) => false,
    }
}

impl MeshAuth {
    fn join_accepted(&self, conn: &Connection, retiring: bool) {
        let mut state = self.state.lock();
        let peer = conn.remote_id();
        let Some(control) = state.lanes.get_mut(&(peer, MeshLane::Control)) else {
            return;
        };
        if !control
            .cached
            .as_ref()
            .is_some_and(|current| current.stable_id() == conn.stable_id())
        {
            return;
        }
        if retiring {
            control.cached = None;
        }
        // The receiver retires our old inbound data connection on the first
        // join on this control connection. Do not open more streams on it
        // while its existing replies are finishing in the other direction.
        if !control.joined {
            control.joined = true;
            state.lanes.remove(&(peer, MeshLane::Data));
        }
    }

    fn evict(&self, peer: AuthenticatedIrohPeer, lane: MeshLane) {
        if let Some(slot) = self.state.lock().lanes.get_mut(&(peer.endpoint_id, lane))
            && slot
                .cached
                .as_ref()
                .is_some_and(|conn| conn.stable_id() == peer.connection_id)
        {
            slot.cached = None;
        }
    }

    fn new(secret: &[u8]) -> Self {
        Self {
            endpoint: OnceLock::new(),
            key: HmacSha256::new(secret),
            state: Mutex::default(),
            auth_warnings: Mutex::default(),
            proof_delivery_warnings: Mutex::default(),
            admission_warnings: Mutex::default(),
            attempts: Mutex::default(),
            #[cfg(test)]
            pause_after_nonce: Mutex::default(),
        }
    }

    fn begin_auth(&self, peer: EndpointId) -> AuthAttemptGuard<'_> {
        let mut state = self.state.lock();
        let id = state.next_auth_id;
        state.next_auth_id = id
            .checked_add(1)
            .expect("mesh authentication IDs exhausted");
        state.in_flight_auth.entry(peer).or_default().insert(id);
        AuthAttemptGuard {
            state: &self.state,
            peer,
            id,
        }
    }

    fn commit_grant(&self, peer: EndpointId, auth_id: u64) -> bool {
        let mut state = self.state.lock();
        if !state
            .in_flight_auth
            .get(&peer)
            .is_some_and(|ids| ids.contains(&auth_id))
        {
            return false;
        }
        let grants = &mut state.grants;
        let now = Instant::now();
        grants.retain(|_, expires| *expires > now);
        if !grants.contains_key(&peer)
            && grants.len() >= MAX_AUTH_GRANTS
            && let Some(oldest) = grants
                .iter()
                .min_by_key(|(_, expires)| **expires)
                .map(|(id, _)| *id)
        {
            grants.remove(&oldest);
        }
        grants.insert(peer, now + AUTH_GRANT_TTL);
        true
    }

    fn is_peer_connection_active(&self, peer: AuthenticatedIrohPeer) -> bool {
        self.state
            .lock()
            .connections
            .get(&peer.endpoint_id)
            .is_some_and(|connections| {
                connections
                    .get(&peer.connection_id)
                    .is_some_and(|entry| !entry.retired)
            })
    }

    fn admit(self: &Arc<Self>, conn: &Connection) -> bool {
        let peer = conn.remote_id();
        let id = conn.stable_id();
        let handle = conn.weak_handle();
        {
            let mut state = self.state.lock();
            if !state.has_valid_grant(peer) {
                return false;
            }
            state
                .connections
                .entry(peer)
                .or_default()
                .insert(id, AdmittedConnection::new(handle.clone()));
        }
        let auth = Arc::downgrade(self);
        tokio::spawn(async move {
            handle.closed().await;
            if let Some(auth) = auth.upgrade() {
                let mut state = auth.state.lock();
                if let Some(session) = state.sessions.get_mut(&peer)
                    && session.last_join_connection_id == Some(id)
                {
                    session.last_join_connection_id = None;
                }
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    state.connections.entry(peer)
                {
                    entry.get_mut().remove(&id);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
            // Keep the weak handle through removal so its stable ID cannot be reused.
            drop(handle);
        });
        true
    }

    async fn authenticate(&self, addr: &EndpointAddr) -> bool {
        // A new connection proves both sides again. A remote restart can
        // discard its authentication state without changing its endpoint ID.
        let attempt = self.attempts.lock().entry(addr.id).or_default().clone();
        let result = *attempt
            .get_or_init(|| async {
                let reason = match self.endpoint.get().and_then(Weak::upgrade) {
                    Some(endpoint) => match timeout(
                        AUTH_TIMEOUT,
                        self.initiate(&endpoint, addr.clone(), &attempt),
                    )
                    .await
                    {
                        Ok(Ok(())) => return true,
                        Ok(Err(reason)) => reason,
                        Err(_) => "authentication timed out",
                    },
                    None => "mesh endpoint closed",
                };
                self.warn_auth_failure(addr.id, reason);
                false
            })
            .await;
        let mut attempts = self.attempts.lock();
        if attempts
            .get(&addr.id)
            .is_some_and(|current| Arc::ptr_eq(current, &attempt))
        {
            attempts.remove(&addr.id);
        }
        result
    }

    async fn initiate(
        &self,
        endpoint: &Endpoint,
        addr: EndpointAddr,
        pending: &Arc<OnceCell<bool>>,
    ) -> Result<(), &'static str> {
        let b = addr.id;
        let attempt = self.begin_auth(b);
        // A waiter on a detached OnceCell can become its initializer if the
        // original future was canceled. It cannot start a fresh proof.
        if !self
            .attempts
            .lock()
            .get(&b)
            .is_some_and(|current| Arc::ptr_eq(current, pending))
        {
            return Err(AUTH_REVOKED);
        }
        let conn = AuthConnGuard::new(
            endpoint
                .connect(addr, MESH_AUTH_ALPN)
                .await
                .map_err(|_| "could not connect for mesh authentication")?,
        );
        let (mut send, mut recv) = conn
            .conn
            .open_bi()
            .await
            .map_err(|_| "auth stream unavailable")?;
        let mut nonce_a = [0; 32];
        getrandom::fill(&mut nonce_a).map_err(|_| "could not generate mesh initiator nonce")?;
        send.write_all(&nonce_a)
            .await
            .map_err(|_| "could not send mesh initiator nonce")?;
        let mut nonce_b = [0; 32];
        recv.read_exact(&mut nonce_b)
            .await
            .map_err(|_| "invalid mesh responder nonce")?;
        #[cfg(test)]
        {
            let pause = self.pause_after_nonce.lock().take();
            if let Some((entered, resume)) = pause {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
        }
        let a = endpoint.id();
        send.write_all(
            &self
                .key
                .tag(b"c2-mesh-auth-v12-init", a, b, &nonce_a, &nonce_b),
        )
        .await
        .map_err(|_| "could not send mesh initiator proof")?;
        send.finish()
            .map_err(|_| "could not finish mesh initiator proof")?;
        let tag_b: [u8; 32] = recv
            .read_to_end(32)
            .await
            .map_err(|_| "could not read mesh responder proof")?
            .try_into()
            .map_err(|_| "invalid mesh responder proof length")?;
        let expected = self
            .key
            .tag(b"c2-mesh-auth-v12-resp", b, a, &nonce_a, &nonce_b);
        if !constant_time_eq(&expected, &tag_b) {
            return Err("invalid mesh responder proof");
        }
        if !self.commit_grant(b, attempt.id) {
            return Err(AUTH_REVOKED);
        }
        conn.accept();
        Ok(())
    }

    async fn serve_auth(&self, conn: &Connection) {
        let mut grant_committed = false;
        let reason = match timeout(AUTH_TIMEOUT, self.respond(conn, &mut grant_committed)).await {
            Ok(Ok(())) => return,
            Ok(Err(reason)) => reason,
            Err(_) if grant_committed => "mesh responder proof delivery timed out",
            Err(_) => "authentication timed out",
        };
        conn.close(AUTH_DENIED, AUTH_DENIED_REASON);
        if grant_committed {
            self.warn_proof_delivery(conn.remote_id(), reason);
        } else {
            self.warn_auth_failure(conn.remote_id(), reason);
        }
    }

    fn warn_auth_failure(&self, peer: EndpointId, reason: &'static str) {
        let warning = self.auth_warnings.lock().record(Instant::now());
        if let Some(suppressed) = warning {
            tracing::warn!(
                remote_id = %peer, reason, suppressed, "mesh authentication failed"
            );
        }
    }

    fn warn_proof_delivery(&self, peer: EndpointId, reason: &'static str) {
        let warning = self.proof_delivery_warnings.lock().record(Instant::now());
        if let Some(suppressed) = warning {
            tracing::warn!(
                remote_id = %peer, reason, suppressed,
                "mesh responder proof delivery unconfirmed"
            );
        }
    }

    async fn respond(
        &self,
        conn: &Connection,
        grant_committed: &mut bool,
    ) -> Result<(), &'static str> {
        // Return fixed diagnostics so peer-supplied transport errors never enter the log.
        let a = conn.remote_id();
        let attempt = self.begin_auth(a);
        let endpoint = self
            .endpoint
            .get()
            .and_then(Weak::upgrade)
            .ok_or("mesh endpoint closed")?;
        let b = endpoint.id();
        let (mut send, mut recv) = conn
            .accept_bi()
            .await
            .map_err(|_| "auth stream unavailable")?;
        let mut nonce_a = [0; 32];
        let mut nonce_b = [0; 32];
        recv.read_exact(&mut nonce_a)
            .await
            .map_err(|_| "invalid mesh initiator nonce")?;
        getrandom::fill(&mut nonce_b).map_err(|_| "could not generate mesh responder nonce")?;
        send.write_all(&nonce_b)
            .await
            .map_err(|_| "could not send mesh responder nonce")?;
        // The nonce is the only reply until the initiator proves membership.
        let tag_a = recv
            .read_to_end(32)
            .await
            .map_err(|_| "could not read mesh initiator proof")?;
        let tag_a: [u8; 32] = tag_a
            .try_into()
            .map_err(|_| "invalid mesh initiator proof length")?;
        let expected = self
            .key
            .tag(b"c2-mesh-auth-v12-init", a, b, &nonce_a, &nonce_b);
        if !constant_time_eq(&expected, &tag_a) {
            return Err("invalid mesh initiator proof");
        }
        if !self.commit_grant(a, attempt.id) {
            return Err(AUTH_REVOKED);
        }
        *grant_committed = true;
        send.write_all(
            &self
                .key
                .tag(b"c2-mesh-auth-v12-resp", b, a, &nonce_a, &nonce_b),
        )
        .await
        .map_err(|_| "could not send mesh responder proof")?;
        send.finish()
            .map_err(|_| "could not finish mesh responder proof")?;
        // Retain the connection until the peer ACKs tag_b + FIN or closes cleanly with code 0.
        if !responder_proof_delivered(send.stopped().await) {
            return Err("mesh responder proof delivery failed");
        }
        Ok(())
    }
}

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

struct HmacSha256 {
    inner: Sha256,
    outer: Sha256,
}

impl HmacSha256 {
    fn new(secret: &[u8]) -> Self {
        let digest;
        let secret = if secret.len() > 64 {
            digest = Sha256::digest(secret);
            digest.as_slice()
        } else {
            secret
        };
        let mut inner = [0x36; 64];
        let mut outer = [0x5c; 64];
        for (i, &byte) in secret.iter().enumerate() {
            inner[i] ^= byte;
            outer[i] ^= byte;
        }
        Self {
            inner: Sha256::new_with_prefix(inner),
            outer: Sha256::new_with_prefix(outer),
        }
    }

    fn tag(
        &self,
        domain: &[u8],
        sender: EndpointId,
        recipient: EndpointId,
        a: &[u8; 32],
        b: &[u8; 32],
    ) -> [u8; 32] {
        self.sign(&[domain, sender.as_bytes(), recipient.as_bytes(), a, b])
    }

    fn sign(&self, message: &[&[u8]]) -> [u8; 32] {
        let mut inner = self.inner.clone();
        for part in message {
            inner.update(part);
        }
        self.outer
            .clone()
            .chain_update(inner.finalize())
            .finalize()
            .into()
    }
}

#[cfg(test)]
mod tests;
