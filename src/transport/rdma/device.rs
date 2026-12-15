//! RNIC device contexts built directly on `orbit_rdma::core::ProtectionDomain`.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use orbit_rdma::{Limits, Link, Port, ProtectionDomain};

use super::{
    QpReadDepths, RdmaConfig, RdmaStats,
    discovery::{self, RdmaAddress},
    map_rdma_error,
    quota::DeviceSelector,
    rail_monitor::RailMonitor,
};
use crate::runtime::topology::Topology;
use crate::{Error, Result};

/// One initialized RNIC device, its protection domain, and selected port route.
pub(super) struct NicContext {
    pub(super) id: usize,
    pub(super) name: String,
    pub(super) route: RdmaAddress,
    pub(super) pd: ProtectionDomain,
    pub(super) port: Port,
    pub(super) read_depths: QpReadDepths,
}

impl NicContext {
    fn open(id: usize, mut route: RdmaAddress, config: &RdmaConfig) -> Result<Self> {
        let limits = Limits {
            regions: config.max_cached_mrs.max(64),
            region_bytes: config.max_cached_mr_bytes.max(config.max_direct_bytes),
            windows: config.max_grants.max(64),
            key_indices: config.max_window_key_indices,
            shared_cqs: config.num_lanes.max(1) * 2,
            ..Limits::default()
        };
        let pd = ProtectionDomain::open(&route.device, route.port, route.gid_index, limits)
            .map_err(map_rdma_error)?;
        let caps = pd.capabilities();
        let port = pd.port();
        if let Ok(attr) = pd.query_port_attributes() {
            route.link_speed_mbps = orbit_rdma::link_speed_mbps(&attr);
            route.effective_speed_mbps = route.link_speed_mbps;
            route.descriptor.lid = attr.lid;
            route.descriptor.link_layer = attr.link_layer;
        } else {
            route.descriptor.lid = port.lid;
            route.descriptor.link_layer = if port.link == Link::InfiniBand { 1 } else { 2 };
        }
        route.descriptor.mtu = port.mtu;
        route.descriptor.gid = port.gid;

        let read_depths = QpReadDepths {
            supports_atomics: caps.remote_atomics,
            initiator_limit: caps.max_initiator_depth,
            responder_limit: caps.max_responder_depth,
            initiator: config.max_rd_atomic.min(caps.max_initiator_depth),
            responder: config.max_dest_rd_atomic.min(caps.max_responder_depth),
        };
        Ok(Self {
            id,
            name: route.device.clone(),
            route,
            pd,
            port,
            read_depths,
        })
    }
}

/// Lazily initialized RDMA device inventory, topology, selector, and rail health monitor.
pub(super) struct DeviceState {
    pub(super) devices: Vec<Arc<NicContext>>,
    pub(super) topology: Topology,
    pub(super) selector: Arc<DeviceSelector>,
    pub(super) rails: Arc<RailMonitor>,
}

impl DeviceState {
    pub(super) fn initialize(config: &RdmaConfig, usage: &Arc<Mutex<RdmaStats>>) -> Result<Self> {
        let (mut topology, routes) = discovery::discover(config)?;
        // Deduplicate to the highest-priority route per physical RNIC (up to 64 NICs).
        let mut selected_routes: Vec<RdmaAddress> = Vec::new();
        for route in routes {
            if !selected_routes.iter().any(|r| r.device == route.device) {
                selected_routes.push(route);
            }
            if selected_routes.len() == 64 {
                break;
            }
        }

        let mut devices = Vec::new();
        let mut first_error = None;
        for route in selected_routes {
            let id = devices.len();
            match NicContext::open(id, route, config) {
                Ok(ctx) => {
                    let _ = ctx.route.publish(&mut topology);
                    devices.push(Arc::new(ctx));
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
        if devices.is_empty() {
            return Err(
                first_error.unwrap_or(Error::Unavailable("no usable RDMA device could be opened"))
            );
        }

        // Retain only actually opened NICs in topology so device indices stay aligned.
        topology
            .nic_list
            .retain(|nic| devices.iter().any(|d| d.name == nic.name));
        topology.rank();

        let all_mask = u64::MAX
            .checked_shr((64 - devices.len()) as u32)
            .unwrap_or(0);
        let selector = DeviceSelector::new(&topology, all_mask, config)?;
        for ctx in &devices {
            selector.set_bandwidth(ctx.id, ctx.route.effective_speed_mbps);
        }
        let rails = Arc::new(RailMonitor::default());
        rails.configure(config);

        let mut stats = usage.lock().unwrap_or_else(|e| e.into_inner());
        stats.active_devices = devices.len();
        stats.opened_devices += devices.len() as u64;
        if let Some(first) = devices.first() {
            stats.last_connected_qp = Some(first.read_depths);
        }

        Ok(Self {
            devices,
            topology,
            selector,
            rails,
        })
    }
}
