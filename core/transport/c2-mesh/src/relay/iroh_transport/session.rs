//! A join fences cache publication under the same lock as admission. QUIC
//! closes and path observation run only after releasing the membership locks.
use super::*;
use futures::StreamExt;
use tokio_util::sync::DropGuard;

#[derive(Default)]
pub(super) struct PeerSession {
    pub(super) instance_id: Option<String>,
    pub(super) generation: u64,
    pub(super) last_join_connection_id: Option<usize>,
    pub(super) superseded: CancellationToken,
    pub(super) resetting: Option<CancellationToken>,
}

impl PeerSession {
    fn observe_instance(&mut self, instance_id: &str) -> bool {
        if self.instance_id.as_deref() == Some(instance_id) {
            return false;
        }
        self.instance_id.replace(instance_id.to_owned()).is_some()
    }
}

pub(super) struct AdmittedConnection {
    pub(super) handle: WeakConnectionHandle,
    active: usize,
    pub(super) retired: bool,
}

impl AdmittedConnection {
    pub(super) fn new(handle: WeakConnectionHandle) -> Self {
        Self {
            handle,
            active: 0,
            retired: false,
        }
    }
}

/// Held by the HTTP driver through the last response bytes. The same accounting
/// protects a business stream accepted on the old inbound data connection.
pub(super) struct ConnectionUse {
    pub(super) conn: Connection,
    pub(super) cached: bool,
    auth: Arc<MeshAuth>,
}

impl std::ops::Deref for ConnectionUse {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl ConnectionUse {
    pub(super) fn peer(&self) -> AuthenticatedIrohPeer {
        AuthenticatedIrohPeer {
            endpoint_id: self.remote_id(),
            connection_id: self.stable_id(),
        }
    }

    pub(super) fn acquire(
        auth: &Arc<MeshAuth>,
        state: &mut MeshAuthState,
        conn: Connection,
        cached: bool,
    ) -> Option<Self> {
        let entry = state
            .connections
            .get_mut(&conn.remote_id())?
            .get_mut(&conn.stable_id())?;
        if entry.retired {
            return None;
        }
        entry.active += 1;
        Some(Self {
            conn,
            cached,
            auth: auth.clone(),
        })
    }
}

impl Drop for ConnectionUse {
    fn drop(&mut self) {
        let mut state = self.auth.state.lock();
        let Some(entry) = state
            .connections
            .get_mut(&self.remote_id())
            .and_then(|peer| peer.get_mut(&self.stable_id()))
        else {
            return;
        };
        entry.active -= 1;
        if entry.retired && entry.active == 0 {
            drop(state);
            self.conn.close(AUTH_OK, b"peer rejoined");
        }
    }
}

pub(in crate::relay) struct JoinCleanup {
    incoming: Connection,
    old: Vec<Connection>,
    draining: Vec<Connection>,
    _ready: DropGuard,
}

impl IrohMeshTransport {
    pub(in crate::relay) fn snapshot_peer_connections(
        &self,
        endpoint_id: EndpointId,
    ) -> PeerConnectionSnapshot {
        let state = self.auth.state.lock();
        let connections = state
            .connections
            .get(&endpoint_id)
            .into_iter()
            .flatten()
            .map(|(&id, entry)| (id, entry.handle.clone()))
            .collect();
        PeerConnectionSnapshot {
            endpoint_id,
            instance_id: state
                .sessions
                .get(&endpoint_id)
                .and_then(|session| session.instance_id.clone()),
            connections,
        }
    }

    /// Called when the direct join reply is committed under the route-table lock.
    pub(in crate::relay) fn observe_peer_instance(
        &self,
        instance_id: &str,
        prior: &PeerConnectionSnapshot,
    ) -> RestartedPeerConnections {
        let mut state = self.auth.state.lock();
        let id = prior.endpoint_id;
        let session = state.sessions.entry(id).or_default();
        // A competing join may have established a different instance during
        // this exchange. Instance IDs carry no ordering across those replies.
        if session.instance_id.is_some() && session.instance_id != prior.instance_id {
            return RestartedPeerConnections::default();
        }
        if !session.observe_instance(instance_id) {
            return RestartedPeerConnections::default();
        }

        // The join and the reverse synchronization can each open a control
        // connection while the join is in flight. Retire only the prior set.
        let mut old = Vec::new();
        if let Some(connections) = state.connections.get_mut(&id) {
            for (key, entry) in connections {
                if prior.connections.contains_key(key) {
                    entry.retired = true;
                    old.extend(entry.handle.upgrade());
                }
            }
        }
        if let Some(lane) = state.lanes.get_mut(&(id, MeshLane::Data))
            && lane
                .cached
                .as_ref()
                .is_some_and(|conn| prior.connections.contains_key(&conn.stable_id()))
        {
            lane.cached = None;
        }
        RestartedPeerConnections(old)
    }

