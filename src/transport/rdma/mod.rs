//! RC RDMA transport built directly on `orbit_rdma::core`.
//!
//! Provides 0-RTT persistent slab MRs by default (with optional Type-2B
//! `StrictWindow` mode), lock-free per-lane `CqGroup` progress workers,
//! multi-rail slicing, bandwidth-aware NIC scheduling, and per-peer / per-rail
//! fault isolation.

#![deny(missing_docs)]

/// Unstable callable reference core; no engine integration or API stability promise.
#[cfg(feature = "rdma-adaptive")]
#[doc(hidden)]
pub mod adaptive_congestion_control;
#[allow(dead_code)]
mod bw_arbitration;
mod config;
mod device;
mod discovery;
mod mr_pool;
#[allow(dead_code)]
mod path;
#[allow(dead_code)]
mod promotion_policy;
mod protocol;
#[allow(dead_code)]
mod quota;
#[allow(dead_code)]
mod rail_monitor;
mod session;
#[allow(dead_code, unsafe_code)]
mod shared_quota;
mod slice;
mod stats;
mod transport;
mod worker;

pub use config::{
    GpuDirectRegistration, RdmaConfig, RdmaCudaMemory, RdmaHostMemory, RdmaProgressMode,
    RdmaSecurityMode,
};
pub use quota::{NicLoadStats, SchedulingParams};
pub use stats::{QpReadDepths, RdmaStats};
pub(crate) use transport::RdmaTransport;
#[cfg(feature = "cuda")]
pub(crate) use transport::{RdmaSetup, RdmaTransfer};

use protocol::{DESCRIPTOR_SIZE, Descriptor};

use crate::Error;

pub(super) fn map_rdma_error(err: orbit_rdma::Error) -> Error {
    match err {
        orbit_rdma::Error::Load(_) => Error::Unavailable("libibverbs.so.1 is unavailable"),
        orbit_rdma::Error::DeviceNotFound(_) => Error::Unavailable("RDMA device is unavailable"),
        orbit_rdma::Error::DeviceList(io) | orbit_rdma::Error::ControlIo(io) => Error::Io(io),
        orbit_rdma::Error::Invalid(reason) => Error::InvalidConfig(reason),
        orbit_rdma::Error::Unsupported(reason) => Error::Unavailable(reason),
        orbit_rdma::Error::Exhausted(_) => Error::ResourceExhausted,
        orbit_rdma::Error::Busy => Error::Unavailable("RDMA resource is busy"),
        orbit_rdma::Error::Closed => Error::SourceClosed,
        orbit_rdma::Error::PermissionDenied => Error::PermissionDenied,
        orbit_rdma::Error::Native { operation, code } => Error::Backend { operation, code },
        orbit_rdma::Error::Unquiesced { operation, code } => Error::Unquiesced { operation, code },
        _ => Error::Unavailable("RDMA error"),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/transport/rdma/mod.rs"]
pub(crate) mod tests;
