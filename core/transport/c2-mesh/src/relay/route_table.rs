use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use c2_contract::{ExpectedRouteContract, MAX_WIRE_TEXT_BYTES};

use crate::relay::peer::PeerSender;
use crate::relay::types::*;

/// Route table — owns all route entries and peer info.
///
/// Primary key for routes: (name, relay_id).
/// New acquisitions require exactly one live registration of the route name.
pub struct RouteTable {
    /// Routes keyed by (name, relay_id) for O(1) upsert/delete.
    routes: HashMap<(String, String), RouteEntry>,
    /// Deleted routes keyed by (name, relay_id). Tombstones are short-lived
    /// control-plane state used by anti-entropy to converge deletions.
    tombstones: HashMap<(String, String), RouteTombstone>,
    upstream_intents: HashMap<String, UpstreamIntent>,
    /// Known peer relays keyed by relay_id.
    peers: HashMap<String, PeerInfo>,
    /// This relay's ID (for distinguishing LOCAL vs PEER).
    relay_id: String,
    /// Per-relay hybrid logical timestamp encoded as epoch milliseconds.
    /// Local events use max(current wall milliseconds, previous + 1), keeping
    /// process-local monotonicity while still outranking stale pre-restart
    /// logical counters seen through anti-entropy.
    next_timestamp: f64,
    /// Before-images for names changed by the current write transaction only.
    /// Drained before unlocking; never used by lookup or retained across writes.
    conflict_changes: Option<BTreeMap<String, Vec<RouteRegistrationInfo>>>,
    #[cfg(test)]
    conflict_comparisons: parking_lot::Mutex<Vec<String>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForceLeaveError {
    InvalidRelayId(String),
    SelfRelay,
    Alive,
    Unknown,
}

#[derive(Debug, Clone)]
pub(crate) struct TombstoneGcEntry {
    pub tombstone: RouteTombstone,
    pub reason: TombstoneGcReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TombstoneGcReason {
    ReplacedByActiveRoute,
    RetentionExpired,
}

impl TombstoneGcReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReplacedByActiveRoute => "replaced-by-active-route",
            Self::RetentionExpired => "retention-expired",
        }
    }
}

/// A configured target and the events that wake its supervisor.
#[derive(Clone)]
pub(super) struct UpstreamIntent {
    server_id: String,
    address: String,
    expected: Option<ExpectedRouteContract>,
    pub(super) cancel: tokio_util::sync::CancellationToken,
    pub(super) changed: std::sync::Arc<tokio::sync::Notify>,
}

impl RouteTable {
    pub fn new(relay_id: String) -> Self {
        Self {
            routes: HashMap::new(),
            tombstones: HashMap::new(),
            upstream_intents: HashMap::new(),
            peers: HashMap::new(),
            relay_id,
            next_timestamp: current_epoch_millis().saturating_sub(1) as f64,
            conflict_changes: None,
            #[cfg(test)]
            conflict_comparisons: parking_lot::Mutex::new(Vec::new()),
        }
    }

    fn valid_route_entry(&self, entry: &RouteEntry) -> bool {
        if !valid_route_name(&entry.name)
            || !valid_relay_id(&entry.relay_id)
            || !valid_mesh_peer_address(&entry.address)
            || !valid_crm_tag(&entry.crm_ns, &entry.crm_name, &entry.crm_ver)
            || c2_contract::validate_contract_hash("abi_hash", &entry.abi_hash).is_err()
            || c2_contract::validate_contract_hash("signature_hash", &entry.signature_hash).is_err()
            || entry.max_payload_size == 0
            || !entry.registered_at.is_finite()
        {
            return false;
        }

        match entry.locality {
            Locality::Local => {
                entry.relay_id == self.relay_id
                    && entry.route_uid.as_deref().is_some_and(|uid| {
                        c2_contract::validate_call_route_key("route_uid", uid).is_ok()
                    })
                    && entry.server_id.as_deref().is_some_and(valid_server_id)
                    && entry
                        .server_instance_id
                        .as_deref()
                        .is_some_and(valid_server_instance_id)
                    && entry.ipc_address.as_deref().is_some_and(valid_ipc_address)
            }
            Locality::Peer => {
                entry.relay_id != self.relay_id
                    && entry.route_uid.is_none()
                    && entry.server_id.is_none()
                    && entry.server_instance_id.is_none()
                    && entry.ipc_address.is_none()
            }
        }
    }

    fn valid_tombstone(&self, tombstone: &RouteTombstone) -> bool {
        tombstone.removed_at.is_finite()
            && valid_route_name(&tombstone.name)
            && valid_relay_id(&tombstone.relay_id)
            && tombstone.server_id.as_deref().is_none_or(valid_server_id)
    }

    // -- Route operations --

    pub(crate) fn can_register_route(&self, entry: &RouteEntry) -> bool {
        if !self.valid_route_entry(entry) {
            return false;
        }
        let key = (entry.name.clone(), entry.relay_id.clone());
        if self
            .routes
            .get(&key)
            .is_some_and(|current| current.registered_at > entry.registered_at)
        {
            return false;
        }
        if let Some(tombstone) = self.tombstones.get(&key)
            && entry.registered_at <= tombstone.removed_at
        {
            return false;
        }
        true
    }

    pub(crate) fn register_prevalidated_route(&mut self, entry: RouteEntry) {
        let key = (entry.name.clone(), entry.relay_id.clone());
        if !self.routes.contains_key(&key) {
            self.note_conflict_changes([entry.name.clone()]);
        }
        self.tombstones.remove(&key);
        self.routes.insert(key, entry);
    }

    /// Register or update a route (upsert semantics).
    pub fn register_route(&mut self, entry: RouteEntry) -> bool {
        if !self.can_register_route(&entry) {
            return false;
        }
        self.register_prevalidated_route(entry);
        true
    }

    pub fn unregister_route_with_tombstone(
        &mut self,
        name: &str,
        relay_id: &str,
        removed_at: f64,
    ) -> Option<RouteEntry> {
        let tombstone = RouteTombstone {
            name: name.to_string(),
            relay_id: relay_id.to_string(),
            removed_at,
            server_id: None,
            observed_at: Instant::now(),
        };
        if !self.valid_tombstone(&tombstone) {
            return None;
        }
        let key = (name.to_string(), relay_id.to_string());
        if self
            .routes
            .get(&key)
            .is_some_and(|entry| entry.registered_at > removed_at)
        {
            return None;
        }
        let removed = self.routes.get(&key).cloned();
        if !self.apply_tombstone(tombstone) {
            return None;
        }
        if removed.is_some() {
            self.wake_upstream_intent(name);
        }
        removed
    }

    pub fn unregister_local_route_if_matches(
        &mut self,
        expected: &RouteEntry,
    ) -> (Option<RouteEntry>, f64) {
        if let Some(entry) = self.local_route(&expected.name)
            && local_route_matches(&entry, expected)
        {
            return self.withdraw_local_route(&entry);
        }
        (None, self.next_local_timestamp())
    }

    pub(super) fn withdraw_local_route(&mut self, entry: &RouteEntry) -> (Option<RouteEntry>, f64) {
        let removed_at = self.next_local_timestamp();
        let tombstone = RouteTombstone {
            name: entry.name.clone(),
            relay_id: self.relay_id.clone(),
            removed_at,
            server_id: entry.server_id.clone(),
            observed_at: Instant::now(),
        };
        let removed = self
            .apply_prevalidated_tombstone(tombstone)
            .then(|| entry.clone());
        if removed.is_some() {
            self.wake_upstream_intent(&entry.name);
        }
        (removed, removed_at)
    }

    pub fn next_local_timestamp(&mut self) -> f64 {
        let wall = current_epoch_millis() as f64;
        self.next_timestamp = if self.next_timestamp.is_finite() {
            wall.max(self.next_timestamp + 1.0)
        } else {
            wall
        };
        self.next_timestamp
    }

    pub(super) fn install_upstream_intents(
        &mut self,
        targets: &[crate::relay::UpstreamTarget],
    ) -> Result<Vec<UpstreamIntent>, String> {
        if let Some(target) = targets
            .iter()
            .find(|target| self.upstream_intents.contains_key(target.name()))
        {
            return Err(format!(
                "Upstream intent already exists for '{}'",
                target.name()
            ));
        }
        Ok(targets
            .iter()
            .map(|target| {
                let intent = UpstreamIntent {
                    server_id: target.server_id().into(),
                    address: target.address().into(),
                    expected: None,
                    cancel: tokio_util::sync::CancellationToken::new(),
                    changed: std::sync::Arc::new(tokio::sync::Notify::new()),
                };
                self.upstream_intents
                    .insert(target.name().into(), intent.clone());
                intent
            })
            .collect())
    }

    pub(super) fn intent_expected_contract(&self, name: &str) -> Option<ExpectedRouteContract> {
        self.upstream_intents
            .get(name)
            .and_then(|intent| intent.expected.clone())
    }

