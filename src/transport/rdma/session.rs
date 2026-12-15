//! Persistent per-(peer, rail, qp_index) RC QP pool and remote slab rkey cache.
//!
//! Enables 0-RTT one-sided RDMA transfers in `PersistentSlab` mode once a QP
//! and remote region `rkey` are cached, with strict per-peer and per-QP
//! isolation on failure or peer retirement.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use orbit_rdma::MemberId;

use super::worker::LaneHandle;
use crate::runtime::segment_manager::PeerKey;
use crate::{Error, Result};

/// Identity of one persistent RC QP between a local NIC and a remote peer NIC.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct QpKey {
    pub(super) peer: PeerKey,
    pub(super) local_nic: usize,
    pub(super) remote_nic: usize,
    pub(super) qp_index: usize,
}

/// Identity of one cached remote slab MR on a peer NIC.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct SlabKey {
    pub(super) peer: PeerKey,
    pub(super) region_id: u64,
    pub(super) remote_nic: usize,
}

/// Cached connected `Rts` QP handle owned by one lock-free progress lane.
#[derive(Clone)]
pub(super) struct CachedQp {
    pub(super) lane: Arc<LaneHandle>,
    pub(super) member: MemberId,
}

/// Cached static remote slab `(rkey, base_addr, len)` for 0-RTT one-sided RDMA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RemoteSlab {
    pub(super) rkey: u32,
    pub(super) base_addr: u64,
    pub(super) len: u64,
}

impl RemoteSlab {
    /// Validate `[offset, offset + len)` within this slab and return `(remote_addr, rkey)`.
    #[inline]
    pub(super) fn resolve(&self, offset: usize, len: usize) -> Result<(u64, u32)> {
        let end = (offset as u64)
            .checked_add(len as u64)
            .ok_or(Error::InvalidRange)?;
        if len == 0 || end > self.len {
            return Err(Error::InvalidRange);
        }
        let addr = self
            .base_addr
            .checked_add(offset as u64)
            .ok_or(Error::InvalidRange)?;
        Ok((addr, self.rkey))
    }
}

/// Read-mostly cache of live RC QPs and peer slab rkeys.
#[derive(Default)]
pub(super) struct SessionPool {
    qps: RwLock<HashMap<QpKey, CachedQp>>,
    slabs: RwLock<HashMap<SlabKey, RemoteSlab>>,
    /// Source-side server QPs indexed by `(requester_key, local_nic, qp_index)`.
    server_qps: RwLock<HashMap<(u64, usize, usize), CachedQp>>,
}

impl SessionPool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn get_qp(&self, key: QpKey) -> Result<Option<CachedQp>> {
        let map = self
            .qps
            .read()
            .map_err(|_| Error::Internal("RDMA QP pool lock poisoned"))?;
        Ok(map.get(&key).cloned())
    }

    pub(super) fn get_slab(&self, key: SlabKey) -> Result<Option<RemoteSlab>> {
        let map = self
            .slabs
            .read()
            .map_err(|_| Error::Internal("RDMA slab cache lock poisoned"))?;
        Ok(map.get(&key).cloned())
    }

    pub(super) fn insert_qp(&self, key: QpKey, qp: CachedQp) -> Result<()> {
        let previous = {
            let mut map = self
                .qps
                .write()
                .map_err(|_| Error::Internal("RDMA QP pool lock poisoned"))?;
            map.insert(key, qp)
        };
        if let Some(old) = previous {
            let _ = old.lane.close_qp(old.member);
        }
        Ok(())
    }

    pub(super) fn insert_slab(&self, key: SlabKey, slab: RemoteSlab) -> Result<()> {
        let mut map = self
            .slabs
            .write()
            .map_err(|_| Error::Internal("RDMA slab cache lock poisoned"))?;
        map.insert(key, slab);
        Ok(())
    }

    pub(super) fn insert_server_qp(
        &self,
        peer_tag: u64,
        local_nic: usize,
        qp_index: usize,
        qp: CachedQp,
    ) -> Result<()> {
        let previous = {
            let mut map = self
                .server_qps
                .write()
                .map_err(|_| Error::Internal("RDMA server QP pool lock poisoned"))?;
            map.insert((peer_tag, local_nic, qp_index), qp)
        };
        if let Some(old) = previous {
            let _ = old.lane.close_qp(old.member);
        }
        Ok(())
    }

    /// Quarantine and close ONLY one failed QP without affecting any sibling QP or peer.
    pub(super) fn invalidate_qp(&self, key: QpKey) {
        let removed = self.qps.write().ok().and_then(|mut map| map.remove(&key));
        if let Some(qp) = removed {
            let _ = qp.lane.close_qp(qp.member);
        }
    }

    /// Evict and close all QPs and cached remote slabs belonging to a retired peer.
    pub(super) fn close_peer(&self, peer: PeerKey) -> Result<()> {
        let to_close: Vec<CachedQp> = {
            let mut map = self
                .qps
                .write()
                .map_err(|_| Error::Internal("RDMA QP pool lock poisoned"))?;
            let keys: Vec<QpKey> = map.keys().copied().filter(|k| k.peer == peer).collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        if let Ok(mut slabs) = self.slabs.write() {
            slabs.retain(|k, _| k.peer != peer);
        }
        let mut first_err = None;
        for qp in to_close {
            if let Err(err) = qp.lane.close_qp(qp.member) {
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Drain and close every requester and server QP during engine shutdown.
    pub(super) fn close_all(&self) -> Result<()> {
        let mut all = Vec::new();
        if let Ok(mut qps) = self.qps.write() {
            all.extend(qps.drain().map(|(_, v)| v));
        }
        if let Ok(mut server) = self.server_qps.write() {
            all.extend(server.drain().map(|(_, v)| v));
        }
        if let Ok(mut slabs) = self.slabs.write() {
            slabs.clear();
        }
        let mut first_err = None;
        for qp in all {
            if let Err(err) = qp.lane.close_qp(qp.member) {
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    pub(super) fn active_qp_count(&self) -> usize {
        let req = self.qps.read().map_or(0, |m| m.len());
        let srv = self.server_qps.read().map_or(0, |m| m.len());
        req + srv
    }
}
