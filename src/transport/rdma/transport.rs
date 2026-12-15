//! SOTA RDMA transport built directly on `orbit_rdma::core`.
//!
//! - Default **0-RTT Persistent Slab MR** (`RdmaSecurityMode::PersistentSlab`):
//!   registers each host or NVIDIA CUDA MR once per active RNIC with static
//!   remote keys; once a QP and remote slab rkey are cached, transfers run
//!   one-sided RDMA READ/WRITE with zero TCP round-trips.
//! - Optional **StrictWindow** (`RdmaSecurityMode::StrictWindow`): binds a
//!   single-use Type-2B `MemoryWindow` per transfer and invalidates on drain.
//! - **Lock-free per-lane Progress Workers**: each lane owns its
//!   `orbit_rdma::CqGroup` exclusively on one thread and coalesces consecutive
//!   posts into a single `post_send` doorbell.
//! - **Per-Peer / Per-Rail Fault Isolation**: failures quarantine only the
//!   affected QP and update `RailMonitor` without poisoning unrelated peers.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orbit_rdma::{RemoteAccess, RemoteAddr, Sge};

use super::{
    NicLoadStats, RdmaConfig, RdmaCudaMemory, RdmaHostMemory, RdmaSecurityMode, RdmaStats,
    device::{DeviceState, NicContext},
    map_rdma_error,
    mr_pool::MrPool,
    protocol::{
        ConnectReply, ConnectRequest, FRAME_ACK, FRAME_DONE, MODE_PERSISTENT_SLAB,
        MODE_STRICT_WINDOW, REPLY_OK, read_tag, write_tag,
    },
    session::{CachedQp, QpKey, RemoteSlab, SessionPool, SlabKey},
    slice::plan_rdma_slices,
    worker::{BindWindowSpec, LaneHandle, OpCompletion, PostSpec},
};
use crate::engine::{PreparedTransfer, remaining};
use crate::runtime::control_plane::{ControlChannel, Operation, Request};
use crate::runtime::segment_manager::PeerKey;
use crate::runtime::topology::Topology;
use crate::runtime::transport_selector::{SelectionResult, qp_pools::QpLayout};
use crate::{
    Error, MemoryLocation, RegisteredMemory, RemoteEffect, RemoteSegment, Result, SourceEpoch,
    TransferOp,
};

struct ActiveRuntime {
    state: DeviceState,
    /// `[device_id][lane_idx]` lock-free progress workers owning `CqGroup`s.
    lanes: Vec<Vec<Arc<LaneHandle>>>,
    next_lane: AtomicUsize,
}

impl ActiveRuntime {
    fn initialize(config: &RdmaConfig, usage: &Arc<Mutex<RdmaStats>>) -> Result<Self> {
        let state = DeviceState::initialize(config, usage)?;
        let cq_depth = u32::try_from(config.max_cqes).unwrap_or(1024);
        let mut lanes = Vec::with_capacity(state.devices.len());
        for (dev_idx, nic) in state.devices.iter().enumerate() {
            let mut dev_lanes = Vec::with_capacity(config.num_lanes);
            for lane_idx in 0..config.num_lanes {
                let global_id = dev_idx * config.num_lanes + lane_idx;
                dev_lanes.push(LaneHandle::spawn(
                    nic.pd.clone(),
                    cq_depth,
                    config.progress_mode,
                    global_id,
                )?);
            }
            lanes.push(dev_lanes);
        }
        Ok(Self {
            state,
            lanes,
            next_lane: AtomicUsize::new(0),
        })
    }

    fn pick_lane(&self, device_id: usize, qp_index: usize) -> Result<Arc<LaneHandle>> {
        let dev_lanes = self
            .lanes
            .get(device_id)
            .ok_or(Error::Unavailable("RDMA device index out of bounds"))?;
        if dev_lanes.is_empty() {
            return Err(Error::Unavailable("no RDMA progress lanes"));
        }
        let idx = if qp_index < dev_lanes.len() {
            qp_index
        } else {
            self.next_lane.fetch_add(1, Ordering::Relaxed) % dev_lanes.len()
        };
        Ok(Arc::clone(&dev_lanes[idx]))
    }