    pub(in crate::relay) async fn wait_for_join_reset(&self, id: EndpointId) {
        let wait = self
            .auth
            .state
            .lock()
            .sessions
            .get(&id)
            .and_then(|session| Some((session.resetting.clone()?, session.superseded.clone())));
        if let Some((ready, superseded)) = wait {
            tokio::select! {
                _ = ready.cancelled() => {}
                _ = superseded.cancelled() => {}
            }
        }
    }

    /// Called only after record_peer_join succeeds, still under its write lock.
    pub(in crate::relay) fn accept_join(
        &self,
        peer: AuthenticatedIrohPeer,
        instance_id: &str,
    ) -> Option<JoinCleanup> {
        let mut state = self.auth.state.lock();
        let id = peer.endpoint_id;
        let incoming = state
            .connections
            .get(&id)?
            .get(&peer.connection_id)?
            .handle
            .upgrade()?;
        let session = state.sessions.entry(id).or_default();
        if session.last_join_connection_id == Some(peer.connection_id) {
            return None;
        }
        let restarted = session.observe_instance(instance_id);
        session.last_join_connection_id = Some(peer.connection_id);
        session.generation = session
            .generation
            .checked_add(1)
            .expect("mesh generation exhausted");
        std::mem::take(&mut session.superseded).cancel();
        let ready = CancellationToken::new();
        session.resetting = Some(ready.clone());

        // Capture strong references before dropping the cache. An old connection
        // cannot accept another request once it has been marked retired.
        let mut cleanup = JoinCleanup {
            incoming,
            old: Vec::new(),
            draining: Vec::new(),
            _ready: ready.drop_guard(),
        };
        for (key, entry) in state.connections.get_mut(&id).unwrap() {
            if *key == peer.connection_id {
                continue;
            }
            entry.retired = true;
            if let Some(conn) = entry.handle.upgrade() {
                if !restarted && conn.alpn() == MESH_DATA_ALPN && entry.active != 0 {
                    cleanup.draining.push(conn);
                } else {
                    cleanup.old.push(conn);
                }
            }
        }
        state.lanes.remove(&(id, MeshLane::Control));
        state.lanes.remove(&(id, MeshLane::Data));
        self.auth.attempts.lock().remove(&id);
        Some(cleanup)
    }
}

impl JoinCleanup {
    /// QUIC connection closure alone does not mean iroh has consumed it. In
    /// 1.6.0 the path stream ends when RemoteStateActor removes the connection.
    async fn removed(conn: &Connection) {
        conn.closed().await;
        let mut events = conn.path_events();
        while events.next().await.is_some() {}
    }

    pub(in crate::relay) fn close_old(self) -> Option<Arc<Self>> {
        for conn in &self.old {
            conn.close(AUTH_OK, b"peer rejoined");
        }
        if self.incoming.paths().iter().any(|p| p.is_selected()) {
            return None;
        }
        // iroh#4600: closing the last owner of a stale path does not reselect
        // it while the fresh responder is open. Keep it for the join reply.
        Some(Arc::new(self))
    }

    pub(in crate::relay) async fn after_reply(&self) {
        let mut paths = self.incoming.paths_stream();
        let retired = self.old.iter().chain(&self.draining);
        tokio::select! {
            Some(_) = paths.wait_any(|p| p.is_selected()) => return,
            _ = futures::future::join_all(retired.map(Self::removed)) => {}
        }
        if !self.incoming.paths().iter().any(|p| p.is_selected()) {
            self.incoming.close(AUTH_OK, b"peer rejoin path reset");
            Self::removed(&self.incoming).await;
        }
        // The ready guard releases new dials, including the reverse digest,
        // only after the actor has processed all of the close notifications.
    }
}
