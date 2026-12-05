#![deny(missing_docs)]

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::ptr::NonNull;
#[cfg(feature = "rdma")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[cfg(feature = "cuda")]
use std::time::Instant;

use crate::{Error, RemoteRegion, Result, SourceEpoch};

mod location;
pub use location::{MemoryLocation, MemoryType, RangeLocation};

/// Source-enforced remote access for a registration. Local access still follows its loans.
/// This enum is non-exhaustive; handle unknown variants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
#[non_exhaustive]
pub enum Permission {
    /// Keep the range local; peers cannot read or write it.
    LocalOnly = 0,
    /// Allow peers to read, but not write, the range.
    RemoteRead = 1,
    /// Allow peers to write, but not read, the range.
    RemoteWrite = 2,
    /// Allow both remote operations.
    RemoteReadWrite = 3,
}

impl Permission {
    pub(crate) fn allows(self, write: bool) -> bool {
        self as u8 & if write { 2 } else { 1 } != 0
    }

    pub(crate) fn decode(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::LocalOnly),
            1 => Ok(Self::RemoteRead),
            2 => Ok(Self::RemoteWrite),
            3 => Ok(Self::RemoteReadWrite),
            _ => Err(Error::Protocol("unknown permission bits")),
        }
    }
}

pub(crate) fn checked_range(offset: usize, length: usize, capacity: usize) -> Result<Range<usize>> {
    let end = offset.checked_add(length).ok_or(Error::InvalidRange)?;
    if length == 0 || end > capacity {
        return Err(Error::InvalidRange);
    }
    Ok(offset..end)
}

/// Stable host backing and its shared access lock.
/// Registrations and admitted work retain this owner. Use engine close/drain
/// and the relevant batch's [`crate::Batch::locally_drained`] receipt before
/// reusing externally owned bytes; timeout, cancel and handle drop are not receipts.
/// Use the same `Arc<HostMemory>`
/// for overlapping registrations, including registrations in different engines.
/// Direct RDMA leases exclude conflicting access until native teardown succeeds.
/// `HostMemory::new` does not pin pages. CUDA-pinned construction retains its
/// native allocation; RDMA registration remains a separate provider operation.
pub struct HostMemory {
    address: u64,
    length: usize,
    location: MemoryLocation,
    backing: Mutex<HostAccess>,
    #[cfg(feature = "cuda")]
    cuda_pinned: bool,
    #[cfg(feature = "cuda")]
    ipc_idle: std::sync::Condvar,
}

struct HostAccess {
    bytes: HostBacking,
    #[cfg(feature = "cuda")]
    cuda_uncertain: bool,
    #[cfg(feature = "cuda")]
    cuda_inflight: bool,
    #[cfg(feature = "cuda")]
    fabric_pin: std::sync::Weak<crate::cuda::fabric::HostPin>,
    #[cfg(native_dma)]
    dma: Vec<Range<usize>>,
}

#[cfg(feature = "cuda")]
pub(crate) struct CudaHostAccess<'a> {
    backing: std::sync::MutexGuard<'a, HostAccess>,
}

#[cfg(feature = "cuda")]
impl CudaHostAccess<'_> {
    pub(crate) fn context(&self) -> Result<Arc<crate::cuda::Context>> {
        if let HostBacking::CudaPinned(a) = &self.backing.bytes {
            return Ok(a.context.clone());
        }
        self.backing
            .fabric_pin
            .upgrade()
            .map(|pin| pin.context.clone())
            .ok_or(Error::Unavailable("host memory has no CUDA registration"))
    }
    pub(crate) fn shared_loan(&self) -> Result<Option<crate::transport::shm::RangeLock>> {
        self.backing
            .bytes
            .shared()
            .map(|mapping| mapping.access(&(0..mapping.size()), true))
            .transpose()
    }
    pub(crate) fn begin_ipc(&mut self) {
        self.backing.cuda_inflight = true;
    }

    pub(crate) fn fence(&mut self) {
        self.backing.cuda_uncertain = true;
    }
}

impl HostAccess {
    fn prepare_access(&self, range: &Range<usize>) -> Result<()> {
        self.check_access(range)?;
        #[cfg(feature = "cuda")]
        if let HostBacking::CudaPinned(allocation) = &self.bytes {
            allocation.prepare_access()?;
        }
        Ok(())
    }

    fn prepare_write(
        &mut self,
        _allocation: &HostMemory,
        range: &Range<usize>,
        _input: &[u8],
    ) -> Result<()> {
        self.prepare_access(range)?;
        #[cfg(all(
            target_os = "linux",
            feature = "io-uring",
            not(any(feature = "cuda", feature = "rdma"))
        ))]
        if let HostBacking::FileDestination(owner) = &mut self.bytes {
            if let Some(pool) = owner.pool.upgrade() {
                let start = owner.mapping.address.as_ptr() as usize + range.start;
                let covered = start..start + range.len();
                let source = _input.as_ptr_range();
                if (source.end as usize) <= covered.start || (source.start as usize) >= covered.end
                {
                    #[allow(unsafe_code)]
                    // SAFETY: this backing's access lock excludes competing CPU access and
                    // prepare_access rejected active DMA over the replacement. The private
                    // mapping and independent replacement bytes both live through the copy.
                    let moved = unsafe { pool.recycle_overwrite(_allocation, covered) };
                    if let Err(error) = moved {
                        owner.move_fault = Some(error.for_report());
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    fn check_access(&self, range: &Range<usize>) -> Result<()> {
        #[cfg(all(
            target_os = "linux",
            feature = "io-uring",
            not(any(feature = "cuda", feature = "rdma"))
        ))]
        if let HostBacking::FileDestination(owner) = &self.bytes {
            if let Some(fault) = &owner.move_fault {
                return Err(fault.for_report());
            }
        }
        #[cfg(feature = "cuda")]
        {
            if self.cuda_uncertain {
                return Err(Error::Unquiesced {
                    operation: "CUDA host memory",
                    code: -1,
                });
            }
            if self.cuda_inflight {
                return Err(Error::Unavailable("host allocation is owned by CUDA IPC"));
            }
        }
        #[cfg(native_dma)]
        if self
            .dma
            .iter()
            .any(|loan| range.start < loan.end && loan.start < range.end)
        {
            return Err(Error::Unavailable(
                "host range has an active native I/O loan",
            ));
        }
        #[cfg(not(native_dma))]
        let _ = range;
        Ok(())
    }
}

#[cfg(all(
    feature = "io-uring",
    not(any(feature = "cuda", feature = "rdma")),
    target_os = "linux"
))]
struct FileDestination {
    pool: std::sync::Weak<crate::transport::io_uring::pool::Pool>,
    move_fault: Option<Error>,
    mapping: crate::platform::numa::MappedMemory,
    // The original registration charge lives with this dedicated mapping,
    // including when an internal owner outlives its registration.
    charge: Option<(Arc<Mutex<MemoryUsage>>, usize)>,
}

enum HostBacking {
    #[cfg(all(
        feature = "io-uring",
        not(any(feature = "cuda", feature = "rdma")),
        target_os = "linux"
    ))]
    FileDestination(std::mem::ManuallyDrop<Box<FileDestination>>),
    #[cfg(target_os = "linux")]
    Numa(crate::platform::numa::MappedMemory),
    #[cfg(target_os = "linux")]
    Shared(Arc<crate::transport::shm::Local>),
    #[cfg(feature = "cuda")]
    CudaPinned(Arc<crate::cuda::PinnedAllocation>),
    Owned {
        address: NonNull<u8>,
        length: usize,
    },
    External {
        #[cfg(feature = "cuda")]
        pin: Option<Arc<crate::cuda::local_copy::PinnedHostRegistration>>,
        address: NonNull<u8>,
        _owner: Arc<dyn Send + Sync>,
    },
}

