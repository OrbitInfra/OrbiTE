use std::alloc::{Layout, alloc, dealloc};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::sync::Arc;

use io_uring::{opcode, squeue, types};

use super::FileRequest;
use crate::memory::DmaLease;
use crate::{Error, Result, TransferOp};

pub(super) struct Bounce {
    pub(super) ptr: NonNull<u8>,
    storage: Allocation,
}

enum Allocation {
    Heap(Layout),
    Mapping(std::mem::ManuallyDrop<Box<crate::platform::numa::MappedMemory>>),
}

const HUGE_PAGE: usize = 2 << 20;

#[allow(unsafe_code)]
// SAFETY: Bounce uniquely owns stable aligned bytes. Moving it never moves those
// bytes. Pool leases or the task’s CQE protect access for the entire native use.
unsafe impl Send for Bounce {}
impl Bounce {
    #[allow(unsafe_code)]
    pub(super) fn new(length: usize, alignment: usize) -> Result<Self> {
        let layout = Layout::from_size_align(length, alignment).map_err(|_| Error::InvalidRange)?;
        // SAFETY: file admission validated nonzero length, and Layout checked alignment.
        let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(Error::ResourceExhausted)?;
        Ok(Self {
            ptr,
            storage: Allocation::Heap(layout),
        })
    }

    // Match the destination's offset within a huge page so whole PMDs can
    // move even when the transfer starts inside its registered allocation.
    #[allow(unsafe_code)]
    pub(super) fn mapped(
        length: usize,
        destination: usize,
        native: &'static crate::platform::numa::Numa,
    ) -> Result<Self> {
        let capacity = length.checked_add(HUGE_PAGE).ok_or(Error::InvalidRange)?;
        let mapping = crate::platform::numa::MappedMemory::anonymous(capacity, native)?;
        let base = mapping.address;
        let offset = destination.wrapping_sub(base.as_ptr() as usize) % HUGE_PAGE;
        // SAFETY: offset is strictly less than the extra space reserved above.
        let ptr = unsafe { base.cast::<u8>().add(offset) };
        // SAFETY: ptr and length cover the private, page-aligned direct I/O range.
        // Keep the payload in one VMA for page publication. Its unused alignment
        // padding must not be populated as part of the first or last huge page.
        unsafe { libc::madvise(ptr.as_ptr().cast(), length, libc::MADV_HUGEPAGE) };
        Ok(Self {
            ptr,
            storage: Allocation::Mapping(std::mem::ManuallyDrop::new(Box::new(mapping))),
        })
    }