    fn shutdown(&self) -> Result<()> {
        let mut first_err = None;
        for dev_lanes in &self.lanes {
            for lane in dev_lanes {
                if let Err(err) = lane.shutdown() {
                    first_err.get_or_insert(err);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

/// Core RDMA transport owner shared across requester and source paths.
pub(crate) struct RdmaTransport {
    #[cfg(feature = "cuda")]
    _proxy: Arc<crate::runtime::proxy_manager::ProxyManager>,
    pub(crate) qp_layout: Option<Arc<QpLayout>>,
    pub(crate) registrations: Arc<MrPool>,
    config: RdmaConfig,
    usage: Arc<Mutex<RdmaStats>>,
    runtime: Mutex<Option<Arc<ActiveRuntime>>>,
    sessions: SessionPool,
    closed: AtomicBool,
}

impl RdmaTransport {
    pub(crate) fn new(
        config: RdmaConfig,
        qp_layout: Option<Arc<QpLayout>>,
        #[cfg(feature = "cuda")] proxy: Arc<crate::runtime::proxy_manager::ProxyManager>,
    ) -> Result<Arc<Self>> {
        config.validate()?;
        if let Err(orbit_rdma::Error::Load(_)) = orbit_rdma::inventory::device_nodes() {
            return Err(Error::Unavailable("libibverbs.so.1 is unavailable"));
        }
        Ok(Arc::new(Self {
            #[cfg(feature = "cuda")]
            _proxy: proxy,
            qp_layout,
            registrations: Arc::new(MrPool::new()),
            config,
            usage: Arc::default(),
            runtime: Mutex::new(None),
            sessions: SessionPool::new(),
            closed: AtomicBool::new(false),
        }))
    }

    fn ensure_runtime(&self) -> Result<Arc<ActiveRuntime>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::SourceClosed);
        }
        let mut guard = self
            .runtime
            .lock()
            .map_err(|_| Error::Internal("RDMA runtime lock poisoned"))?;
        if let Some(rt) = guard.as_ref() {
            return Ok(Arc::clone(rt));
        }
        let rt = Arc::new(ActiveRuntime::initialize(&self.config, &self.usage)?);
        *guard = Some(Arc::clone(&rt));
        Ok(rt)
    }

    fn loaded_runtime(&self) -> Result<Option<Arc<ActiveRuntime>>> {
        let guard = self
            .runtime
            .lock()
            .map_err(|_| Error::Internal("RDMA runtime lock poisoned"))?;
        Ok(guard.clone())
    }

    pub(crate) fn direct(&self, memory: &RegisteredMemory) -> bool {
        if memory.is_cuda() {
            self.config.cuda_memory == RdmaCudaMemory::Direct
        } else {
            self.config.host_memory == RdmaHostMemory::Direct
        }
    }

    pub(crate) fn direct_gpu_ranges(&self) -> bool {
        self.config.cuda_memory == RdmaCudaMemory::Direct
    }

    pub(crate) fn check_ready(&self) -> Result<()> {
        let _ = self.ensure_runtime()?;
        Ok(())
    }

    pub(crate) fn policy_devices(&self) -> Result<Vec<String>> {
        match self.ensure_runtime() {
            Ok(rt) => Ok(rt
                .state
                .topology
                .nic_list
                .iter()
                .map(|nic| nic.name.clone())
                .collect()),
            Err(Error::Unavailable(_)) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn check_policy_paths(
        &self,
        location: Option<MemoryLocation>,
        selection: &SelectionResult,
    ) -> Result<()> {
        let Some(rt) = self.loaded_runtime()? else {
            return Ok(());
        };
        let mask = self.config.device_mask
            & selection.device_mask
            & location.map_or(u64::MAX, |loc| rt.state.selector.priority(loc).eligible);
        if mask == 0 {
            return Err(selection.rejected("no eligible RDMA NIC for policy mask"));
        }
        Ok(())
    }

    pub(crate) fn topology(&self) -> Result<Option<Topology>> {
        Ok(self.loaded_runtime()?.map(|rt| rt.state.topology.clone()))
    }

    pub(crate) fn nic_load_stats(&self) -> Result<Vec<NicLoadStats>> {
        let Some(rt) = self.loaded_runtime()? else {
            return Ok(Vec::new());
        };
        let mut stats = rt.state.selector.stats();
        rt.state.rails.nic_snapshot(&mut stats);
        Ok(stats)
    }

    pub(crate) fn admission_bandwidth(&self, mask: u64) -> f64 {
        let Ok(Some(rt)) = self.loaded_runtime() else {
            return 0.0;
        };
        rt.state
            .selector
            .admission_bandwidth(mask & self.config.device_mask)
    }

    #[cfg(feature = "metrics")]
    pub(crate) fn quota_totals(&self) -> (u64, u64) {
        let Ok(Some(rt)) = self.loaded_runtime() else {
            return (0, 0);
        };
        rt.state.selector.quota_totals()
    }

    #[cfg(feature = "metrics")]
    pub(crate) fn rail_health_stats(&self) -> RdmaStats {
        let Ok(Some(rt)) = self.loaded_runtime() else {
            return RdmaStats::default();
        };
        let mut stats = RdmaStats::default();
        rt.state.rails.snapshot(&mut stats);
        stats
    }

    pub(crate) fn stats(&self) -> Result<RdmaStats> {
        let mut snapshot = *self
            .usage
            .lock()
            .map_err(|_| Error::Internal("RDMA stats lock poisoned"))?;
        snapshot.active_endpoints = self.sessions.active_qp_count();
        if let Some(rt) = self.loaded_runtime()? {
            rt.state.rails.snapshot(&mut snapshot);
        }
        Ok(snapshot)
    }

    pub(crate) fn wake_cancel(&self) {
        // Cancellation flags are observed directly by `OpCompletion::wait`.
    }

    pub(crate) fn register_memory(
        &self,
        memory: &[RegisteredMemory],
        _deadline: Instant,
    ) -> Result<()> {
        if memory.is_empty() {
            return Ok(());
        }
        let needs_direct = memory.iter().any(|m| self.direct(m));
        if !needs_direct {
            return Ok(());
        }
        let rt = match self.ensure_runtime() {
            Ok(rt) => rt,
            Err(Error::Unavailable(_)) if !memory.iter().any(|m| m.is_cuda()) => return Ok(()),
            Err(err) => return Err(err),
        };
        for region in memory {
            if self.direct(region) {
                self.registrations.register_one(
                    &rt.state.devices,
                    region,
                    &self.config,
                    &self.usage,
                )?;
            }
        }
        Ok(())
    }

    fn ensure_local_mr(
        &self,
        rt: &ActiveRuntime,
        memory: &RegisteredMemory,
        device_id: usize,
    ) -> Result<(Arc<Vec<super::mr_pool::LocalMr>>, u32, u32, u64)> {
        if self.registrations.get(memory.id())?.is_none() {
            self.registrations.register_one(
                &rt.state.devices,
                memory,
                &self.config,
                &self.usage,
            )?;
        }
        let mrs = self
            .registrations
            .get(memory.id())?
            .ok_or(Error::RegionNotFound)?;
        let entry = mrs
            .iter()
            .find(|m| m.device_id == device_id)
            .ok_or(Error::RegionNotFound)?;
        Ok((Arc::clone(&mrs), entry.lkey, entry.rkey, entry.addr))
    }

    fn qp_index_for(&self, selection: &SelectionResult, slice_idx: usize) -> usize {
        if let Some(layout) = &self.qp_layout {
            let range = selection.qp_pool.unwrap_or_else(|| layout.range(None));
            range.index(slice_idx as i32)
        } else {
            slice_idx % self.config.num_lanes.max(1)
        }
    }

    fn wire_mode(&self) -> u8 {
        match self.config.security_mode {
            RdmaSecurityMode::PersistentSlab => MODE_PERSISTENT_SLAB,
            RdmaSecurityMode::StrictWindow => MODE_STRICT_WINDOW,
        }
    }

    /// Execute one requester RDMA READ or WRITE (multi-rail sliced, 0-RTT when warm).
    pub(crate) fn transfer(
        &self,
        operation: TransferOp,
        peer: &RemoteSegment,
        request: &PreparedTransfer,
        epoch: SourceEpoch,
        deadline: Instant,
        posted: &mut bool,
    ) -> std::result::Result<(), (Error, RemoteEffect)> {
        let rt = self.ensure_runtime().map_err(|e| (e, RemoteEffect::None))?;
        remaining(deadline).map_err(|e| (e, RemoteEffect::None))?;

        let (block, count) = plan_rdma_slices(
            request.length,
            self.config.block_size,
            self.config.max_send_wr,
        )
        .map_err(|e| (e, RemoteEffect::None))?;

        let local_loc = request
            .local
            .location()
            .map_err(|e| (e, RemoteEffect::None))?
            .location;
        let device_mask = self.config.device_mask
            & request.selection.device_mask
            & rt.state.selector.priority(local_loc).eligible;
        if device_mask == 0 {
            return Err((
                Error::Unavailable("no eligible local RDMA NIC"),
                RemoteEffect::None,
            ));
        }

        let allocation = rt
            .state
            .selector
            .allocate(request.length, block, count, local_loc, device_mask)
            .map_err(|e| (e, RemoteEffect::None))?;

        let peer_key = PeerKey {
            endpoint: peer.endpoint(),
            epoch: peer.source_epoch(),
        };
        let mut inflight = Vec::with_capacity(count);

        for (slice_idx, dev_lease) in allocation.enumerate() {
            remaining(deadline).map_err(|e| (e, RemoteEffect::None))?;
            let slice_off = slice_idx * block;
            let slice_len = dev_lease.length();
            let local_nic = dev_lease.device_id();
            let remote_nic = local_nic;
            let qp_index = self.qp_index_for(&request.selection, slice_idx);
            let qp_key = QpKey {
                peer: peer_key,
                local_nic,
                remote_nic,
                qp_index,
            };
            let slab_key = SlabKey {
                peer: peer_key,
                region_id: request.remote.id(),
                remote_nic,
            };

            let (mrs, lkey, _rkey, _base) = self
                .ensure_local_mr(&rt, &request.local, local_nic)
                .map_err(|e| (e, RemoteEffect::None))?;

            let lease = if operation == TransferOp::Write {
                request
                    .local
                    .dma_read_lease(request.local_offset + slice_off, slice_len)
            } else {
                request
                    .local
                    .dma_lease(request.local_offset + slice_off, slice_len)
            }
            .map_err(|e| (e, RemoteEffect::None))?;

            let local_sge = Sge::new(
                lease.address().as_ptr() as usize as u64,
                u32::try_from(slice_len).map_err(|_| (Error::InvalidRange, RemoteEffect::None))?,
                lkey,
            );

            // 0-RTT fast path: warm QP + cached remote slab rkey -> ZERO TCP round-trips!
            let (cached_qp, remote_addr, strict_channel) =
                if self.config.security_mode == RdmaSecurityMode::PersistentSlab {
                    let warm_qp = self
                        .sessions
                        .get_qp(qp_key)
                        .map_err(|e| (e, RemoteEffect::None))?;
                    let warm_slab = self
                        .sessions
                        .get_slab(slab_key)
                        .map_err(|e| (e, RemoteEffect::None))?;
                    if let (Some(qp), Some(slab)) = (warm_qp, warm_slab) {
                        let (addr, rkey) = slab
                            .resolve(request.remote_offset + slice_off, slice_len)
                            .map_err(|e| (e, RemoteEffect::None))?;
                        (qp, RemoteAddr::new(addr, rkey), None)
                    } else {
                        self.handshake_requester(
                            &rt, operation, peer, request, epoch, slice_off, slice_len, qp_key,
                            slab_key, deadline,
                        )
                        .map_err(|e| (e, RemoteEffect::None))?
                    }
                } else {
                    self.handshake_requester(
                        &rt, operation, peer, request, epoch, slice_off, slice_len, qp_key,
                        slab_key, deadline,
                    )
                    .map_err(|e| (e, RemoteEffect::None))?
                };

            let completion = OpCompletion::new();
            cached_qp
                .lane
                .post_rdma(PostSpec {
                    member: cached_qp.member,
                    op: operation,
                    local: local_sge,
                    remote: remote_addr,
                    lease: Some(lease),
                    mr: mrs,
                    completion: Arc::clone(&completion),
                })
                .map_err(|e| {
                    self.sessions.invalidate_qp(qp_key);
                    (e, RemoteEffect::None)
                })?;
            *posted = true;
            inflight.push((qp_key, dev_lease, completion, strict_channel));
        }

        let cancel_flag = request.rdma_cancel.as_deref();
        let mut first_err: Option<(Error, RemoteEffect)> = None;
        for (qp_key, dev_lease, completion, strict_channel) in inflight {
            match completion.wait(deadline, cancel_flag) {
                Ok(_) => {
                    if let Some(mut channel) = strict_channel {
                        let _ = write_tag(&mut channel, FRAME_DONE);
                        let _ = read_tag(&mut channel, FRAME_ACK);
                    }
                    drop(dev_lease);
                }
                Err((err, effect)) => {
                    // Per-QP fault isolation: quarantine ONLY this failed QP, never whole transport!
                    self.sessions.invalidate_qp(qp_key);
                    drop(dev_lease);
                    if first_err.is_none() {
                        first_err = Some((err, effect));
                    }
                }
            }
        }

        match first_err {
            None => Ok(()),
            Some(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handshake_requester(
        &self,
        rt: &ActiveRuntime,
        operation: TransferOp,
        peer: &RemoteSegment,
        request: &PreparedTransfer,
        _epoch: SourceEpoch,
        slice_off: usize,
        slice_len: usize,
        qp_key: QpKey,
        slab_key: SlabKey,
        deadline: Instant,
    ) -> Result<(CachedQp, RemoteAddr, Option<ControlChannel<'static>>)> {
        let nic = rt
            .state
            .devices
            .get(qp_key.local_nic)
            .ok_or(Error::Unavailable("local RDMA NIC index invalid"))?;
        let lane = rt.pick_lane(qp_key.local_nic, qp_key.qp_index)?;

        let existing_qp = self.sessions.get_qp(qp_key)?;
        let (member, local_params, reuse_qp) = if let Some(cached) = &existing_qp {
            let dummy_params = orbit_rdma::ConnectionParams {
                qpn: cached.member.qpn(),
                psn: 0,
                link: nic.port.link,
                lid: nic.port.lid,
                gid: nic.port.gid,
                mtu: nic.port.mtu,
                initiator_depth: nic.read_depths.initiator,
                responder_depth: nic.read_depths.responder,
            };
            (cached.member, dummy_params, true)
        } else {
            let (member, params, _caps) = lane.create_qp(
                self.config.max_send_wr as u32,
                16,
                nic.read_depths.initiator,
                self.config.signal_interval as u32,
            )?;
            (member, params, false)
        };

        let mut channel = ControlChannel::connect(peer.endpoint(), deadline)?;
        let control_op = match operation {
            TransferOp::Read => Operation::RdmaRead,
            TransferOp::Write => Operation::RdmaWrite,
        };
        let wire_req = Request {
            operation: control_op,
            epoch: peer.source_epoch(),
            region: request.remote.id(),
            offset: (request.remote_offset + slice_off) as u64,
            length: slice_len as u64,
        };
        channel.write_all(&wire_req.encode())?;
        let connect_req = ConnectRequest {
            security_mode: self.wire_mode(),
            local_nic: qp_key.local_nic as u8,
            remote_nic: qp_key.remote_nic as u8,
            qp_index: qp_key.qp_index as u8,
            reuse_qp,
            params: local_params,
        };
        connect_req.write(&mut channel)?;

        let reply = ConnectReply::read(&mut channel)?;
        if reply.status != REPLY_OK {
            if !reuse_qp {
                let _ = lane.close_qp(member);
            }
            return Err(Error::Unavailable("peer rejected RDMA connect handshake"));
        }

        let cached_qp = if let Some(cached) = existing_qp {
            cached
        } else {
            if let Err(err) = lane.connect_qp(member, reply.params) {
                let _ = lane.close_qp(member);
                return Err(err);
            }
            let cached = CachedQp { lane, member };
            self.sessions.insert_qp(qp_key, cached.clone())?;
            cached
        };

        let strict_channel = if self.config.security_mode == RdmaSecurityMode::PersistentSlab {
            self.sessions.insert_slab(
                slab_key,
                RemoteSlab {
                    rkey: reply.rkey,
                    base_addr: reply.region_base,
                    len: reply.region_len,
                },
            )?;
            None
        } else {
            Some(channel)
        };

        Ok((
            cached_qp,
            RemoteAddr::new(reply.remote_addr, reply.rkey),
            strict_channel,
        ))
    }

    /// Serve an inbound RDMA connect / key-exchange request on the source control channel.
    pub(crate) fn serve(
        &self,
        io: &mut ControlChannel<'_>,
        _epoch: SourceEpoch,
        request: &Request,
        memory: &RegisteredMemory,
    ) -> Result<()> {
        let rt = self.ensure_runtime()?;
        let connect_req = ConnectRequest::read(io)?;

        let local_nic = (connect_req.remote_nic as usize).min(rt.state.devices.len() - 1);
        let nic: &Arc<NicContext> = &rt.state.devices[local_nic];
        let lane = rt.pick_lane(local_nic, connect_req.qp_index as usize)?;

        let (mrs, _lkey, slab_rkey, base_addr) = self.ensure_local_mr(&rt, memory, local_nic)?;
        let offset = usize::try_from(request.offset).map_err(|_| Error::InvalidRange)?;
        let length = usize::try_from(request.length).map_err(|_| Error::InvalidRange)?;
        crate::memory::checked_range(offset, length, memory.len())?;

        let (member, local_params) = if connect_req.reuse_qp {
            let params = orbit_rdma::ConnectionParams {
                qpn: connect_req.params.qpn,
                psn: 0,
                link: nic.port.link,
                lid: nic.port.lid,
                gid: nic.port.gid,
                mtu: nic.port.mtu,
                initiator_depth: nic.read_depths.initiator,
                responder_depth: nic.read_depths.responder,
            };
            (None, params)
        } else {
            let (member, params, _caps) = lane.create_qp(
                self.config.max_send_wr as u32,
                16,
                nic.read_depths.initiator,
                self.config.signal_interval as u32,
            )?;
            if let Err(err) = lane.connect_qp(member, connect_req.params) {
                let _ = lane.close_qp(member);
                return Err(err);
            }
            let peer_tag =
                u64::from(connect_req.params.qpn) ^ (u64::from(connect_req.local_nic) << 32);
            self.sessions.insert_server_qp(
                peer_tag,
                local_nic,
                connect_req.qp_index as usize,
                CachedQp {
                    lane: Arc::clone(&lane),
                    member,
                },
            )?;
            (Some(member), params)
        };

        if connect_req.security_mode == MODE_STRICT_WINDOW {
            let member = member.ok_or(Error::Unavailable(
                "StrictWindow mode requires a bound source QP",
            ))?;
            let window = Arc::new(nic.pd.allocate_window().map_err(map_rdma_error)?);
            let mw_rkey = window.rkey();
            let access = match request.operation {
                Operation::RdmaRead | Operation::RdmaReadSlices => RemoteAccess::Read,
                _ => RemoteAccess::Write,
            };
            let bind_done = lane.bind_window(BindWindowSpec {
                member,
                window: Arc::clone(&window),
                mrs,
                device_id: local_nic,
                offset,
                len: length,
                access,
            })?;
            bind_done
                .wait(Instant::now() + Duration::from_secs(10), None)
                .map_err(|(e, _)| e)?;

            let reply = ConnectReply {
                status: REPLY_OK,
                remote_nic: local_nic as u8,
                params: local_params,
                rkey: mw_rkey,
                remote_addr: base_addr + offset as u64,
                region_base: base_addr,
                region_len: memory.len() as u64,
            };
            reply.write(io)?;

            // Wait for requester DONE, then invalidate the single-use MW before returning ACK.
            let _ = read_tag(io, FRAME_DONE);
            let inv_done = lane.invalidate_window(member, mw_rkey, window)?;
            let _ = inv_done.wait(Instant::now() + Duration::from_secs(10), None);
            let _ = write_tag(io, FRAME_ACK);
            return Ok(());
        }

        // Default 0-RTT PersistentSlab mode: advertise static slab rkey and return immediately.
        let reply = ConnectReply {
            status: REPLY_OK,
            remote_nic: local_nic as u8,
            params: local_params,
            rkey: slab_rkey,
            remote_addr: base_addr + offset as u64,
            region_base: base_addr,
            region_len: memory.len() as u64,
        };
        reply.write(io)?;
        Ok(())
    }

    pub(crate) fn close_peer(&self, peer: PeerKey, _deadline: Instant) -> Result<()> {
        self.sessions.close_peer(peer)
    }

    pub(crate) fn close(&self, _deadline: Instant) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        let mut first_err = None;
        if let Err(err) = self.sessions.close_all() {
            first_err.get_or_insert(err);
        }
        if let Err(err) = self.registrations.close_all() {
            first_err.get_or_insert(err);
        }
        let runtime = self
            .runtime
            .lock()
            .map_err(|_| Error::Internal("RDMA runtime lock poisoned"))?
            .take();
        if let Some(rt) = runtime {
            if let Err(err) = rt.shutdown() {
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn staging_concurrency(&self, _length: usize) -> usize {
        self.config.num_lanes.clamp(1, 16)
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn prepare_source(
        &self,
        io: &mut ControlChannel<'_>,
        epoch: SourceEpoch,
        request: &Request,
        memory: &RegisteredMemory,
        _width: usize,
    ) -> Result<Option<RdmaTransfer>> {
        self.serve(io, epoch, request, memory)?;
        Ok(Some(RdmaTransfer {
            completion: None,
            is_source: true,
        }))
    }
}

/// Non-blocking RDMA setup state for CUDA remote-staging pipelines.
#[cfg(feature = "cuda")]
pub(crate) struct RdmaSetup {
    operation: TransferOp,
    peer_key: PeerKey,
    peer_epoch: SourceEpoch,
    local: RegisteredMemory,
    local_offset: usize,
    remote_region_id: u64,
    remote_offset: usize,
    length: usize,
}

#[cfg(feature = "cuda")]
impl RdmaSetup {
    pub(crate) fn new(
        transport: &RdmaTransport,
        operation: TransferOp,
        peer: &RemoteSegment,
        request: &PreparedTransfer,
        _epoch: SourceEpoch,
        _width: usize,
    ) -> Result<Self> {
        let _ = transport.ensure_runtime()?;
        Ok(Self {
            operation,
            peer_key: PeerKey {
                endpoint: peer.endpoint(),
                epoch: peer.source_epoch(),
            },
            peer_epoch: peer.source_epoch(),
            local: request.local.clone(),
            local_offset: request.local_offset,
            remote_region_id: request.remote.id(),
            remote_offset: request.remote_offset,
            length: request.length,
        })
    }

    pub(crate) fn progress(
        &mut self,
        transport: &RdmaTransport,
        io: &mut ControlChannel<'_>,
        advanced: &mut bool,
    ) -> Result<Option<RdmaTransfer>> {
        let rt = transport.ensure_runtime()?;
        let local_nic = 0usize;
        let nic = rt
            .state
            .devices
            .first()
            .ok_or(Error::Unavailable("no RDMA NIC available"))?;
        let lane = rt.pick_lane(local_nic, 0)?;
        let qp_key = QpKey {
            peer: self.peer_key,
            local_nic,
            remote_nic: 0,
            qp_index: 0,
        };
        let slab_key = SlabKey {
            peer: self.peer_key,
            region_id: self.remote_region_id,
            remote_nic: 0,
        };

        let existing_qp = transport.sessions.get_qp(qp_key)?;
        let (member, local_params, reuse_qp) = if let Some(cached) = &existing_qp {
            let params = orbit_rdma::ConnectionParams {
                qpn: cached.member.qpn(),
                psn: 0,
                link: nic.port.link,
                lid: nic.port.lid,
                gid: nic.port.gid,
                mtu: nic.port.mtu,
                initiator_depth: nic.read_depths.initiator,
                responder_depth: nic.read_depths.responder,
            };
            (cached.member, params, true)
        } else {
            let (member, params, _caps) = lane.create_qp(
                transport.config.max_send_wr as u32,
                16,
                nic.read_depths.initiator,
                transport.config.signal_interval as u32,
            )?;
            (member, params, false)
        };

        let connect_req = ConnectRequest {
            security_mode: transport.wire_mode(),
            local_nic: 0,
            remote_nic: 0,
            qp_index: 0,
            reuse_qp,
            params: local_params,
        };
        connect_req.write(io)?;
        let reply = ConnectReply::read(io)?;
        if reply.status != REPLY_OK {
            if !reuse_qp {
                let _ = lane.close_qp(member);
            }
            return Err(Error::Unavailable("peer rejected staging RDMA connect"));
        }

        let cached_qp = if let Some(cached) = existing_qp {
            cached
        } else {
            if let Err(err) = lane.connect_qp(member, reply.params) {
                let _ = lane.close_qp(member);
                return Err(err);
            }
            let cached = CachedQp { lane, member };
            transport.sessions.insert_qp(qp_key, cached.clone())?;
            cached
        };
        if transport.config.security_mode == RdmaSecurityMode::PersistentSlab {
            transport.sessions.insert_slab(
                slab_key,
                RemoteSlab {
                    rkey: reply.rkey,
                    base_addr: reply.region_base,
                    len: reply.region_len,
                },
            )?;
        }

        let (mrs, lkey, _rkey, _base) = transport.ensure_local_mr(&rt, &self.local, local_nic)?;
        let lease = if self.operation == TransferOp::Write {
            self.local.dma_read_lease(self.local_offset, self.length)?
        } else {
            self.local.dma_lease(self.local_offset, self.length)?
        };
        let local_sge = Sge::new(
            lease.address().as_ptr() as usize as u64,
            u32::try_from(self.length).map_err(|_| Error::InvalidRange)?,
            lkey,
        );
        let completion = OpCompletion::new();
        cached_qp.lane.post_rdma(PostSpec {
            member: cached_qp.member,
            op: self.operation,
            local: local_sge,
            remote: RemoteAddr::new(reply.remote_addr, reply.rkey),
            lease: Some(lease),
            mr: mrs,
            completion: Arc::clone(&completion),
        })?;
        let _ = (self.peer_epoch, self.remote_offset);
        *advanced = true;
        Ok(Some(RdmaTransfer {
            completion: Some(completion),
            is_source: false,
        }))
    }

    pub(crate) fn abort(self, _transport: &RdmaTransport, error: Error) -> Error {
        error
    }
}

/// Active RDMA transfer handle for CUDA staging pipelines.
#[cfg(feature = "cuda")]
pub(crate) struct RdmaTransfer {
    completion: Option<Arc<OpCompletion>>,
    is_source: bool,
}

#[cfg(feature = "cuda")]
impl RdmaTransfer {
    pub(crate) fn query(&self) -> Result<bool> {
        match &self.completion {
            Some(c) => Ok(c.is_done()),
            None => Ok(true),
        }
    }

    pub(crate) fn progress_finish(
        &mut self,
        _transport: &RdmaTransport,
        _io: &mut ControlChannel<'_>,
        advanced: &mut bool,
    ) -> Result<bool> {
        if let Some(c) = &self.completion {
            if let Some(res) = c.poll() {
                self.completion = None;
                *advanced = true;
                return res.map(|_| true).map_err(|(e, _)| e);
            }
            return Ok(false);
        }
        *advanced = true;
        Ok(true)
    }

    pub(crate) fn finish(
        self,
        _transport: &RdmaTransport,
        _io: &mut ControlChannel<'_>,
    ) -> Result<()> {
        let _ = self.is_source;
        Ok(())
    }

    pub(crate) fn close(self, result: Result<()>) -> Result<()> {
        if let Some(c) = self.completion {
            let _ = c.wait(Instant::now() + Duration::from_secs(5), None);
        }
        result
    }
}
