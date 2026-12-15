//! TENT-aligned RDMA multi-rail slice geometry.
#![forbid(unsafe_code)]

use crate::{Error, Result};

// Geometry follows TENT planRdmaSlices.
/// Bounded slice geometry shared by multi-rail dispatch and work-request batching.
pub(super) fn plan_rdma_slices(length: usize, base: usize, cap: usize) -> Result<(usize, usize)> {
    if length == 0
        || length > u32::MAX as usize
        || !(1..=64 << 20).contains(&base)
        || !(1..=64).contains(&cap)
    {
        return Err(Error::InvalidRange);
    }
    let initial = length.div_ceil(base).min(cap);
    let block = length.div_ceil(initial).div_ceil(base) * base;
    let mut count = length.div_ceil(block);
    if count > 1 && (length - (count - 1) * block) * 4 < block {
        count -= 1;
    }
    Ok((block, count))
}

/// Partition `length` into `(offset, slice_len)` tuples matching [`plan_rdma_slices`].
#[cfg(test)]
pub(super) fn slice_ranges(length: usize, base: usize, cap: usize) -> Result<Vec<(usize, usize)>> {
    let (block, count) = plan_rdma_slices(length, base, cap)?;
    let mut out = Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| Error::ResourceExhausted)?;
    for index in 0..count {
        let offset = index * block;
        let len = if index + 1 == count {
            length - offset
        } else {
            block
        };
        out.push((offset, len));
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../../../tests/unit/transport/rdma/slice.rs"]
mod tests;
