use super::*;
use crate::platform::numa::{NATIVE, Numa};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn failed_idle_unmap_keeps_reserved_bytes_after_eviction_and_last_drop() -> Result<()> {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static FAIL: Numa = Numa {
        unmap: |_, _| {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Err(Error::Io(std::io::Error::from_raw_os_error(libc::EIO)))
        },
        ..NATIVE
    };
    let bytes = super::super::task::PRIVATE_READ_BYTES;
    for stage in ["close", "admission", "drop"] {
        let pool = Pool::new(IoUringConfig::default(), bytes)?;
        let state = Arc::downgrade(&pool.state);
        let mut active = pool.charge_read(bytes, Some(4096))?;
        active.buffer = Some(Bounce::mapped(bytes, 0, &FAIL)?);
        active.finish()?;
        drop(active);
        let before = CALLS.load(Ordering::SeqCst);
        assert_eq!(pool.stats().idle_read_bytes, bytes);
        if stage == "admission" {
            assert!(matches!(pool.charge(1), Err(Error::Unavailable(_))));
        }
        if stage != "drop" {
            for _ in 0..2 {
                assert!(matches!(
                    pool.close(),
                    Err(Error::Unquiesced {
                        code: libc::EIO,
                        ..
                    })
                ));
                assert!(matches!(pool.charge(1), Err(Error::Unavailable(_))));
                let stats = pool.stats();
                assert_eq!((stats.pageable_bytes, stats.idle_read_bytes), (0, bytes));
            }
        }
        drop(pool);
        assert_eq!(CALLS.load(Ordering::SeqCst), before + 1);
        let retained = state
            .upgrade()
            .expect("the failed mapping and its charge survive final drop");
        let retained = retained.lock().unwrap();
        assert!(retained.fault.is_some() && retained.idle_buffer.is_some());
        assert_eq!(retained.stats.idle_read_bytes, bytes);
    }
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn drained_private_slot_releases_34_mib_of_whole_pages() -> Result<()> {
    const SIZE: usize = super::super::task::PRIVATE_READ_BYTES;
    // SAFETY: sysconf returns the process page size without accessing user memory.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
    for residue in [0, page] {
        let mut buffer = Bounce::mapped(SIZE, residue, &NATIVE)?;
        let address = buffer.ptr.as_ptr();
        // SAFETY: the mapping exclusively owns SIZE writable bytes at address.
        unsafe { address.write_bytes(0xa5, SIZE) };
        assert!(buffer.discard_idle_pages());
        let mut vec = vec![0u8; SIZE / page];
        // SAFETY: both residues give a page-aligned readable mapping; vec has a
        // byte per page. No other owner can change its residency during this test.
        let rc = unsafe { libc::mincore(address.cast(), SIZE, vec.as_mut_ptr()) };
        assert_eq!(rc, 0);
        let end = (address as usize + SIZE) & !((2 << 20) - 1);
        let bytes = super::super::task::IDLE_DISCARD_BYTES;
        let start = (end - bytes - address as usize) / page;
        assert!(vec.iter().enumerate().all(|(index, value)| {
            (*value & 1 == 0) == (start..start + bytes / page).contains(&index)
        }));
        buffer.release_mapping()?;
    }
    Ok(())
}
