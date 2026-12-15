//! Unified internal transport backend contract aligned with Mooncake TENT.
//!
//! Each concrete NVIDIA/CPU/storage transport (`Tcp`, `HpTcp`, `Shm`, `Rdma`,
//! `Nvlink`, `Mnnvl`, `IoUring`, `Gds`) implements [`TransportBackend`] so the
//! engine can query installation and memory-domain capabilities uniformly
//! without scattering per-transport capability tables.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Static capability profile advertised by an installed transport backend.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct TransportCapabilities {
    /// Supports CPU host memory directly (without staging).
    pub host_memory: bool,
    /// Supports NVIDIA CUDA device memory directly (without host staging).
    pub cuda_memory: bool,
    /// Supports local file / NVMe segment transfers.
    pub file_io: bool,
    /// Supports native peer notifications on this transport.
    pub notifications: bool,
}

/// Common capability contract implemented by every installed OrbiTE transport backend.
pub(crate) trait TransportBackend: Send + Sync {
    /// Static capability profile of this transport backend.
    fn capabilities(&self) -> TransportCapabilities;
}

impl TransportBackend for super::tcp::TcpTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: false,
            file_io: false,
            notifications: true,
        }
    }
}

impl TransportBackend for super::hp_tcp::HpTcpTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: false,
            file_io: false,
            notifications: false,
        }
    }
}

#[cfg(target_os = "linux")]
impl TransportBackend for super::shm::ShmTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: false,
            file_io: false,
            notifications: false,
        }
    }
}

#[cfg(feature = "io-uring")]
impl TransportBackend for super::io_uring::IoUringTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: false,
            file_io: true,
            notifications: false,
        }
    }
}

#[cfg(feature = "gds")]
impl TransportBackend for super::gds::Provider {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: true,
            file_io: true,
            notifications: false,
        }
    }
}

#[cfg(feature = "cuda")]
impl TransportBackend for super::nvlink::NVLinkTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: true,
            file_io: false,
            notifications: false,
        }
    }
}

#[cfg(feature = "rdma")]
impl TransportBackend for super::rdma::RdmaTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            host_memory: true,
            cuda_memory: cfg!(feature = "cuda"),
            file_io: false,
            notifications: true,
        }
    }
}