    #[cfg(all(test, not(any(feature = "cuda", feature = "rdma"))))]
    #[allow(unsafe_code)]
    pub(super) fn mapping_residency(&self) -> std::io::Result<(usize, usize, usize)> {
        let Allocation::Mapping(owner) = &self.storage else {
            return Err(std::io::Error::other(
                "expected private direct read mapping",
            ));
        };
        // SAFETY: sysconf reads the local page size without a user pointer.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(std::io::Error::other)?;
        let start = self.ptr.as_ptr() as usize - owner.address.as_ptr() as usize;
        let end = start + PRIVATE_READ_BYTES;
        assert!(end <= owner.length && start % page == 0 && end % page == 0);
        let mut pages = vec![0u8; owner.length.div_ceil(page)];
        // SAFETY: the original live mapping owns this entire range including
        // alignment padding. mincore writes one byte per page into pages.
        if unsafe {
            libc::mincore(
                owner.address.as_ptr().cast(),
                owner.length,
                pages.as_mut_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let resident = |p: &[u8]| p.iter().filter(|v| **v & 1 != 0).count() * page;
        let payload = resident(&pages[start / page..end / page]);
        Ok((owner.length, payload, resident(&pages) - payload))
    }

    pub(super) fn release_mapping(&mut self) -> Result<()> {
        if let Allocation::Mapping(owner) = &mut self.storage {
            owner.close()?;
        }
        Ok(())
    }

    fn matches_destination(&self, destination: usize) -> bool {
        matches!(self.storage, Allocation::Mapping(_))
            && self.ptr.as_ptr() as usize % HUGE_PAGE == destination % HUGE_PAGE
    }

    // Trim only whole PMDs, including when the public range starts inside a PMD.
    pub(super) fn cold_span(&self) -> (usize, usize) {
        let end = self.ptr.as_ptr() as usize + PRIVATE_READ_BYTES;
        let aligned_end = end - end % HUGE_PAGE;
        (aligned_end - IDLE_DISCARD_BYTES, IDLE_DISCARD_BYTES)
    }

    #[allow(unsafe_code)]
    pub(super) fn discard_idle_pages(&self) -> bool {
        let (start, len) = self.cold_span();
        // SAFETY: the span is wholly inside the drained, exclusively owned scratch slot.
        unsafe { libc::madvise(start as *mut _, len, libc::MADV_DONTNEED) == 0 }
    }

    #[cfg(test)]
    #[allow(unsafe_code)]
    pub(super) fn idle_residency(&self) -> std::io::Result<(usize, usize)> {
        // SAFETY: sysconf reads the process-wide page size without a user pointer.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(std::io::Error::other)?;
        let addr = self.ptr.as_ptr() as usize;
        let base = addr & !(page - 1);
        let len = (addr - base + PRIVATE_READ_BYTES).next_multiple_of(page);
        let mut vec = vec![0u8; len / page];
        // SAFETY: base and len cover the live cache allocation rounded to OS
        // pages. vec contains one output byte per page. The pool lock prevents reuse.
        if unsafe { libc::mincore(base as *mut _, len, vec.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let resident = |pages: &[u8]| pages.iter().filter(|v| **v & 1 != 0).count() * page;
        let (cold, bytes) = self.cold_span();
        let first = (cold - base) / page;
        let discarded = resident(&vec[first..first + bytes / page]);
        Ok((resident(&vec), discarded))
    }

    fn pageable(
        transport: &super::IoUringTransport,
        length: usize,
        alignment: usize,
        direct_read: bool,
    ) -> Result<Self> {
        // Faulting every base page during GUP dominates a large, fresh direct
        // READ buffer. Only advise complete 2 MiB units of private scratch.
        // The kernel can always satisfy this hint with ordinary pages.
        const HUGE: usize = 2 << 20;
        let advise = direct_read && length >= HUGE;
        let buffer = if advise && alignment < HUGE {
            match (transport.allocate)(length, HUGE) {
                Err(Error::ResourceExhausted) => (transport.allocate)(length, alignment)?,
                result => result?,
            }
        } else {
            (transport.allocate)(length, alignment)?
        };
        if advise && buffer.ptr.as_ptr() as usize % HUGE == 0 {
            // SAFETY: the pointer is huge-page aligned and exclusively owned.
            // The hinted extent only includes complete units inside the allocation.
            #[allow(unsafe_code)]
            unsafe {
                libc::madvise(
                    buffer.ptr.as_ptr().cast(),
                    length / HUGE * HUGE,
                    libc::MADV_HUGEPAGE,
                );
            }
        }
        Ok(buffer)
    }
}

impl Drop for Bounce {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        match &mut self.storage {
            Allocation::Heap(layout) => {
                // SAFETY: exact allocator, pointer and layout, before submit or after drain.
                unsafe { dealloc(self.ptr.as_ptr(), *layout) };
            }
            Allocation::Mapping(owner) => {
                if let Err(error) = owner.close() {
                    // Keep the original mapping owner. Its cached result forbids
                    // retrying a partially successful native release.
                    log::error!("retaining direct read staging mapping: {error}");
                } else {
                    // SAFETY: this Box has a unique owner. close() records its
                    // terminal outcome, so dropping it will not unmap twice.
                    unsafe {
                        std::mem::ManuallyDrop::drop(owner);
                    }
                }
            }
        }
    }
}

enum Scratch {
    Slot(super::pool::Slot),
    Pageable {
        buffer: Bounce,
        _charge: super::pool::Charge,
    },
}
impl Scratch {
    fn acquire(
        transport: &super::IoUringTransport,
        length: usize,
        alignment: usize,
        direct_read: bool,
    ) -> Result<Self> {
        if transport.pool.enabled {
            if let Some(slot) = transport.pool.acquire(
                length,
                alignment,
                super::pool::Access::Host,
                super::pool::Slab::host,
            )? {
                return Ok(Self::Slot(slot));
            }
        }
        let charge = transport.pool.charge(length)?;
        let buffer = Bounce::pageable(transport, length, alignment, direct_read)?;
        Ok(Self::Pageable {
            buffer,
            _charge: charge,
        })
    }

    /// Give each padding element a slice of one scratch lease before submitting
    /// the vector to the kernel. A protected READ submits its own contiguous buffer.
    #[allow(unsafe_code)]
    fn bind_padding(
        transport: &super::IoUringTransport,
        iovecs: &mut [libc::iovec],
        operation: TransferOp,
    ) -> Result<Option<Self>> {
        let length = iovecs
            .iter()
            .filter(|v| v.iov_base.is_null())
            .map(|v| v.iov_len)
            .sum();
        if length == 0 {
            return Ok(None);
        }
        let scratch = Self::acquire(transport, length, 4096, false)?;
        let base = scratch.address().as_ptr();
        if operation == TransferOp::Write {
            // SAFETY: this exclusive lease covers every padding byte. An idle
            // slot may contain data from a previous READ.
            unsafe { base.write_bytes(0, length) };
        }
        let mut offset = 0;
        for iov in iovecs.iter_mut().filter(|v| v.iov_base.is_null()) {
            iov.iov_base = base.wrapping_add(offset).cast();
            offset += iov.iov_len;
        }
        Ok(Some(scratch))
    }

    fn address(&self) -> NonNull<u8> {
        match self {
            Self::Slot(slot) => slot.ptr,
            Self::Pageable { buffer, .. } => buffer.ptr,
        }
    }
}

// The idle slot holds one complete scalar READ. Its CQE confirms the exact
// prefix that may be published into the caller's destination.
pub(super) const PRIVATE_READ_BYTES: usize = 64 << 20;
const READ_SPAN_BYTES: usize = 64 << 10;
pub(super) const IDLE_DISCARD_BYTES: usize = 34 << 20;
#[cfg(test)]
pub(super) static PUBLISHED_BY_MOVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(super) static RECYCLED_BY_MOVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct PrivateRead {
    // Remains the authoritative CQE source even if a recycled spare replaces
    // its mapping in the pool charge before publication.
    source: NonNull<u8>,
    native_spans: Vec<libc::iovec>,
    charge: super::pool::Charge,
    move_pages: bool,
}

impl PrivateRead {
    fn new(
        transport: &super::IoUringTransport,
        memory: DmaLease,
        file: Arc<File>,
        alignment: usize,
        segment_alignment: u64,
    ) -> Result<(Self, DmaLease, Arc<File>)> {
        let mut charge = transport
            .pool
            .charge_read(PRIVATE_READ_BYTES, Some(alignment))?;
        match Self::prepare(transport, &memory, alignment, &mut charge) {
            Ok((source, move_pages)) => Ok((
                Self {
                    source,
                    native_spans: Self::native_spans(source, alignment, segment_alignment),
                    move_pages,
                    charge,
                },
                memory,
                file,
            )),
            Err(error) => {
                if let Err(cleanup) = charge.finish() {
                    // No SQE exists. This request nevertheless owns the taken
                    // mapping and its failed native retirement. Keep this exact
                    // charge, the file and the destination's exclusive range.
                    std::mem::forget((charge, memory, file));
                    return Err(cleanup);
                }
                Err(error)
            }
        }
    }

    // Each address and each segment length must satisfy the direct fd.
    // If this partition is unavailable, the original full-length iovec still fits.
    fn native_spans(
        source: NonNull<u8>,
        alignment: usize,
        segment_alignment: u64,
    ) -> Vec<libc::iovec> {
        let mut spans = Vec::new();
        let count = PRIVATE_READ_BYTES / READ_SPAN_BYTES;
        if READ_SPAN_BYTES % alignment == 0
            && READ_SPAN_BYTES as u64 % segment_alignment == 0
            && spans.try_reserve_exact(count).is_ok()
        {
            spans.extend(
                (0..PRIVATE_READ_BYTES)
                    .step_by(READ_SPAN_BYTES)
                    .map(|offset| libc::iovec {
                        iov_base: source.as_ptr().wrapping_add(offset).cast(),
                        iov_len: READ_SPAN_BYTES,
                    }),
            );
        }
        spans
    }

    fn prepare(
        transport: &super::IoUringTransport,
        memory: &DmaLease,
        alignment: usize,
        charge: &mut super::pool::Charge,
    ) -> Result<(NonNull<u8>, bool)> {
        let destination = memory.address().as_ptr() as usize;
        // Mapped scratch only guarantees congruence modulo a huge page.
        let move_pages = alignment <= HUGE_PAGE
            && memory.can_publish_file_pages()
            && destination % alignment == 0;
        if move_pages
            && charge
                .buffer
                .as_ref()
                .is_some_and(|p| !p.matches_destination(destination))
        {
            charge.evict_buffer()?;
        }
        if charge.buffer.is_none() && move_pages {
            charge.buffer =
                Bounce::mapped(PRIVATE_READ_BYTES, destination, transport.mappings).ok();
        }
        if charge.buffer.is_none() {
            charge.buffer = Some(Bounce::pageable(
                transport,
                PRIVATE_READ_BYTES,
                alignment,
                true,
            )?);
        }
        let buffer = charge
            .buffer
            .as_ref()
            .ok_or(Error::Internal("missing direct read staging"))?;
        let move_pages = move_pages && buffer.matches_destination(destination);
        #[cfg(not(any(feature = "cuda", feature = "rdma")))]
        if move_pages {
            charge.overwrite_range = Some(super::pool::OverwriteTarget {
                owner: memory.host_owner(),
                range: destination..destination + PRIVATE_READ_BYTES,
            });
        }
        // The spare receives superseded destination pages after a full CQE.
        // Only a successful page move populates it.
        charge.spare = if move_pages {
            Bounce::mapped(PRIVATE_READ_BYTES, destination, transport.mappings).ok()
        } else {
            None
        };
        Ok((buffer.ptr, move_pages))
    }

    #[allow(unsafe_code)]
    fn publish(&mut self, memory: &DmaLease, length: usize) -> Result<()> {
        if length == memory.len() {
            #[cfg(all(test, not(any(feature = "cuda", feature = "rdma"))))]
            self.charge.record_full_cqe_residency();
            if let Some(spare) = &self.charge.spare {
                // SAFETY: the CQE confirmed every old destination byte is replaceable.
                // The fresh spare and destination are exclusive private CPU mappings.
                let moved = unsafe {
                    super::page_publish::recycle(memory.address(), spare.ptr, PRIVATE_READ_BYTES)?
                };
                #[cfg(test)]
                RECYCLED_BY_MOVE.fetch_add(moved, std::sync::atomic::Ordering::Relaxed);
                if moved != 0 {
                    // Keep the old iovec source until its authoritative bytes are published.
                    // Only the spare, containing old pages, can return to the cache.
                    std::mem::swap(&mut self.charge.spare, &mut self.charge.buffer);
                }
            }
        }
        if self.move_pages {
            // SAFETY: the charge still owns the private source, the exclusive
            // destination loan is disjoint, and the CQE confirmed these bytes.
            let _moved =
                unsafe { super::page_publish::publish(self.source, memory.address(), length)? };
            #[cfg(test)]
            PUBLISHED_BY_MOVE.fetch_add(_moved, std::sync::atomic::Ordering::Relaxed);
        } else {
            // SAFETY: the CQE initialized exactly this prefix of the disjoint
            // scratch. The exclusive destination loan covers the entire prefix.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.source.as_ptr(),
                    memory.address().as_ptr(),
                    length,
                )
            };
        }
        Ok(())
    }
}

enum HostMemory {
    One(DmaLease),
    PrivateRead {
        memory: DmaLease,
        private: Box<PrivateRead>,
    },
    Vector {
        _loans: Vec<DmaLease>,
        iovecs: Box<[libc::iovec]>,
        _padding: Option<Scratch>,
    },
}

pub(super) struct Task {
    pub(super) file: Arc<File>,
    memory: Option<HostMemory>,
    length: usize,
    bounce: Option<Scratch>,
    offset: u64,
    pub(super) result: Option<i32>,
    pub(super) late: bool,
}

impl Task {
    #[allow(unsafe_code)]
    pub(super) fn new(
        operation: TransferOp,
        request: &FileRequest,
        transport: &super::IoUringTransport,
    ) -> Result<(Self, libc::iovec)> {
        if request.parts.vectored() {
            let (loans, spans) = request.parts.borrow_ranges(|m, o, n| m.dma_lease(o, n))?;
            let mut iovecs: Vec<_> = request
                .parts
                .iter()
                .zip(spans)
                .map(|(part, span)| libc::iovec {
                    iov_base: span.map_or(std::ptr::null_mut(), |span| {
                        loans[span.loan]
                            .address()
                            .as_ptr()
                            .wrapping_add(span.offset)
                            .cast()
                    }),
                    iov_len: part.length,
                })
                .collect();
            let mut padding = None;
            if operation == TransferOp::Write {
                // WRITE submits these addresses, so check the actual padding alignment.
                padding = Scratch::bind_padding(transport, &mut iovecs, operation)?;
            }
            let (file, alignment) = request.lease.file_for_iovecs(request.offset, &iovecs)?;
            let bounce = if request.lease.is_direct_read(operation, &file) {
                // The kernel sees one aligned buffer. A null destination in the
                // scatter list advances the file position without publishing bytes.
                Some(Scratch::acquire(
                    transport,
                    request.length,
                    alignment,
                    true,
                )?)
            } else {
                if operation == TransferOp::Read {
                    padding = Scratch::bind_padding(transport, &mut iovecs, operation)?;
                }
                None
            };
            let span = libc::iovec {
                iov_base: bounce
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |b| b.address().as_ptr().cast()),
                iov_len: request.length,
            };
            return Ok((
                Self {
                    file,
                    memory: Some(HostMemory::Vector {
                        _loans: loans,
                        iovecs: iovecs.into_boxed_slice(),
                        _padding: padding,
                    }),
                    length: request.length,
                    bounce,
                    offset: request.offset,
                    result: None,
                    late: false,
                },
                span,
            ));
        }
        let part = &request.parts[0];
        let local = part.registered()?;
        let memory = local.dma_lease(part.local_offset, part.length)?;
        // CUDA-owned host memory is directly accessible after dma_lease consumes
        // its producer event. Use buffered I/O for an unaligned view, without a copy.
        #[cfg(feature = "cuda")]
        let direct_host = if local.is_cuda_pinned_host() {
            Some(request.lease.file_for_buffer(
                request.offset,
                request.length,
                memory.address().as_ptr() as usize,
            )?)
        } else {
            None
        };
        #[cfg(not(feature = "cuda"))]
        let direct_host = None;
        let host_pinned = direct_host.is_some();
        let (file, alignment) = match direct_host {
            Some(descriptor) => descriptor,
            None => request.lease.io_file(request.offset, request.length)?,
        };
        let staging_alignment = if !host_pinned && transport.pool.enabled {
            alignment.memory.max(4096)
        } else {
            alignment.memory
        };
        // A direct READ racing truncate can zero the rest of the last block
        // even when its CQE reports a shorter prefix. Keep that write private.
        let protect = request.lease.is_direct_read(operation, &file);
        if protect
            && transport.private_read_size() == Some(request.length)
            && request.length % staging_alignment == 0
        {
            let (private, memory, file) = PrivateRead::new(
                transport,
                memory,
                file,
                staging_alignment,
                alignment.segment,
            )?;
            let private = Box::new(private);
            let iov = libc::iovec {
                iov_base: private.source.as_ptr().cast(),
                iov_len: request.length,
            };
            return Ok((
                Self {
                    file,
                    memory: Some(HostMemory::PrivateRead { memory, private }),
                    length: request.length,
                    bounce: None,
                    offset: request.offset,
                    result: None,
                    late: false,
                },
                iov,
            ));
        }
        let bounce = if protect || memory.address().as_ptr() as usize % staging_alignment != 0 {
            let bounce = Scratch::acquire(transport, request.length, staging_alignment, protect)?;
            if operation == TransferOp::Write {
                // SAFETY: the exclusive loan covers all initialized WRITE bytes.
                // The fresh bounce is disjoint and has exactly that capacity.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        memory.address().as_ptr(),
                        bounce.address().as_ptr(),
                        request.length,
                    );
                }
            }
            Some(bounce)
        } else {
            None
        };
        let iov = libc::iovec {
            iov_base: bounce
                .as_ref()
                .map_or(memory.address(), Scratch::address)
                .as_ptr()
                .cast(),
            iov_len: memory.len(),
        };
        Ok((
            Self {
                file,
                memory: Some(HostMemory::One(memory)),
                length: request.length,
                bounce,
                offset: request.offset,
                result: None,
                late: false,
            },
            iov,
        ))
    }

    pub(super) fn is_private_read(&self) -> bool {
        matches!(self.memory, Some(HostMemory::PrivateRead { .. }))
    }

    pub(super) fn bytes(&self) -> usize {
        self.result.unwrap_or(0).max(0) as usize
    }

    pub(super) fn observed_error(&self, operation: TransferOp) -> Option<Error> {
        cqe_error(operation, self.result?, self.length, self.late)
    }

    pub(super) fn native_iovecs<'a>(&'a self, iov: &'a libc::iovec) -> &'a [libc::iovec] {
        match (&self.memory, &self.bounce) {
            (Some(HostMemory::PrivateRead { private, .. }), _)
                if !private.native_spans.is_empty() =>
            {
                private.native_spans.as_slice()
            }
            (Some(HostMemory::Vector { iovecs, .. }), None) => iovecs,
            _ => std::slice::from_ref(iov),
        }
    }

    pub(super) fn entry(
        &self,
        operation: TransferOp,
        iov: &libc::iovec,
        index: usize,
    ) -> squeue::Entry {
        entry(
            &self.file,
            self.offset,
            operation,
            self.native_iovecs(iov),
            index,
        )
    }
    /// Retire private staging without publishing bytes or releasing the destination loan.
    pub(super) fn finish_staging(&mut self) -> Result<()> {
        if let Some(HostMemory::PrivateRead { private, .. }) = &mut self.memory {
            private.charge.finish()?;
        }
        Ok(())
    }

    pub(super) fn retire_unsubmitted(mut self) -> Result<()> {
        let result = self.finish_staging();
        if result.is_err() {
            // An uncertain mapping teardown retains its fd, loan and staging charge.
            std::mem::forget(self);
        }
        result
    }

    #[allow(unsafe_code)]
    pub(super) fn complete(&mut self, operation: TransferOp, result: i32, late: bool) -> bool {
        let Some(memory) = &mut self.memory else {
            return false;
        };
        if result > 0 && result as usize > self.length {
            return false;
        }
        if operation == TransferOp::Read && result > 0 {
            let length = result as usize;
            match (&mut *memory, &self.bounce) {
                (HostMemory::PrivateRead { memory, private }, _) => {
                    if private.publish(memory, length).is_err() {
                        return false;
                    }
                }
                (HostMemory::One(memory), Some(bounce)) => {
                    // SAFETY: this CQE initialized length disjoint scratch bytes.
                    // The exclusive destination loan covers the checked prefix.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bounce.address().as_ptr(),
                            memory.address().as_ptr(),
                            length,
                        )
                    };
                }
                (HostMemory::Vector { iovecs, .. }, Some(bounce)) => {
                    let mut copied = 0;
                    for iov in iovecs {
                        let n = iov.iov_len.min(length - copied);
                        if n == 0 {
                            break;
                        }
                        if !iov.iov_base.is_null() {
                            // SAFETY: the CQE covers this scratch prefix and the retained
                            // loan covers this destination. Padding has a null address.
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    bounce.address().as_ptr().add(copied),
                                    iov.iov_base.cast(),
                                    n,
                                )
                            };
                        }
                        copied += n;
                    }
                }
                (_, None) => (),
            }
        }
        if self.finish_staging().is_err() {
            // Quarantine the entire batch before returning the destination loan.
            return false;
        }
        self.result = Some(result);
        self.late = late;
        // Publish only after releasing this CQE's exclusive range. Another task
        // in the same ring can still be using its own disjoint range.
        self.bounce.take();
        self.memory.take();
        true
    }
}

pub(super) fn entry(
    file: &File,
    offset: u64,
    operation: TransferOp,
    iov: &[libc::iovec],
    index: usize,
) -> squeue::Entry {
    let fd = types::Fd(file.as_raw_fd());
    let entry = match operation {
        TransferOp::Read => opcode::Readv::new(fd, iov.as_ptr(), iov.len() as u32)
            .offset(offset)
            .build(),
        TransferOp::Write => opcode::Writev::new(fd, iov.as_ptr(), iov.len() as u32)
            .offset(offset)
            .build(),
    };
    entry.user_data(index as u64)
}

pub(super) fn cqe_error(
    operation: TransferOp,
    result: i32,
    length: usize,
    late: bool,
) -> Option<Error> {
    match result {
        code if code < 0 => Some(Error::Backend {
            operation: "io_uring CQE",
            code,
        }),
        bytes if bytes as usize != length => Some(Error::Io(std::io::Error::new(
            if operation == TransferOp::Read {
                std::io::ErrorKind::UnexpectedEof
            } else {
                std::io::ErrorKind::WriteZero
            },
            "short io_uring completion",
        ))),
        _ if late => Some(Error::Timeout),
        _ => None,
    }
}