impl HostBacking {
    #[cfg(target_os = "linux")]
    fn shared(&self) -> Option<&Arc<crate::transport::shm::Local>> {
        match self {
            Self::Shared(local) => Some(local),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    fn shm_lock(
        &self,
        range: &Range<usize>,
        write: bool,
    ) -> Result<Option<crate::transport::shm::RangeLock>> {
        self.shared().map(|a| a.access(range, write)).transpose()
    }
    fn address(&self) -> NonNull<u8> {
        match self {
            #[cfg(all(
                feature = "io-uring",
                not(any(feature = "cuda", feature = "rdma")),
                target_os = "linux"
            ))]
            Self::FileDestination(owner) => owner.mapping.address,
            #[cfg(target_os = "linux")]
            Self::Shared(local) => local.address(),
            #[cfg(target_os = "linux")]
            Self::Numa(mapping) => mapping.address,
            Self::Owned { address, .. } | Self::External { address, .. } => *address,
            #[cfg(feature = "cuda")]
            Self::CudaPinned(allocation) => allocation.address,
        }
    }
}

#[allow(unsafe_code)]
// SAFETY: all CPU dereferences hold HostAccess's lock and reject overlapping
// native loans. External owners additionally promise stable host access on any
// thread. Raw owned backing avoids forming Rust slices across disjoint DMA.
unsafe impl Send for HostBacking {}

impl Drop for HostBacking {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        #[cfg(all(
            feature = "io-uring",
            not(any(feature = "cuda", feature = "rdma")),
            target_os = "linux"
        ))]
        if let Self::FileDestination(owner) = self {
            // A failed unmap may have partially completed. Retain this Box, its
            // immutable mapping receipt and its budget. No destructor retries it.
            let retired = match &owner.move_fault {
                Some(fault) => Err(fault.for_report()),
                None => owner.mapping.close(),
            };
            if let Some((budget, length)) = &owner.charge {
                let mut usage = budget.lock().unwrap_or_else(|p| p.into_inner());
                match &retired {
                    Ok(()) => {
                        usage.regions -= 1;
                        usage.bytes -= length;
                    }
                    Err(error) => {
                        usage
                            .file_mapping_fault
                            .get_or_insert_with(|| error.for_report());
                    }
                }
            }
            if let Err(error) = retired {
                log::error!("retaining dedicated file destination: {error}");
            } else {
                // SAFETY: the unique Box remains initialized until this terminal
                // Drop path. The successful mapping.close() is cached inside it.
                unsafe {
                    std::mem::ManuallyDrop::drop(owner);
                }
            }
        }
        if let Self::Owned { address, length } = self {
            // SAFETY: this exact Box was consumed by HostMemory::new. Native
            // leases retain their actual owner until successful QP/MR teardown.
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    address.as_ptr(),
                    *length,
                )));
            }
        }
    }
}

#[cfg(feature = "cuda")]
#[path = "memory/local_copy.rs"]
mod local_copy;

