//! Persistent slab MR pool built directly on `orbit_rdma::core::MemoryRegion`.
//!
//! Registers each host or NVIDIA CUDA registration once per active RNIC
//! protection domain with static remote keys (0-RTT default) or `MW_BIND`
//! flags (`StrictWindow` mode). `orbit_rdma::MemoryRegion` retains the
//! underlying `RegisteredMemory` (and Linux dma-buf fd when applicable) until
//! `ibv_dereg_mr` returns cleanly.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, RwLock};

use orbit_rdma::{AccessFlags, MemoryRegion};

use super::{
    RdmaConfig, RdmaCudaMemory, RdmaHostMemory, RdmaSecurityMode, RdmaStats, device::NicContext,
    map_rdma_error,
};
use crate::{Error, Permission, RegisteredMemory, Result};

/// One registered MR copy on a specific local RNIC.
pub(super) struct LocalMr {
    pub(super) device_id: usize,
    pub(super) mr: MemoryRegion,
    pub(super) lkey: u32,
    pub(super) rkey: u32,
    pub(super) addr: u64,
}

/// Fast read-mostly local MR registry keyed by `RegisteredMemory::id()`.
#[derive(Default)]
pub(crate) struct MrPool {
    entries: RwLock<HashMap<u64, Arc<Vec<LocalMr>>>>,
}

fn access_flags(permission: Permission, security_mode: RdmaSecurityMode) -> AccessFlags {
    match security_mode {
        RdmaSecurityMode::PersistentSlab => match permission {
            Permission::LocalOnly => AccessFlags::LOCAL_WRITE,
            Permission::RemoteRead => AccessFlags::LOCAL_WRITE.with(AccessFlags::REMOTE_READ),
            Permission::RemoteWrite => AccessFlags::LOCAL_WRITE.with(AccessFlags::REMOTE_WRITE),
            Permission::RemoteReadWrite => AccessFlags::SLAB_RW,
        },
        RdmaSecurityMode::StrictWindow => AccessFlags::LOCAL_WRITE.with(AccessFlags::MW_BIND),
    }
}

