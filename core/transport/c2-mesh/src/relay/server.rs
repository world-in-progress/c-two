//! Relay server runtime used by the `c4 relay` CLI and Rust callers.
//!
//! Runs axum + tokio in a background thread. Provides synchronous
//! control methods (start, stop, register_upstream, etc.) that send
//! commands to the async runtime via channels.
//!
//! Includes a configurable idle sweeper that periodically evicts
//! upstream connections that have not been used recently. Evicted
//! upstreams are lazily reconnected through the route's upstream slot
//! on the next HTTP request.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::relay::authority::{
    ControlError, LocalRegistration, LocalRouteOwner, RouteAttestationError, RouteAuthority,
};
use crate::relay::background::spawn_background_tasks;
use crate::relay::gossip::{broadcast_route_announce, broadcast_route_withdraw};
use crate::relay::iroh_transport::{IrohMeshTransport, MeshLane};
use crate::relay::peer::{PeerEnvelope, PeerMessage};
use crate::relay::peer_client::PeerHttpClient;
use crate::relay::router;
use crate::relay::state::{RegisterCommitResult, RelayState, UnregisterResult};
use crate::relay::tls::EdgeTls;
use crate::relay::transport::{EdgeLimits, HttpListener, ListenerSurface};
use crate::relay::{RelayBridgeSpec, RelayConfig};
use c2_config::{
    ConfigResolver, ConfigSources, DomainLimitsOverrides, EnvCatalog, LocalEndpointContext,
    LocalEndpointOptions,
};
use c2_ipc::IpcClient;

