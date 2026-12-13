//! A join fences cache publication under the same lock as admission. QUIC
//! closes and path observation run only after releasing the membership locks.
use super::*;
use futures::StreamExt;
use tokio_util::sync::DropGuard;

#[derive(Default)]
pub(super) struct PeerSession {
    pub(super) generation: u64,
    pub(super) last_join_connection_id: Option<usize>,
    pub(super) superseded: CancellationToken,
    pub(super) resetting: Option<CancellationToken>,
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
    pub(in crate::relay) fn accept_join(&self, peer: AuthenticatedIrohPeer) -> Option<JoinCleanup> {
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
                if conn.alpn() == MESH_DATA_ALPN && entry.active != 0 {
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