impl MrPool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn register_one(
        &self,
        devices: &[Arc<NicContext>],
        memory: &RegisteredMemory,
        config: &RdmaConfig,
        usage: &Mutex<RdmaStats>,
    ) -> Result<()> {
        let id = memory.id();
        {
            let map = self
                .entries
                .read()
                .map_err(|_| Error::Internal("RDMA MR pool lock poisoned"))?;
            if map.contains_key(&id) {
                return Ok(());
            }
        }

        let access = access_flags(memory.permission(), config.security_mode);
        let mut registered = Vec::new();
        registered
            .try_reserve_exact(devices.len())
            .map_err(|_| Error::ResourceExhausted)?;

        #[cfg_attr(not(feature = "cuda"), allow(unused_mut))]
        let mut dmabuf_count = 0u64;
        #[cfg_attr(not(feature = "cuda"), allow(unused_mut))]
        let mut peermem_count = 0u64;

        for nic in devices {
            let mr = if memory.is_cuda() {
                if config.cuda_memory != RdmaCudaMemory::Direct {
                    return Ok(());
                }
                #[cfg(feature = "cuda")]
                {
                    match memory.prepare_cuda_rdma_export(config.gpu_direct_registration)? {
                        crate::cuda::rdma::GpuRdmaExport::Dmabuf {
                            dmabuf,
                            iova,
                            offset,
                            length,
                        } => {
                            let fd = dmabuf.fd;
                            // SAFETY: `memory` and `dmabuf` are moved into the MR's `owner`
                            // box so OrbitRDMA retains both until `ibv_dereg_mr` succeeds.
                            let mr = unsafe {
                                nic.pd.register_dmabuf(
                                    iova,
                                    offset,
                                    length,
                                    fd,
                                    access,
                                    Some(Box::new((memory.clone(), dmabuf))),
                                )
                            }
                            .map_err(map_rdma_error)?;
                            dmabuf_count += 1;
                            mr
                        }
                        crate::cuda::rdma::GpuRdmaExport::Peermem { address, length } => {
                            // SAFETY: `memory` is moved into the MR's `owner` box so the
                            // device allocation stays pinned until `ibv_dereg_mr` succeeds.
                            let mr = unsafe {
                                nic.pd.register_raw(
                                    address as usize as *mut c_void,
                                    length,
                                    access,
                                    Some(Box::new(memory.clone())),
                                )
                            }
                            .map_err(map_rdma_error)?;
                            peermem_count += 1;
                            mr
                        }
                    }
                }
                #[cfg(not(feature = "cuda"))]
                {
                    return Err(Error::Unavailable("CUDA support not compiled"));
                }
            } else {
                if config.host_memory != RdmaHostMemory::Direct {
                    return Ok(());
                }
                // SAFETY: `memory` is moved into the MR's `owner` box so the host backing
                // stays alive at its fixed virtual address until `ibv_dereg_mr` succeeds.
                unsafe {
                    nic.pd.register_raw(
                        memory.base_address() as usize as *mut c_void,
                        memory.len(),
                        access,
                        Some(Box::new(memory.clone())),
                    )
                }
                .map_err(map_rdma_error)?
            };

            let lkey = mr.lkey();
            let rkey = mr.rkey();
            let addr = mr.addr();
            registered.push(LocalMr {
                device_id: nic.id,
                mr,
                lkey,
                rkey,
                addr,
            });
        }

        {
            let mut map = self
                .entries
                .write()
                .map_err(|_| Error::Internal("RDMA MR pool lock poisoned"))?;
            map.insert(id, Arc::new(registered));
        }

        if dmabuf_count > 0 || peermem_count > 0 {
            let mut stats = usage.lock().unwrap_or_else(|e| e.into_inner());
            stats.dmabuf_registrations += dmabuf_count;
            stats.peermem_registrations += peermem_count;
            #[cfg(feature = "cuda")]
            {
                use std::sync::atomic::Ordering;
                let bits = u8::from(dmabuf_count > 0) | (u8::from(peermem_count > 0) << 1);
                memory.0.gpu_direct_routes.fetch_or(bits, Ordering::AcqRel);
            }
        }
        Ok(())
    }

    /// Look up the registered MR set for `registration_id` on `device_id`.
    pub(super) fn get(&self, registration_id: u64) -> Result<Option<Arc<Vec<LocalMr>>>> {
        let map = self
            .entries
            .read()
            .map_err(|_| Error::Internal("RDMA MR pool lock poisoned"))?;
        Ok(map.get(&registration_id).cloned())
    }

    /// Retire and deregister all per-NIC MR copies for `memory`.
    pub(crate) fn retire(&self, memory: &RegisteredMemory) -> Result<()> {
        let removed = {
            let mut map = self
                .entries
                .write()
                .map_err(|_| Error::Internal("RDMA MR pool lock poisoned"))?;
            map.remove(&memory.id())
        };
        let Some(mrs) = removed else {
            return Ok(());
        };
        if let Ok(mrs) = Arc::try_unwrap(mrs) {
            let mut first_err = None;
            for local in mrs {
                if let Err(err) = local.mr.deregister().map_err(map_rdma_error) {
                    first_err.get_or_insert(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Deregister all cached MRs during transport shutdown.
    pub(super) fn close_all(&self) -> Result<()> {
        let drained: Vec<_> = {
            let mut map = self
                .entries
                .write()
                .map_err(|_| Error::Internal("RDMA MR pool lock poisoned"))?;
            map.drain().map(|(_, v)| v).collect()
        };
        let mut first_err = None;
        for mrs in drained {
            if let Ok(mrs) = Arc::try_unwrap(mrs) {
                for local in mrs {
                    if let Err(err) = local.mr.deregister().map_err(map_rdma_error) {
                        first_err.get_or_insert(err);
                    }
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}
