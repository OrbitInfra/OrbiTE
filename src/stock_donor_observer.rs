//! Measurement-only, read-only residency observations. No production measurement uses this build.
use std::os::fd::AsRawFd;

pub(crate) fn enabled() -> bool {
    std::env::var_os("ORBITE_OBSERVE_STOCK_DONORS").is_some()
}

/// Count fully covered, resident base pages without faulting any payload data.
#[allow(unsafe_code)]
pub(crate) fn observe(role: &str, address: usize, length: usize) {
    if !enabled() || length < 32 << 20 {
        return;
    }
    // SAFETY: sysconf receives one recognized constant and no pointer.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        eprintln!("DONOR_ERROR role={role} sysconf");
        return;
    }
    let page = page as usize;
    let start = address.next_multiple_of(page);
    let end = address + length;
    let size = (end - start) / page * page;
    let mut pages = vec![0u8; size / page];
    // SAFETY: callers own the live mapped byte range for this instant. mincore
    // copies residency flags only, one per base page, to the sized output array.
    let rc = unsafe { libc::mincore(start as *mut _, size, pages.as_mut_ptr()) };
    if rc == 0 {
        let resident = pages.iter().filter(|v| **v & 1 != 0).count() * page;
        eprintln!("DONOR_MEMORY role={role} length={length} eligible_extent={size} resident={resident}");
    } else {
        eprintln!("DONOR_ERROR role={role} mincore={}", std::io::Error::last_os_error());
    }
}

#[allow(unsafe_code)]
pub(crate) fn observe_file(file: &std::fs::File, length: usize) {
    if !enabled() || length < 32 << 20 {
        return;
    }
    // SAFETY: only a new read-only, nonpopulated view of the live regular fd is created.
    let ptr = unsafe { libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
    if ptr == libc::MAP_FAILED {
        eprintln!("DONOR_ERROR file_mmap={}",std::io::Error::last_os_error());
        return;
    }
    observe("file_cache_other_owner",ptr as usize,length);
    // SAFETY: this matches the complete observation-only mapping allocated above.
    if unsafe { libc::munmap(ptr,length) } != 0 {
        eprintln!("DONOR_ERROR file_munmap={}",std::io::Error::last_os_error());
    }
}