impl fmt::Debug for HostMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostMemory")
            .field("address", &self.address)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl HostMemory {
    /// Adopt bytes for a CPU engine that can submit direct file I/O. Only this
    /// constructor creates the private mapping used to publish confirmed pages.
    #[cfg(all(
        feature = "io-uring",
        not(any(feature = "cuda", feature = "rdma")),
        target_os = "linux"
    ))]
    #[allow(unsafe_code)]
    pub(crate) fn for_file_registration(
        bytes: Box<[u8]>,
        pool: std::sync::Weak<crate::transport::io_uring::pool::Pool>,
    ) -> Result<Self> {
        let length = bytes.len();
        let Ok(mapping) =
            crate::platform::numa::MappedMemory::anonymous(length, &crate::platform::numa::NATIVE)
        else {
            return Self::new(bytes);
        };
        // SAFETY: this is a dedicated, freshly mapped private region with capacity
        // for all input bytes. No part of it is exposed until the copy finishes.
        unsafe {
            libc::madvise(
                mapping.address.as_ptr().cast(),
                mapping.length,
                libc::MADV_HUGEPAGE,
            );
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.address.as_ptr(), length);
        }
        Ok(Self::owned(
            HostBacking::FileDestination(std::mem::ManuallyDrop::new(Box::new(FileDestination {
                mapping,
                pool,
                move_fault: None,
                charge: None,
            }))),
            length,
            None,
        ))
    }

    /// Inspect a bounded range without touching payload bytes or waiting for
    /// producers. Ordinary/external DRAM placement remains unknown; CUDA-pinned
    /// memory is still CPU memory and only a bound mapping claims a NUMA node.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an invalid view.
    pub fn location(&self, offset: usize, length: usize) -> Result<RangeLocation> {
        checked_range(offset, length, self.length)?;
        Ok(RangeLocation {
            address: self.address + offset as u64,
            length,
            location: self.location,
        })
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn owned_pin(&self) -> Option<Arc<crate::cuda::PinnedAllocation>> {
        let lock = self.backing.lock().unwrap_or_else(|p| p.into_inner());
        match &lock.bytes {
            HostBacking::CudaPinned(a) => Some(a.clone()),
            _ => None,
        }
    }
    #[cfg(feature = "cuda")]
    pub(crate) fn retire_mnnvl_pin(&self, pin: Arc<crate::cuda::fabric::HostPin>) -> Result<()> {
        let mut lock = self.backing.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(mut last) = Arc::try_unwrap(pin) {
            lock.fabric_pin = Default::default();
            if let Err(e) = last.close() {
                lock.cuda_uncertain = true;
                return Err(e);
            }
        }
        Ok(())
    }
    #[cfg(feature = "cuda")]
    pub(crate) fn mnnvl_pin(
        self: &Arc<Self>,
        context: &Arc<crate::cuda::Context>,
        native: bool,
        create: impl FnOnce(&Arc<Self>) -> Result<Arc<crate::cuda::fabric::HostPin>>,
    ) -> Result<Arc<crate::cuda::fabric::HostPin>> {
        let mut lock = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("host memory lock"))?;
        lock.prepare_access(&(0..self.length))?;
        if let Some(pin) = lock.fabric_pin.upgrade() {
            if !pin.compatible(context, native) {
                return Err(Error::Unavailable("incompatible MNNVL host registration"));
            }
            return Ok(pin);
        }
        match create(self) {
            Ok(pin) => {
                lock.fabric_pin = Arc::downgrade(&pin);
                Ok(pin)
            }
            Err(e @ Error::Unquiesced { .. }) => {
                lock.cuda_uncertain = true;
                std::mem::forget(self.clone());
                Err(e)
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(feature = "cuda")]
    pub(crate) fn from_cuda_pinned(allocation: Arc<crate::cuda::PinnedAllocation>) -> Self {
        Self {
            address: allocation.address.as_ptr() as usize as u64,
            length: allocation.length,
            location: MemoryLocation::Cpu(allocation.numa_node),
            cuda_pinned: true,
            #[cfg(feature = "cuda")]
            ipc_idle: std::sync::Condvar::new(),
            backing: Mutex::new(HostAccess {
                bytes: HostBacking::CudaPinned(allocation),
                cuda_uncertain: false,
                #[cfg(feature = "cuda")]
                cuda_inflight: false,
                #[cfg(feature = "cuda")]
                fabric_pin: Default::default(),
                #[cfg(native_dma)]
                dma: Vec::new(),
            }),
        }
    }

    /// Capture already-queued GPU producer work for CUDA-pinned host memory.
    /// The first CPU, staging, RDMA or IPC access consumes its event generation;
    /// final native allocation release also drains any pending producer.
    /// Ordinary owned or externally wrapped host memory is unsupported.
    ///
    /// # Safety
    /// `stream` must be live, noncapturing and belong to the CUDA context selected
    /// by `cuda::allocate_pinned_host`. Special default handles use this calling
    /// thread's current context. `owner` must retain the stream and every producer
    /// input through completion, without an ownership cycle with this memory.
    /// Coordinate exclusive external access before queuing work: no CPU/native
    /// transfer may access this allocation until capture completes, and no further
    /// external access is allowed until engine completion. Aliases must share one
    /// `Arc<HostMemory>`. A pre-capture admission error leaves work caller-owned;
    /// unproven capture/completion fences and retains the actual native owners.
    #[cfg(feature = "cuda")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cuda")))]
    #[allow(unsafe_code)]
    pub unsafe fn record_producer_stream(
        &self,
        stream: *mut std::ffi::c_void,
        owner: Arc<dyn Send + Sync>,
    ) -> Result<()> {
        let backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        backing.prepare_access(&(0..self.length))?;
        let HostBacking::CudaPinned(allocation) = &backing.bytes else {
            return Err(Error::Unavailable(
                "producer handoff requires allocate_pinned_host",
            ));
        };
        // SAFETY: the caller supplies the producer lifetime; the shared host
        // lock and whole-allocation admission exclude engine access during capture.
        unsafe { allocation.record_producer_stream(stream, owner) }
    }

    #[cfg(feature = "cuda")]
    #[cfg(test)]
    pub(crate) fn cuda_pinned(
        &self,
        deadline: Instant,
    ) -> Result<Arc<crate::cuda::PinnedAllocation>> {
        let backing = self.lock_ipc(deadline)?;
        backing.prepare_access(&(0..self.length))?;
        match &backing.bytes {
            HostBacking::CudaPinned(allocation) => Ok(Arc::clone(allocation)),
            _ => Err(Error::Unavailable(
                "NVLink host requester requires allocate_pinned_host",
            )),
        }
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn release_ipc(&self) {
        self.backing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cuda_inflight = false;
        self.ipc_idle.notify_all();
    }

    #[cfg(feature = "cuda")]
    fn lock_ipc(&self, deadline: Instant) -> Result<std::sync::MutexGuard<'_, HostAccess>> {
        let mut backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        while backing.cuda_inflight && !backing.cuda_uncertain {
            backing = self
                .ipc_idle
                .wait_timeout(backing, crate::engine::remaining(deadline)?)
                .map_err(|_| Error::Internal("memory lock poisoned"))?
                .0;
        }
        Ok(backing)
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn lock_cuda_pinned(&self, deadline: Instant) -> Result<CudaHostAccess<'_>> {
        let backing = self.lock_ipc(deadline)?;
        backing.prepare_access(&(0..self.length))?;
        let access = CudaHostAccess { backing };
        access.context()?;
        Ok(access)
    }

    #[cfg(feature = "cuda")]
    #[allow(unsafe_code)]
    pub(crate) fn with_staging_bytes<T>(
        &self,
        length: usize,
        operation: impl FnOnce(&mut [u8]) -> Result<T>,
    ) -> Result<T> {
        let range = checked_range(0, length, self.length)?;
        let backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        backing.prepare_access(&range)?;
        let bytes =
            // SAFETY: the checked range is exclusively locked and has no overlapping DMA loan.
            unsafe { std::slice::from_raw_parts_mut(backing.bytes.address().as_ptr(), length) };
        operation(bytes)
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn with_staging_access<T>(
        &self,
        length: usize,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let range = checked_range(0, length, self.length)?;
        let mut backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        backing.prepare_access(&range)?;
        let result = operation();
        if matches!(result, Err(Error::Unquiesced { .. })) {
            backing.cuda_uncertain = true;
        }
        result
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn fence_cuda(&self) {
        self.backing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cuda_uncertain = true;
        self.ipc_idle.notify_all();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_shm(local: Arc<crate::transport::shm::Local>) -> Self {
        Self {
            address: local.address().as_ptr() as usize as u64,
            length: local.size(),
            location: MemoryLocation::Cpu(None),
            #[cfg(feature = "cuda")]
            cuda_pinned: false,
            #[cfg(feature = "cuda")]
            ipc_idle: std::sync::Condvar::new(),
            backing: Mutex::new(HostAccess {
                bytes: HostBacking::Shared(local),
                #[cfg(feature = "cuda")]
                cuda_uncertain: false,
                #[cfg(feature = "cuda")]
                cuda_inflight: false,
                #[cfg(feature = "cuda")]
                fabric_pin: Default::default(),
                #[cfg(native_dma)]
                dma: Vec::new(),
            }),
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn shared(&self) -> Option<Arc<crate::transport::shm::Local>> {
        self.backing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bytes
            .shared()
            .cloned()
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn free_shm(self) -> Result<()> {
        let local = self.shared().ok_or(Error::ForeignRegistration)?;
        drop(self);
        Arc::try_unwrap(local)
            .map_err(|_| Error::Unavailable("SHM mapping still has live owners"))?
            .retire()
    }
    /// Take ownership of nonempty ordinary host bytes without pinning pages.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an empty allocation.
    pub fn new(bytes: Box<[u8]>) -> Result<Self> {
        if bytes.is_empty() {
            return Err(Error::InvalidRange);
        }
        let length = bytes.len();
        let address = NonNull::new(Box::into_raw(bytes).cast::<u8>()).ok_or(Error::InvalidRange)?;
        Ok(Self::owned(
            HostBacking::Owned { address, length },
            length,
            None,
        ))
    }

    /// Allocate on an explicit allowed Linux NUMA node. Failure to bind returns
    /// an error before publishing the pointer.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an invalid extent, [`Error::Unavailable`]
    /// for an unavailable NUMA node, and [`Error::Io`] for discovery, mapping or binding failure.
    /// A failed cleanup returns [`Error::Unquiesced`] and retains the mapping.
    #[cfg(target_os = "linux")]
    #[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
    pub fn new_on_node(length: usize, node: u32) -> Result<Self> {
        use crate::platform::numa::{MappedMemory, NATIVE};
        if !(NATIVE.nodes)()?.contains(&node) {
            return Err(Error::Unavailable("NUMA node is not available"));
        }
        Ok(Self::owned(
            HostBacking::Numa(MappedMemory::new(length, node, &NATIVE)?),
            length,
            Some(node),
        ))
    }

    /// Retire an exclusively held, engine-allocated host mapping.
    #[doc(hidden)]
    pub fn release_owned(self) -> Result<()> {
        #[cfg(target_os = "linux")]
        let mut owned = self;
        #[cfg(target_os = "linux")]
        match &mut owned
            .backing
            .get_mut()
            .map_err(|_| Error::Internal("host owner lock poisoned"))?
            .bytes
        {
            HostBacking::Numa(mapping) => mapping.close()?,
            #[cfg(all(feature = "io-uring", not(any(feature = "cuda", feature = "rdma"))))]
            HostBacking::FileDestination(owner) => {
                if let Some(fault) = &owner.move_fault {
                    return Err(fault.for_report());
                }
                owner.mapping.close()?
            }
            _ => {}
        }
        Ok(())
    }

    fn owned(bytes: HostBacking, length: usize, node: Option<u32>) -> Self {
        Self {
            address: bytes.address().as_ptr() as usize as u64,
            length,
            location: MemoryLocation::Cpu(node),
            #[cfg(feature = "cuda")]
            cuda_pinned: false,
            #[cfg(feature = "cuda")]
            ipc_idle: std::sync::Condvar::new(),
            backing: Mutex::new(HostAccess {
                bytes,
                #[cfg(feature = "cuda")]
                cuda_uncertain: false,
                #[cfg(feature = "cuda")]
                cuda_inflight: false,
                #[cfg(feature = "cuda")]
                fabric_pin: Default::default(),
                #[cfg(native_dma)]
                dma: Vec::new(),
            }),
        }
    }

    /// Retains an existing allocation without copying, pinning or taking over
    /// its deallocator. Registrations and admitted handlers retain this owner.
    ///
    /// # Safety
    /// `address..address+length` must be valid host memory, readable and writable
    /// on any engine thread, and stable until the last `HostMemory` is dropped.
    /// `owner` must keep that actual allocation alive, including after unregister
    /// or a timeout. No owner API may reallocate or free the retained range.
    /// Coordinate all external CPU/device accesses with these copies and native
    /// DMA leases; no live Rust reference may conflict with them. Concurrent
    /// aliases must share one `Arc<HostMemory>` instead of independent locks.
    /// A device pointer without host access does not satisfy this contract.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for a zero, overflowing or non-addressable extent.
    /// It cannot verify the caller's ownership or aliasing contract.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw_parts(
        address: NonNull<u8>,
        length: usize,
        owner: Arc<dyn Send + Sync>,
    ) -> Result<Self> {
        if length == 0
            || length > isize::MAX as usize
            || (address.as_ptr() as usize).checked_add(length).is_none()
        {
            return Err(Error::InvalidRange);
        }
        Ok(Self {
            address: address.as_ptr() as usize as u64,
            length,
            location: MemoryLocation::Cpu(None),
            #[cfg(feature = "cuda")]
            cuda_pinned: false,
            #[cfg(feature = "cuda")]
            ipc_idle: std::sync::Condvar::new(),
            backing: Mutex::new(HostAccess {
                bytes: HostBacking::External {
                    #[cfg(feature = "cuda")]
                    pin: None,
                    address,
                    _owner: owner,
                },
                #[cfg(feature = "cuda")]
                cuda_uncertain: false,
                #[cfg(feature = "cuda")]
                cuda_inflight: false,
                #[cfg(feature = "cuda")]
                fabric_pin: Default::default(),
                #[cfg(native_dma)]
                dma: Vec::new(),
            }),
        })
    }

    /// Base address of this view, valid only while its backing remains owned.
    /// Reading the number does not grant permission to dereference it.
    pub fn base_address(&self) -> u64 {
        self.address
    }
    /// Length of this view in bytes.
    pub fn len(&self) -> usize {
        self.length
    }
    /// Whether this view has no bytes.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Copy a checked range into a host slice under the backing access guard.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an empty or out-of-bounds range,
    /// [`Error::Unavailable`] for a conflicting native loan, and [`Error::Internal`]
    /// for a poisoned access lock. Native backing access can return [`Error::Backend`]
    /// or [`Error::Unquiesced`]; the latter keeps the backing fenced and retained.
    #[allow(unsafe_code)]
    pub fn read(&self, offset: usize, destination: &mut [u8]) -> Result<()> {
        let range = checked_range(offset, destination.len(), self.length)?;
        let backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        backing.prepare_access(&range)?;
        #[cfg(target_os = "linux")]
        let shared = backing.bytes.shm_lock(&range, false)?;
        // SAFETY: the validated range has no conflicting DMA lease. The shared
        // lock serializes CPU copies and lease acquisition. External access is
        // coordinated by from_raw_parts' caller. No allocation-wide slice exists.
        unsafe {
            std::ptr::copy(
                backing.bytes.address().as_ptr().add(offset),
                destination.as_mut_ptr(),
                destination.len(),
            );
        }
        #[cfg(target_os = "linux")]
        crate::transport::shm::RangeLock::finish(shared)?;
        Ok(())
    }

    /// Copy a host slice into a checked range under the backing access guard.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an empty or out-of-bounds range,
    /// [`Error::Unavailable`] for a conflicting native loan, and [`Error::Internal`]
    /// for a poisoned access lock. Native backing access can return [`Error::Backend`]
    /// or [`Error::Unquiesced`]; failure is not a receipt allowing backing reuse.
    #[allow(unsafe_code)]
    pub fn write(&self, offset: usize, source: &[u8]) -> Result<()> {
        let range = checked_range(offset, source.len(), self.length)?;
        let mut backing = self
            .backing
            .lock()
            .map_err(|_| Error::Internal("memory lock poisoned"))?;
        backing.prepare_write(self, &range, source)?;
        #[cfg(target_os = "linux")]
        let shared = backing.bytes.shm_lock(&range, true)?;
        // SAFETY: as for read; only this checked range is accessed under the
        // shared lock. Disjoint native leases do not conflict with this copy.
        unsafe {
            std::ptr::copy(
                source.as_ptr(),
                backing.bytes.address().as_ptr().add(offset),
                source.len(),
            );
        }
        #[cfg(target_os = "linux")]
        crate::transport::shm::RangeLock::finish(shared)?;
        Ok(())
    }
}

#[cfg(native_dma_lease)]
pub(crate) struct DmaLease {
    #[cfg(target_os = "linux")]
    _shared_access: Option<crate::transport::shm::RangeLock>,
    _registration: RegisteredMemory,
    allocation: MemoryBacking,
    range: Range<usize>,
    address: NonNull<u8>,
}

#[cfg(native_dma_lease)]
impl DmaLease {
    #[cfg(feature = "io-uring")]
    pub(crate) fn can_publish_file_pages(&self) -> bool {
        #[cfg(all(target_os = "linux", not(any(feature = "cuda", feature = "rdma"))))]
        {
            let MemoryBacking::Host(allocation) = &self.allocation;
            let Ok(page) = crate::platform::numa::page_round(1) else {
                return false;
            };
            self.address.as_ptr() as usize % page == 0
                && self.range.len() % page == 0
                && self._registration.permission() == Permission::LocalOnly
                && allocation
                    .backing
                    .lock()
                    .is_ok_and(|access| matches!(access.bytes, HostBacking::FileDestination(_)))
        }
        #[cfg(not(all(target_os = "linux", not(any(feature = "cuda", feature = "rdma")))))]
        {
            false
        }
    }
    #[cfg(all(
        target_os = "linux",
        feature = "io-uring",
        not(any(feature = "cuda", feature = "rdma"))
    ))]
    pub(crate) fn host_owner(&self) -> std::sync::Weak<HostMemory> {
        let MemoryBacking::Host(host) = &self.allocation;
        Arc::downgrade(host)
    }

    #[cfg(feature = "rdma")]
    pub(crate) fn registration(&self) -> RegisteredMemory {
        self._registration.clone()
    }
    #[cfg(feature = "rdma")]
    pub(crate) fn complete(&self) -> Result<()> {
        match &self.allocation {
            MemoryBacking::Host(_) => Ok(()),
            #[cfg(feature = "cuda")]
            MemoryBacking::Cuda(memory) => memory.complete_dma(),
        }
    }

    pub(crate) fn address(&self) -> NonNull<u8> {
        self.address
    }
    #[cfg(any(feature = "rdma", feature = "io-uring"))]
    pub(crate) fn len(&self) -> usize {
        self.range.len()
    }
}

#[cfg(native_dma_lease)]
impl Drop for DmaLease {
    fn drop(&mut self) {
        match &self.allocation {
            MemoryBacking::Host(memory) => memory
                .backing
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .dma
                .retain(|range| *range != self.range),
            #[cfg(all(feature = "cuda", feature = "rdma"))]
            MemoryBacking::Cuda(memory) => memory.release_dma(&self.range),
            #[cfg(all(feature = "cuda", not(feature = "rdma")))]
            MemoryBacking::Cuda(_) => {}
        }
    }
}

/// One registered range. Clones and admitted operations retain its backing and
/// shared allocation lock. Cloning does not add an explicit registration reference.
/// Clones share backing, native registrations and charges. Unregister fences
/// new users but existing handles and admitted work keep the allocation alive.
/// Use [`crate::TransferEngine::close_source`] for source work and
/// [`crate::Batch::locally_drained`] for a requester batch. Native cleanup failure
/// returns [`Error::Unquiesced`] where reportable and retains the actual owners.
#[derive(Clone)]
pub struct RegisteredMemory(pub(crate) Arc<Registration>);

impl fmt::Debug for RegisteredMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredMemory")
            .field("id", &self.id())
            .field("length", &self.len())
            .finish_non_exhaustive()
    }
}

impl RegisteredMemory {
    #[cfg(target_os = "linux")]
    pub(crate) fn shared(&self) -> Option<(Arc<crate::transport::shm::Local>, usize)> {
        match &self.0.allocation {
            MemoryBacking::Host(host) => host.shared().map(|s| (s, self.0.allocation_offset)),
            #[cfg(feature = "cuda")]
            MemoryBacking::Cuda(_) => None,
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn with_shm_access<T>(
        &self,
        offset: usize,
        length: usize,
        copy: impl FnOnce(NonNull<u8>, usize, Option<&crate::transport::shm::Local>) -> Result<T>,
    ) -> Result<T> {
        checked_range(offset, length, self.len())?;
        #[cfg(not(feature = "cuda"))]
        let MemoryBacking::Host(host) = &self.0.allocation;
        #[cfg(feature = "cuda")]
        let MemoryBacking::Host(host) = &self.0.allocation else {
            return Err(Error::Unavailable("SHM requires host memory"));
        };
        let start = self.0.allocation_offset + offset;
        let guard = host
            .backing
            .lock()
            .map_err(|_| Error::Internal("host backing lock"))?;
        guard.prepare_access(&checked_range(start, length, host.len())?)?;
        copy(
            guard.bytes.address(),
            start,
            guard.bytes.shared().map(Arc::as_ref),
        )
    }
    #[cfg(all(feature = "io-uring", feature = "cuda"))]
    pub(crate) fn is_cuda_pinned_host(&self) -> bool {
        matches!(&self.0.allocation, MemoryBacking::Host(host) if host.cuda_pinned)
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn ipc_requester(&self) -> bool {
        match &self.0.allocation {
            MemoryBacking::Host(memory) => memory.cuda_pinned,
            MemoryBacking::Cuda(memory) => memory.ipc_requester,
        }
    }

    /// True once this retired registration has no users besides the caller's handle.
    /// Check after closing registration admission. This never authorizes a retry of failed native retirement.
    #[doc(hidden)]
    pub fn exclusively_held(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    /// Classification from the retained backing, without driver calls or locks.
    pub fn memory_type(&self) -> MemoryType {
        self.0.descriptor.memory_type
    }

    /// Location of exactly this registration, never the larger backing range.
    /// The registration retains its owner; the returned metadata is a snapshot.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an invalid view. Native CUDA-backed location
    /// checks can return [`Error::Backend`], [`Error::Unavailable`] or [`Error::Unquiesced`]
    /// when context access or restoration fails.
    pub fn location(&self) -> Result<RangeLocation> {
        match &self.0.allocation {
            MemoryBacking::Host(memory) => memory.location(self.0.allocation_offset, self.len()),
            #[cfg(feature = "cuda")]
            MemoryBacking::Cuda(memory) => memory.location(self.0.allocation_offset, self.len()),
        }
    }

    /// Registration identity within its source engine epoch.
    pub fn id(&self) -> u64 {
        self.0.descriptor.id
    }
    /// Length of this view in bytes.
    pub fn len(&self) -> usize {
        self.0.descriptor.length
    }
    /// Whether this view has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Base address of this view, valid only while its backing remains owned.
    /// Reading the number does not grant permission to dereference it.
    pub fn base_address(&self) -> u64 {
        self.0.descriptor.address
    }
    /// Remote access permission fixed by the first registration of this view.
    pub fn permission(&self) -> Permission {
        self.0.descriptor.permission
    }

    #[cfg(feature = "rdma")]
    pub(crate) fn is_active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }

    #[cfg(feature = "rdma")]
    pub(crate) fn with_rdma_registration<T>(
        &self,
        handles: &mut crate::transport::rdma::MemoryHandles,
        policy: crate::transport::rdma::GpuDirectRegistration,
        verbs: &crate::transport::rdma::Verbs,
        operation: impl FnOnce(&mut crate::transport::rdma::MemoryHandles) -> Result<T>,
    ) -> Result<T> {
        #[cfg(not(feature = "cuda"))]
        let _ = (policy, verbs);
        match &self.0.allocation {
            MemoryBacking::Host(_) => operation(handles),
            #[cfg(feature = "cuda")]
            MemoryBacking::Cuda(memory) => {
                memory.with_rdma_registration(handles, policy, &verbs.gpu_registration, operation)
            }
        }
    }

    #[cfg(feature = "rdma")]
    pub(crate) fn is_cuda(&self) -> bool {
        self.memory_type() == MemoryType::Cuda
    }

    #[cfg(native_dma_lease)]
    pub(crate) fn dma_lease(&self, offset: usize, length: usize) -> Result<DmaLease> {
        checked_range(offset, length, self.len())?;
        let offset = self
            .0
            .allocation_offset
            .checked_add(offset)
            .ok_or(Error::InvalidRange)?;
        let range = checked_range(offset, length, self.0.allocation.len())?;
        let address =
            NonNull::new((self.0.allocation.base_address() + offset as u64) as usize as *mut u8)
                .ok_or(Error::InvalidRange)?;
        #[cfg(target_os = "linux")]
        let shared_access;
        match &self.0.allocation {
            MemoryBacking::Host(memory) => {
                let mut backing = memory
                    .backing
                    .lock()
                    .map_err(|_| Error::Internal("memory lock poisoned"))?;
                backing.prepare_access(&range)?;
                #[cfg(target_os = "linux")]
                {
                    shared_access = backing.bytes.shm_lock(&range, true)?;
                }
                backing
                    .dma
                    .try_reserve(1)
                    .map_err(|_| Error::ResourceExhausted)?;
                backing.dma.push(range.clone());
            }
            #[cfg(all(feature = "cuda", feature = "rdma"))]
            MemoryBacking::Cuda(memory) => {
                memory.acquire_dma(range.clone())?;
                #[cfg(target_os = "linux")]
                {
                    shared_access = None;
                }
            }
            #[cfg(all(feature = "cuda", not(feature = "rdma")))]
            MemoryBacking::Cuda(_) => return Err(Error::Unavailable("file I/O requires DRAM")),
        }
        Ok(DmaLease {
            #[cfg(target_os = "linux")]
            _shared_access: shared_access,
            _registration: self.clone(),
            allocation: self.0.allocation.clone(),
            range,
            address,
        })
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn allocation_range(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<(MemoryBacking, usize)> {
        checked_range(offset, length, self.len())?;
        Ok((self.0.allocation.clone(), self.0.allocation_offset + offset))
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn cuda_range(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<(Arc<crate::cuda::CudaMemory>, usize)> {
        checked_range(offset, length, self.len())?;
        match &self.0.allocation {
            MemoryBacking::Cuda(memory) => {
                Ok((Arc::clone(memory), self.0.allocation_offset + offset))
            }
            MemoryBacking::Host(_) => {
                Err(Error::Unavailable("NVLink IPC requires CUDA device memory"))
            }
        }
    }

    /// Copy a checked range into a host slice under the backing access guard.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an empty or out-of-bounds range,
    /// [`Error::Unavailable`] for a conflicting native loan, and [`Error::Internal`]
    /// for a poisoned access lock. Native backing access can return [`Error::Backend`]
    /// or [`Error::Unquiesced`]; the latter keeps the backing fenced and retained.
    pub fn read(&self, offset: usize, destination: &mut [u8]) -> Result<()> {
        checked_range(offset, destination.len(), self.len())?;
        self.0
            .allocation
            .read(self.0.allocation_offset + offset, destination)
    }

    /// Copy a host slice into a checked range under the backing access guard.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for an empty or out-of-bounds range,
    /// [`Error::Unavailable`] for a conflicting native loan, and [`Error::Internal`]
    /// for a poisoned access lock. Native backing access can return [`Error::Backend`]
    /// or [`Error::Unquiesced`]; failure is not a receipt allowing backing reuse.
    pub fn write(&self, offset: usize, source: &[u8]) -> Result<()> {
        checked_range(offset, source.len(), self.len())?;
        self.0
            .allocation
            .write(self.0.allocation_offset + offset, source)
    }
}

/// Retained host or CUDA allocation used by range-batch registration.
/// Clones share the real allocation owner; unregistering a view does not release
/// it while admitted work can still access the bytes.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone)]
#[non_exhaustive]
pub enum MemoryBacking {
    /// Shared host owner, including pinned or externally retained allocations.
    Host(Arc<HostMemory>),
    #[cfg(feature = "cuda")]
    /// Shared CUDA owner with driver-validated range and context identity.
    Cuda(Arc<crate::cuda::CudaMemory>),
}

impl MemoryBacking {
    fn memory_type(&self) -> MemoryType {
        match self {
            Self::Host(_) => MemoryType::Cpu,
            #[cfg(feature = "cuda")]
            Self::Cuda(_) => MemoryType::Cuda,
        }
    }

    fn ipc_exportable(&self) -> bool {
        match self {
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => memory.ipc_exportable,
            _ => false,
        }
    }

    pub(crate) fn base_address(&self) -> u64 {
        match self {
            Self::Host(memory) => memory.base_address(),
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => memory.base_address(),
        }
    }
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Host(memory) => memory.len(),
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => memory.len(),
        }
    }
    fn read(&self, offset: usize, destination: &mut [u8]) -> Result<()> {
        match self {
            Self::Host(memory) => memory.read(offset, destination),
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => memory.read(offset, destination),
        }
    }
    fn write(&self, offset: usize, source: &[u8]) -> Result<()> {
        match self {
            Self::Host(memory) => memory.write(offset, source),
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => memory.write(offset, source),
        }
    }
    fn weak(&self) -> AllocationRef {
        match self {
            Self::Host(memory) => AllocationRef::Host(Arc::downgrade(memory)),
            #[cfg(feature = "cuda")]
            Self::Cuda(memory) => AllocationRef::Cuda(Arc::downgrade(memory)),
        }
    }
}

enum AllocationRef {
    Host(Weak<HostMemory>),
    #[cfg(feature = "cuda")]
    Cuda(Weak<crate::cuda::CudaMemory>),
}
impl AllocationRef {
    fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Host(a), Self::Host(b)) => Weak::ptr_eq(a, b),
            #[cfg(feature = "cuda")]
            (Self::Cuda(a), Self::Cuda(b)) => Weak::ptr_eq(a, b),
            #[cfg(feature = "cuda")]
            _ => false,
        }
    }
}

pub(crate) struct Registration {
    pub(crate) gpu_direct_routes: std::sync::atomic::AtomicU8,
    pub(crate) internal: bool,
    #[cfg(feature = "metrics")]
    pub(crate) metric_transports: std::sync::atomic::AtomicU16,
    #[cfg(feature = "gds")]
    pub(crate) gds: Mutex<crate::transport::gds::BufferSlot>,
    #[cfg(feature = "cuda")]
    pub(crate) fabric: std::sync::OnceLock<crate::cuda::fabric::Registration>,
    pub(crate) descriptor: RemoteRegion,
    allocation: MemoryBacking,
    allocation_offset: usize,
    #[cfg(feature = "rdma")]
    active: AtomicBool,
    budget: Option<Arc<Mutex<MemoryUsage>>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        #[cfg(feature = "cuda")]
        if let Some(r) = self.fabric.get_mut() {
            if let Err(e) = r.retire() {
                log::error!("retaining MNNVL registration: {e}");
                std::mem::forget(self.allocation.clone());
                return;
            }
        }
        #[cfg(feature = "gds")]
        if self
            .gds
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .close()
            .is_err()
        {
            // Failed native release retains the allocation and its capacity.
            std::mem::forget(self.allocation.clone());
            return;
        }
        if let Some(budget) = &self.budget {
            let mut usage = budget.lock().unwrap_or_else(|p| p.into_inner());
            usage.regions -= 1;
            usage.bytes -= self.descriptor.length;
        }
    }
}

#[derive(Debug, Default)]
struct MemoryUsage {
    #[cfg(all(
        feature = "io-uring",
        not(any(feature = "cuda", feature = "rdma")),
        target_os = "linux"
    ))]
    file_mapping_fault: Option<Error>,
    regions: usize,
    bytes: usize,
}

