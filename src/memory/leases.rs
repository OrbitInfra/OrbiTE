//! Shared-read / exclusive-write range lease tracker for host memory.
//!
//! Separates short-lived CPU copy leases (which run unlocked during `memcpy` and
//! serialize only conflicting overlapping CPU accesses via a condvar) from
//! asynchronous native DMA leases (which fail fast with `Error::Unavailable` on
//! conflict). Concurrent readers (both CPU and read-only DMA) share overlapping
//! ranges without blocking each other.
#![forbid(unsafe_code)]

use std::ops::Range;

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LeaseKind {
    Cpu,
    Dma,
}

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    range: Range<usize>,
    write: bool,
    kind: LeaseKind,
}

/// Range lease conflict result distinguishing fast-fail DMA conflicts from
/// short-lived CPU copy conflicts that callers may wait on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Conflict {
    None,
    Cpu,
    Dma,
}

#[inline]
fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

#[derive(Default)]
pub(crate) struct RangeLeases {
    next_id: u64,
    entries: Vec<Entry>,
}

impl RangeLeases {
    /// Inspect whether acquiring `(range, write)` conflicts with any active lease.
    ///
    /// - A read (`write == false`) conflicts only with overlapping **write** leases.
    /// - A write (`write == true`) conflicts with any overlapping read or write lease.
    #[inline]
    pub(crate) fn conflict(&self, range: &Range<usize>, write: bool) -> Conflict {
        let mut cpu_conflict = false;
        for entry in &self.entries {
            if overlaps(range, &entry.range) && (write || entry.write) {
                if entry.kind == LeaseKind::Dma {
                    return Conflict::Dma;
                }
                cpu_conflict = true;
            }
        }
        if cpu_conflict {
            Conflict::Cpu
        } else {
            Conflict::None
        }
    }

    /// Acquire a single range lease assuming conflict checks already passed.
    pub(crate) fn insert(
        &mut self,
        range: Range<usize>,
        write: bool,
        kind: LeaseKind,
    ) -> Result<u64> {
        self.entries
            .try_reserve(1)
            .map_err(|_| Error::ResourceExhausted)?;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.entries.push(Entry {
            id,
            range,
            write,
            kind,
        });
        Ok(id)
    }

    /// Release one lease by its unique ID.
    #[inline]
    pub(crate) fn remove(&mut self, id: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            self.entries.swap_remove(pos);
        }
    }

    /// Acquire exclusive DMA leases for a batch of disjoint ranges (used by CUDA local copy).
    #[cfg(feature = "cuda")]
    pub(crate) fn insert_dma_writes(&mut self, ranges: &[Range<usize>]) -> Result<()> {
        self.entries
            .try_reserve(ranges.len())
            .map_err(|_| Error::ResourceExhausted)?;
        for range in ranges {
            self.next_id = self.next_id.wrapping_add(1).max(1);
            self.entries.push(Entry {
                id: self.next_id,
                range: range.clone(),
                write: true,
                kind: LeaseKind::Dma,
            });
        }
        Ok(())
    }

    /// Release exclusive DMA write leases matching a sorted slice of disjoint ranges.
    #[cfg(feature = "cuda")]
    pub(crate) fn remove_dma_writes(&mut self, ranges: &[Range<usize>]) {
        self.entries.retain(|entry| {
            !(entry.kind == LeaseKind::Dma
                && entry.write
                && ranges
                    .binary_search_by_key(&entry.range.start, |x| x.start)
                    .is_ok())
        });
    }
}
