//! Join is asymmetric: the reply carries the receiver's snapshot. Pull the
//! joining relay's authoritative registrations and withdrawals separately.
use std::{collections::HashSet, sync::Arc};

use futures::{StreamExt, stream::FuturesUnordered};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{MeshPeerAddress, PeerAddress, PeerSender, PeerStatus, RelayState, exchange_digest};

#[derive(Default)]
pub(crate) struct JoinSync {
    pending: Mutex<HashSet<String>>,
    wake: Notify,
    outgoing: Mutex<Vec<OutgoingJoin>>,
}

struct OutgoingJoin {
    relay_id: Option<String>,
    endpoint: Option<iroh::EndpointId>,
    done: CancellationToken,
}

impl JoinSync {
    // A reverse digest can arrive before we have even read the join response.
    // Publish that pending membership until the snapshot/peer update commits.
    // A failed or cancelled join releases waiters to the normal sender checks.
    pub(super) fn begin(&self, address: &PeerAddress, relay_id: Option<&str>) -> DropGuard {
        let done = CancellationToken::new();
        let mut outgoing = self.outgoing.lock();
        outgoing.retain(|join| !join.done.is_cancelled());
        outgoing.push(OutgoingJoin {
            relay_id: relay_id.map(str::to_owned),
            endpoint: address.endpoint_id(),
            done: done.clone(),
        });
        done.drop_guard()
    }

    pub(crate) async fn wait_for_join(&self, sender: PeerSender<'_>) {
        loop {
            let pending = self
                .outgoing
                .lock()
                .iter()
                .find(|join| {
                    !join.done.is_cancelled()
                        && join.endpoint == sender.endpoint_id
                        && join
                            .relay_id
                            .as_deref()
                            .is_none_or(|id| id == sender.relay_id)
                })
                .map(|join| join.done.clone());
            let Some(done) = pending else {
                return;
            };
            done.cancelled().await;
        }
    }

    pub(crate) fn request(&self, relay_id: String) {
        if self.pending.lock().insert(relay_id) {
            self.wake.notify_one();
        }
    }

    pub(super) async fn run(state: Arc<RelayState>, cancel: CancellationToken) {
        // Dropping this set on shutdown cancels every control request. No
        // detached task owns RelayState or can enqueue a follow-up after stop.
        let sync = &state.join_sync;
        let mut active = HashSet::new();
        let mut pulls = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                Some(id) = pulls.next(), if !pulls.is_empty() => {
                    active.remove(&id);
                }
                _ = sync.wake.notified() => {}
            }
            // Leave a single pending entry for each relay already in flight.
            for id in sync
                .pending
                .lock()
                .extract_if(|id| active.insert(id.clone()))
            {
                pulls.push(pull(&state, id));
            }
        }
    }
}

async fn pull(state: &RelayState, id: String) -> String {
    // A reset may have to wait for an old data request. Neither the digest
    // nor its control timeout should start while that connection drains.
    if let Some(mesh) = state.peer_client().iroh()
        && let Some(endpoint) = state.with_route_table(|table| {
            table
                .get_peer(&id)
                .filter(|peer| peer.status == PeerStatus::Alive)
                .and_then(|peer| peer.address.endpoint_id())
        })
    {
        mesh.wait_for_join_reset(endpoint).await;
    }
    let address = state.with_route_table(|table| {
        table
            .get_peer(&id)
            .filter(|p| p.status == PeerStatus::Alive)
            .map(|p| p.address.clone())
    });
    if let Some(address) = address {
        exchange_digest(state, &id, &address).await;
    }
    id
}