    pub(super) fn record_opened_intent_contract(&mut self, entry: &RouteEntry) {
        if let Some(intent) = self.upstream_intents.get_mut(&entry.name)
            && entry.server_id.as_deref() == Some(intent.server_id.as_str())
            && entry.ipc_address.as_deref() == Some(intent.address.as_str())
        {
            intent
                .expected
                .get_or_insert_with(|| crate::relay::state::expected_contract_for_route(entry));
        }
    }

    #[cfg(test)]
    pub(super) fn upstream_intent_cancelled(&self, name: &str) -> bool {
        self.upstream_intents
            .get(name)
            .is_some_and(|intent| intent.cancel.is_cancelled())
    }

    pub(super) fn pause_upstream_intent(&self, name: &str, server_id: &str) {
        if let Some(intent) = self.upstream_intents.get(name)
            && intent.server_id == server_id
        {
            intent.cancel.cancel();
        }
    }

    pub(super) fn wake_upstream_intent(&self, name: &str) {
        if let Some(intent) = self.upstream_intents.get(name) {
            intent.changed.notify_one();
        }
    }

    pub(super) fn wake_upstream_intents_for_owner(&self, key: &UpstreamEndpointKey) {
        for (name, intent) in &self.upstream_intents {
            if self
                .local_route(name)
                .as_ref()
                .and_then(UpstreamEndpointKey::from_route)
                .as_ref()
                == Some(key)
            {
                intent.changed.notify_one();
            }
        }
    }

    pub fn local_tombstone_matches_server(&self, name: &str, server_id: &str) -> bool {
        self.tombstones
            .get(&(name.to_string(), self.relay_id.clone()))
            .and_then(|tombstone| tombstone.server_id.as_deref())
            .is_some_and(|stored| stored == server_id)
    }

    pub fn apply_tombstone(&mut self, tombstone: RouteTombstone) -> bool {
        self.valid_tombstone(&tombstone) && self.apply_prevalidated_tombstone(tombstone)
    }

    fn apply_prevalidated_tombstone(&mut self, mut tombstone: RouteTombstone) -> bool {
        let key = (tombstone.name.clone(), tombstone.relay_id.clone());
        if let Some(entry) = self.routes.get(&key)
            && entry.registered_at > tombstone.removed_at
        {
            return false;
        }
        if let Some(existing) = self.tombstones.get(&key) {
            if existing.removed_at >= tombstone.removed_at {
                return false;
            }
            if tombstone.server_id.is_none() {
                tombstone.server_id = existing.server_id.clone();
            }
        }
        tombstone.observed_at = Instant::now();
        if self.routes.contains_key(&key) {
            self.note_conflict_changes([tombstone.name.clone()]);
        }
        self.routes.remove(&key);
        self.tombstones.insert(key, tombstone);
        true
    }

    pub fn local_route(&self, name: &str) -> Option<RouteEntry> {
        self.routes
            .get(&(name.to_string(), self.relay_id.clone()))
            .cloned()
    }

    pub fn has_local_route_for_endpoint(&self, key: &UpstreamEndpointKey) -> bool {
        self.routes
            .values()
            .any(|entry| UpstreamEndpointKey::from_route(entry).as_ref() == Some(key))
    }

    /// Resolve only a unique live registration; timestamps never choose a winner.
    pub fn resolve_matching(
        &self,
        expected: &ExpectedRouteContract,
    ) -> Result<Option<RouteInfo>, RouteResolutionError> {
        self.resolve_entry_matching(expected)
            .map(|entry| entry.map(|entry| entry.to_route_info()))
    }

    /// The full-table sibling of [`Self::resolve_matching`]: the resolved live
    /// entry itself, local or peer, for callers that need the origin relay's
    /// registration view rather than its client projection.
    pub(crate) fn resolve_entry_matching(
        &self,
        expected: &ExpectedRouteContract,
    ) -> Result<Option<RouteEntry>, RouteResolutionError> {
        let named: Vec<_> = self
            .routes
            .values()
            .filter(|entry| entry.name == expected.route_name())
            .collect();
        let live: Vec<_> = named
            .iter()
            .copied()
            .filter(|entry| self.route_is_live(entry))
            .collect();
        if live.len() > 1 {
            return Err(RouteResolutionError::Conflict(
                self.registration_infos(live),
            ));
        }
        let Some(entry) = live.first().copied() else {
            return if named.is_empty() {
                Ok(None)
            } else {
                Err(RouteResolutionError::Unavailable(
                    self.registration_infos(named),
                ))
            };
        };
        Ok((entry.crm_ns == expected.crm_ns()
            && entry.crm_name == expected.crm_name()
            && entry.crm_ver == expected.crm_ver()
            && entry.abi_hash == expected.abi_hash()
            && entry.signature_hash == expected.signature_hash())
        .then(|| entry.clone()))
    }

    /// Whether the table still holds exactly this peer registration of a name.
    pub(crate) fn peer_entry_matches(&self, entry: &RouteEntry) -> bool {
        self.routes.values().any(|current| {
            current.name == entry.name
                && current.relay_id == entry.relay_id
                && current.address.same_identity(&entry.address)
                && current.registered_at == entry.registered_at
                && current.crm_ns == entry.crm_ns
                && current.crm_name == entry.crm_name
                && current.crm_ver == entry.crm_ver
                && current.abi_hash == entry.abi_hash
                && current.signature_hash == entry.signature_hash
                && current.max_payload_size == entry.max_payload_size
                && current.locality == Locality::Peer
                && entry.locality == Locality::Peer
        })
    }

    fn route_is_live(&self, entry: &RouteEntry) -> bool {
        entry.locality == Locality::Local || self.peer_is_alive(&entry.relay_id)
    }

    pub(crate) fn registration_info(&self, entry: &RouteEntry) -> RouteRegistrationInfo {
        RouteRegistrationInfo {
            relay_id: entry.relay_id.clone(),
            relay_url: entry.address.display_target(),
            registered_at: entry.registered_at,
            relay_status: if entry.locality == Locality::Local {
                PeerStatus::Alive
            } else {
                self.peers
                    .get(&entry.relay_id)
                    .expect("peer registration has a known relay")
                    .status
            },
        }
    }

    fn registration_infos(&self, entries: Vec<&RouteEntry>) -> Vec<RouteRegistrationInfo> {
        let mut infos: Vec<_> = entries
            .into_iter()
            .map(|entry| self.registration_info(entry))
            .collect();
        infos.sort_by(|a, b| a.relay_id.cmp(&b.relay_id));
        infos
    }

    pub(crate) fn name_holders(&self, name: &str) -> Vec<RouteRegistrationInfo> {
        self.registration_infos(
            self.routes
                .values()
                .filter(|entry| entry.name == name)
                .collect(),
        )
    }

    pub(crate) fn peer_name_holders(&self, name: &str) -> Vec<RouteRegistrationInfo> {
        self.registration_infos(
            self.routes
                .values()
                .filter(|entry| entry.name == name && entry.locality == Locality::Peer)
                .collect(),
        )
    }

    pub(crate) fn conflicts(&self) -> BTreeMap<String, Vec<RouteRegistrationInfo>> {
        self.conflicts_for_names(None)
    }

    fn conflicts_for_names(
        &self,
        affected: Option<&BTreeSet<String>>,
    ) -> BTreeMap<String, Vec<RouteRegistrationInfo>> {
        #[cfg(test)]
        self.conflict_comparisons
            .lock()
            .extend(affected.map_or_else(
                || self.route_names(),
                |names| names.iter().cloned().collect(),
            ));
        let mut names: BTreeMap<String, Vec<&RouteEntry>> = BTreeMap::new();
        for entry in self.routes.values().filter(|entry| {
            affected.is_none_or(|names| names.contains(&entry.name)) && self.route_is_live(entry)
        }) {
            names.entry(entry.name.clone()).or_default().push(entry);
        }
        names
            .into_iter()
            .filter(|(_, entries)| entries.len() > 1)
            .map(|(name, entries)| (name, self.registration_infos(entries)))
            .collect()
    }

    pub(crate) fn begin_conflict_changes(&mut self) {
        assert!(self.conflict_changes.is_none());
        self.conflict_changes = Some(BTreeMap::new());
    }

    fn note_conflict_changes(&mut self, names: impl IntoIterator<Item = String>) {
        let Some(changes) = &self.conflict_changes else {
            return;
        };
        let names: BTreeSet<_> = names
            .into_iter()
            .filter(|name| !changes.contains_key(name))
            .collect();
        if names.is_empty() {
            return;
        }
        let mut before = self.conflicts_for_names(Some(&names));
        self.conflict_changes
            .as_mut()
            .unwrap()
            .extend(names.into_iter().map(|name| {
                let registrations = before.remove(&name).unwrap_or_default();
                (name, registrations)
            }));
    }

    pub(crate) fn finish_conflict_changes(
        &mut self,
    ) -> (
        BTreeMap<String, Vec<RouteRegistrationInfo>>,
        BTreeMap<String, Vec<RouteRegistrationInfo>>,
    ) {
        let before = self
            .conflict_changes
            .take()
            .expect("write transaction tracks changes");
        if before.is_empty() {
            return (before, BTreeMap::new());
        }
        let names = before.keys().cloned().collect();
        let after = self.conflicts_for_names(Some(&names));
        (before, after)
    }