fn bind_listener(addr: SocketAddr) -> Result<TcpListener, String> {
    let listener = TcpListener::bind(addr)
        .map_err(|error| format!("Relay failed to start: Failed to bind {addr}: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("Failed to make relay listener nonblocking: {error}"))?;
    Ok(listener)
}

const REGISTER_ATTESTATION_CONNECT_ATTEMPTS: usize = 3;
const REGISTER_ATTESTATION_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Errors from the relay control API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayControlError {
    DuplicateRoute { name: String },
    PeerRouteHeld { name: String, registrations: String },
    Other(String),
}

impl std::fmt::Display for RelayControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelayControlError::DuplicateRoute { name } => {
                write!(f, "Route name already registered: '{name}'")
            }
            RelayControlError::PeerRouteHeld {
                name,
                registrations,
            } => write!(
                f,
                "Route name already registered: '{name}', registrations={registrations}"
            ),
            RelayControlError::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for RelayControlError {}

impl RelayControlError {
    pub fn to_c2_error(&self) -> c2_error::C2Error {
        match self {
            RelayControlError::DuplicateRoute { .. } => c2_error::C2Error::new(
                c2_error::ErrorCode::ResourceAlreadyRegistered,
                self.to_string(),
            ),
            RelayControlError::PeerRouteHeld {
                name,
                registrations,
            } => c2_error::C2Error::new(
                c2_error::ErrorCode::ResourceAlreadyRegistered,
                self.to_string(),
            )
            .with_details(std::collections::BTreeMap::from([
                ("name".into(), name.clone()),
                ("registrations".into(), registrations.clone()),
            ])),
            RelayControlError::Other(message) => c2_error::C2Error::unknown(message.clone()),
        }
    }
}

impl From<String> for RelayControlError {
    fn from(message: String) -> Self {
        RelayControlError::Other(message)
    }
}

impl From<&str> for RelayControlError {
    fn from(message: &str) -> Self {
        RelayControlError::Other(message.to_string())
    }
}

/// Commands sent from the sync API to the async runtime.
enum Command {
    RegisterUpstream {
        name: String,
        server_id: String,
        address: String,
        reply: oneshot::Sender<Result<(), RelayControlError>>,
    },
    UnregisterUpstream {
        name: String,
        server_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ListRoutes {
        reply: oneshot::Sender<Vec<(String, String)>>,
    },
}

struct RelayThreadCompletion(std::sync::mpsc::Sender<()>);
impl Drop for RelayThreadCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn validate_register_command(
    state: &RelayState,
    name: &str,
    server_id: &str,
) -> Result<(), RelayControlError> {
    let authority = RouteAuthority::new(state);
    authority
        .validate_route_name(name)
        .map_err(control_error_to_relay_error)?;
    authority
        .validate_server_id(server_id)
        .map_err(control_error_to_relay_error)
}

fn control_error_to_relay_error(err: ControlError) -> RelayControlError {
    match err {
        ControlError::InvalidName { reason }
        | ControlError::InvalidServerId { reason }
        | ControlError::InvalidServerInstanceId { reason }
        | ControlError::InvalidAddress { reason }
        | ControlError::ContractMismatch { reason } => RelayControlError::Other(reason),
        ControlError::PeerRouteHeld { registrations } => RelayControlError::Other(registrations),
        ControlError::AddressMismatch { .. }
        | ControlError::DuplicateRoute { .. }
        | ControlError::OwnerMismatch
        | ControlError::NotFound => {
            RelayControlError::Other("invalid relay register command".to_string())
        }
    }
}

fn close_client(client: crate::relay::client_lifecycle::ManagedClient) {
    drop(client);
}

fn should_retry_register_attestation_connect(error: &c2_ipc::IpcError) -> bool {
    matches!(
        error,
        c2_ipc::IpcError::Io(err) | c2_ipc::IpcError::Connect(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::WouldBlock
            )
    )
}

pub(super) async fn connect_register_attestation_client(
    address: &str,
    context: &LocalEndpointContext,
    clients: &Arc<crate::relay::client_lifecycle::ClientLifecycle>,
) -> Result<crate::relay::client_lifecycle::ManagedClient, c2_ipc::IpcError> {
    for attempt in 1..=REGISTER_ATTESTATION_CONNECT_ATTEMPTS {
        // Attestation uses private memory accounting and the frozen relay endpoint namespace.
        let endpoint = context.endpoint(address).map_err(c2_ipc::IpcError::Io)?;
        let mut client = clients.manage(|| IpcClient::with_endpoint(endpoint))?;
        match client.connect().await {
            Ok(()) => return Ok(client),
            Err(err)
                if attempt < REGISTER_ATTESTATION_CONNECT_ATTEMPTS
                    && should_retry_register_attestation_connect(&err) =>
            {
                tokio::time::sleep(REGISTER_ATTESTATION_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("register attestation connect loop always returns");
}

/// Typed startup overrides for the relay's single role domain. Code
/// overrides take precedence over the `C2_*` environment and `.env` values
/// and are frozen with the domain before the listener becomes ready.
#[derive(Debug, Clone, Default)]
pub struct RelayServerOptions {
    pub domain_limits: DomainLimitsOverrides,
}

/// Observation of the original relay shutdown transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayShutdownReceipt {
    pub completed: bool,
}

struct MeshStartup {
    key: iroh::SecretKey,
    bridge: Option<RelayBridgeSpec>,
    #[cfg(test)]
    relay_only: bool,
}

struct RelayStartup {
    config: Arc<RelayConfig>,
    context: LocalEndpointContext,
    mesh: Option<MeshStartup>,
    idle_timeout: Duration,
}

/// Relay server with a synchronous control API.
#[allow(dead_code)]
pub struct RelayServer {
    local_addr: SocketAddr,
    edge_addr: Option<SocketAddr>,
    edge_cert_sha256: Option<[u8; 32]>,
    cmd_tx: Option<mpsc::Sender<Command>>,
    thread: Option<std::thread::JoinHandle<()>>,
    thread_stopped: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    shutdown_error: Option<String>,
    state: Arc<RelayState>,
    cancel: CancellationToken,
}

impl RelayServer {
    /// The actual HTTP listener address, available after startup succeeds.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The actual business-edge listener address, if configured.
    pub fn edge_local_addr(&self) -> Option<SocketAddr> {
        self.edge_addr
    }

    /// SHA-256 of the DER-encoded edge leaf certificate.
    pub fn edge_cert_sha256(&self) -> Option<[u8; 32]> {
        self.edge_cert_sha256
    }

    /// Stable identity of the encrypted mesh endpoint.
    pub fn iroh_endpoint_id(&self) -> Option<iroh::EndpointId> {
        self.iroh_transport().map(IrohMeshTransport::endpoint_id)
    }

    /// Current address hints for the encrypted mesh endpoint.
    pub fn iroh_endpoint_addr(&self) -> Option<iroh::EndpointAddr> {
        self.iroh_transport().map(IrohMeshTransport::endpoint_addr)
    }

    pub fn iroh_transport(&self) -> Option<&IrohMeshTransport> {
        self.state.peer_client().iroh().map(Arc::as_ref)
    }

    /// The configured or derived business data-plane URL.
    pub fn advertise_url(&self) -> String {
        self.state.config().effective_advertise_url()
    }

    #[cfg(test)]
    pub(crate) fn state_for_test(&self) -> Arc<RelayState> {
        self.state.clone()
    }

    /// Observe the frozen forwarding domain without changing admission or owners.
    pub fn call_execution_snapshot(&self) -> c2_mem::RetentionSnapshot {
        self.state.call_execution_snapshot()
    }

    /// Observe the relay's single shared role domain. Purely read-only: never
    /// connects, maps, or resets accounting.
    pub fn domain_snapshot(&self) -> c2_mem::DomainSnapshot {
        self.state.domain_snapshot()
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn pause_next_topic_frame_for_test(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        assert!(
            self.state
                .topic_pause
                .lock()
                .replace((entered_tx, release_rx))
                .is_none()
        );
        (entered_rx, release_tx)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn topic_shutdown_signal_for_test(&self) -> CancellationToken {
        self.state.forwarding.shutdown_token()
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn route_lookup_count_for_test(&self) -> u64 {
        self.state
            .route_lookups
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn blocked_topic_subscribers_for_test(&self) -> usize {
        self.state.topics.blocked_subscribers()
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn topic_confirm_count_for_test(&self) -> u64 {
        self.state
            .topic_confirms
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn pause_next_topic_confirm_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        assert!(
            self.state
                .topic_confirm_pause
                .lock()
                .replace((entered_tx, release_rx))
                .is_none()
        );
        (entered_rx, release_tx)
    }

    /// Start the relay server on a background thread.
    pub fn start(config: RelayConfig) -> Result<Self, String> {
        Self::start_with_options(config, RelayServerOptions::default())
    }

    pub fn start_with_options(
        config: RelayConfig,
        options: RelayServerOptions,
    ) -> Result<Self, String> {
        // One catalog per startup resolves the local endpoint and the relay
        // role domain together; the environment is never re-read afterwards.
        let catalog = EnvCatalog::load(ConfigSources::from_process())
            .map_err(|error| format!("Invalid relay environment configuration: {error}"))?;
        let context =
            ConfigResolver::resolve_local_endpoint(LocalEndpointOptions::default(), &catalog)
                .map_err(|error| format!("Invalid relay local endpoint configuration: {error}"))?;
        Self::start_with_context_catalog_and_options(config, context, &catalog, options)
    }

    /// Start with the caller's immutable native endpoint context.
    pub fn start_with_context(
        config: RelayConfig,
        context: LocalEndpointContext,
    ) -> Result<Self, String> {
        Self::start_with_context_and_options(config, context, RelayServerOptions::default())
    }

    pub fn start_with_context_and_options(
        config: RelayConfig,
        context: LocalEndpointContext,
        options: RelayServerOptions,
    ) -> Result<Self, String> {
        let catalog = EnvCatalog::load(ConfigSources::from_process())
            .map_err(|error| format!("Invalid relay environment configuration: {error}"))?;
        Self::start_with_context_catalog_and_options(config, context, &catalog, options)
    }

    fn start_with_context_catalog_and_options(
        mut config: RelayConfig,
        context: LocalEndpointContext,
        catalog: &EnvCatalog,
        options: RelayServerOptions,
    ) -> Result<Self, String> {
        config.domain_limits =
            ConfigResolver::resolve_domain_limits(&options.domain_limits, catalog)
                .map_err(|error| format!("Invalid relay domain capacity configuration: {error}"))?;
        Self::start_resolved(config, context)
    }

    /// Start with the configuration and endpoint resolved by the caller's catalog.
    pub fn start_resolved(
        config: RelayConfig,
        context: LocalEndpointContext,
    ) -> Result<Self, String> {
        Self::start_with_idle_timeout(
            config,
            context,
            c2_config::IDLE_CONNECTION_TIMEOUT,
            #[cfg(test)]
            false,
        )
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn start_with_context_for_test(
        config: RelayConfig,
        context: LocalEndpointContext,
        idle_timeout: Duration,
    ) -> Result<Self, String> {
        Self::start_with_idle_timeout(
            config,
            context,
            idle_timeout,
            #[cfg(test)]
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_relay_only_for_test(
        config: RelayConfig,
        context: LocalEndpointContext,
    ) -> Result<Self, String> {
        Self::start_with_idle_timeout(config, context, c2_config::IDLE_CONNECTION_TIMEOUT, true)
    }

    fn start_with_idle_timeout(
        mut config: RelayConfig,
        context: LocalEndpointContext,
        idle_timeout: Duration,
        #[cfg(test)] relay_only: bool,
    ) -> Result<Self, String> {
        let bridge = config
            .validate_with_bridge_spec()
            .map_err(|e| format!("Invalid relay config: {e}"))?;

        let listener = bind_listener(config.local_bind_addr().expect("validated --bind"))?;
        let local_addr = listener.local_addr().map_err(|error| error.to_string())?;
        config.bind = local_addr.to_string();
        let edge_listener = config.edge_bind_addr().map(bind_listener).transpose()?;
        let edge_addr = edge_listener
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()
            .map_err(|error| error.to_string())?;
        config.edge_bind = edge_addr.map(|addr| addr.to_string());
        let effective_advertise_url = config.effective_advertise_url();
        if !c2_http::valid_relay_url(&effective_advertise_url) {
            return Err(format!(
                "Invalid relay advertise_url '{}': must be an http(s) URL with a host",
                effective_advertise_url
            ));
        }
        let edge_tls = EdgeTls::load(&config)?;
        let edge_cert_sha256 = edge_tls.as_ref().map(|tls| tls.leaf_sha256);
        let edge = edge_listener.map(|listener| (listener, edge_tls.map(|tls| tls.acceptor)));

        let mesh_key = config
            .iroh_enabled()
            .then(|| IrohMeshTransport::load_identity(&config))
            .transpose()?;
        if let Some(key) = &mesh_key
            && !config.relay_id_explicit
        {
            config.relay_id = RelayConfig::derive_iroh_relay_id(key.public().as_bytes());
        }
        let startup = RelayStartup {
            config: Arc::new(config),
            context,
            mesh: mesh_key.map(|key| MeshStartup {
                key,
                bridge,
                #[cfg(test)]
                relay_only,
            }),
            idle_timeout,
        };

        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(64);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (thread_done, thread_stopped) = std::sync::mpsc::channel();

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let thread = std::thread::Builder::new()
            .name("c2-relay".into())
            .spawn(move || {
                let _completion = RelayThreadCompletion(thread_done);
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create tokio runtime");

                rt.block_on(async move {
                    Self::run(listener, edge, startup, cmd_rx, ready_tx, cancel_clone).await;
                });
            })
            .map_err(|e| format!("Failed to spawn relay thread: {e}"))?;

        // Wait for the listener to be ready.
        let readiness = ready_rx
            .blocking_recv()
            .map_err(|_| "Relay thread exited before ready".to_string())
            .and_then(|result| result.map_err(|e| format!("Relay failed to start: {e}")));
        let state = match readiness {
            Ok(state) => state,
            Err(error) => {
                let _ = thread.join();
                return Err(error);
            }
        };

        Ok(Self {
            local_addr,
            edge_addr,
            edge_cert_sha256,
            cmd_tx: Some(cmd_tx),
            thread: Some(thread),
            thread_stopped: std::sync::Mutex::new(thread_stopped),
            shutdown_error: None,
            state,
            cancel,
        })
    }

    /// Register a new upstream IPC connection with an explicit server identity.
    pub fn register_upstream(
        &self,
        name: &str,
        server_id: &str,
        address: &str,
    ) -> Result<(), RelayControlError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(Command::RegisterUpstream {
            name: name.to_string(),
            server_id: server_id.to_string(),
            address: address.to_string(),
            reply: reply_tx,
        })
        .map_err(RelayControlError::Other)?;
        reply_rx
            .blocking_recv()
            .map_err(|_| RelayControlError::Other("Relay thread dropped".to_string()))?
    }

    /// Unregister an upstream by name.
    pub fn unregister_upstream(&self, name: &str, server_id: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(Command::UnregisterUpstream {
            name: name.to_string(),
            server_id: server_id.to_string(),
            reply: reply_tx,
        })?;
        reply_rx
            .blocking_recv()
            .map_err(|_| "Relay thread dropped".to_string())?
    }

    /// List registered routes: Vec<(name, address)>.
    pub fn list_routes(&self) -> Result<Vec<(String, String)>, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(Command::ListRoutes { reply: reply_tx })?;
        reply_rx
            .blocking_recv()
            .map_err(|_| "Relay thread dropped".to_string())
    }

    fn initiate_stop(&mut self) {
        self.state.forwarding.close();
        self.state.topics.cancel_sources_for_shutdown();
        // Leave broadcast happens inside the tokio runtime (in `run()`'s shutdown block).
        self.cancel.cancel();
        // This is the sole command sender. Closing it wakes the command loop
        // without making a bounded shutdown observation wait to enqueue work.
        self.cmd_tx.take();
    }

    fn join_stopped_thread(&mut self) -> Result<(), String> {
        if let Some(error) = &self.shutdown_error {
            return Err(error.clone());
        }
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                let error = "Relay thread panicked before shutdown completed".to_string();
                self.shutdown_error = Some(error.clone());
                return Err(error);
            }
        }
        Ok(())
    }

    /// Initiate shutdown and observe it for at most `timeout`. A timeout does
    /// not cancel cleanup; a later call observes the same running transaction.
    pub fn shutdown_and_wait(&mut self, timeout: Duration) -> Result<RelayShutdownReceipt, String> {
        self.initiate_stop();
        if self.thread.is_none() {
            self.join_stopped_thread()?;
            return Ok(RelayShutdownReceipt { completed: true });
        }
        let observed = self
            .thread_stopped
            .get_mut()
            .map_err(|_| "relay shutdown observation lock poisoned".to_string())?
            .recv_timeout(timeout);
        match observed {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.join_stopped_thread()?;
                Ok(RelayShutdownReceipt { completed: true })
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Ok(RelayShutdownReceipt { completed: false })
            }
        }
    }

    /// Close forwarding admission and wait for all real cleanup to finish.
    pub fn stop(&mut self) -> Result<(), String> {
        self.initiate_stop();
        self.join_stopped_thread()
    }

    // -- Internal ---------------------------------------------------------

    fn send_cmd(&self, cmd: Command) -> Result<(), String> {
        self.cmd_tx
            .as_ref()
            .ok_or_else(|| "Relay is stopped".to_string())?
            .blocking_send(cmd)
            .map_err(|_| "Relay thread is not running".to_string())
    }

    async fn run(
        listener: TcpListener,
        edge: Option<(TcpListener, Option<tokio_rustls::TlsAcceptor>)>,
        startup: RelayStartup,
        mut cmd_rx: mpsc::Receiver<Command>,
        ready_tx: oneshot::Sender<Result<Arc<RelayState>, String>>,
        cancel: CancellationToken,
    ) {
        let RelayStartup {
            config,
            context,
            mesh,
            idle_timeout,
        } = startup;
        let memory_budget = config.domain_limits.memory_budget_bytes;
        let (iroh, bridge) = match mesh {
            Some(mesh) => {
                let result = IrohMeshTransport::bind_with(
                    &config,
                    mesh.key,
                    mesh.bridge.clone(),
                    #[cfg(test)]
                    mesh.relay_only,
                )
                .await;
                match result {
                    Ok(transport) => (Some(Arc::new(transport)), mesh.bridge),
                    Err(error) => {
                        let _ = ready_tx
                            .send(Err(format!("Failed to bind iroh mesh endpoint: {error}")));
                        return;
                    }
                }
            }
            None => (None, None),
        };
        let peer_client = match PeerHttpClient::new(&config, iroh.clone(), bridge.as_ref()) {
            Ok(client) => Arc::new(client),
            Err(error) => {
                let _ = ready_tx.send(Err(format!("Failed to build relay peer client: {error}")));
                return;
            }
        };
        let disseminator = Arc::new(crate::relay::disseminator::FullBroadcast::new(
            peer_client.clone(),
        ));
        let domain_budget = c2_mem::DomainBudget::from_limits(&config.domain_limits);
        let state = match RelayState::new_with_peer_client(
            config,
            disseminator,
            peer_client,
            context,
            domain_budget,
            idle_timeout,
        ) {
            Ok(state) => Arc::new(state),
            Err(error) => {
                let _ = ready_tx.send(Err(format!(
                    "Failed to generate relay instance ID: {error}"
                )));
                return;
            }
        };
        let listeners = (|| {
            let mut listeners = vec![(
                tokio::net::TcpListener::from_std(listener)?,
                HttpListener {
                    app: router::build_local_router(state.clone()),
                    surface: ListenerSurface::LocalControl,
                    tls: None,
                    memory_budget,
                    edge_limits: None,
                },
            )];
            if let Some((listener, tls)) = edge {
                listeners.push((
                    tokio::net::TcpListener::from_std(listener)?,
                    HttpListener {
                        app: router::build_edge_router(state.clone()),
                        surface: ListenerSurface::PublicEdge,
                        tls,
                        memory_budget,
                        edge_limits: Some(EdgeLimits {
                            max_connections: state.config().edge_max_connections,
                            max_concurrent_streams: state.config().edge_max_concurrent_streams,
                            handshake_timeout: state.config().effective_edge_handshake_timeout(),
                            idle_timeout: state.config().edge_idle_timeout,
                        }),
                    },
                ));
            }
            Ok::<_, std::io::Error>(listeners)
        })();
        let listeners = match listeners {
            Ok(listeners) => listeners,
            Err(error) => {
                let _ = ready_tx.send(Err(format!("Failed to adopt relay listener: {error}")));
                return;
            }
        };

        // Native cleanup observation must exist before readiness or commands.
        let clients = state.clients.clone();
        let client_observer = tokio::spawn(async move { clients.run().await });

        let http_stop = CancellationToken::new();
        let mut http_servers = tokio::task::JoinSet::new();
        for (listener, driver) in listeners {
            http_servers.spawn(driver.serve(listener, http_stop.clone()));
        }
        if let Some(iroh) = iroh {
            let control = router::build_mesh_router(state.clone(), MeshLane::Control);
            let data = router::build_mesh_router(state.clone(), MeshLane::Data);
            let stop = http_stop.clone();
            http_servers.spawn(async move { iroh.serve(control, data, stop).await });
        }
        let _ = ready_tx.send(Ok(state.clone()));
        let bg_handles = spawn_background_tasks(state.clone(), cancel.clone());
        let sweeper = Self::idle_sweeper(state.clone(), idle_timeout);

        tokio::select! {
            _ = http_servers.join_next() => {}
            _ = Self::command_loop(state.clone(), &mut cmd_rx) => {}
            _ = sweeper => {}
        }

        // Fence admission and observe native forwarding before the runtime can
        // destroy tasks/IPC futures. Waiter disappearance never counts as drain.
        state.forwarding.close();
        state.topics.cancel_sources_for_shutdown();
        state.forwarding.drain().await;
        // Registration handlers can be waiting for control publication. Fence
        // it before awaiting HTTP handlers, so graceful drain has no cycle.
        state.stop_upstream_controls().await;
        // Send leave while the authenticated mesh transport is still open.
        cancel.cancel();
        let leave = PeerEnvelope::new(
            state.relay_id(),
            PeerMessage::RelayLeave {
                relay_id: state.relay_id().to_string(),
            },
        );
        let peers = state.list_peers();
        let leave_handle = state.disseminator().broadcast(leave, &peers);
        if let Some(h) = leave_handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
        http_stop.cancel();
        http_servers.join_all().await;
        for handle in bg_handles {
            let _ = handle.await;
        }
        state.clients.shutdown().await;
        let _ = client_observer.await;
    }

    /// Periodically evict upstream connections that have been idle longer
    /// than the shared idle timeout. Tests may pass a shorter duration.
    pub(crate) async fn idle_sweeper(state: Arc<RelayState>, idle_timeout: Duration) {
        let check_interval =
            std::cmp::max(idle_timeout / 10, Duration::from_secs(5)).max(Duration::from_secs(1));
        let mut interval = tokio::time::interval(check_interval);
        let idle_timeout_ms = idle_timeout.as_millis().min(u128::from(u64::MAX)) as u64;

        loop {
            interval.tick().await;

            let evicted = state.evict_idle(idle_timeout_ms);
            for (endpoint, old_client) in evicted {
                if let Some(arc_client) = old_client {
                    let dead = !arc_client.is_connected();
                    state.clients.close(&arc_client);
                    if dead {
                        eprintln!("[relay] Evicted dead upstream endpoint: {endpoint}");
                    } else {
                        eprintln!("[relay] Evicted idle upstream endpoint: {endpoint}");
                    }
                }
            }
        }
    }

    async fn command_loop(state: Arc<RelayState>, cmd_rx: &mut mpsc::Receiver<Command>) {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                Command::RegisterUpstream {
                    name,
                    server_id,
                    address,
                    reply,
                } => {
                    eprintln!(
                        "[relay] Register command: name={name} server_id={server_id} address={address}"
                    );
                    if let Err(err) = validate_register_command(&state, &name, &server_id) {
                        eprintln!(
                            "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={err}"
                        );
                        let _ = reply.send(Err(err));
                        continue;
                    }
                    let replacement_candidate = match RouteAuthority::new(&state)
                        .prepare_candidate_registration(&name, &server_id, &address)
                        .await
                    {
                        Ok(replacement) => replacement,
                        Err(ControlError::PeerRouteHeld { registrations }) => {
                            let _ = reply.send(Err(RelayControlError::PeerRouteHeld {
                                name,
                                registrations,
                            }));
                            continue;
                        }
                        Err(ControlError::AddressMismatch { .. })
                        | Err(ControlError::DuplicateRoute { .. }) => {
                            eprintln!(
                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=duplicate"
                            );
                            let _ = reply.send(Err(RelayControlError::DuplicateRoute { name }));
                            continue;
                        }
                        Err(ControlError::InvalidName { reason })
                        | Err(ControlError::InvalidServerId { reason })
                        | Err(ControlError::InvalidServerInstanceId { reason })
                        | Err(ControlError::InvalidAddress { reason })
                        | Err(ControlError::ContractMismatch { reason }) => {
                            eprintln!(
                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                            );
                            let _ = reply.send(Err(RelayControlError::Other(reason)));
                            continue;
                        }
                        Err(ControlError::OwnerMismatch) | Err(ControlError::NotFound) => {
                            eprintln!(
                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=owner_not_replaceable"
                            );
                            let _ = reply.send(Err(RelayControlError::DuplicateRoute { name }));
                            continue;
                        }
                    };
                    let result = {
                        match connect_register_attestation_client(
                            &address,
                            state.endpoint_context(),
                            &state.clients,
                        )
                        .await
                        {
                            Ok(client) => {
                                let server_identity_matches =
                                    client.server_id() == Some(server_id.as_str());
                                if !server_identity_matches {
                                    close_client(client);
                                    eprintln!(
                                        "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=identity_mismatch"
                                    );
                                    let _ = reply.send(Err(RelayControlError::Other(format!(
                                        "IPC server identity mismatch for upstream '{name}'"
                                    ))));
                                    continue;
                                }
                                let Some(server_instance_id) =
                                    client.server_instance_id().map(ToOwned::to_owned)
                                else {
                                    close_client(client);
                                    eprintln!(
                                        "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=missing_server_instance_id"
                                    );
                                    let _ = reply.send(Err(RelayControlError::Other(format!(
                                        "IPC server identity mismatch for upstream '{name}'"
                                    ))));
                                    continue;
                                };
                                if let Err(ControlError::InvalidServerInstanceId { reason }) =
                                    RouteAuthority::new(&state)
                                        .validate_server_instance_id(&server_instance_id)
                                {
                                    close_client(client);
                                    eprintln!(
                                        "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                                    );
                                    let _ = reply.send(Err(RelayControlError::Other(reason)));
                                    continue;
                                }
                                if let Err(err) = client.rebuild_route_catalog().await {
                                    let reason = match err {
                                        c2_ipc::IpcError::RouteNotFound(_) => {
                                            "route_not_exported".to_string()
                                        }
                                        c2_ipc::IpcError::ContractMismatch(reason)
                                        | c2_ipc::IpcError::Protocol(reason) => reason,
                                        other => format!("route_attestation_failed: {other}"),
                                    };
                                    close_client(client);
                                    eprintln!(
                                        "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                                    );
                                    let _ = reply.send(Err(RelayControlError::Other(format!(
                                        "IPC upstream at {address} does not export route '{name}'"
                                    ))));
                                    continue;
                                }
                                let contract =
                                    match crate::relay::authority::read_ipc_route_contract(
                                        &client, &name,
                                    )
                                    .await
                                    {
                                        Ok(contract) => contract,
                                        Err(RouteAttestationError::ContractMismatch { reason }) => {
                                            close_client(client);
                                            eprintln!(
                                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                                            );
                                            let _ =
                                                reply.send(Err(RelayControlError::Other(reason)));
                                            continue;
                                        }
                                        Err(RouteAttestationError::NotFound) => {
                                            close_client(client);
                                            eprintln!(
                                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=route_not_exported"
                                            );
                                            let _ = reply.send(Err(RelayControlError::Other(
                                                format!(
                                                    "IPC upstream at {address} does not export route '{name}'"
                                                ),
                                            )));
                                            continue;
                                        }
                                        Err(RouteAttestationError::UpstreamUnavailable {
                                            reason,
                                        }) => {
                                            close_client(client);
                                            eprintln!(
                                                "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                                            );
                                            let _ =
                                                reply.send(Err(RelayControlError::Other(reason)));
                                            continue;
                                        }
                                    };
                                let client = client.into_shared();
                                let replacement = match RouteAuthority::new(&state)
                                    .confirm_replacement_for_commit(replacement_candidate)
                                    .await
                                {
                                    Ok(replacement) => replacement,
                                    Err(ControlError::PeerRouteHeld { registrations }) => {
                                        state.clients.close(&client);
                                        let _ = reply.send(Err(RelayControlError::PeerRouteHeld {
                                            name,
                                            registrations,
                                        }));
                                        continue;
                                    }
                                    Err(ControlError::AddressMismatch { .. })
                                    | Err(ControlError::DuplicateRoute { .. })
                                    | Err(ControlError::OwnerMismatch)
                                    | Err(ControlError::NotFound) => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=duplicate"
                                        );
                                        let _ = reply
                                            .send(Err(RelayControlError::DuplicateRoute { name }));
                                        continue;
                                    }
                                    Err(ControlError::InvalidName { reason })
                                    | Err(ControlError::InvalidServerId { reason })
                                    | Err(ControlError::InvalidServerInstanceId { reason })
                                    | Err(ControlError::InvalidAddress { reason })
                                    | Err(ControlError::ContractMismatch { reason }) => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason={reason}"
                                        );
                                        let _ = reply.send(Err(RelayControlError::Other(reason)));
                                        continue;
                                    }
                                };
                                match state.commit_register_upstream(LocalRegistration {
                                    owner: LocalRouteOwner {
                                        name: name.clone(),
                                        server_id,
                                        server_instance_id,
                                        address,
                                    },
                                    contract,
                                    replacement,
                                }) {
                                    RegisterCommitResult::Registered { entry } => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command committed: name={} server_id={} server_instance_id={} address={} crm={}/{}/{}",
                                            entry.name,
                                            entry.server_id.as_deref().unwrap_or(""),
                                            entry.server_instance_id.as_deref().unwrap_or(""),
                                            entry.ipc_address.as_deref().unwrap_or(""),
                                            entry.crm_ns,
                                            entry.crm_name,
                                            entry.crm_ver
                                        );
                                        state.start_upstream_control(&entry);
                                        broadcast_route_announce(&state, &entry);
                                        Ok(())
                                    }
                                    RegisterCommitResult::SameOwner { entry } => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command same-owner: name={} server_id={} server_instance_id={} address={} crm={}/{}/{}",
                                            entry.name,
                                            entry.server_id.as_deref().unwrap_or(""),
                                            entry.server_instance_id.as_deref().unwrap_or(""),
                                            entry.ipc_address.as_deref().unwrap_or(""),
                                            entry.crm_ns,
                                            entry.crm_name,
                                            entry.crm_ver
                                        );
                                        state.start_upstream_control(&entry);
                                        Ok(())
                                    }
                                    RegisterCommitResult::PeerRouteHeld { registrations } => {
                                        state.clients.close(&client);
                                        Err(RelayControlError::PeerRouteHeld {
                                            name,
                                            registrations,
                                        })
                                    }
                                    RegisterCommitResult::Duplicate { .. }
                                    | RegisterCommitResult::ConflictingOwner { .. } => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command rejected: name={name} reason=duplicate"
                                        );
                                        Err(RelayControlError::DuplicateRoute { name })
                                    }
                                    RegisterCommitResult::Invalid { reason } => {
                                        state.clients.close(&client);
                                        eprintln!(
                                            "[relay] Register command rejected: name={name} reason={reason}"
                                        );
                                        Err(RelayControlError::Other(reason))
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!(
                                    "[relay] Register command rejected: name={name} server_id={server_id} address={address} reason=connect_failed error={e}"
                                );
                                Err(RelayControlError::Other(format!("Failed to connect: {e}")))
                            }
                        }
                    };
                    let _ = reply.send(result);
                }
                Command::UnregisterUpstream {
                    name,
                    server_id,
                    reply,
                } => {
                    eprintln!("[relay] Unregister command: name={name} server_id={server_id}");
                    match state.unregister_upstream(&name, &server_id) {
                        UnregisterResult::Removed {
                            entry,
                            removed_at,
                            client,
                        } => {
                            if let Some(arc_client) = client {
                                state.clients.close(&arc_client);
                            }
                            eprintln!(
                                "[relay] Unregister command removed: name={} server_id={} removed_at={removed_at}",
                                entry.name,
                                entry.server_id.as_deref().unwrap_or("")
                            );
                            broadcast_route_withdraw(&state, &entry, removed_at);
                            let _ = reply.send(Ok(()));
                        }
                        UnregisterResult::AlreadyRemoved => {
                            eprintln!(
                                "[relay] Unregister command already removed: name={name} server_id={server_id}"
                            );
                            let _ = reply.send(Ok(()));
                        }
                        UnregisterResult::OwnerMismatch => {
                            eprintln!(
                                "[relay] Unregister command rejected: name={name} server_id={server_id} reason=owner_mismatch"
                            );
                            let _ =
                                reply.send(Err(format!("Server id does not own route: '{name}'")));
                        }
                        UnregisterResult::NotFound => {
                            eprintln!(
                                "[relay] Unregister command rejected: name={name} server_id={server_id} reason=not_found"
                            );
                            let _ = reply.send(Err(format!("Route name not registered: '{name}'")));
                        }
                    }
                }
                Command::ListRoutes { reply } => {
                    let routes: Vec<(String, String)> = state
                        .list_routes()
                        .into_iter()
                        .map(|r| (r.name, r.ipc_address.unwrap_or_default()))
                        .collect();
                    let _ = reply.send(routes);
                }
            }
        }
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{
        Command, RelayControlError, RelayServer, should_retry_register_attestation_connect,
    };
    use crate::relay::RelayConfig;
    use tokio::sync::{mpsc, oneshot};

    use crate::relay::disseminator::Disseminator;
    use crate::relay::peer::{PeerEnvelope, PeerMessage};
    use crate::relay::state::{RegisterCommitResult, RelayState};
    use crate::relay::test_support::{
        TEST_ABI_HASH, TEST_SIGNATURE_HASH, shutdown_live_server,
        start_live_server_with_identity_and_contracts, start_live_server_with_routes,
    };
    use crate::relay::types::PeerSnapshot;
    use c2_ipc::IpcClient;

    static NEXT_IPC_SUFFIX: AtomicU64 = AtomicU64::new(0);

    fn port_test_context() -> (tempfile::TempDir, c2_config::LocalEndpointContext) {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let context = c2_config::LocalEndpointContext::with_unix_root(root.path()).unwrap();
        #[cfg(windows)]
        let context = c2_config::LocalEndpointContext::default_for_platform().unwrap();
        (root, context)
    }

    fn assert_healthy(address: std::net::SocketAddr) {
        use std::io::{Read, Write};
        let mut stream =
            std::net::TcpStream::connect_timeout(&address, Duration::from_secs(10)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    }

    #[test]
    fn bound_address_avoids_a_deterministically_stolen_probe_port() {
        let (_root, context) = port_test_context();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = probe.local_addr().unwrap();
        let (released, release_wait) = std::sync::mpsc::channel();
        let (occupied, occupy_wait) = std::sync::mpsc::channel();
        let (finished, finish_wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                release_wait.recv_timeout(Duration::from_secs(10)).unwrap();
                let _competitor = std::net::TcpListener::bind(address).unwrap();
                occupied.send(()).unwrap();
                let _ = finish_wait.recv_timeout(Duration::from_secs(10));
            });
            drop(probe);
            released.send(()).unwrap();
            occupy_wait.recv_timeout(Duration::from_secs(10)).unwrap();
            let error = match RelayServer::start_with_context(
                RelayConfig {
                    bind: address.to_string(),
                    ..Default::default()
                },
                context.clone(),
            ) {
                Err(error) => error,
                Ok(_) => panic!("the competing listener must prevent the old startup pattern"),
            };
            assert!(error.contains("Failed to bind"), "{error}");
            let mut relay = RelayServer::start_with_context(
                RelayConfig {
                    bind: "127.0.0.1:0".into(),
                    ..Default::default()
                },
                context,
            )
            .unwrap();
            assert_ne!(relay.local_addr().port(), 0);
            assert_ne!(relay.local_addr(), address);
            assert_healthy(relay.local_addr());
            relay.stop().unwrap();
            finished.send(()).unwrap();
        });
    }

    #[test]
    fn bound_address_ephemeral_port_is_advertised_after_startup() {
        let (_root, context) = port_test_context();
        let mut relay = RelayServer::start_with_context(
            RelayConfig {
                bind: "127.0.0.1:0".into(),
                ..Default::default()
            },
            context,
        )
        .unwrap();
        let address = relay.local_addr();
        assert_ne!(address.port(), 0);
        assert_eq!(relay.state.config().bind, address.to_string());
        assert_eq!(
            relay.state.config().effective_advertise_url(),
            format!("http://{address}")
        );
        assert_healthy(address);
        relay.stop().unwrap();
    }

    #[test]
    fn resolved_startup_uses_the_callers_endpoint_and_domain_limits() {
        let (_root, context) = port_test_context();
        let namespace = context.namespace_id().to_owned();
        let limits = c2_config::DomainLimits {
            memory_budget_bytes: 4096,
            file_spill_budget_bytes: 8192,
            max_outstanding_calls: 3,
        };
        let mut relay = RelayServer::start_resolved(
            RelayConfig {
                bind: "127.0.0.1:0".into(),
                domain_limits: limits.clone(),
                ..Default::default()
            },
            context,
        )
        .unwrap();
        assert_eq!(relay.state.endpoint_context().namespace_id(), namespace);
        let domain = relay.domain_snapshot();
        assert_eq!(domain.memory.limit_bytes, limits.memory_budget_bytes);
        assert_eq!(
            domain.file_spill.limit_bytes,
            limits.file_spill_budget_bytes
        );
        assert_eq!(
            domain.operations.max_operations,
            limits.max_outstanding_calls
        );
        relay.stop().unwrap();
    }

    #[test]
    fn bound_address_nonzero_port_keeps_existing_advertise_derivation() {
        let (_root, context) = port_test_context();
        for bind in ["127.0.0.1:0", "localhost:0"] {
            let mut relay = RelayServer::start_with_context(
                RelayConfig {
                    bind: bind.into(),
                    ..Default::default()
                },
                context.clone(),
            )
            .unwrap();
            let address = relay.local_addr();
            assert_ne!(address.port(), 0);
            let fixed_config = RelayConfig {
                bind: address.to_string(),
                ..Default::default()
            };
            let expected = format!("http://127.0.0.1:{}", address.port());
            assert_eq!(fixed_config.effective_advertise_url(), expected);
            assert_eq!(relay.state.config().effective_advertise_url(), expected);
            relay.stop().unwrap();
        }
    }

    #[derive(Default)]
    struct RecordingDisseminator {
        envelopes: Mutex<Vec<PeerEnvelope>>,
    }

    fn source_between<'a>(source: &'a str, start: &str, end: &str) -> Option<&'a str> {
        let start_idx = source.find(start)?;
        let after_start = &source[start_idx..];
        let end_idx = after_start.find(end)?;
        Some(&after_start[..end_idx])
    }

    #[test]
    fn command_register_final_confirmation_stays_after_candidate_attestation() {
        let source = include_str!("server.rs");
        let body = source_between(
            source,
            "Command::RegisterUpstream {\n                    name,",
            "Command::UnregisterUpstream",
        )
        .expect("RegisterUpstream command branch should be found");
        let prepare = body
            .find(".prepare_candidate_registration(")
            .expect("command registration must prepare replacement eligibility");
        let connect = body
            .find("connect_register_attestation_client(")
            .expect("command registration must connect candidate IPC");
        let read = body
            .find("read_ipc_route_contract")
            .expect("command registration must read candidate route contract");
        let confirm = body
            .find(".confirm_replacement_for_commit(")
            .expect("command registration must perform final replacement confirmation");
        let commit = body
            .find(".commit_register_upstream(")
            .expect("command registration must commit through RelayState");

        assert!(
            prepare < connect && connect < read,
            "preliminary eligibility must run before candidate IPC and route attestation"
        );
        assert!(
            read < confirm,
            "final replacement proof must be created after candidate route attestation"
        );
        assert!(
            confirm < commit,
            "relay commit must consume only post-attestation final proof"
        );
    }

    #[test]
    fn command_control_plane_logs_register_and_unregister_events() {
        let source = include_str!("server.rs");
        let register_body = source_between(
            source,
            "Command::RegisterUpstream {\n                    name,",
            "Command::UnregisterUpstream",
        )
        .expect("RegisterUpstream command branch should be found");
        let unregister_body = source_between(
            source,
            "Command::UnregisterUpstream {\n                    name,",
            "Command::ListRoutes",
        )
        .expect("UnregisterUpstream command branch should be found");

        for expected in [
            "[relay] Register command:",
            "[relay] Register command committed:",
            "[relay] Register command same-owner:",
            "[relay] Register command rejected:",
        ] {
            assert!(
                register_body.contains(expected),
                "command register path must log diagnostic event: {expected}"
            );
        }
        for expected in [
            "[relay] Unregister command:",
            "[relay] Unregister command removed:",
            "[relay] Unregister command already removed:",
            "[relay] Unregister command rejected:",
        ] {
            assert!(
                unregister_body.contains(expected),
                "command unregister path must log diagnostic event: {expected}"
            );
        }
    }

    impl RecordingDisseminator {
        fn envelopes(&self) -> Vec<PeerEnvelope> {
            self.envelopes.lock().unwrap().clone()
        }
    }

    impl Disseminator for RecordingDisseminator {
        fn broadcast(
            &self,
            envelope: PeerEnvelope,
            _peers: &[PeerSnapshot],
        ) -> Option<tokio::task::JoinHandle<()>> {
            self.envelopes.lock().unwrap().push(envelope);
            None
        }
    }

    fn command_loop_state_with_config(
        config: RelayConfig,
    ) -> (
        Arc<RelayState>,
        Arc<RecordingDisseminator>,
        mpsc::Sender<Command>,
        tokio::task::JoinHandle<()>,
    ) {
        let disseminator = Arc::new(RecordingDisseminator::default());
        let state = Arc::new(RelayState::new(Arc::new(config), disseminator.clone()));
        let (tx, mut rx) = mpsc::channel(8);
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            RelayServer::command_loop(task_state, &mut rx).await;
        });
        (state, disseminator, tx, task)
    }

    fn command_loop_state() -> (
        Arc<RelayState>,
        Arc<RecordingDisseminator>,
        mpsc::Sender<Command>,
        tokio::task::JoinHandle<()>,
    ) {
        command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        })
    }

    fn unique_ipc_address(label: &str) -> String {
        let suffix = NEXT_IPC_SUFFIX.fetch_add(1, Ordering::Relaxed);
        format!(
            "ipc://relay_server_{label}_{}_{}",
            std::process::id(),
            suffix
        )
    }

    #[test]
    fn duplicate_route_error_has_stable_variant_and_message() {
        let err = RelayControlError::DuplicateRoute {
            name: "grid".to_string(),
        };

        assert_eq!(
            err,
            RelayControlError::DuplicateRoute {
                name: "grid".to_string(),
            },
        );
        assert_eq!(err.to_string(), "Route name already registered: 'grid'");
    }

    #[test]
    fn duplicate_route_error_maps_to_c2_error() {
        let err = RelayControlError::DuplicateRoute {
            name: "grid".to_string(),
        };
        let c2 = err.to_c2_error();

        assert_eq!(c2.code, c2_error::ErrorCode::ResourceAlreadyRegistered);
        assert_eq!(c2.message, "Route name already registered: 'grid'");
    }

    #[test]
    fn register_attestation_retry_policy_is_transport_only() {
        assert!(should_retry_register_attestation_connect(
            &c2_ipc::IpcError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
        ));
        assert!(should_retry_register_attestation_connect(
            &c2_ipc::IpcError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
        ));
        assert!(!should_retry_register_attestation_connect(
            &c2_ipc::IpcError::IdentityMismatch {
                expected_server_id: "server-a".into(),
                expected_server_instance_id: "instance-a".into(),
                actual_server_id: "server-b".into(),
                actual_server_instance_id: "instance-b".into(),
            }
        ));
        assert!(!should_retry_register_attestation_connect(
            &c2_ipc::IpcError::ContractMismatch("wrong contract".into())
        ));
    }

    /// Attestation and the data plane must name the same OS endpoint.
    ///
    /// The production attestation helper connects to the same native endpoint
    /// the relay data plane uses and completes its identity handshake.
    #[tokio::test]
    async fn register_attestation_client_uses_the_native_endpoint() {
        let suffix = NEXT_IPC_SUFFIX.fetch_add(1, Ordering::Relaxed);
        let address = format!("ipc://relay-attest-native-{suffix}");
        let server_id = "relay-attest-server";
        let server_config = c2_config::ServerIpcConfig::default();
        let server = Arc::new(
            c2_server::Server::new_with_identity(
                &address,
                server_config,
                c2_server::ServerIdentity {
                    server_id: server_id.to_string(),
                    server_instance_id: format!("{server_id}-instance"),
                },
            )
            .unwrap(),
        );
        let server_task = {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                let _ = server.run().await;
            })
        };
        server
            .wait_until_ready(std::time::Duration::from_secs(5))
            .await
            .expect("configured server ready");

        let clients = crate::relay::client_lifecycle::ClientLifecycle::new();
        let observer = {
            let clients = clients.clone();
            tokio::spawn(async move { clients.run().await })
        };
        // The managed client the relay actually builds connects.
        let client = super::connect_register_attestation_client(
            &address,
            &c2_config::LocalEndpointContext::default_for_platform().unwrap(),
            &clients,
        )
        .await
        .expect("configured attestation client connects");
        assert_eq!(client.server_id(), Some(server_id));
        super::close_client(client);
        clients.shutdown().await;
        observer.await.unwrap();

        let _ = server
            .shutdown_and_wait(std::time::Duration::from_secs(5))
            .await;
        let _ = server_task.await;
    }

    #[test]
    fn start_rejects_invalid_advertise_url_before_route_state() {
        let mut config = RelayConfig {
            bind: "127.0.0.1:0".into(),
            relay_id: "relay-invalid-url".into(),
            advertise_url: "not a url".into(),
            ..RelayConfig::default()
        };

        let err = match RelayServer::start(config.clone()) {
            Err(err) => err,
            Ok(mut relay) => {
                let _ = relay.stop();
                panic!("invalid advertise URL must fail");
            }
        };
        assert!(err.contains("advertise_url"));

        config.advertise_url = "ftp://relay-a:8080".into();
        let err = match RelayServer::start(config) {
            Err(err) => err,
            Ok(mut relay) => {
                let _ = relay.stop();
                panic!("non-http advertise URL must fail");
            }
        };
        assert!(err.contains("advertise_url"));
    }

    #[test]
    fn relay_control_unregister_rejects_wrong_server_id() {
        let address = unique_ipc_address("control_unregister_wrong_owner");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let server = rt.block_on(start_live_server_with_routes(
            &address,
            "server-grid",
            &["grid"],
        ));
        let config = RelayConfig {
            bind: "127.0.0.1:0".to_string(),
            ..RelayConfig::default()
        };
        let relay = RelayServer::start(config).expect("relay starts");

        relay
            .register_upstream("grid", "server-grid", &address)
            .expect("relay registers attested IPC upstream");

        assert!(relay.unregister_upstream("grid", "server-other").is_err());
        assert!(relay.unregister_upstream("grid", "server-grid").is_ok());
        rt.block_on(shutdown_live_server(&server));
    }

    #[tokio::test]
    async fn command_register_broadcasts_route_announce() {
        let (_state, disseminator, tx, task) = command_loop_state();
        let address = unique_ipc_address("command_broadcast");
        let server = start_live_server_with_routes(&address, "server-grid", &["grid"]).await;
        let (reply, result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply,
        })
        .await
        .unwrap();

        result.await.unwrap().unwrap();
        drop(tx);
        task.await.unwrap();

        let envelopes = disseminator.envelopes();
        assert_eq!(envelopes.len(), 1);
        match &envelopes[0].message {
            PeerMessage::RouteAnnounce {
                name,
                relay_id,
                address,
                ..
            } => {
                assert_eq!(name, "grid");
                assert_eq!(relay_id, "relay-a");
                assert_eq!(address.display_target(), "http://relay-a:8080");
            }
            other => panic!("expected RouteAnnounce, got {other:?}"),
        }
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn command_register_broadcasts_attested_crm_tag() {
        let (_state, disseminator, tx, task) = command_loop_state();
        let address = unique_ipc_address("command_attested_contract");
        let server = start_live_server_with_routes(&address, "server-grid", &["grid"]).await;
        let (reply, result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply,
        })
        .await
        .unwrap();

        result.await.unwrap().unwrap();
        drop(tx);
        task.await.unwrap();

        let envelopes = disseminator.envelopes();
        assert_eq!(envelopes.len(), 1);
        match &envelopes[0].message {
            PeerMessage::RouteAnnounce {
                crm_ns,
                crm_name,
                crm_ver,
                ..
            } => {
                assert_eq!(crm_ns, "test.echo");
                assert_eq!(crm_name, "Echo");
                assert_eq!(crm_ver, "0.1.0");
            }
            other => panic!("expected RouteAnnounce, got {other:?}"),
        }
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn command_register_rejects_upstream_that_does_not_export_route() {
        let (state, disseminator, tx, task) = command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        });
        let address = unique_ipc_address("missing_route");
        let server = start_live_server_with_routes(&address, "server-grid", &["counter"]).await;
        let (reply, result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply,
        })
        .await
        .unwrap();

        let err = result.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            RelayControlError::Other(message)
                if message == format!("IPC upstream at {address} does not export route 'grid'")
        ));
        assert!(
            state.list_routes().is_empty(),
            "relay command path must not advertise an unexported upstream route"
        );
        assert!(
            disseminator.envelopes().is_empty(),
            "rejected command registrations must not broadcast route announce"
        );

        drop(tx);
        task.await.unwrap();
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn command_register_derives_crm_contract_from_ipc_handshake() {
        let (state, _disseminator, tx, task) = command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        });
        let address = unique_ipc_address("contract_attested");
        let server = start_live_server_with_routes(&address, "server-grid", &["grid"]).await;
        let (reply, result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply,
        })
        .await
        .unwrap();

        result.await.unwrap().unwrap();
        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.crm_ns, "test.echo");
        assert_eq!(route.crm_ver, "0.1.0");

        drop(tx);
        task.await.unwrap();
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn command_register_same_owner_rejects_contract_change() {
        let (state, disseminator, tx, task) = command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        });
        let address = unique_ipc_address("same_owner_contract_mismatch");
        match test_commit_registration!(
            &state,
            "grid".into(),
            "server-grid".into(),
            "server-grid-instance".into(),
            address.clone(),
            "test.echo".into(),
            "Echo".into(),
            "0.1.0".into(),
            TEST_ABI_HASH.to_string(),
            TEST_SIGNATURE_HASH.to_string(),
            1024,
            "grid-server-grid-uid".into(),
            None,
        ) {
            RegisterCommitResult::Registered { .. } => {}
            _ => panic!("unexpected initial registration result"),
        }
        let server = start_live_server_with_identity_and_contracts(
            &address,
            "server-grid",
            "server-grid-instance",
            &[(
                "grid",
                "test.other",
                "OtherGrid",
                "0.1.0",
                TEST_ABI_HASH,
                TEST_SIGNATURE_HASH,
            )],
        )
        .await;
        let (reply, result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply,
        })
        .await
        .unwrap();

        let err = result.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            RelayControlError::Other(message)
                if message.contains("CRM contract mismatch")
        ));
        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.crm_ns, "test.echo");
        assert_eq!(route.crm_name, "Echo");
        assert!(
            disseminator.envelopes().is_empty(),
            "rejected same-owner contract changes must not broadcast route announce"
        );

        drop(tx);
        task.await.unwrap();
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn command_register_duplicate_live_owner_rejects_before_candidate_connect() {
        let (state, disseminator, tx, task) = command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        });
        let old_address = unique_ipc_address("duplicate_live_old");
        let old_server = start_live_server_with_routes(&old_address, "server-old", &["grid"]).await;
        let (first_reply, first_result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-old".into(),
            address: old_address.clone(),
            reply: first_reply,
        })
        .await
        .unwrap();
        first_result.await.unwrap().unwrap();

        let bad_candidate_address = unique_ipc_address("duplicate_live_bad_candidate");
        let (second_reply, second_result) = oneshot::channel();
        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-new".into(),
            address: bad_candidate_address,
            reply: second_reply,
        })
        .await
        .unwrap();

        let err = second_result.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            RelayControlError::DuplicateRoute { name } if name == "grid"
        ));
        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.server_id.as_deref(), Some("server-old"));
        assert_eq!(route.ipc_address.as_deref(), Some(old_address.as_str()));
        assert_eq!(
            disseminator.envelopes().len(),
            1,
            "duplicate command registrations must not broadcast route announce"
        );

        drop(tx);
        task.await.unwrap();
        shutdown_live_server(&old_server).await;
    }

    #[tokio::test]
    async fn command_register_replaces_dead_evicted_owner_after_candidate_attestation() {
        let (state, disseminator, tx, task) = command_loop_state_with_config(RelayConfig {
            relay_id: "relay-a".into(),
            advertise_url: "http://relay-a:8080".into(),
            ..RelayConfig::default()
        });
        let old_address = unique_ipc_address("dead_evicted_old");
        let old_server = start_live_server_with_routes(&old_address, "server-old", &["grid"]).await;
        let (first_reply, first_result) = oneshot::channel();

        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-old".into(),
            address: old_address,
            reply: first_reply,
        })
        .await
        .unwrap();
        first_result.await.unwrap().unwrap();
        if let Some(client) = state.evict_connection("grid") {
            client.close_shared().await;
        }
        shutdown_live_server(&old_server).await;

        let new_address = unique_ipc_address("dead_evicted_new");
        let new_server = start_live_server_with_routes(&new_address, "server-new", &["grid"]).await;
        let (second_reply, second_result) = oneshot::channel();
        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-new".into(),
            address: new_address.clone(),
            reply: second_reply,
        })
        .await
        .unwrap();

        second_result.await.unwrap().unwrap();
        let route = state.local_route("grid").unwrap().to_route_info();
        assert_eq!(route.server_id.as_deref(), Some("server-new"));
        assert_eq!(route.ipc_address.as_deref(), Some(new_address.as_str()));
        assert_eq!(disseminator.envelopes().len(), 2);

        drop(tx);
        task.await.unwrap();
        shutdown_live_server(&new_server).await;
    }

    #[tokio::test]
    async fn command_unregister_broadcasts_route_withdraw() {
        let (_state, disseminator, tx, task) = command_loop_state();
        let address = unique_ipc_address("command_unregister_broadcast");
        let server = start_live_server_with_routes(&address, "server-grid", &["grid"]).await;
        let (register_reply, register_result) = oneshot::channel();
        tx.send(Command::RegisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            address: address.clone(),
            reply: register_reply,
        })
        .await
        .unwrap();
        register_result.await.unwrap().unwrap();

        let (unregister_reply, unregister_result) = oneshot::channel();
        tx.send(Command::UnregisterUpstream {
            name: "grid".into(),
            server_id: "server-grid".into(),
            reply: unregister_reply,
        })
        .await
        .unwrap();

        unregister_result.await.unwrap().unwrap();
        drop(tx);
        task.await.unwrap();

        let envelopes = disseminator.envelopes();
        assert_eq!(envelopes.len(), 2);
        match &envelopes[1].message {
            PeerMessage::RouteWithdraw { name, relay_id, .. } => {
                assert_eq!(name, "grid");
                assert_eq!(relay_id, "relay-a");
            }
            other => panic!("expected RouteWithdraw, got {other:?}"),
        }
        shutdown_live_server(&server).await;
    }

    #[tokio::test]
    async fn production_idle_sweeper_preserves_owner_and_reconnects_shared_endpoint() {
        use crate::relay::conn_pool::CachedClient;
        use crate::relay::test_support::NoopDisseminator;
        use c2_config::LocalEndpointContext;
        use futures::FutureExt;
        use std::sync::atomic::AtomicUsize;

        struct Callback(Arc<AtomicUsize>);

        impl c2_server::CrmCallback for Callback {
            fn invoke(
                &self,
                _route_name: &str,
                _method_idx: u16,
                request: Vec<u8>,
                _response_pool: Arc<c2_server::ResponsePool>,
            ) -> Result<c2_server::ResponseMeta, c2_server::CrmError> {
                assert!(request.is_empty());
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(c2_server::ResponseMeta::Inline(b"ok".to_vec()))
            }
        }

        const CLEANUP: Duration = Duration::from_secs(10);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = format!(
            "idle_sweeper_{}_{}_{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let address = format!("ipc://{id}");
        #[cfg(unix)]
        let endpoint_root = {
            use std::os::unix::fs::DirBuilderExt;
            let root = std::path::Path::new("/tmp").join(&id);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            root
        };
        #[cfg(unix)]
        let endpoint_context = LocalEndpointContext::with_unix_root(&endpoint_root).unwrap();
        #[cfg(windows)]
        let endpoint_context = LocalEndpointContext::default_for_platform().unwrap();

        let server_id = format!("{id}-owner");
        let instance_id = format!("{id}-instance");
        let callback_count = Arc::new(AtomicUsize::new(0));
        let server = Arc::new(
            c2_server::Server::new_with_identity_and_endpoint(
                endpoint_context.endpoint(&address).unwrap(),
                c2_server::ServerIpcConfig::default(),
                c2_server::ServerIdentity {
                    server_id: server_id.clone(),
                    server_instance_id: instance_id.clone(),
                },
            )
            .unwrap(),
        );
        let manager_route = server
            .build_route(
                c2_server::RouteBuildSpec {
                    name: "manager".into(),
                    crm_ns: "test.echo".into(),
                    crm_name: "Echo".into(),
                    crm_ver: "0.1.0".into(),
                    abi_hash: TEST_ABI_HASH.into(),
                    signature_hash: TEST_SIGNATURE_HASH.into(),
                    method_names: vec!["ping".into()],
                    access_map: std::collections::HashMap::new(),
                    concurrency_mode: c2_server::ConcurrencyMode::ReadParallel,
                    limits: c2_server::SchedulerLimits::default(),
                },
                Arc::new(Callback(callback_count.clone())),
            )
            .unwrap();
        let reservation = server.reserve_route(manager_route).await.unwrap();
        server.commit_reserved_route(reservation).await.unwrap();
        let running = server.clone();
        let server_task = tokio::spawn(async move { running.run().await });
        let state = Arc::new(RelayState::new_with_context(
            Arc::new(RelayConfig {
                relay_id: id.clone(),
                ..RelayConfig::default()
            }),
            Arc::new(NoopDisseminator),
            endpoint_context.clone(),
        ));
        let clients = state.clients.clone();
        let mut observer = tokio::spawn(async move { clients.run().await });
        let sweeper_state = state.clone();
        let mut sweeper = tokio::spawn(async move {
            RelayServer::idle_sweeper(sweeper_state, Duration::from_secs(1)).await;
        });

        let body = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(
                CLEANUP,
                server.wait_until_responsive(Duration::from_secs(2)),
            )
            .await
            .expect("upstream readiness timed out")
            .unwrap();

            // The first route is attested and committed before the data-plane
            // connection is acquired. Registering builder afterward must use
            // that same endpoint connection and acquire its newly published route.
            let mut attestor =
                IpcClient::with_endpoint(endpoint_context.endpoint(&address).unwrap()).unwrap();
            attestor.connect().await.unwrap();
            let manager_contract = attestor.route_contract("manager").unwrap();
            let manager_binding = attestor
                .attest_route_for_registration(&manager_contract)
                .await
                .unwrap();
            let manager = match test_commit_registration!(
                &state,
                "manager".into(),
                server_id.clone(),
                instance_id.clone(),
                address.clone(),
                "test.echo".into(),
                "Echo".into(),
                "0.1.0".into(),
                TEST_ABI_HASH.to_string(),
                TEST_SIGNATURE_HASH.to_string(),
                manager_binding.max_payload_size,
                manager_binding.route_uid,
                None,
            ) {
                RegisterCommitResult::Registered { entry } => entry,
                _ => panic!("live manager registration failed"),
            };
            attestor.close().await;

            let (manager_lease, manager_binding, _) = state
                .acquire_upstream_for_route(&manager)
                .await
                .unwrap_or_else(|_| panic!("live manager route acquisition failed"));
            let manager_client = manager_lease.client();
            manager_client
                .call_bound(
                    &manager_binding,
                    "ping",
                    &[],
                    &c2_config::CallMetadata::empty(),
                )
                .await
                .unwrap();
            let builder_route = server
                .build_route(
                    c2_server::RouteBuildSpec {
                        name: "builder".into(),
                        crm_ns: "test.echo".into(),
                        crm_name: "Echo".into(),
                        crm_ver: "0.1.0".into(),
                        abi_hash: TEST_ABI_HASH.into(),
                        signature_hash: TEST_SIGNATURE_HASH.into(),
                        method_names: vec!["ping".into()],
                        access_map: std::collections::HashMap::new(),
                        concurrency_mode: c2_server::ConcurrencyMode::ReadParallel,
                        limits: c2_server::SchedulerLimits::default(),
                    },
                    Arc::new(Callback(callback_count.clone())),
                )
                .unwrap();
            let reservation = server.reserve_route(builder_route).await.unwrap();
            server.commit_reserved_route(reservation).await.unwrap();
            // The authored contract is known independently of watch delivery.
            // Live acquisition must discover the newly published route even
            // when the connection's handshake/directory has not caught up.
            let builder_contract = c2_contract::ExpectedRouteContract {
                route_name: "builder".into(),
                ..manager_contract.clone()
            };
            let builder_binding = manager_client
                .attest_route_for_registration(&builder_contract)
                .await
                .unwrap();
            let builder = match test_commit_registration!(
                &state,
                "builder".into(),
                server_id.clone(),
                instance_id.clone(),
                address.clone(),
                "test.echo".into(),
                "Echo".into(),
                "0.1.0".into(),
                TEST_ABI_HASH.to_string(),
                TEST_SIGNATURE_HASH.to_string(),
                builder_binding.max_payload_size,
                builder_binding.route_uid,
                None,
            ) {
                RegisterCommitResult::Registered { entry } => entry,
                _ => panic!("live builder registration failed"),
            };
            drop(manager_lease);

            let (builder_lease, builder_binding, _) = state
                .acquire_upstream_for_route(&builder)
                .await
                .unwrap_or_else(|_| panic!("live builder route acquisition failed"));
            let old_client_id = Arc::as_ptr(&manager_client) as usize;
            assert!(Arc::ptr_eq(&manager_client, &builder_lease.client()));
            builder_lease
                .client()
                .call_bound(
                    &builder_binding,
                    "ping",
                    &[],
                    &c2_config::CallMetadata::empty(),
                )
                .await
                .unwrap();
            assert_eq!(callback_count.load(Ordering::SeqCst), 2);
            // Successful acquisition renews the owner lease epoch. Capture
            // after that renewal so this fence observes only idle eviction.
            let owner_token = state.owner_token("builder").expect("builder owner token");
            assert!(state.matches_owner_token("builder", &owner_token));

            // Keep the request lease active beyond a real production tick.
            // The elapsed-time condition is bounded and confirms that the
            // sweeper leaves an in-use endpoint connected until release.
            let active_since = Instant::now();
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if active_since.elapsed() >= Duration::from_secs(6) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("active lease observation timed out");
            assert!(matches!(
                state.connection_lookup("builder"),
                CachedClient::Ready { .. }
            ));
            assert!(manager_client.is_connected());
            drop(builder_lease);

            // The production sweeper ticks immediately and then every 5s for
            // this timeout. Wait on pool state with a hard upper bound; do not
            // synthesize an eviction or control Tokio's clock.
            tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    if matches!(
                        state.connection_lookup("builder"),
                        CachedClient::Evicted { .. }
                    ) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("production idle sweeper did not evict the idle data client");
            assert!(!manager_client.is_connected());
            assert!(state.matches_owner_token("builder", &owner_token));
            assert!(state.local_route("manager").is_some());
            assert!(state.local_route("builder").is_some());
            let routes = state.list_routes();
            for route in [&manager, &builder] {
                let retained = routes
                    .iter()
                    .find(|entry| entry.name == route.name)
                    .unwrap();
                assert_eq!(retained.server_id.as_deref(), Some(server_id.as_str()));
                assert_eq!(
                    retained.server_instance_id.as_deref(),
                    Some(instance_id.as_str())
                );
                assert_eq!(retained.route_uid, route.route_uid);
                assert_eq!(retained.crm_ns, "test.echo");
                assert_eq!(retained.crm_name, "Echo");
                assert_eq!(retained.crm_ver, "0.1.0");
                assert_eq!(retained.abi_hash, TEST_ABI_HASH);
                assert_eq!(retained.signature_hash, TEST_SIGNATURE_HASH);
            }

            let mut call_tasks = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let state = state.clone();
                let expected = builder.clone();
                call_tasks.spawn(async move {
                    let (lease, binding, _) =
                        tokio::time::timeout(CLEANUP, state.acquire_upstream_for_route(&expected))
                            .await
                            .map_err(|_| "concurrent route acquisition timed out")?
                            .map_err(|_| "concurrent route acquisition failed")?;
                    let client = lease.client();
                    let client_id = Arc::as_ptr(&client) as usize;
                    tokio::time::timeout(
                        CLEANUP,
                        client.call_bound(&binding, "ping", &[], &c2_config::CallMetadata::empty()),
                    )
                    .await
                    .map_err(|_| "concurrent upstream call timed out")?
                    .map_err(|error| error.to_string())?;
                    Ok::<_, String>(client_id)
                });
            }
            let mut reconnected_client_ids = Vec::new();
            while let Some(joined) = call_tasks.join_next().await {
                match joined {
                    Ok(Ok(client_id)) => reconnected_client_ids.push(client_id),
                    Ok(Err(error)) => {
                        call_tasks.abort_all();
                        while call_tasks.join_next().await.is_some() {}
                        panic!("concurrent reconnect/call failed: {error}");
                    }
                    Err(error) => {
                        call_tasks.abort_all();
                        while call_tasks.join_next().await.is_some() {}
                        panic!("concurrent reconnect/call task failed: {error}");
                    }
                }
            }
            assert_eq!(reconnected_client_ids.len(), 8);
            let reconnected_client_id = reconnected_client_ids[0];
            assert_ne!(reconnected_client_id, old_client_id);
            assert!(
                reconnected_client_ids
                    .iter()
                    .all(|client_id| *client_id == reconnected_client_id)
            );
            assert_eq!(callback_count.load(Ordering::SeqCst), 10);
        })
        .catch_unwind()
        .await;

        // Always release callback owners and observe every runtime task before
        // removing this test's private endpoint root.
        let clients_done = tokio::time::timeout(CLEANUP, state.clients.shutdown()).await;
        sweeper.abort();
        let sweeper_done = tokio::time::timeout(CLEANUP, &mut sweeper).await;
        let observer_done = tokio::time::timeout(CLEANUP, &mut observer).await;
        let shutdown_done =
            tokio::time::timeout(CLEANUP, server.shutdown_and_wait(Duration::from_secs(2))).await;
        let server_done = tokio::time::timeout(CLEANUP, server_task).await;
        #[cfg(unix)]
        if clients_done.is_ok()
            && matches!(&sweeper_done, Ok(Err(error)) if error.is_cancelled())
            && matches!(&observer_done, Ok(Ok(())))
            && matches!(&shutdown_done, Ok(Ok(_)))
            && matches!(&server_done, Ok(Ok(Ok(_))))
        {
            std::fs::remove_dir_all(&endpoint_root).unwrap();
        }
        clients_done.expect("client lifecycle cleanup timed out");
        assert!(matches!(sweeper_done, Ok(Err(error)) if error.is_cancelled()));
        observer_done
            .expect("client lifecycle observer timed out")
            .unwrap();
        shutdown_done.expect("server shutdown timed out").unwrap();
        server_done
            .expect("server task timed out")
            .unwrap()
            .unwrap();
        if let Err(panic) = body {
            std::panic::resume_unwind(panic);
        }
    }
}