/// Held before an owned allocation is constructed, or while a batch prepares
/// to publish new ranges. Published registrations take over its charges.
struct PendingRegistration<'a> {
    backing_charged: bool,
    usage: &'a Mutex<MemoryUsage>,
    regions: usize,
    bytes: usize,
}

impl Drop for PendingRegistration<'_> {
    fn drop(&mut self) {
        if self.regions != 0 && !self.backing_charged {
            let mut usage = self.usage.lock().unwrap_or_else(|p| p.into_inner());
            usage.regions -= self.regions;
            usage.bytes -= self.bytes;
        }
    }
}

pub(crate) struct MemoryRegistry {
    #[cfg(feature = "metrics")]
    pub(crate) metrics: std::sync::OnceLock<Weak<crate::metrics::Recorder>>,
    epoch: SourceEpoch,
    max_regions: usize,
    max_bytes: usize,
    budget: Arc<Mutex<MemoryUsage>>,
    entries: Mutex<RegistryEntries>,
}

struct RegistryEntries {
    next_id: u64,
    regions: BTreeMap<u64, RegistryEntry>,
    retained: Vec<RetainedRange>,
}

struct RetainedRange {
    registration: Weak<Registration>,
    allocation: AllocationRef,
    address: u64,
    end: u64,
}