    fn note_peer_liveness_change(&mut self, relay_id: &str, status: PeerStatus) {
        if self.peer_is_alive(relay_id) != (status == PeerStatus::Alive) {
            let names = self
                .routes
                .keys()
                .filter(|(_, owner)| owner == relay_id)
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            self.note_conflict_changes(names);
        }
    }

    #[cfg(test)]
    pub(crate) fn take_conflict_comparisons(&self) -> Vec<String> {
        std::mem::take(&mut *self.conflict_comparisons.lock())
    }

    /// List all routes.
    pub fn list_routes(&self) -> Vec<RouteEntry> {
        self.routes.values().cloned().collect()
    }

    pub fn list_tombstones(&self) -> Vec<RouteTombstone> {
        self.tombstones.values().cloned().collect()
    }

    /// List route names (unique).
    pub fn route_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.routes.values().map(|e| e.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Count of LOCAL routes only (for heartbeat reporting).
    pub fn local_route_count(&self) -> u32 {
        self.routes
            .values()
            .filter(|e| e.locality == Locality::Local)
            .count() as u32
    }

    /// Remove all routes from a specific relay.
    pub fn remove_routes_by_relay(&mut self, relay_id: &str) -> Vec<RouteEntry> {
        let keys: Vec<_> = self
            .routes
            .keys()
            .filter(|(_, rid)| rid == relay_id)
            .cloned()
            .collect();
        self.note_conflict_changes(keys.iter().map(|(name, _)| name.clone()));
        let mut removed = Vec::new();
        for key in keys {
            let Some(entry) = self.routes.remove(&key) else {
                continue;
            };
            removed.push(entry);
        }
        removed
    }

    pub fn gc_tombstones(&mut self, retention: Duration) -> Vec<TombstoneGcEntry> {
        let now = Instant::now();
        let expired: Vec<_> = self
            .tombstones
            .iter()
            .filter_map(|(key, tombstone)| {
                let reason = if self.routes.contains_key(key) {
                    TombstoneGcReason::ReplacedByActiveRoute
                } else if now.duration_since(tombstone.observed_at) >= retention {
                    TombstoneGcReason::RetentionExpired
                } else {
                    return None;
                };
                Some((key.clone(), reason))
            })
            .collect();

        let mut removed = Vec::with_capacity(expired.len());
        for (key, reason) in expired {
            if let Some(tombstone) = self.tombstones.remove(&key) {
                removed.push(TombstoneGcEntry { tombstone, reason });
            }
        }
        removed
    }

    // -- Peer operations --

    #[cfg(test)]
    pub fn register_peer(&mut self, info: PeerInfo) {
        let relay_id = info.relay_id.clone();
        let address = info.address.clone();
        self.note_peer_liveness_change(&relay_id, info.status);
        self.peers.insert(relay_id.clone(), info);
        self.sync_peer_route_addresses(&relay_id, &address);
    }

    pub fn record_peer_join(&mut self, relay_id: String, address: PeerAddress) -> bool {
        if !valid_relay_id(&relay_id)
            || relay_id == self.relay_id
            || !valid_mesh_peer_address(&address)
            || self
                .get_peer(&relay_id)
                .is_some_and(|peer| peer.address.endpoint_id_str() != address.endpoint_id_str())
        {
            return false;
        }
        self.note_peer_liveness_change(&relay_id, PeerStatus::Alive);
        let now = Instant::now();
        match self.peers.get_mut(&relay_id) {
            Some(peer) => {
                peer.address = address.clone();
                peer.last_heartbeat = now;
                peer.status = PeerStatus::Alive;
            }
            None => {
                self.peers.insert(
                    relay_id.clone(),
                    PeerInfo {
                        relay_id: relay_id.clone(),
                        address: address.clone(),
                        route_count: 0,
                        last_heartbeat: now,
                        status: PeerStatus::Alive,
                    },
                );
            }
        }
        self.sync_peer_route_addresses(&relay_id, &address);
        true
    }

    pub fn unregister_peer(&mut self, relay_id: &str) -> Option<PeerInfo> {
        if relay_id == self.relay_id {
            return None;
        }
        // Route ownership and membership leave together under the caller's
        // write lock. A delayed announcement can run only before or after it.
        self.remove_routes_by_relay(relay_id);
        self.peers.remove(relay_id)
    }

    /// The caller holds the write lock across the liveness decision and removal.
    /// Static relay-ID validation belongs to the incoming request boundary.
    pub(crate) fn force_leave_peer(&mut self, relay_id: &str) -> Result<PeerInfo, ForceLeaveError> {
        if relay_id == self.relay_id {
            return Err(ForceLeaveError::SelfRelay);
        }
        match self.peers.get(relay_id).map(|peer| peer.status) {
            Some(PeerStatus::Alive) => return Err(ForceLeaveError::Alive),
            None => return Err(ForceLeaveError::Unknown),
            Some(PeerStatus::Suspect | PeerStatus::Dead) => {}
        }
        let peer = self
            .unregister_peer(relay_id)
            .ok_or(ForceLeaveError::Unknown)?;
        self.tombstones.retain(|(_, owner), _| owner != relay_id);
        Ok(peer)
    }

    pub fn get_peer(&self, relay_id: &str) -> Option<&PeerInfo> {
        self.peers.get(relay_id)
    }

    pub fn has_peer(&self, relay_id: &str) -> bool {
        self.peers.contains_key(relay_id)
    }

    pub(super) fn matches_sender(&self, sender: PeerSender<'_>, require_alive: bool) -> bool {
        sender.relay_id != self.relay_id
            && self.get_peer(sender.relay_id).is_some_and(|peer| {
                sender
                    .endpoint_id
                    .is_none_or(|id| peer.address.endpoint_id() == Some(id))
                    && (!require_alive || peer.status == PeerStatus::Alive)
            })
    }

    pub fn peer_is_alive(&self, relay_id: &str) -> bool {
        self.peers
            .get(relay_id)
            .is_some_and(|peer| peer.status == PeerStatus::Alive)
    }

    pub(crate) fn set_peer_status(&mut self, relay_id: &str, status: PeerStatus) {
        if !self.has_peer(relay_id) {
            return;
        }
        self.note_peer_liveness_change(relay_id, status);
        self.peers.get_mut(relay_id).unwrap().status = status;
    }

    pub(crate) fn record_peer_heartbeat(&mut self, relay_id: &str, route_count: u32) {
        if self
            .peers
            .get(relay_id)
            .is_none_or(|peer| peer.status == PeerStatus::Dead)
        {
            return;
        }
        self.set_peer_status(relay_id, PeerStatus::Alive);
        if let Some(peer) = self.peers.get_mut(relay_id) {
            peer.last_heartbeat = Instant::now();
            peer.route_count = route_count;
        }
    }

    pub(crate) fn record_peer_probe_success(
        &mut self,
        relay_id: &str,
        pinned_address: &PeerAddress,
    ) -> bool {
        let Some(peer) = self.get_peer(relay_id) else {
            return false;
        };
        if !peer.address.same_identity(pinned_address) {
            return false;
        }
        self.set_peer_status(relay_id, PeerStatus::Alive);
        let peer = self.peers.get_mut(relay_id).unwrap();
        peer.address = pinned_address.clone();
        peer.last_heartbeat = Instant::now();
        self.sync_peer_route_addresses(relay_id, pinned_address);
        true
    }

    pub fn list_peers(&self) -> Vec<&PeerInfo> {
        self.peers.values().collect()
    }

    pub fn alive_peers(&self) -> Vec<&PeerInfo> {
        self.peers
            .values()
            .filter(|p| p.status == PeerStatus::Alive)
            .collect()
    }

    pub fn dead_peers(&self) -> Vec<&PeerInfo> {
        self.peers
            .values()
            .filter(|p| p.status == PeerStatus::Dead)
            .collect()
    }

    fn sync_peer_route_addresses(&mut self, relay_id: &str, address: &PeerAddress) {
        for entry in self.routes.values_mut() {
            if entry.locality == Locality::Peer && entry.relay_id == relay_id {
                entry.address = address.clone();
            }
        }
    }

    // -- Snapshot operations (for join protocol + anti-entropy) --

    pub fn full_snapshot(&self) -> FullSync {
        FullSync {
            routes: self.list_routes(),
            tombstones: self.list_tombstones(),
            peers: self
                .peers
                .values()
                .map(|p| PeerSnapshot {
                    relay_id: p.relay_id.clone(),
                    address: p.address.clone(),
                    route_count: p.route_count,
                    status: p.status,
                })
                .collect(),
        }
    }

    /// Merge a FULL_SYNC snapshot (join protocol).
    /// Static fields and peer-only ownership were admitted by ValidatedFullSync.
    /// Build the replacement set against current owner state before mutation;
    /// preserve LOCAL routes.
    pub(crate) fn merge_validated_snapshot(&mut self, sync: ValidatedFullSync) -> bool {
        let FullSync {
            routes,
            tombstones,
            peers,
        } = sync.into_inner();

        if peers.iter().any(|snapshot| {
            self.get_peer(&snapshot.relay_id).is_some_and(|peer| {
                peer.address.endpoint_id_str() != snapshot.address.endpoint_id_str()
            })
        }) {
            return false;
        }

        let peer_snapshots: HashMap<_, _> = peers
            .iter()
            .filter(|ps| ps.relay_id != self.relay_id)
            .map(|ps| (ps.relay_id.clone(), ps.clone()))
            .collect();

        let mut replacement_routes = HashMap::new();
        for mut entry in routes {
            if entry.relay_id == self.relay_id {
                continue; // Don't overwrite our own LOCAL routes.
            }
            let Some(peer) = peer_snapshots.get(&entry.relay_id) else {
                return false;
            };
            entry.address = peer.address.clone();
            let key = (entry.name.clone(), entry.relay_id.clone());
            replacement_routes.insert(key, entry);
        }

        // Capture this snapshot's membership changes together, before any
        // mutation. Large snapshots compare each affected name only once.
        let changed_names: Vec<_> = replacement_routes
            .values()
            .filter(|entry| {
                !self
                    .routes
                    .contains_key(&(entry.name.clone(), entry.relay_id.clone()))
                    && self.can_register_route(entry)
            })
            .map(|entry| entry.name.clone())
            .chain(
                tombstones
                    .iter()
                    .filter(|tombstone| {
                        tombstone.relay_id != self.relay_id
                            && self
                                .routes
                                .get(&(tombstone.name.clone(), tombstone.relay_id.clone()))
                                .is_some_and(|entry| entry.registered_at <= tombstone.removed_at)
                    })
                    .map(|tombstone| tombstone.name.clone()),
            )
            .collect();
        self.note_conflict_changes(changed_names);

        for tombstone in tombstones {
            if tombstone.relay_id == self.relay_id {
                continue;
            }
            self.apply_tombstone(tombstone);
        }

        for (key, entry) in replacement_routes {
            if let Some(tombstone) = self.tombstones.get(&key)
                && entry.registered_at <= tombstone.removed_at
            {
                continue;
            }
            self.register_route(entry);
        }

        // Merge peers.
        for ps in peers {
            if ps.relay_id == self.relay_id {
                continue; // Don't add ourselves.
            }
            let relay_id = ps.relay_id.clone();
            let address = ps.address.clone();
            if !self.has_peer(&relay_id) {
                self.note_peer_liveness_change(&relay_id, ps.status);
            }
            self.peers
                .entry(ps.relay_id.clone())
                .and_modify(|existing| {
                    existing.address = address.clone();
                    existing.route_count = ps.route_count;
                })
                .or_insert_with(|| PeerInfo {
                    relay_id: ps.relay_id,
                    address: ps.address,
                    route_count: ps.route_count,
                    last_heartbeat: Instant::now(),
                    status: ps.status,
                });
            self.sync_peer_route_addresses(&relay_id, &address);
        }
        true
    }

    /// Route digest for anti-entropy: (name, relay_id) → hash of fields that
    /// every relay sees the same way.
    ///
    /// **Must not include `ipc_address`**: the route owner stores the local
    /// UDS path, but peers (correctly) store `None`. Hashing the path would
    /// make local-vs-peer digests permanently disagree and cause anti-entropy
    /// to churn the same route forever.
    pub fn route_digest(&self) -> HashMap<(String, String, bool), RouteDigestHash> {
        let mut digest: HashMap<(String, String, bool), RouteDigestHash> = self
            .routes
            .iter()
            .map(|(key, entry)| {
                (
                    (key.0.clone(), key.1.clone(), false),
                    route_entry_digest_hash(entry),
                )
            })
            .collect();
        for (key, tombstone) in &self.tombstones {
            digest.insert(
                (key.0.clone(), key.1.clone(), true),
                tombstone_digest_hash(tombstone),
            );
        }
        digest
    }

    pub fn route_state_for_diff(
        &self,
        name: &str,
        relay_id: &str,
        deleted: bool,
    ) -> Option<crate::relay::peer::DigestDiffEntry> {
        if deleted {
            return self
                .tombstones
                .get(&(name.to_string(), relay_id.to_string()))
                .map(|t| crate::relay::peer::DigestDiffEntry::Deleted {
                    name: t.name.clone(),
                    relay_id: t.relay_id.clone(),
                    removed_at: t.removed_at,
                });
        }
        self.routes
            .get(&(name.to_string(), relay_id.to_string()))
            .map(|entry| crate::relay::peer::DigestDiffEntry::Active {
                name: entry.name.clone(),
                relay_id: entry.relay_id.clone(),
                address: entry.address.clone(),
                crm_ns: entry.crm_ns.clone(),
                crm_name: entry.crm_name.clone(),
                crm_ver: entry.crm_ver.clone(),
                abi_hash: entry.abi_hash.clone(),
                signature_hash: entry.signature_hash.clone(),
                max_payload_size: entry.max_payload_size,
                registered_at: entry.registered_at,
            })
    }

    pub fn authoritative_missing_tombstone(
        &mut self,
        name: &str,
        relay_id: &str,
    ) -> Option<RouteTombstone> {
        if relay_id != self.relay_id {
            return None;
        }
        if !valid_route_name(name) || !valid_relay_id(relay_id) {
            return None;
        }
        let key = (name.to_string(), relay_id.to_string());
        if self.routes.contains_key(&key) {
            return None;
        }
        let removed_at = self.next_local_timestamp();
        let tombstone = RouteTombstone {
            name: name.to_string(),
            relay_id: relay_id.to_string(),
            removed_at,
            server_id: None,
            observed_at: Instant::now(),
        };
        self.apply_tombstone(tombstone);
        self.tombstones.get(&key).cloned()
    }
}

pub(crate) fn valid_route_name(name: &str) -> bool {
    c2_contract::validate_call_route_key("route name", name).is_ok()
}

fn valid_relay_id(relay_id: &str) -> bool {
    crate::relay::validate_relay_id(relay_id).is_ok()
}

pub(crate) fn valid_crm_tag(crm_ns: &str, crm_name: &str, crm_ver: &str) -> bool {
    c2_contract::validate_crm_tag(crm_ns, crm_name, crm_ver).is_ok()
}

fn valid_server_id(server_id: &str) -> bool {
    c2_config::validate_server_id(server_id).is_ok() && server_id.len() <= MAX_WIRE_TEXT_BYTES
}

pub(crate) fn validate_server_instance_id_value(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("invalid server_instance_id: cannot be empty".to_string());
    }
    if value.len() > MAX_WIRE_TEXT_BYTES {
        return Err(format!(
            "invalid server_instance_id: cannot exceed {} bytes",
            MAX_WIRE_TEXT_BYTES
        ));
    }
    if value.trim() != value {
        return Err(
            "invalid server_instance_id: cannot contain leading or trailing whitespace".to_string(),
        );
    }
    if value == "." || value == ".." || value.contains('/') || value.contains('\\') {
        return Err("invalid server_instance_id: cannot contain path separators".to_string());
    }
    if !value.is_ascii() {
        return Err("invalid server_instance_id: must be ASCII".to_string());
    }
    if value.chars().any(char::is_control) {
        return Err("invalid server_instance_id: cannot contain control characters".to_string());
    }
    Ok(())
}