struct RegistrationPlan {
    input: usize,
    address: u64,
    end: u64,
    id: u64,
    references: usize,
}

struct RegistryEntry {
    memory: RegisteredMemory,
    references: usize,
}

impl MemoryRegistry {
    pub(crate) fn new(epoch: SourceEpoch, max_regions: usize, max_bytes: usize) -> Self {
        Self {
            #[cfg(feature = "metrics")]
            metrics: Default::default(),
            epoch,
            max_regions,
            max_bytes,
            budget: Arc::default(),
            entries: Mutex::new(RegistryEntries {
                next_id: 1,
                regions: BTreeMap::new(),
                retained: Vec::new(),
            }),
        }
    }

    fn reserve(&self, regions: usize, bytes: usize) -> Result<PendingRegistration<'_>> {
        let mut usage = self
            .budget
            .lock()
            .map_err(|_| Error::Internal("memory budget lock poisoned"))?;
        let total_regions = usage
            .regions
            .checked_add(regions)
            .filter(|&v| v <= self.max_regions)
            .ok_or(Error::ResourceExhausted)?;
        let total_bytes = usage
            .bytes
            .checked_add(bytes)
            .filter(|&v| v <= self.max_bytes)
            .ok_or(Error::ResourceExhausted)?;
        usage.regions = total_regions;
        usage.bytes = total_bytes;
        Ok(PendingRegistration {
            backing_charged: false,
            usage: &self.budget,
            regions,
            bytes,
        })
    }

    pub(crate) fn register_owned(
        &self,
        length: usize,
        permission: Permission,
        create: impl FnOnce() -> Result<HostMemory>,
        publish: impl FnOnce(&[RegisteredMemory]) -> Result<()>,
    ) -> Result<RegisteredMemory> {
        checked_range(0, length, length)?;
        // A new, exclusively owned allocation cannot share another entry.
        let reservation = self.reserve(1, length)?;
        let host = create()?;
        #[cfg(all(
            feature = "io-uring",
            not(any(feature = "cuda", feature = "rdma")),
            target_os = "linux"
        ))]
        let (host, reservation) = {
            let mut host = host;
            let mut reservation = reservation;
            let backing = host
                .backing
                .get_mut()
                .map_err(|_| Error::Internal("host backing lock"))?;
            if let HostBacking::FileDestination(owner) = &mut backing.bytes {
                owner.charge = Some((Arc::clone(&self.budget), length));
                reservation.backing_charged = true;
            }
            (host, reservation)
        };
        let memory = MemoryBacking::Host(Arc::new(host));
        let result = self.register_reserved_batch(
            &[(memory, 0, length)],
            permission,
            crate::Transport::Unspec,
            false,
            Some(reservation),
            publish,
        );
        #[cfg(all(
            feature = "io-uring",
            not(any(feature = "cuda", feature = "rdma")),
            target_os = "linux"
        ))]
        if result.is_err() {
            self.check_file_mapping_retirements()?;
        }
        result?
            .pop()
            .ok_or(Error::Internal("single registration returned no handle"))
    }

    pub(crate) fn register_host_batch(
        &self,
        ranges: &[(Arc<HostMemory>, usize, usize)],
        permission: Permission,
        publish: impl FnOnce(&[RegisteredMemory]) -> Result<()>,
    ) -> Result<Vec<RegisteredMemory>> {
        let mut allocations = Vec::new();
        allocations
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        for (allocation, offset, length) in ranges {
            allocations.push((
                MemoryBacking::Host(Arc::clone(allocation)),
                *offset,
                *length,
            ));
        }
        self.register_batch(
            &allocations,
            permission,
            crate::Transport::Unspec,
            false,
            publish,
        )
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn register_cuda_batch(
        &self,
        ranges: &[(Arc<crate::cuda::CudaMemory>, usize, usize)],
        permission: Permission,
        publish: impl FnOnce(&[RegisteredMemory]) -> Result<()>,
    ) -> Result<Vec<RegisteredMemory>> {
        let mut allocations = Vec::new();
        allocations
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        for (allocation, offset, length) in ranges {
            allocations.push((
                MemoryBacking::Cuda(Arc::clone(allocation)),
                *offset,
                *length,
            ));
        }
        self.register_batch(
            &allocations,
            permission,
            crate::Transport::Unspec,
            false,
            publish,
        )
    }

    pub(crate) fn register_batch(
        &self,
        ranges: &[(MemoryBacking, usize, usize)],
        permission: Permission,
        route: crate::Transport,
        internal: bool,
        publish: impl FnOnce(&[RegisteredMemory]) -> Result<()>,
    ) -> Result<Vec<RegisteredMemory>> {
        self.register_reserved_batch(ranges, permission, route, internal, None, publish)
    }

    fn register_reserved_batch(
        &self,
        ranges: &[(MemoryBacking, usize, usize)],
        permission: Permission,
        route: crate::Transport,
        internal: bool,
        reserved: Option<PendingRegistration<'_>>,
        publish: impl FnOnce(&[RegisteredMemory]) -> Result<()>,
    ) -> Result<Vec<RegisteredMemory>> {
        let mut plans: Vec<RegistrationPlan> = Vec::new();
        let mut selections = Vec::new();
        let mut registered: Vec<RegisteredMemory> = Vec::new();
        let mut unpublished = Vec::new();
        let mut result = Vec::new();
        plans
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        selections
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        unpublished
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        registered
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        result
            .try_reserve_exact(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?;
        entries
            .retained
            .retain(|entry| entry.registration.strong_count() != 0);
        let mut next_id = entries.next_id;
        let mut added_regions = 0usize;
        let mut added_bytes = 0usize;
        for (input, (allocation, offset, length)) in ranges.iter().enumerate() {
            checked_range(*offset, *length, allocation.len())?;
            let address = allocation
                .base_address()
                .checked_add(*offset as u64)
                .ok_or(Error::InvalidRange)?;
            let end = address
                .checked_add(*length as u64)
                .ok_or(Error::InvalidRange)?;
            let allocation_ref = allocation.weak();
            if entries.retained.iter().any(|previous| {
                address < previous.end
                    && previous.address < end
                    && !previous.allocation.ptr_eq(&allocation_ref)
            }) || plans.iter().any(|previous| {
                address < previous.end
                    && previous.address < end
                    && !ranges[previous.input].0.weak().ptr_eq(&allocation_ref)
            }) {
                return Err(Error::RegistrationConflict);
            }
            if let Some(index) = plans
                .iter()
                .position(|plan| plan.address == address && plan.end == end)
            {
                plans[index].references = plans[index]
                    .references
                    .checked_add(1)
                    .ok_or(Error::ResourceExhausted)?;
                selections.push(index);
                continue;
            }
            let existing = entries.regions.values().find(|entry| {
                entry.memory.base_address() == address && entry.memory.len() == *length
            });
            let (id, references) = if let Some(entry) = existing {
                if entry.memory.0.internal != internal
                    || entry.memory.0.descriptor.profile.route != route
                {
                    return Err(Error::RegistrationConflict);
                }
                (
                    entry.memory.id(),
                    entry
                        .references
                        .checked_add(1)
                        .ok_or(Error::ResourceExhausted)?,
                )
            } else {
                let id = next_id;
                next_id = next_id.checked_add(1).ok_or(Error::ResourceExhausted)?;
                added_regions += 1;
                added_bytes = added_bytes
                    .checked_add(*length)
                    .ok_or(Error::ResourceExhausted)?;
                (id, 1)
            };
            selections.push(plans.len());
            plans.push(RegistrationPlan {
                input,
                address,
                end,
                id,
                references,
            });
        }
        let mut pending = match reserved {
            Some(reservation)
                if reservation.regions == added_regions && reservation.bytes == added_bytes =>
            {
                reservation
            }
            Some(_) => return Err(Error::Internal("owned registration changed extent")),
            None => self.reserve(added_regions, added_bytes)?,
        };
        entries
            .retained
            .try_reserve(added_regions)
            .map_err(|_| Error::ResourceExhausted)?;

        // Unpublished owners are charged too: failed native cleanup can retain them.
        pending.regions = 0;
        entries.next_id = next_id;
        for plan in &plans {
            if let Some(entry) = entries.regions.get(&plan.id) {
                registered.push(entry.memory.clone());
            } else {
                let (allocation, offset, length) = &ranges[plan.input];
                let memory = RegisteredMemory(Arc::new(Registration {
                    gpu_direct_routes: Default::default(),
                    internal,
                    #[cfg(feature = "metrics")]
                    metric_transports: Default::default(),
                    #[cfg(feature = "gds")]
                    gds: Mutex::default(),
                    #[cfg(feature = "cuda")]
                    fabric: Default::default(),
                    descriptor: RemoteRegion {
                        epoch: self.epoch,
                        id: plan.id,
                        address: plan.address,
                        length: *length,
                        permission,
                        memory_type: allocation.memory_type(),
                        gpu_direct_routes: Default::default(),
                        ipc_exportable: allocation.ipc_exportable(),
                        fabric: None,
                        hp_registered: false,
                        profile: crate::segment::RegionProfile {
                            route,
                            node: match allocation {
                                MemoryBacking::Host(h) => match h.location {
                                    MemoryLocation::Cpu(n) => n,
                                    _ => None,
                                },
                                #[cfg(feature = "cuda")]
                                MemoryBacking::Cuda(c) => match c.location {
                                    MemoryLocation::Cuda { device, .. } => {
                                        u32::try_from(device).ok()
                                    }
                                    _ => None,
                                },
                            },
                        },
                    },
                    allocation: allocation.clone(),
                    allocation_offset: *offset,
                    #[cfg(feature = "rdma")]
                    active: AtomicBool::new(true),
                    budget: (!pending.backing_charged).then(|| Arc::clone(&self.budget)),
                }));
                entries.retained.push(RetainedRange {
                    registration: Arc::downgrade(&memory.0),
                    allocation: allocation.weak(),
                    address: plan.address,
                    end: plan.end,
                });
                unpublished.push(memory.clone());
                registered.push(memory);
            }
        }
        publish(&unpublished).inspect_err(|_| {
            #[cfg(feature = "rdma")]
            for memory in &unpublished {
                memory.0.active.store(false, Ordering::Release);
            }
        })?;
        #[cfg(feature = "metrics")]
        if let Some(metrics) = self.metrics.get().and_then(Weak::upgrade) {
            for m in &unpublished {
                metrics.registration(m, true);
            }
        }
        // Native preparation completed; lookup visibility and duplicate bumps commit together.
        for (plan, memory) in plans.iter().zip(&registered) {
            entries.regions.insert(
                plan.id,
                RegistryEntry {
                    memory: memory.clone(),
                    references: plan.references,
                },
            );
        }
        for index in selections {
            result.push(registered[index].clone());
        }
        Ok(result)
    }

    pub(crate) fn unregister(&self, memory: &RegisteredMemory) -> Result<bool> {
        self.check_owner(memory)?;
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?;
        let entry = entries
            .regions
            .get_mut(&memory.id())
            .ok_or(Error::RegionNotFound)?;
        entry.references -= 1;
        let last = entry.references == 0;
        if last {
            #[cfg(feature = "metrics")]
            if let Some(metrics) = self.metrics.get().and_then(Weak::upgrade) {
                metrics.registration(memory, false);
            }
            #[cfg(feature = "rdma")]
            entry.memory.0.active.store(false, Ordering::Release);
            entries.regions.remove(&memory.id());
        }
        Ok(last)
    }

    pub(crate) fn check_owner(&self, memory: &RegisteredMemory) -> Result<()> {
        if memory.0.descriptor.epoch != self.epoch {
            return Err(Error::ForeignRegistration);
        }
        Ok(())
    }

    pub(crate) fn get(&self, id: u64) -> Result<RegisteredMemory> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?;
        entries
            .regions
            .get(&id)
            .map(|entry| entry.memory.clone())
            .ok_or(Error::RegionNotFound)
    }

    pub(crate) fn descriptors(&self, hp_enabled: bool) -> Result<Vec<RemoteRegion>> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?;
        Ok(entries
            .regions
            .values()
            .filter(|entry| {
                !entry.memory.0.internal && entry.memory.permission() != Permission::LocalOnly
            })
            .map(|entry| {
                let mut descriptor = entry.memory.0.descriptor;
                descriptor.gpu_direct_routes = crate::GpuDirectRoutes::from_bits(
                    entry
                        .memory
                        .0
                        .gpu_direct_routes
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                #[cfg(feature = "cuda")]
                {
                    descriptor.fabric = entry
                        .memory
                        .0
                        .fabric
                        .get()
                        .and_then(|r| r.share.as_ref())
                        .map(|s| s.location);
                }
                descriptor.hp_registered = descriptor.profile.permits(crate::Transport::HpTcp)
                    && hp_enabled
                    && crate::transport::hp_tcp::host(&entry.memory)
                    && matches!(
                        descriptor.permission,
                        Permission::RemoteRead | Permission::RemoteReadWrite
                    );
                descriptor
            })
            .collect())
    }

    pub(crate) fn resolve_address(
        &self,
        address: u64,
        length: usize,
    ) -> Result<(RegisteredMemory, usize)> {
        if length == 0 || address.checked_add(length as u64).is_none() {
            return Err(Error::InvalidRange);
        }
        let entries = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?;
        entries
            .regions
            .values()
            .filter_map(|entry| {
                entry
                    .memory
                    .0
                    .descriptor
                    .offset_of(address, length)
                    .map(|offset| (entry.memory.clone(), offset))
            })
            .min_by_key(|(memory, _)| (memory.base_address(), Reverse(memory.len())))
            .ok_or(Error::RegionNotFound)
    }

    #[cfg(feature = "gds")]
    pub(crate) fn close_gds_buffers(&self) -> Result<()> {
        let buffers: Vec<_> = self
            .entries
            .lock()
            .map_err(|_| Error::Internal("registry lock poisoned"))?
            .regions
            .values()
            .map(|e| e.memory.clone())
            .collect();
        let mut result = Ok(());
        for memory in buffers {
            result = result.and(crate::transport::gds::BufferLease::retire(&memory));
        }
        result
    }

    #[cfg(all(
        feature = "io-uring",
        not(any(feature = "cuda", feature = "rdma")),
        target_os = "linux"
    ))]
    pub(crate) fn check_file_mapping_retirements(&self) -> Result<()> {
        let usage = self
            .budget
            .lock()
            .map_err(|_| Error::Internal("memory budget lock poisoned"))?;
        match &usage.file_mapping_fault {
            Some(error) => Err(error.for_report()),
            None => Ok(()),
        }
    }

    pub(crate) fn usage(&self) -> Result<(usize, usize)> {
        let usage = self
            .budget
            .lock()
            .map_err(|_| Error::Internal("memory budget lock poisoned"))?;
        Ok((usage.regions, usage.bytes))
    }
}

#[cfg(test)]
#[path = "../tests/unit/memory.rs"]
mod tests;