fn valid_server_instance_id(value: &str) -> bool {
    validate_server_instance_id_value(value).is_ok()
}

fn valid_ipc_address(address: &str) -> bool {
    // Route-table sanity is logical only. Native scope and capacity belong to
    // the authority's frozen context, never a platform-default derivation.
    address
        .strip_prefix("ipc://")
        .is_some_and(|id| c2_config::validate_server_id(id).is_ok())
}

fn current_epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::peer::PROTOCOL_VERSION;
    use c2_http::valid_relay_url;
    use std::time::Instant;

    #[test]
    fn ipc_address_sanity_is_canonical_logical_validation_on_every_platform() {
        for id in ["worker", "worker-1", "worker_1", "worker space", "工人"] {
            assert!(valid_ipc_address(&format!("ipc://{id}")), "{id}");
        }
        for address in [
            "worker",
            "http://worker",
            "ipc://",
            "ipc://.",
            "ipc://..",
            "ipc:///worker",
            "ipc://worker/path",
            "ipc://worker\\path",
            "ipc:// leading",
            "ipc://trailing ",
            "ipc://worker\n",
            "ipc://worker\0",
        ] {
            assert!(!valid_ipc_address(address), "{address:?}");
        }
    }

    fn local_entry(name: &str, relay_id: &str) -> RouteEntry {
        RouteEntry {
            name: name.into(),
            relay_id: relay_id.into(),
            address: PeerAddress::http(format!("http://{relay_id}:8080")),
            server_id: Some(format!("server-{name}-{relay_id}")),
            server_instance_id: Some(format!("inst-{name}-{relay_id}")),
            ipc_address: Some(format!("ipc://{name}_{relay_id}")),
            crm_ns: "test.ns".into(),
            crm_name: "Grid".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            signature_hash: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .into(),
            max_payload_size: 1024,
            route_uid: Some(format!("{name}-{relay_id}-uid")),
            locality: Locality::Local,
            registered_at: 1000.0,
        }
    }

    fn peer_entry(name: &str, relay_id: &str, registered_at: f64) -> RouteEntry {
        RouteEntry {
            name: name.into(),
            relay_id: relay_id.into(),
            address: PeerAddress::http(format!("http://{relay_id}:8080")),
            server_id: None,
            server_instance_id: None,
            ipc_address: None,
            crm_ns: "test.ns".into(),
            crm_name: "Grid".into(),
            crm_ver: "0.1.0".into(),
            abi_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            signature_hash: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .into(),
            max_payload_size: 1024,
            route_uid: None,
            locality: Locality::Peer,
            registered_at,
        }
    }

    #[test]
    fn digest_diff_roundtrip_recomputes_hashes_and_converges_after_withdrawal() {
        use crate::relay::peer::{
            PeerEnvelope, PeerMessage, ValidatedDigestDiffEntry, ValidatedRouteStateEnvelope,
            validate_route_state_envelope,
        };

        let mut owner = RouteTable::new("relay-a".into());
        let mut peer = RouteTable::new("relay-b".into());
        assert!(owner.register_route(local_entry("grid", "relay-a")));
        for deleted in [false, true, false] {
            if deleted {
                assert!(
                    owner
                        .unregister_local_route_if_matches(&owner.local_route("grid").unwrap())
                        .0
                        .is_some()
                );
            } else if owner.routes.is_empty() {
                let mut fresh = local_entry("grid", "relay-a");
                fresh.registered_at = owner.next_local_timestamp();
                fresh.route_uid = Some("grid-reregistered-uid".into());
                assert!(owner.register_route(fresh));
            }
            let diff = owner
                .route_state_for_diff("grid", "relay-a", deleted)
                .unwrap();
            let envelope = PeerEnvelope::new(
                "relay-a",
                PeerMessage::DigestDiff {
                    entries: vec![diff],
                },
            );
            let bytes = serde_json::to_vec(&envelope).unwrap();
            let envelope = serde_json::from_slice(&bytes).unwrap();
            let ValidatedRouteStateEnvelope::DigestDiff(entries) =
                validate_route_state_envelope(envelope, Some("relay-a")).unwrap()
            else {
                panic!("expected validated diff");
            };
            for entry in entries {
                match entry {
                    ValidatedDigestDiffEntry::Active(entry) => {
                        assert!(peer.register_route(entry));
                    }
                    ValidatedDigestDiffEntry::Deleted {
                        name,
                        relay_id,
                        removed_at,
                    } => {
                        peer.unregister_route_with_tombstone(&name, &relay_id, removed_at);
                    }
                }
            }
            assert_eq!(owner.route_digest(), peer.route_digest());
        }
    }

    fn merge_full_sync(
        table: &mut RouteTable,
        snapshot: FullSync,
    ) -> Result<(), FullSyncValidationError> {
        let validated = ValidatedFullSync::try_from(FullSyncEnvelope {
            protocol_version: PROTOCOL_VERSION,
            sender_relay_id: "relay-seed".into(),
            sender_instance_id: "b".repeat(32),
            snapshot: FullSyncSnapshot::from_internal(snapshot),
        })?;
        table.merge_validated_snapshot(validated);
        Ok(())
    }

    fn expected_contract(name: &str) -> c2_contract::ExpectedRouteContract {
        c2_contract::ExpectedRouteContract::new(
            name,
            "test.ns",
            "Grid",
            "0.1.0",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        )
        .unwrap()
    }

    fn assert_sha256_hex(value: &str) {
        assert_eq!(value.len(), 64);
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    fn register_alive_peer(rt: &mut RouteTable, relay_id: &str) {
        rt.register_peer(PeerInfo {
            relay_id: relay_id.into(),
            address: PeerAddress::http(format!("http://{relay_id}:8080")),
            route_count: 0,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Alive,
        });
    }

    #[test]
    fn older_active_announcement_cannot_replace_newer_active_registration() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        let mut newer = peer_entry("grid", "relay-a", 2000.0);
        newer.crm_ver = "0.2.0".into();
        assert!(rt.register_route(newer.clone()));
        assert!(!rt.register_route(peer_entry("grid", "relay-a", 1000.0)));
        let stored = rt.list_routes().pop().unwrap();
        assert_eq!(stored.registered_at, 2000.0);
        assert_eq!(stored.crm_ver, "0.2.0");
        assert!(rt.register_route(newer));
    }

    #[test]
    fn older_full_sync_active_cannot_replace_newer_active_registration() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        let mut newer = peer_entry("grid", "relay-a", 2000.0);
        newer.crm_ver = "0.2.0".into();
        assert!(rt.register_route(newer));
        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 1000.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 1,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();
        let stored = rt.list_routes().pop().unwrap();
        assert_eq!(stored.registered_at, 2000.0);
        assert_eq!(stored.crm_ver, "0.2.0");
    }

    #[test]
    fn route_digest_is_sha256_hex_and_binds_route_key_and_fingerprints() {
        let mut rt = RouteTable::new("relay-a".into());
        let mut base = peer_entry("grid", "relay-b", 1000.0);
        assert!(rt.register_route(base.clone()));
        let base_hash = rt
            .route_digest()
            .remove(&("grid".to_string(), "relay-b".to_string(), false))
            .expect("active route digest exists");
        assert_sha256_hex(&base_hash);

        let mut renamed = RouteTable::new("relay-a".into());
        base.name = "other".to_string();
        assert!(renamed.register_route(base.clone()));
        let renamed_hash = renamed
            .route_digest()
            .remove(&("other".to_string(), "relay-b".to_string(), false))
            .expect("renamed route digest exists");
        assert_ne!(base_hash, renamed_hash);

        let mut changed_abi = RouteTable::new("relay-a".into());
        base.name = "grid".to_string();
        base.abi_hash =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        assert!(changed_abi.register_route(base.clone()));
        let changed_abi_hash = changed_abi
            .route_digest()
            .remove(&("grid".to_string(), "relay-b".to_string(), false))
            .expect("changed ABI digest exists");
        assert_ne!(base_hash, changed_abi_hash);

        let mut local_a = RouteTable::new("relay-a".into());
        let mut local_route_a = local_entry("grid", "relay-a");
        assert!(local_a.register_route(local_route_a.clone()));
        let local_hash = local_a
            .route_digest()
            .remove(&("grid".to_string(), "relay-a".to_string(), false))
            .expect("local route digest exists");

        let mut local_b = RouteTable::new("relay-a".into());
        local_route_a.server_id = Some("server-other".to_string());
        local_route_a.server_instance_id = Some("instance-other".to_string());
        local_route_a.ipc_address = Some("ipc://other".to_string());
        assert!(local_b.register_route(local_route_a));
        let local_hash_with_other_private_fields = local_b
            .route_digest()
            .remove(&("grid".to_string(), "relay-a".to_string(), false))
            .expect("local route digest exists");
        assert_eq!(local_hash, local_hash_with_other_private_fields);
    }

    #[test]
    fn route_digest_has_fixed_active_and_tombstone_golden_vectors() {
        let mut active_table = RouteTable::new("relay-a".into());
        assert!(active_table.register_route(local_entry("grid", "relay-a")));
        let active_digest = active_table.route_digest();
        assert_eq!(
            active_digest.get(&("grid".to_string(), "relay-a".to_string(), false)),
            Some(&"00550a6731d1750b4ff30d0485b8710434bd3d4eaa1098df5582113d48b90789".to_string())
        );

        let mut deleted_table = RouteTable::new("relay-a".into());
        assert!(deleted_table.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 1001.0,
            server_id: None,
            observed_at: Instant::now(),
        }));
        let deleted_digest = deleted_table.route_digest();
        assert_eq!(
            deleted_digest.get(&("grid".to_string(), "relay-a".to_string(), true)),
            Some(&"cfafdde5bcded22e10fb117488185a44efcd34ba03f8997ec974a8c09539f563".to_string())
        );
    }

    #[test]
    fn route_name_validator_rejects_control_characters() {
        assert!(!valid_route_name("grid\0hidden"));
        assert!(!valid_route_name("grid\nhidden"));
        assert!(!valid_route_name("grid\\hidden"));
        assert!(valid_route_name("grid-visible.name_1"));
    }

    #[test]
    fn route_digest_includes_crm_name() {
        let mut left = RouteTable::new("relay-a".into());
        let mut right = RouteTable::new("relay-a".into());
        let left_entry = local_entry("grid", "relay-a");
        let mut right_entry = left_entry.clone();
        right_entry.crm_name = "OtherGrid".into();

        left.register_route(left_entry);
        right.register_route(right_entry);

        assert_ne!(
            left.route_digest()
                .get(&("grid".into(), "relay-a".into(), false)),
            right
                .route_digest()
                .get(&("grid".into(), "relay-a".into(), false)),
        );
    }

    #[test]
    fn new_table_is_empty() {
        let rt = RouteTable::new("relay-a".into());
        assert!(rt.list_routes().is_empty());
        assert!(rt.list_peers().is_empty());
    }

    #[test]
    fn register_and_resolve_local() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_route(local_entry("grid", "relay-a"));
        let resolved = rt
            .resolve_matching(&expected_contract("grid"))
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "grid");
        assert!(resolved[0].ipc_address.is_some());
        assert_eq!(
            resolved[0].server_id.as_deref(),
            Some("server-grid-relay-a")
        );
        assert_eq!(
            resolved[0].server_instance_id.as_deref(),
            Some("inst-grid-relay-a")
        );
    }

    #[test]
    fn resolve_local_and_peer_reports_conflict() {
        let mut rt = RouteTable::new("relay-a".into());
        register_alive_peer(&mut rt, "relay-b");
        rt.register_route(local_entry("grid", "relay-a"));
        rt.register_route(peer_entry("grid", "relay-b", 500.0));
        let Err(RouteResolutionError::Conflict(registrations)) =
            rt.resolve_matching(&expected_contract("grid"))
        else {
            panic!("new acquisition must report route conflict")
        };
        assert_eq!(registrations.len(), 2);
        assert!(
            registrations
                .iter()
                .all(|entry| entry.relay_status == PeerStatus::Alive)
        );
    }

    #[test]
    fn resolve_live_peers_reports_all_conflicting_registrations() {
        let mut rt = RouteTable::new("relay-a".into());
        register_alive_peer(&mut rt, "relay-b");
        register_alive_peer(&mut rt, "relay-c");
        rt.register_route(peer_entry("grid", "relay-c", 1000.0));
        rt.register_route(peer_entry("grid", "relay-b", 1000.0));
        let Err(RouteResolutionError::Conflict(registrations)) =
            rt.resolve_matching(&expected_contract("grid"))
        else {
            panic!("timestamps must not choose a registration")
        };
        assert_eq!(registrations.len(), 2);
        assert_eq!(registrations[0].relay_id, "relay-b");
        assert_eq!(registrations[1].relay_id, "relay-c");
    }

    #[test]
    fn resolve_retains_dead_peer_name_as_unavailable() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_peer(PeerInfo {
            relay_id: "relay-b".into(),
            address: PeerAddress::http("http://relay-b:8080"),
            route_count: 1,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Dead,
        });
        rt.register_route(peer_entry("grid", "relay-b", 1000.0));

        assert!(matches!(
            rt.resolve_matching(&expected_contract("grid")),
            Err(RouteResolutionError::Unavailable(_))
        ));
        assert_eq!(rt.list_routes().len(), 1);
    }

    #[test]
    fn resolve_includes_routes_owned_by_recovered_peer() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_peer(PeerInfo {
            relay_id: "relay-b".into(),
            address: PeerAddress::http("http://relay-b:8080"),
            route_count: 1,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Alive,
        });
        rt.register_route(peer_entry("grid", "relay-b", 1000.0));

        assert_eq!(
            rt.resolve_matching(&expected_contract("grid"))
                .unwrap()
                .iter()
                .count(),
            1
        );
    }

    #[test]
    fn upsert_semantics() {
        let mut rt = RouteTable::new("relay-a".into());
        let mut entry = local_entry("grid", "relay-a");
        rt.register_route(entry.clone());
        entry.ipc_address = Some("ipc://new_addr".into());
        entry.registered_at = 2000.0;
        rt.register_route(entry);
        let routes = rt.list_routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].ipc_address.as_deref(), Some("ipc://new_addr"));
    }

    #[test]
    fn unregister_route_with_tombstone_removes_active_route() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_route(local_entry("grid", "relay-a"));
        assert!(rt.local_route("grid").is_some());
        let removed = rt.unregister_route_with_tombstone("grid", "relay-a", 2000.0);
        assert!(removed.is_some());
        assert!(rt.local_route("grid").is_none());
        assert_eq!(rt.list_tombstones().len(), 1);
    }

    #[test]
    fn unregister_local_route_records_private_owner_tombstone() {
        let mut rt = RouteTable::new("relay-a".into());
        let registered_at = rt.next_local_timestamp();
        rt.register_route(RouteEntry {
            registered_at,
            ..local_entry("grid", "relay-a")
        });

        rt.unregister_local_route_if_matches(&rt.local_route("grid").unwrap());

        assert!(rt.local_tombstone_matches_server("grid", "server-grid-relay-a"));
        assert!(!rt.local_tombstone_matches_server("grid", "server-other"));
    }

    #[test]
    fn full_sync_tombstone_wire_does_not_expose_private_server_id() {
        let mut rt = RouteTable::new("relay-a".into());
        let registered_at = rt.next_local_timestamp();
        rt.register_route(RouteEntry {
            registered_at,
            ..local_entry("grid", "relay-a")
        });

        rt.unregister_local_route_if_matches(&rt.local_route("grid").unwrap());
        let json = serde_json::to_string(&FullSyncSnapshot::from_internal(FullSync {
            routes: Vec::new(),
            tombstones: rt.list_tombstones(),
            peers: Vec::new(),
        }))
        .unwrap();

        assert!(!json.contains("server-grid-relay-a"));
        assert!(!json.contains("server_id"));
    }

    #[test]
    fn newer_peer_tombstone_preserves_private_local_owner_id() {
        let mut rt = RouteTable::new("relay-a".into());
        let registered_at = rt.next_local_timestamp();
        rt.register_route(RouteEntry {
            registered_at,
            ..local_entry("grid", "relay-a")
        });
        rt.unregister_local_route_if_matches(&rt.local_route("grid").unwrap());
        let newer_removed_at = rt.list_tombstones()[0].removed_at + 1.0;

        assert!(rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: newer_removed_at,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(rt.local_tombstone_matches_server("grid", "server-grid-relay-a"));
    }

    #[test]
    fn local_unregister_uses_monotonic_timestamp() {
        let mut rt = RouteTable::new("relay-a".into());
        let first = rt.next_local_timestamp();
        rt.register_route(RouteEntry {
            registered_at: first,
            ..local_entry("grid", "relay-a")
        });

        let (_removed, removed_at) =
            rt.unregister_local_route_if_matches(&rt.local_route("grid").unwrap());
        assert!(removed_at > first);
    }

    #[test]
    fn remove_routes_by_relay() {
        let mut rt = RouteTable::new("relay-a".into());
        register_alive_peer(&mut rt, "relay-b");
        rt.register_route(peer_entry("grid", "relay-b", 1000.0));
        rt.register_route(peer_entry("net", "relay-b", 1001.0));
        rt.register_route(local_entry("local", "relay-a"));
        let removed = rt.remove_routes_by_relay("relay-b");
        assert_eq!(removed.len(), 2);
        assert_eq!(rt.list_routes().len(), 1);
    }

    #[test]
    fn full_snapshot_and_merge() {
        let mut rt_a = RouteTable::new("relay-a".into());
        rt_a.register_route(local_entry("grid", "relay-a"));
        rt_a.register_route(peer_entry("net", "relay-b", 1000.0));
        rt_a.register_peer(PeerInfo {
            relay_id: "relay-b".into(),
            address: PeerAddress::http("http://relay-b:8080"),
            route_count: 1,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Alive,
        });

        let mut snapshot = rt_a.full_snapshot();
        snapshot.peers.push(PeerSnapshot {
            relay_id: "relay-a".into(),
            address: PeerAddress::http("http://relay-a:8080"),
            route_count: 1,
            status: PeerStatus::Alive,
        });

        let mut rt_c = RouteTable::new("relay-c".into());
        rt_c.register_route(local_entry("local_c", "relay-c"));
        merge_full_sync(&mut rt_c, snapshot).unwrap();

        assert!(rt_c.local_route("local_c").is_some());
        let resolved = rt_c
            .resolve_matching(&expected_contract("grid"))
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].relay_url.as_deref(),
            Some("http://relay-a:8080")
        );
        assert!(resolved[0].ipc_address.is_none());
        let routes = rt_c.list_routes();
        let imported = routes.iter().find(|route| route.name == "grid").unwrap();
        assert_eq!(imported.locality, Locality::Peer);
        assert!(imported.server_id.is_none());
        assert!(imported.server_instance_id.is_none());
        assert!(rt_c.get_peer("relay-b").is_some());
    }

    #[test]
    fn route_digest_stable_when_only_ipc_only_identity_changes() {
        // Critical anti-entropy invariant: owner-private IPC fields must NOT contribute
        // to the digest, because the owning relay stores Some(...) but
        // peers store None — if it contributed, the two views would never
        // converge and anti-entropy would loop forever.
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_route(local_entry("grid", "relay-a"));
        let d1 = rt.route_digest();
        let mut entry = local_entry("grid", "relay-a");
        entry.ipc_address = Some("ipc://changed".into());
        entry.server_id = Some("server-changed".into());
        entry.server_instance_id = Some("inst-changed".into());
        rt.register_route(entry);
        let d2 = rt.route_digest();
        let key = ("grid".to_string(), "relay-a".to_string(), false);
        assert_eq!(d1[&key], d2[&key]);
    }

    #[test]
    fn route_digest_changes_on_relay_url_update() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_route(local_entry("grid", "relay-a"));
        let d1 = rt.route_digest();
        let mut entry = local_entry("grid", "relay-a");
        entry.address = PeerAddress::http("http://changed:9090");
        rt.register_route(entry);
        let d2 = rt.route_digest();
        let key = ("grid".to_string(), "relay-a".to_string(), false);
        assert_ne!(d1[&key], d2[&key]);
    }

    #[test]
    fn resolve_missing_name_returns_empty() {
        let rt = RouteTable::new("relay-a".into());
        assert!(
            rt.resolve_matching(&expected_contract("nonexistent"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn merge_snapshot_does_not_clear_existing_peer_routes_when_snapshot_lacks_owner_peer() {
        let mut rt = RouteTable::new("relay-c".into());
        register_alive_peer(&mut rt, "relay-a");
        rt.register_route(peer_entry("grid", "relay-a", 1000.0));

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("cache", "relay-b", 1001.0)],
                tombstones: vec![],
                peers: vec![],
            },
        )
        .unwrap();

        let resolved = rt
            .resolve_matching(&expected_contract("grid"))
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].relay_url.as_deref(),
            Some("http://relay-a:8080")
        );
    }

    #[test]
    fn resolve_matching_filters_by_full_crm_tag() {
        let mut rt = RouteTable::new("relay-a".into());
        rt.register_route(local_entry("grid", "relay-a"));

        assert_eq!(
            rt.resolve_matching(&expected_contract("grid"))
                .unwrap()
                .iter()
                .count(),
            1,
        );
        let original = expected_contract("grid");
        let mismatched_hash = c2_contract::ExpectedRouteContract::new(
            original.route_name(),
            original.crm_ns(),
            original.crm_name(),
            original.crm_ver(),
            "1".repeat(64),
            original.signature_hash(),
        )
        .unwrap();
        assert!(rt.resolve_matching(&mismatched_hash).unwrap().is_none());
    }

    #[test]
    fn to_route_info_strips_ipc_address_for_peer() {
        // Even if a Peer entry somehow carries an ipc_address, to_route_info
        // must not leak it to clients (defense-in-depth).
        let mut entry = peer_entry("grid", "relay-b", 1000.0);
        entry.ipc_address = Some("ipc://leaked".into());
        entry.server_id = Some("server-leaked".into());
        entry.server_instance_id = Some("inst-leaked".into());
        let info = entry.to_route_info();
        assert!(info.ipc_address.is_none());
        assert!(info.server_id.is_none());
        assert!(info.server_instance_id.is_none());
    }

    #[test]
    fn to_route_info_keeps_ipc_identity_for_local() {
        let entry = local_entry("grid", "relay-a");
        let info = entry.to_route_info();
        assert!(info.ipc_address.is_some());
        assert!(info.server_id.is_some());
        assert!(info.server_instance_id.is_some());
    }

    #[test]
    fn tombstone_blocks_stale_route_announce() {
        let mut rt = RouteTable::new("relay-b".into());
        rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        });

        assert!(!rt.register_route(peer_entry("grid", "relay-a", 1000.0)));
        assert!(rt.list_routes().is_empty());
    }

    #[test]
    fn register_route_rejects_non_finite_timestamp() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");

        assert!(!rt.register_route(peer_entry("grid", "relay-a", f64::NAN)));
        assert!(!rt.register_route(peer_entry("grid", "relay-a", f64::INFINITY)));

        assert!(rt.list_routes().is_empty());
    }

    #[test]
    fn register_route_rejects_invalid_identity_fields_without_mutation() {
        let mut rt = RouteTable::new("relay-a".into());

        let mut bad_crm = peer_entry("grid", "relay-b", 1000.0);
        bad_crm.crm_name = "Grid\nInjected".into();
        assert!(!rt.register_route(bad_crm));
        assert!(rt.list_routes().is_empty());

        let bad_route_name = peer_entry("bad\nroute", "relay-b", 1000.0);
        assert!(!rt.register_route(bad_route_name));
        assert!(rt.list_routes().is_empty());

        let mut peer_with_private_fields = peer_entry("peer-private", "relay-b", 1000.0);
        peer_with_private_fields.server_id = Some("server-leak".into());
        peer_with_private_fields.server_instance_id = Some("instance-leak".into());
        peer_with_private_fields.ipc_address = Some("ipc://leaked".into());
        assert!(!rt.register_route(peer_with_private_fields));
        assert!(rt.list_routes().is_empty());

        let local_wrong_relay = local_entry("local-wrong-relay", "relay-b");
        assert!(!rt.register_route(local_wrong_relay));
        assert!(rt.list_routes().is_empty());

        let mut local_bad_server_id = local_entry("local-bad-server", "relay-a");
        local_bad_server_id.server_id = Some("s".repeat(MAX_WIRE_TEXT_BYTES + 1));
        assert!(!rt.register_route(local_bad_server_id));
        assert!(rt.list_routes().is_empty());

        let mut local_bad_instance = local_entry("local-bad-instance", "relay-a");
        local_bad_instance.server_instance_id = Some("bad/instance".into());
        assert!(!rt.register_route(local_bad_instance));
        assert!(rt.list_routes().is_empty());

        let mut local_bad_ipc = local_entry("local-bad-ipc", "relay-a");
        local_bad_ipc.ipc_address = Some("ipc://../escape".into());
        assert!(!rt.register_route(local_bad_ipc));
        assert!(rt.list_routes().is_empty());

        let mut bad_relay_url = peer_entry("bad-relay-url", "relay-b", 1000.0);
        bad_relay_url.address = PeerAddress::http("not a url");
        assert!(!rt.register_route(bad_relay_url));
        assert!(rt.list_routes().is_empty());
    }

    #[test]
    fn register_route_rejects_invalid_relay_id_without_mutation() {
        let mut rt = RouteTable::new("relay-a".into());

        let invalid_peer = peer_entry("grid", "bad/relay", 1000.0);

        assert!(!rt.register_route(invalid_peer));
        assert!(rt.list_routes().is_empty());
    }

    #[test]
    fn apply_tombstone_rejects_non_finite_timestamp() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        assert!(rt.register_route(peer_entry("grid", "relay-a", 1000.0)));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: f64::NAN,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn apply_tombstone_rejects_invalid_identity_fields_without_mutation() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        assert!(rt.register_route(peer_entry("grid", "relay-a", 1000.0)));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "bad\nroute".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: " ".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: Some("bad/server".into()),
            observed_at: Instant::now(),
        }));

        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn apply_tombstone_rejects_path_like_relay_id_without_mutation() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        assert!(rt.register_route(peer_entry("grid", "relay-a", 1000.0)));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "bad/relay".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn unregister_route_rejects_non_finite_tombstone_without_removing_route() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        assert!(rt.register_route(peer_entry("grid", "relay-a", 1000.0)));

        let removed = rt.unregister_route_with_tombstone("grid", "relay-a", f64::NAN);

        assert!(removed.is_none());
        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn valid_relay_url_rejects_non_base_urls() {
        assert!(valid_relay_url("http://relay-a:8080"));
        assert!(valid_relay_url("https://relay-a.example/mesh"));

        for url in [
            "not a url",
            "ftp://relay-a:8080",
            "http://relay-a:8080?token=secret",
            "http://relay-a:8080/#fragment",
            "http://user:pass@relay-a:8080",
        ] {
            assert!(!valid_relay_url(url), "{url}");
        }
    }

    #[test]
    fn record_peer_join_rejects_endpoint_ids_that_are_not_curve_points() {
        // Compressed Edwards y = 2 has no corresponding x coordinate.
        let address = PeerAddress {
            http_url: Some("http://peer:8080".into()),
            iroh: Some(IrohPeerAddr {
                endpoint_id: format!("02{}", "00".repeat(31)),
                bridge_url: None,
                direct_addrs: Vec::new(),
            }),
        };
        assert!(address.is_valid());

        let mut table = RouteTable::new("local".into());
        assert!(!table.record_peer_join("peer".into(), address));
        assert!(table.get_peer("peer").is_none());
    }

    #[test]
    fn record_peer_join_rejects_invalid_relay_id_without_peer_mutation() {
        let mut rt = RouteTable::new("relay-a".into());

        assert!(!rt.record_peer_join(
            "bad/relay".into(),
            PeerAddress::http("http://bad-relay:8080")
        ));
        assert!(!rt.has_peer("bad/relay"));
        assert!(rt.list_peers().is_empty());
    }

    #[test]
    fn newer_route_replaces_tombstone() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        });

        assert!(rt.register_route(peer_entry("grid", "relay-a", 2001.0)));
        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn old_tombstone_cannot_delete_newer_route() {
        let mut rt = RouteTable::new("relay-b".into());
        register_alive_peer(&mut rt, "relay-a");
        rt.register_route(peer_entry("grid", "relay-a", 2001.0));

        assert!(!rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        }));

        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn merge_snapshot_updates_known_peer_url() {
        let mut rt = RouteTable::new("relay-b".into());
        rt.register_peer(PeerInfo {
            relay_id: "relay-a".into(),
            address: PeerAddress::http("http://relay-a:8080"),
            route_count: 1,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Alive,
        });

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 2001.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a-new:8080"),
                    route_count: 99,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert_eq!(
            rt.get_peer("relay-a").unwrap().address.display_target(),
            "http://relay-a-new:8080"
        );
        assert_eq!(rt.get_peer("relay-a").unwrap().route_count, 99);
        assert_eq!(
            rt.resolve_matching(&expected_contract("grid"))
                .unwrap()
                .unwrap()
                .relay_url
                .as_deref(),
            Some("http://relay-a-new:8080")
        );
    }

    #[test]
    fn merge_snapshot_keeps_url_for_new_peer() {
        let mut rt = RouteTable::new("relay-b".into());

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 2001.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 99,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert_eq!(
            rt.get_peer("relay-a").unwrap().address.display_target(),
            "http://relay-a:8080"
        );
        assert_eq!(
            rt.resolve_matching(&expected_contract("grid"))
                .unwrap()
                .unwrap()
                .relay_url
                .as_deref(),
            Some("http://relay-a:8080")
        );
    }

    #[test]
    fn monotonic_timestamp_clamps_backwards_steps() {
        let mut rt = RouteTable::new("relay-a".into());
        let first = rt.next_local_timestamp();
        rt.register_route(RouteEntry {
            registered_at: first,
            ..local_entry("grid", "relay-a")
        });

        let (_removed, removed_at) =
            rt.unregister_local_route_if_matches(&rt.local_route("grid").unwrap());
        let updated = rt.register_route(RouteEntry {
            registered_at: removed_at + 1.0,
            ..local_entry("grid", "relay-a")
        });

        assert!(updated);
        assert!(removed_at > first);
        assert!(rt.local_route("grid").unwrap().registered_at > removed_at);
    }

    #[test]
    fn local_register_after_restart_outranks_old_tombstone() {
        let mut rt = RouteTable::new("relay-a".into());
        assert!(rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 10.0,
            server_id: None,
            observed_at: Instant::now(),
        }));

        let registered_at = rt.next_local_timestamp();
        assert!(
            registered_at > 10.0,
            "fresh local events after restart must outrank old peer tombstones",
        );
        assert!(rt.register_route(RouteEntry {
            registered_at,
            ..local_entry("grid", "relay-a")
        }));

        assert!(rt.local_route("grid").is_some());
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn merge_snapshot_applies_tombstone_before_old_route() {
        let mut rt = RouteTable::new("relay-b".into());

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 1000.0)],
                tombstones: vec![RouteTombstone {
                    name: "grid".into(),
                    relay_id: "relay-a".into(),
                    removed_at: 2000.0,
                    server_id: None,
                    observed_at: Instant::now(),
                }],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 0,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert!(rt.list_routes().is_empty());
        assert_eq!(rt.list_tombstones().len(), 1);
    }

    #[test]
    fn merge_snapshot_newer_route_removes_older_tombstone() {
        let mut rt = RouteTable::new("relay-b".into());

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 2001.0)],
                tombstones: vec![RouteTombstone {
                    name: "grid".into(),
                    relay_id: "relay-a".into(),
                    removed_at: 2000.0,
                    server_id: None,
                    observed_at: Instant::now(),
                }],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 1,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert!(matches!(rt.list_routes().as_slice(), [route] if route.name == "grid"));
        assert!(rt.list_tombstones().is_empty());
    }

    #[test]
    fn merge_snapshot_keeps_dead_peer_registration_unavailable() {
        let mut rt = RouteTable::new("relay-c".into());

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 1000.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 1,
                    status: PeerStatus::Dead,
                }],
            },
        )
        .unwrap();

        assert_eq!(rt.list_routes().len(), 1);
        assert!(matches!(
            rt.resolve_matching(&expected_contract("grid")),
            Err(RouteResolutionError::Unavailable(_))
        ));
        assert_eq!(
            rt.get_peer("relay-a").map(|peer| peer.status),
            Some(PeerStatus::Dead)
        );
    }

    #[test]
    fn merge_snapshot_keeps_registration_without_recovering_locally_dead_peer() {
        let mut rt = RouteTable::new("relay-c".into());
        rt.register_peer(PeerInfo {
            relay_id: "relay-a".into(),
            address: PeerAddress::http("http://relay-a:8080"),
            route_count: 0,
            last_heartbeat: Instant::now(),
            status: PeerStatus::Dead,
        });

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 1000.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 1,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert_eq!(rt.list_routes().len(), 1);
        assert!(matches!(
            rt.resolve_matching(&expected_contract("grid")),
            Err(RouteResolutionError::Unavailable(_))
        ));
        assert_eq!(
            rt.get_peer("relay-a").map(|peer| peer.status),
            Some(PeerStatus::Dead)
        );
    }

    #[test]
    fn merge_snapshot_accepts_routes_after_peer_status_recovers() {
        let mut rt = RouteTable::new("relay-c".into());

        merge_full_sync(
            &mut rt,
            FullSync {
                routes: vec![peer_entry("grid", "relay-a", 1000.0)],
                tombstones: vec![],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-a".into(),
                    address: PeerAddress::http("http://relay-a:8080"),
                    route_count: 1,
                    status: PeerStatus::Alive,
                }],
            },
        )
        .unwrap();

        assert_eq!(
            rt.resolve_matching(&expected_contract("grid"))
                .unwrap()
                .iter()
                .count(),
            1
        );
        assert_eq!(
            rt.get_peer("relay-a").map(|peer| peer.status),
            Some(PeerStatus::Alive)
        );
    }

    #[test]
    fn full_sync_rejects_invalid_fields_without_partial_mutation() {
        let cases: [(&str, fn(&mut FullSync)); 7] = [
            ("route name", |sync| {
                sync.routes[0].name = "x".repeat(MAX_WIRE_TEXT_BYTES + 1)
            }),
            ("CRM tag", |sync| {
                sync.routes[0].crm_name = "Grid\0Injected".into()
            }),
            ("second route CRM tag", |sync| {
                let mut invalid = peer_entry("invalid", "relay-c", 2002.0);
                invalid.crm_name = "Grid\0Injected".into();
                sync.routes.push(invalid);
                sync.peers[0].route_count = 2;
            }),
            ("tombstone name", |sync| {
                sync.tombstones[0].name = "x".repeat(MAX_WIRE_TEXT_BYTES + 1)
            }),
            ("empty relay ids", |sync| {
                sync.routes[0].relay_id.clear();
                sync.peers[0].relay_id.clear();
            }),
            ("invalid second peer", |sync| {
                sync.peers.push(PeerSnapshot {
                    relay_id: String::new(),
                    address: PeerAddress::http("http://blank:8080"),
                    route_count: 0,
                    status: PeerStatus::Alive,
                })
            }),
            ("peer URL", |sync| {
                sync.peers[0].address = PeerAddress::http("not a url")
            }),
        ];
        for (case, invalidate) in cases {
            let mut rt = RouteTable::new("relay-b".into());
            register_alive_peer(&mut rt, "relay-a");
            rt.register_route(peer_entry("existing", "relay-a", 1000.0));
            let mut snapshot = FullSync {
                routes: vec![peer_entry("grid", "relay-c", 2001.0)],
                tombstones: vec![RouteTombstone {
                    name: "existing".into(),
                    relay_id: "relay-a".into(),
                    removed_at: 3000.0,
                    server_id: None,
                    observed_at: Instant::now(),
                }],
                peers: vec![PeerSnapshot {
                    relay_id: "relay-c".into(),
                    address: PeerAddress::http("http://relay-c:8080"),
                    route_count: 1,
                    status: PeerStatus::Alive,
                }],
            };
            invalidate(&mut snapshot);
            assert!(merge_full_sync(&mut rt, snapshot).is_err(), "{case}");
            assert!(
                matches!(rt.list_routes().as_slice(), [route] if route.name == "existing"),
                "{case}"
            );
            assert!(rt.list_tombstones().is_empty(), "{case}");
            assert!(rt.get_peer("relay-c").is_none(), "{case}");
        }
    }

    #[test]
    fn tombstone_gc_removes_expired_negative_state() {
        let mut rt = RouteTable::new("relay-b".into());
        rt.apply_tombstone(RouteTombstone {
            name: "grid".into(),
            relay_id: "relay-a".into(),
            removed_at: 2000.0,
            server_id: None,
            observed_at: Instant::now(),
        });

        let removed = rt.gc_tombstones(Duration::from_secs(0));
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].tombstone.name, "grid");
        assert_eq!(removed[0].tombstone.relay_id, "relay-a");
        assert_eq!(removed[0].tombstone.server_id, None);
        assert_eq!(removed[0].reason, TombstoneGcReason::RetentionExpired);
        assert!(rt.list_tombstones().is_empty());
    }
}
