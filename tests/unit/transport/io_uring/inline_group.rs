use super::*;

pub(super) fn directory(variable: &str) -> Option<PathBuf> {
    let path = std::env::var_os(variable).map(PathBuf::from);
    if path.is_none() {
        assert!(!required(), "{variable} must select the real filesystem");
        eprintln!("skipping real file control without {variable}");
    }
    path
}

fn warm(f: &Fixture, trace: &Mutex<Trace>) -> Result<()> {
    trace.lock().unwrap().wait_ready = true;
    assert!(
        f.run(TransferOp::Read, &[f.request(128, 0, 1)])?
            .is_complete()
    );
    *trace.lock().unwrap() = Trace::default();
    Ok(())
}

const PAGE: usize = 4096;

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[path = "rollback.rs"]
mod rollback;

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
fn large_direct_read_with_failed_scratch_unmap_retains_admission_and_mapping() -> Result<()> {
    check_failed_scratch_unmap(None)
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
fn partial_direct_read_with_failed_unmap_keeps_every_owner() -> Result<()> {
    // Each failed native unmap deliberately retains a full mapping and charge.
    // Reap a separate process for each scenario to bound the test suite's RSS.
    const CASE: &str = "ORBITE_TEST_PARTIAL_READ_UNMAP";
    if let Ok(case) = std::env::var(CASE) {
        return check_failed_scratch_unmap(Some(&case));
    }
    for case in ["rejected-push", "zero-enter", "one-consumed"] {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "transport::io_uring::tests::inline::group::partial_direct_read_with_failed_unmap_keeps_every_owner", "--nocapture"])
            .env(CASE, case)
            .status()?;
        assert!(status.success(), "{case}");
    }
    Ok(())
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
fn check_failed_scratch_unmap(partial: Option<&str>) -> Result<()> {
    use crate::platform::numa::{NATIVE, Numa};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    static ARMED: AtomicBool = AtomicBool::new(false);
    static WARM_FAILURES: AtomicUsize = AtomicUsize::new(0);
    static NEW_FAILURES: AtomicUsize = AtomicUsize::new(0);
    fn fail(counter: &AtomicUsize) -> Result<()> {
        counter.fetch_add(1, Ordering::SeqCst);
        Err(Error::Io(std::io::Error::from_raw_os_error(libc::EIO)))
    }
    static WARM: Numa = Numa {
        unmap: |address, length| {
            if ARMED.load(Ordering::SeqCst) {
                fail(&WARM_FAILURES)
            } else {
                (NATIVE.unmap)(address, length)
            }
        },
        ..NATIVE
    };
    static NEW: Numa = Numa {
        unmap: |_, _| fail(&NEW_FAILURES),
        ..NATIVE
    };
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = 64 << 20;
    let (mut f, trace, start) = direct_fixture(&dir, &vec![0x39; SIZE], true)?;
    let set_mapping_ops = |f: &mut Fixture, ops: &'static Numa| {
        Arc::get_mut(&mut f.engine)
            .unwrap()
            .io_uring
            .as_mut()
            .unwrap()
            .mappings = ops;
    };
    if partial.is_some() {
        // Mappings keep the table they were allocated with. A full CQE may
        // recycle destination pages and swap the new spare with the warm prefix.
        set_mapping_ops(&mut f, &WARM);
        assert!(
            f.run(TransferOp::Read, &[f.request(start, 0, SIZE)])?
                .is_complete()
        );
        assert_eq!(trace.lock().unwrap().pushes, [1]);
        *trace.lock().unwrap() = Trace::default();
    }
    ARMED.store(true, Ordering::SeqCst);
    set_mapping_ops(&mut f, &NEW);
    let recycled_before = task::RECYCLED_BY_MOVE.load(Ordering::Relaxed);
    let expected_receipts = match partial {
        Some("rejected-push") => {
            trace.lock().unwrap().reject_push = Some((1, libc::ENOSPC));
            0
        }
        Some("zero-enter") => {
            trace.lock().unwrap().submit_limit = Some(0);
            0
        }
        Some("one-consumed") => {
            trace.lock().unwrap().submit_limit = Some(1);
            1
        }
        None => 1,
        Some(other) => panic!("unknown partial unmap scenario: {other}"),
    };
    let (receipt_sender, receipt) = std::sync::mpsc::sync_channel(1);
    let (resume, released) = std::sync::mpsc::sync_channel(1);
    resume.send(()).unwrap();
    trace.lock().unwrap().hold_read_receipt = Some((receipt_sender, released));
    let mut batch = f.engine.submit_async(
        TransferOp::Read,
        &f.segment,
        &[f.request(start, 0, SIZE)],
        None,
        TIMEOUT,
    )?;
    let state = batch.wait(TIMEOUT)?;
    let task = batch.task_status(0)?;
    let native_bytes = receipt.try_recv().ok();
    assert_eq!(native_bytes, (expected_receipts == 1).then_some(SIZE));
    let recycled = task::RECYCLED_BY_MOVE.load(Ordering::Relaxed) - recycled_before;
    let warm_failed = usize::from(partial.is_some() && recycled > 0);
    let failures = || {
        (
            WARM_FAILURES.load(Ordering::SeqCst),
            NEW_FAILURES.load(Ordering::SeqCst),
        )
    };
    assert_eq!(failures(), (warm_failed, 1 - warm_failed));
    if partial == Some("one-consumed") && std::env::var_os("ORBITE_REQUIRE_PAGE_MOVE").is_some() {
        assert!(recycled > 0, "one-consumed requires a real page recycle");
    }
    assert!(!state.locally_drained && !task.locally_drained);
    assert_eq!((state.completed_tasks, state.transferred_bytes), (0, 0));
    let Error::Unquiesced { operation, code } = task.failure.unwrap().error else {
        panic!("failed mapping retirement must keep the task unquiesced");
    };
    // A consumed entry quarantines its ring. Before consumption the individual
    // task carries the mapping error directly. The pool retains EIO in both cases.
    assert_eq!(
        (operation, code),
        if expected_receipts == 1 {
            ("io_uring drain", -libc::EPROTO)
        } else {
            ("staging host munmap", libc::EIO)
        }
    );
    assert!(matches!(batch.free(), Err(Error::BatchBusy)));
    drop(batch);
    let stats = f.engine.stats()?;
    assert_eq!(stats.inflight_bytes, SIZE);
    let file = stats.io_uring.unwrap();
    assert_eq!((file.pageable_bytes, file.idle_read_bytes), (SIZE, 0));
    {
        let observed = trace.lock().unwrap();
        // An unsubmitted Task retains its failed mapping and loan on its own.
        // A consumed entry whose completion cannot retire keeps the whole ring.
        assert_eq!(observed.alive.upgrade().is_some(), expected_receipts == 1);
        assert_eq!(observed.pushes, [1]);
        assert_eq!(
            observed.submits,
            usize::from(partial != Some("rejected-push"))
        );
        assert_eq!(observed.reaps, expected_receipts);
    }
    assert!(f.memory.read(start, &mut [0]).is_err());
    assert!(f.memory.write(start, &[1]).is_err());
    f.memory.write(0, &[1])?;
    let pool = &f.engine.io_uring.as_ref().unwrap().pool;
    for _ in 0..2 {
        assert!(matches!(pool.charge(1), Err(Error::Unavailable(_))));
        assert!(matches!(
            pool.close(),
            Err(Error::Unquiesced {
                code: libc::EIO,
                ..
            })
        ));
        assert_eq!(failures(), (warm_failed, 1 - warm_failed));
    }
    assert!(matches!(
        f.engine.close_file_segment(&f.segment, Duration::ZERO),
        Err(Error::Timeout)
    ));
    eprintln!(
        "retirement case={} CQE={native_bytes:?} recycled_bytes={recycled} warm_unmap_failures={} new_unmap_failures={} locally_drained={} retained_bytes={}",
        partial.unwrap_or("cold"),
        failures().0,
        failures().1,
        task.locally_drained,
        file.pageable_bytes
    );
    Ok(())
}

fn direct_fixture(
    dir: &Path,
    image: &[u8],
    ready: bool,
) -> Result<(Fixture, Arc<Mutex<Trace>>, usize)> {
    let (mut f, trace) = observed_at(dir, image, ready, false, false)?;
    f.memory = f.engine.register_memory(
        vec![0x9a; image.len() + 2 * PAGE].into_boxed_slice(),
        Permission::LocalOnly,
    )?;
    let base = f.memory.base_address();
    let start = (base.next_multiple_of(PAGE as u64) - base) as usize + PAGE;
    Ok((f, trace, start))
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
fn large_direct_read_keeps_alignment_padding_nonresident() -> Result<()> {
    check_direct_read_padding(true)
}

// Run on the parent revision with this test patch to measure both sides of the change.
#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
#[ignore = "paired baseline footprint recorder"]
fn record_large_direct_read_alignment_padding() -> Result<()> {
    check_direct_read_padding(false)
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
fn check_direct_read_padding(strict: bool) -> Result<()> {
    use std::sync::atomic::Ordering;
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = 64 << 20;
    const PMD: usize = 2 << 20;
    let image: Vec<_> = (0..SIZE).map(|i| ((i >> 12) ^ i) as u8).collect();
    let (mut f, trace) = observed_at(&dir, &image, true, false, false)?;
    f.engine.unregister_memory(&f.memory)?;
    let span = SIZE + 2 * PMD;
    f.memory = f
        .engine
        .register_memory(vec![0xa5; span].into_boxed_slice(), Permission::LocalOnly)?;
    let base = f.memory.base_address() as usize;
    let pool = &f.engine.io_uring.as_ref().unwrap().pool;
    pool.observe_mapping();
    let mut block = vec![0; 64 << 10];
    for residue in [0, PAGE, PMD / 2, PMD - PAGE] {
        let offset = (residue + PMD - base % PMD) % PMD;
        let start = if offset == 0 { PMD } else { offset };
        assert_eq!((base + start) % PMD, residue);
        // Adjacent transfer ranges overlap across cases. Reset registered bytes for guard checks.
        for i in (0..span).step_by(block.len()) {
            block.fill(0xa5);
            let n = block.len().min(span - i);
            f.memory.write(i, &block[..n])?;
        }
        for cycle in 0..2 {
            *trace.lock().unwrap() = Trace::default();
            let moved0 = task::PUBLISHED_BY_MOVE.load(Ordering::Relaxed);
            let recycled0 = task::RECYCLED_BY_MOVE.load(Ordering::Relaxed);
            let full = f.run(TransferOp::Read, &[f.request(start, 0, SIZE)])?;
            assert!(full.is_complete() && full.locally_drained);
            assert_eq!(full.transferred_bytes, SIZE);
            let t = trace.lock().unwrap();
            assert_eq!(t.pushes, [1]);
            assert_eq!((t.submits, t.reaps), (1, 1));
            drop(t);
            let [
                (extent, cqe_payload, cqe_outside),
                (idle_extent, idle_payload, idle_outside),
            ] = pool.full_and_idle_mapping()?;
            let published = task::PUBLISHED_BY_MOVE.load(Ordering::Relaxed) - moved0;
            let recycled = task::RECYCLED_BY_MOVE.load(Ordering::Relaxed) - recycled0;
            eprintln!(
                "READ_MAPPING residue={residue} cycle={cycle} extent={extent} cqe_payload={cqe_payload} cqe_outside={cqe_outside} idle_payload={idle_payload} idle_outside={idle_outside} published={published} recycled={recycled}"
            );
            assert_eq!((extent, idle_extent), (SIZE + PMD, SIZE + PMD));
            assert_eq!(
                (cqe_payload, idle_payload),
                (SIZE, SIZE - task::IDLE_DISCARD_BYTES)
            );
            assert!(cqe_outside <= PMD && idle_outside <= PMD);
            if strict {
                assert_eq!((cqe_outside, idle_outside), (0, 0));
            }
            if std::env::var_os("ORBITE_REQUIRE_PAGE_MOVE").is_some() {
                assert!(published >= SIZE && recycled >= SIZE);
            }
            for i in (0..span).step_by(block.len()) {
                let n = block.len().min(span - i);
                f.memory.read(i, &mut block[..n])?;
                assert!(block[..n].iter().enumerate().all(|(j, value)| {
                    *value
                        == if (start..start + SIZE).contains(&(i + j)) {
                            image[i + j - start]
                        } else {
                            0xa5
                        }
                }));
            }
        }
    }
    Ok(())
}

#[test]
fn a_scalar_read_larger_than_the_cache_slot_uses_its_full_sized_bounce() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let size = task::PRIVATE_READ_BYTES + PAGE;
    let image = vec![0x63; size];
    let (f, trace, start) = direct_fixture(&dir, &image, true)?;
    // The current public cap is 64 MiB. Give the backend a valid larger fd
    // and memory loan directly to exercise its independent scratch-size check.
    let op = TransferOp::Read;
    let (lease, offset) = f.engine.files.admit(&f.segment, op, 0, size)?;
    let request = FileRequest {
        parts: crate::segment::file::FileParts::One(crate::segment::file::FilePart {
            local: Some(f.memory.clone()),
            local_offset: start,
            length: size,
            #[cfg(feature = "gds")]
            buffer: None,
        }),
        selection: crate::runtime::transport_selector::SelectionResult::plain(Transport::IoUring),
        lease,
        offset,
        length: size,
    };
    let io = f.engine.io_uring.as_ref().unwrap();
    let submitted = io
        .start_host(op, &[request], 1, Instant::now() + TIMEOUT, false, None)
        .map_err(|failure| failure.error)?;
    let report = submitted.finish(op, None);
    assert!(report.is_complete() && report.locally_drained);
    assert_eq!(report.transferred_bytes, size);
    assert_eq!(io.stats().idle_read_bytes, 0);
    assert_eq!(trace.lock().unwrap().pushes, [1]);
    let mut actual = vec![0; f.memory.len()];
    f.memory.read(0, &mut actual)?;
    assert!(actual[..start].iter().all(|&b| b == 0x9a));
    assert!(actual[start..start + size] == image);
    assert!(actual[start + size..].iter().all(|&b| b == 0x9a));
    Ok(())
}

#[test]
fn large_direct_read_with_negative_cqe_preserves_the_entire_destination() -> Result<()> {
    check_large_direct_read(None, false)
}

#[test]
fn large_direct_read_after_truncate_publishes_only_the_confirmed_prefix() -> Result<()> {
    for prefix in [(16 << 20) - 1, (16 << 20) + 511, (64 << 20) - 1] {
        check_large_direct_read(Some(prefix), false)?;
    }
    Ok(())
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
fn overwrite_donates_only_superseded_resident_pages_before_short_or_negative_reads() -> Result<()> {
    for short in [None, Some((31 << 20) + 511), Some((64 << 20) - 1)] {
        check_large_direct_read(short, true)?;
    }
    Ok(())
}

#[cfg(not(any(feature = "cuda", feature = "rdma")))]
#[test]
fn a_new_host_owner_at_the_same_payload_address_cannot_donate() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = task::PRIVATE_READ_BYTES;
    let image: Vec<_> = (0..SIZE).map(|i| ((i >> 12) ^ i) as u8).collect();
    let (f, _) = observed_at(&dir, &image, true, false, false)?;
    let pool = &f.engine.io_uring.as_ref().unwrap().pool;
    let len = SIZE + 2 * PAGE;
    let old_owner = Arc::new(crate::HostMemory::for_file_registration(
        vec![0x9a; len].into(),
        Arc::downgrade(pool),
    )?);
    let old_identity = Arc::as_ptr(&old_owner);
    let old =
        f.engine
            .register_host_memory(Arc::clone(&old_owner), 0, len, Permission::LocalOnly)?;
    let base = old.base_address();
    let address = base.next_multiple_of(PAGE as u64) + PAGE as u64;
    let request = TransferRequest::new(Transport::IoUring, address, 0, SIZE);
    assert!(f.run(TransferOp::Read, &[request])?.is_complete());
    f.engine.unregister_memory(&old)?;
    drop(old);
    assert!(pool.has_overwrite_target());
    // Reuse exactly the old payload mapping while changing the owner identity,
    // without relying on the kernel to choose the same address on a fresh mmap.
    let allocation =
        Arc::try_unwrap(old_owner).map_err(|_| Error::Internal("old host owner still borrowed"))?;
    let new_owner = Arc::new(allocation);
    assert_ne!(old_identity, Arc::as_ptr(&new_owner));
    let new = f
        .engine
        .register_host_memory(new_owner, 0, len, Permission::LocalOnly)?;
    assert_eq!(new.base_address(), base);
    let before = pool.idle_read_residency()?;
    assert_eq!(before.2, 0);
    let replacement: Vec<_> = (0..len).map(|i| ((i >> 10) ^ i) as u8).collect();
    new.write(0, &replacement)?;
    // A raw-address match would have consumed this marker even on a kernel
    // without UFFDIO_MOVE. Its survival proves the move was never attempted.
    assert!(pool.has_overwrite_target());
    assert_eq!(pool.idle_read_residency()?, before);
    assert_eq!(pool.moved_on_overwrite(), 0);
    let mut chunk = vec![0; 64 << 10];
    for at in (0..len).step_by(chunk.len()) {
        let n = chunk.len().min(len - at);
        new.read(at, &mut chunk[..n])?;
        assert!(chunk[..n] == replacement[at..at + n]);
    }
    eprintln!(
        "OVERWRITE_IDENTITY same_payload=true same_owner=false move_attempted=false moved_bytes=0"
    );
    Ok(())
}

// Truncation is applied after admission, before kernel submission. The negative
// receipt is injected only after the kernel has already written into its iovec.
fn check_large_direct_read(truncate: Option<usize>, donate: bool) -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = 64 << 20;
    let image: Vec<_> = (0..SIZE)
        .map(|i| 0x80 | (((i >> 12) ^ i) & 0x7f) as u8)
        .collect();
    let (f, trace, start) = direct_fixture(&dir, &image, true)?;
    let original: Vec<_> = (0..64 * 1024)
        .map(|i: usize| ((i ^ (i >> 8)) & 0x7f) as u8)
        .collect();
    for at in (0..f.memory.len()).step_by(original.len()) {
        f.memory
            .write(at, &original[..original.len().min(f.memory.len() - at)])?;
    }
    #[cfg(any(feature = "cuda", feature = "rdma"))]
    assert!(!donate);
    #[cfg(not(any(feature = "cuda", feature = "rdma")))]
    if donate {
        let full = f.run(TransferOp::Read, &[f.request(start, 0, SIZE)])?;
        assert!(full.is_complete() && full.locally_drained);
        let pool = &f.engine.io_uring.as_ref().unwrap().pool;
        assert_eq!(pool.idle_read_residency()?.2, 0);
        f.memory.write(start, &original[..PAGE])?;
        assert_eq!(pool.moved_on_overwrite(), 0);
        let bytes: Vec<_> = original
            .iter()
            .copied()
            .cycle()
            .take(f.memory.len())
            .collect();
        f.memory.write(0, &bytes)?;
        let moved = pool.moved_on_overwrite();
        let (_, resident, cold_resident) = pool.idle_read_residency()?;
        assert_eq!(cold_resident, moved);
        assert_eq!(resident, SIZE - task::IDLE_DISCARD_BYTES + moved);
        if std::env::var_os("ORBITE_REQUIRE_PAGE_MOVE").is_some() {
            assert_eq!(moved, task::IDLE_DISCARD_BYTES);
        }
        let mut before_read = vec![0; bytes.len()];
        f.memory.read(0, &mut before_read)?;
        assert_eq!(before_read, bytes);
        f.memory.write(0, &bytes)?;
        assert_eq!(pool.moved_on_overwrite(), moved);
        *trace.lock().unwrap() = Trace::default();
        eprintln!(
            "OVERWRITE_RECEIPT moved={moved} cold_resident={cold_resident} next_short={truncate:?}"
        );
    }
    if let Some(prefix) = truncate {
        trace.lock().unwrap().truncate_to = Some(prefix as u64);
    } else {
        trace.lock().unwrap().read_bytes_before_eio = Some(8 << 20);
    }
    let mut batch = f.engine.submit_async(
        TransferOp::Read,
        &f.segment,
        &[TransferRequest::new(
            Transport::IoUring,
            f.memory.base_address() + start as u64,
            0,
            SIZE,
        )],
        None,
        TIMEOUT,
    )?;
    let status = batch.wait(TIMEOUT)?;
    let task = batch.task_status(0)?;
    let prefix = truncate.unwrap_or(0);
    assert_eq!(
        f.engine.file_segment_info(&f.segment)?.direct_io,
        Some(true)
    );
    assert!(status.locally_drained && task.locally_drained);
    assert_eq!(
        (task.state, task.transferred_bytes),
        (TaskState::Failed, prefix)
    );
    assert_eq!(
        (status.completed_tasks, status.transferred_bytes),
        (0, prefix)
    );
    let failure = task.failure.unwrap();
    let error = &failure.error;
    if truncate.is_some() {
        assert!(trace.lock().unwrap().truncate_to.is_none());
        assert!(matches!(error, Error::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
    } else {
        assert!(trace.lock().unwrap().read_bytes_before_eio.is_none());
        assert!(matches!(error, Error::Backend { code, .. } if *code == -libc::EIO));
    }
    let mut actual = vec![0; original.len()];
    let mut expected = original.clone();
    for at in (0..f.memory.len()).step_by(original.len()) {
        let len = actual.len().min(f.memory.len() - at);
        expected[..len].copy_from_slice(&original[..len]);
        let lo = at.max(start);
        let hi = (at + len).min(start + prefix);
        if lo < hi {
            expected[lo - at..hi - at].copy_from_slice(&image[lo - start..hi - start]);
        }
        f.memory.read(at, &mut actual[..len])?;
        assert!(
            actual[..len] == expected[..len],
            "destination changed in chunk at {at}"
        );
    }
    batch.free()?;
    let stats = f.engine.stats()?;
    let file = stats.io_uring.unwrap();
    assert_eq!(
        (stats.inflight_bytes, file.pageable_bytes, file.active_slots),
        (0, 0, 0)
    );
    Ok(())
}

#[test]
fn large_direct_read_reuses_only_one_private_prefix_and_publishes_exact_short_cqes() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = task::PRIVATE_READ_BYTES;
    let image: Vec<_> = (0..SIZE).map(|i| ((i ^ (i >> 8)) & 127) as u8).collect();
    let (f, trace, start) = direct_fixture(&dir, &image, true)?;
    let sentinel = vec![0xa5; f.memory.len()];
    let mut actual = vec![0; sentinel.len()];
    let mut receipts = Vec::new();
    let mut enters = Vec::new();
    let destination = f.memory.base_address() as usize + start;
    let boundary = SIZE - task::IDLE_DISCARD_BYTES - destination % (2 << 20);
    let moved_before = task::PUBLISHED_BY_MOVE.load(std::sync::atomic::Ordering::Relaxed);
    let recycled_before = task::RECYCLED_BY_MOVE.load(std::sync::atomic::Ordering::Relaxed);
    let pool = &f.engine.io_uring.as_ref().unwrap().pool;
    for prefix in [SIZE, boundary - 11, boundary, boundary + 511, SIZE - 1] {
        *trace.lock().unwrap() = Trace::default();
        fs::write(&f.path, &image)?;
        f.memory.write(0, &sentinel)?;
        trace.lock().unwrap().truncate_to = Some(prefix as u64);
        let mut batch = f.engine.submit_async(
            TransferOp::Read,
            &f.segment,
            &[f.request(start, 0, SIZE)],
            None,
            TIMEOUT,
        )?;
        let status = batch.wait(TIMEOUT)?;
        assert!(status.locally_drained);
        assert_eq!(status.completed_tasks, usize::from(prefix == SIZE));
        assert_eq!(status.transferred_bytes, prefix);
        batch.free()?;
        f.memory.read(0, &mut actual)?;
        assert!(actual[..start] == sentinel[..start]);
        assert!(actual[start..start + prefix] == image[..prefix]);
        assert!(actual[start + prefix..] == sentinel[start + prefix..]);
        let observed = trace.lock().unwrap();
        assert_eq!(observed.pushes, [1]);
        assert_eq!((observed.submits, observed.reaps), (1, 1));
        receipts.push(observed.reaps);
        enters.push(observed.submits);
        drop(observed);
        let stats = f.engine.stats()?.io_uring.unwrap();
        assert_eq!((stats.pageable_bytes, stats.idle_read_bytes), (0, SIZE));
        let (before, resident, discarded_resident) = pool.idle_read_residency()?;
        assert_eq!(discarded_resident, 0);
        assert!(resident <= SIZE - task::IDLE_DISCARD_BYTES + 65536);
        if prefix == SIZE {
            eprintln!("idle direct READ pages: {before} -> {resident} resident bytes");
            if std::env::var_os("ORBITE_REQUIRE_TRIM_RECEIPT").is_some() {
                assert!(before >= SIZE && resident <= 32 << 20);
            }
        }
    }
    let moved = task::PUBLISHED_BY_MOVE.load(std::sync::atomic::Ordering::Relaxed) - moved_before;
    let recycled =
        task::RECYCLED_BY_MOVE.load(std::sync::atomic::Ordering::Relaxed) - recycled_before;
    eprintln!(
        "direct READ page publication: {moved} confirmed bytes moved; {recycled} old bytes recycled"
    );
    if std::env::var_os("ORBITE_REQUIRE_PAGE_MOVE").is_some() {
        assert!(moved >= SIZE && recycled >= SIZE);
    }
    eprintln!("private READ receipts {receipts:?}; contiguous idle span; enters {enters:?}");
    assert_eq!(receipts, [1; 5]);
    let _competing = pool.charge(EngineConfig::default().max_inflight_bytes)?;
    assert_eq!(pool.stats().idle_read_bytes, 0);
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn idle_direct_read_ring_yields_its_fd_to_larger_and_scalar_submissions() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const CHILD: &str = "ORBITE_IDLE_RING_FD_LIMIT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let run = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "transport::io_uring::tests::inline::group::idle_direct_read_ring_yields_its_fd_to_larger_and_scalar_submissions"])
            .env(CHILD, "1")
            .output()?;
        let out = String::from_utf8_lossy(&run.stdout);
        let err = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success() && out.contains("1 passed"),
            "{out}\n{err}"
        );
        return Ok(());
    }
    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: limit is initialized and this child runs only the fd pressure test.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let image: Vec<_> = (0..8 * PAGE).map(|i| (i % 251) as u8).collect();
    for width in [8, 1] {
        let (f, trace, start) = direct_fixture(&dir, &image, true)?;
        warm(&f, &trace)?;
        trace.lock().unwrap().allow_reuse = true;
        let reqs: Vec<_> = (0..8)
            .map(|i| f.request(start + i * PAGE, (i * PAGE) as u64, PAGE))
            .collect();
        let mut b =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &reqs[..2], None, TIMEOUT)?;
        assert_eq!(b.wait(TIMEOUT)?.completed_tasks, 2);
        b.free()?;
        assert!(trace.lock().unwrap().alive.upgrade().is_some());
        let mut expected = vec![0x9a; f.memory.len()];
        f.memory.write(0, &expected)?;
        let mut held = Vec::new();
        loop {
            match fs::File::open("/dev/null") {
                Ok(fd) => held.push(fd),
                Err(e) if e.raw_os_error() == Some(libc::EMFILE) => break,
                Err(e) => return Err(e.into()),
            }
        }
        let mut b =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &reqs[..width], None, TIMEOUT)?;
        let st = b.wait(TIMEOUT)?;
        assert_eq!(
            (st.completed_tasks, st.transferred_bytes),
            (width, width * PAGE)
        );
        b.free()?;
        drop(held);
        // Growing evicts before setup. An unrelated scalar setup retries once.
        let t = trace.lock().unwrap();
        assert_eq!(t.setups, if width == 8 { 2 } else { 3 });
        assert_eq!(t.submits, 2);
        drop(t);
        expected[start..start + width * PAGE].copy_from_slice(&image[..width * PAGE]);
        let mut actual = vec![0; expected.len()];
        f.memory.read(0, &mut actual)?;
        assert_eq!(actual, expected);
    }
    Ok(())
}

#[test]
fn drained_direct_read_ring_is_bounded_and_short_cqes_retire_it() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image = vec![0x76; 8 * PAGE];
    let (f, trace, start) = direct_fixture(&dir, &image, true)?;
    warm(&f, &trace)?;
    trace.lock().unwrap().allow_reuse = true;
    assert_eq!(
        f.engine.file_segment_info(&f.segment)?.direct_io,
        Some(true)
    );
    let reqs: Vec<_> = (0..8)
        .map(|i| f.request(start + i * PAGE, (i * PAGE) as u64, PAGE))
        .collect();
    for _ in 0..2 {
        let mut b = f
            .engine
            .submit_async(TransferOp::Read, &f.segment, &reqs, None, TIMEOUT)?;
        assert_eq!(b.wait(TIMEOUT)?.completed_tasks, 8);
        assert!(
            b.task_statuses()?
                .iter()
                .all(|t| t.transferred_bytes == PAGE && t.locally_drained)
        );
        b.free()?;
        assert_eq!(trace.lock().unwrap().setups, 1);
    }
    let mut bytes = vec![0; f.memory.len()];
    f.memory.read(0, &mut bytes)?;
    assert_eq!(&bytes[start..start + image.len()], image.as_slice());
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    f.memory.write(0, &bytes)?;
    // Shrink only after range admission, before the cached ring publishes SQEs.
    trace.lock().unwrap().truncate_before_push =
        Some((f.path.clone(), (image.len() - PAGE + 512) as u64));
    let mut b = f
        .engine
        .submit_async(TransferOp::Read, &f.segment, &reqs, None, TIMEOUT)?;
    let st = b.wait(TIMEOUT)?;
    assert!(st.locally_drained);
    assert_eq!(
        (st.completed_tasks, st.transferred_bytes),
        (7, 7 * PAGE + 512)
    );
    let prefix = 7 * PAGE + 512;
    bytes[start..start + prefix].copy_from_slice(&image[..prefix]);
    let mut actual = vec![0; bytes.len()];
    f.memory.read(0, &mut actual)?;
    assert_eq!(actual, bytes);
    b.free()?;
    assert!(
        f.engine
            .io_uring
            .as_ref()
            .unwrap()
            .idle_read
            .lock()
            .unwrap()
            .take(8)
            .is_none()
    );
    fs::write(&f.path, &image)?;
    let mut b = f
        .engine
        .submit_async(TransferOp::Read, &f.segment, &reqs, None, TIMEOUT)?;
    assert_eq!(b.wait(TIMEOUT)?.completed_tasks, 8);
    b.free()?;
    assert_eq!(trace.lock().unwrap().setups, 2);
    f.engine.close(TIMEOUT)?;
    assert!(
        f.engine
            .io_uring
            .as_ref()
            .unwrap()
            .idle_read
            .lock()
            .unwrap()
            .take(8)
            .is_none()
    );
    Ok(())
}

#[test]
fn direct_read_group_keeps_eight_receipts_across_partial_submit_and_handoff() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image: Vec<u8> = (0..8 * PAGE).map(|i| (i % 251) as u8).collect();
    for (ready, limit) in [
        (true, None),
        (false, None),
        (true, Some(3)),
        (false, Some(3)),
    ] {
        let (f, trace, start) = direct_fixture(&dir, &image, ready)?;
        warm(&f, &trace)?;
        assert_eq!(
            f.engine.file_segment_info(&f.segment)?.direct_io,
            Some(true)
        );
        let mut expected = vec![0; f.memory.len()];
        f.memory.read(0, &mut expected)?;
        trace.lock().unwrap().submit_limit = limit;
        let requests = (0..8)
            .map(|i| f.request(start + i * PAGE, (i * PAGE) as u64, PAGE))
            .collect::<Vec<_>>();
        let workers = WORKER_STARTS.with(|n| n.get());
        let mut batch =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &requests, None, TIMEOUT)?;
        let status = batch.wait(TIMEOUT)?;
        let count = limit.unwrap_or(8) as usize;
        assert!(status.locally_drained);
        assert_eq!(
            (status.completed_tasks, status.transferred_bytes),
            (count, count * PAGE)
        );
        for (i, task) in batch.task_statuses()?.iter().enumerate() {
            assert!(task.locally_drained);
            assert_eq!(task.physical_owner, i);
            if i < count {
                assert_eq!(
                    (task.state, task.transferred_bytes),
                    (TaskState::Completed, PAGE)
                );
            } else {
                assert_eq!(task.transferred_bytes, 0);
                assert_eq!(
                    task.failure.as_ref().unwrap().remote_effect,
                    RemoteEffect::None
                );
            }
        }
        expected[start..start + count * PAGE].copy_from_slice(&image[..count * PAGE]);
        let mut bytes = vec![0; expected.len()];
        f.memory.read(0, &mut bytes)?;
        assert_eq!(bytes, expected);
        assert_eq!(fs::read(&f.path)?, image);
        assert_eq!(
            WORKER_STARTS.with(|n| n.get()) - workers,
            usize::from(!ready)
        );
        let t = trace.lock().unwrap();
        assert_eq!(t.submitter, Some(std::thread::current().id()));
        assert_eq!(t.submits, if limit.is_some() { 2 } else { 1 });
        assert_eq!(t.group_checks.len(), 1);
        assert_eq!(t.group_checks[0].0, count as u32);
        assert!(t.alive.upgrade().is_none());
        drop(t);
        batch.free()?;
        assert_eq!(f.engine.stats()?.inflight_bytes, 0);
    }
    Ok(())
}

#[test]
fn direct_groups_that_need_a_worker_keep_worker_submission() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image = vec![0x41; 4 * PAGE];
    let read = TransferOp::Read;
    // Vary just one eligibility condition from a warmed, aligned, adjacent READ.
    for (op, cold, local_offset, file_offset, length, gap) in [
        (TransferOp::Write, false, 0, 0, PAGE, 0),
        (read, true, 0, 0, PAGE, 0),
        (read, false, 0, 0, PAGE, PAGE),
        (read, false, 1, 0, PAGE, 0),
        (read, false, 0, 1, PAGE, 0),
        (read, false, 0, 0, PAGE - 1, 0),
    ] {
        let (f, trace, start) = direct_fixture(&dir, &image, true)?;
        if !cold {
            warm(&f, &trace)?;
        }
        let requests = [
            f.request(start, file_offset, length),
            f.request(
                start + PAGE + local_offset,
                file_offset + (length + gap) as u64,
                length,
            ),
        ];
        let workers = WORKER_STARTS.with(|n| n.get());
        let mut batch = f
            .engine
            .submit_async(op, &f.segment, &requests, None, TIMEOUT)?;
        assert_eq!(batch.wait(TIMEOUT)?.completed_tasks, 2);
        assert_eq!(WORKER_STARTS.with(|n| n.get()) - workers, 1);
        let t = trace.lock().unwrap();
        assert_ne!(t.submitter, Some(std::thread::current().id()));
        assert!(t.group_checks.is_empty());
        drop(t);
        batch.free()?;
    }
    Ok(())
}

#[test]
fn direct_read_copies_only_each_cqes_prefix_after_truncate() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image: Vec<_> = (0..4 * PAGE).map(|i| (i % 251) as u8).collect();
    for ready in [true, false] {
        for tail in [0, 1, 512, PAGE - 1] {
            let (f, trace, start) = direct_fixture(&dir, &image, ready)?;
            warm(&f, &trace)?;
            let mut expected = vec![0; f.memory.len()];
            f.memory.read(0, &mut expected)?;
            // Truncate after validation and before the kernel consumes any SQE.
            trace.lock().unwrap().truncate_to = Some((2 * PAGE + tail) as u64);
            let requests = (0..3)
                .map(|i| f.request(start + i * PAGE, ((i + 1) * PAGE) as u64, PAGE))
                .collect::<Vec<_>>();
            let mut batch =
                f.engine
                    .submit_async(TransferOp::Read, &f.segment, &requests, None, TIMEOUT)?;
            let status = batch.wait(TIMEOUT)?;
            assert!(status.locally_drained);
            assert_eq!(
                (status.completed_tasks, status.transferred_bytes),
                (1, PAGE + tail)
            );
            for (task, (state, n)) in batch.task_statuses()?.iter().zip([
                (TaskState::Completed, PAGE),
                (TaskState::Failed, tail),
                (TaskState::Failed, 0),
            ]) {
                assert_eq!(
                    (task.state, task.transferred_bytes, task.locally_drained),
                    (state, n, true)
                );
            }
            expected[start..start + PAGE + tail].copy_from_slice(&image[PAGE..2 * PAGE + tail]);
            let mut actual = vec![0; expected.len()];
            f.memory.read(0, &mut actual)?;
            assert_eq!(actual, expected);
            batch.free()?;
            assert_eq!(f.engine.stats()?.io_uring.unwrap().pageable_bytes, 0);
        }
    }
    Ok(())
}

#[test]
fn large_direct_read_uses_device_alignment_when_huge_alignment_is_unavailable() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HINT_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let length = 2 << 20;
    let image: Vec<_> = (0..length).map(|i| (i % 251) as u8).collect();
    for prefix in [length, length - PAGE + 511] {
        let (mut f, trace, start) = direct_fixture(&dir, &image, true)?;
        Arc::get_mut(&mut f.engine)
            .unwrap()
            .io_uring
            .as_mut()
            .unwrap()
            .allocate = |len, align| {
            if align > PAGE {
                HINT_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                Err(Error::ResourceExhausted)
            } else {
                task::Bounce::new(len, align)
            }
        };
        warm(&f, &trace)?;
        assert_eq!(
            f.engine.file_segment_info(&f.segment)?.direct_io,
            Some(true)
        );
        let mut expected = vec![0; f.memory.len()];
        f.memory.read(0, &mut expected)?;
        expected[start..start + prefix].copy_from_slice(&image[..prefix]);
        if prefix < length {
            trace.lock().unwrap().truncate_to = Some(prefix as u64);
        }
        let before = HINT_ATTEMPTS.load(Ordering::Relaxed);
        let mut batch = f.engine.submit_async(
            TransferOp::Read,
            &f.segment,
            &[f.request(start, 0, length)],
            None,
            TIMEOUT,
        )?;
        let status = batch.wait(TIMEOUT)?;
        assert_eq!(HINT_ATTEMPTS.load(Ordering::Relaxed) - before, 1);
        assert!(status.locally_drained);
        assert_eq!(status.transferred_bytes, prefix);
        assert_eq!(status.completed_tasks, usize::from(prefix == length));
        let mut received = vec![0; expected.len()];
        f.memory.read(0, &mut received)?;
        assert_eq!(received, expected);
        batch.free()?;
        assert_eq!(f.engine.stats()?.io_uring.unwrap().pageable_bytes, 0);
    }
    Ok(())
}

#[test]
fn direct_vector_read_preserves_ranges_beyond_eof_and_skips_padding() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image: Vec<_> = (0..6 * PAGE).map(|i| (i % 251) as u8).collect();
    for padding in [false, true] {
        let (f, trace, start) = direct_fixture(&dir, &image, true)?;
        let address = f.memory.base_address() + start as u64;
        let mut parts = vec![(address + (2 * PAGE) as u64, PAGE).into()];
        if padding {
            parts.push(crate::FileIoElement::Padding(PAGE));
        }
        parts.push((address, PAGE).into());
        parts.push((address + PAGE as u64, PAGE).into());
        let req = TransferRequest::file_vectored(Transport::IoUring, PAGE as u64, &parts)?;
        let second_offset = (2 + usize::from(padding)) * PAGE;
        trace.lock().unwrap().truncate_to = Some((second_offset + 512) as u64);
        let mut batch =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &[req], None, TIMEOUT)?;
        let status = batch.wait(TIMEOUT)?;
        assert!(status.locally_drained);
        assert_eq!(status.transferred_bytes, second_offset + 512 - PAGE);
        assert_eq!(batch.task_status(0)?.state, TaskState::Failed);
        let mut expected = vec![0x9a; f.memory.len()];
        expected[start + 2 * PAGE..start + 3 * PAGE].copy_from_slice(&image[PAGE..2 * PAGE]);
        expected[start..start + 512].copy_from_slice(&image[second_offset..second_offset + 512]);
        let mut actual = vec![0; expected.len()];
        f.memory.read(0, &mut actual)?;
        assert_eq!(actual, expected);
        batch.free()?;
        assert_eq!(f.engine.stats()?.io_uring.unwrap().pageable_bytes, 0);
    }
    Ok(())
}

#[test]
fn buffered_group_drains_only_the_consumed_prefix_and_preserves_gaps() -> Result<()> {
    let Some(dir) = directory("ORBITE_TMPFS_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    let image = (0..32).collect::<Vec<u8>>();
    for (op, ready) in [
        (TransferOp::Write, true),
        (TransferOp::Write, false),
        (TransferOp::Read, true),
        (TransferOp::Read, false),
    ] {
        for limit in [None, Some(3), Some(1)] {
            let (f, trace) = observed_at(&dir, &image, ready, false, false)?;
            warm(&f, &trace)?;
            let mut expected_memory = vec![0; f.memory.len()];
            f.memory.read(0, &mut expected_memory)?;
            trace.lock().unwrap().submit_limit = limit;
            let requests = (0..8)
                .map(|i| f.request(i * 2, (i * 3) as u64, 1))
                .collect::<Vec<_>>();
            let workers = WORKER_STARTS.with(|n| n.get());
            let mut batch = f
                .engine
                .submit_async(op, &f.segment, &requests, None, TIMEOUT)?;
            let status = batch.wait(TIMEOUT)?;
            let count = limit.unwrap_or(8) as usize;
            assert_eq!(
                WORKER_STARTS.with(|n| n.get()) - workers,
                usize::from(!ready)
            );
            assert_eq!(
                (
                    status.completed_tasks,
                    status.transferred_bytes,
                    status.locally_drained
                ),
                (count, count, true)
            );
            let mut expected_file = image.clone();
            for i in 0..8 {
                let task = batch.task_status(i)?;
                assert!(task.locally_drained);
                if i < count {
                    assert_eq!(
                        (task.state, task.transferred_bytes),
                        (TaskState::Completed, 1)
                    );
                    match op {
                        TransferOp::Read => expected_memory[i * 2] = image[i * 3],
                        TransferOp::Write => expected_file[i * 3] = expected_memory[i * 2],
                    }
                } else {
                    let failure = task.failure.unwrap();
                    assert_eq!(failure.remote_effect, RemoteEffect::None);
                    assert!(matches!(
                        failure.error,
                        Error::Backend {
                            operation: "io_uring submit",
                            ..
                        }
                    ));
                }
            }
            assert_eq!(fs::read(&f.path)?, expected_file);
            let mut bytes = vec![0; f.memory.len()];
            f.memory.read(0, &mut bytes)?;
            assert_eq!(bytes, expected_memory);
            let t = trace.lock().unwrap();
            let checked: Vec<_> = t.group_checks.iter().map(|(n, _)| *n as usize).collect();
            if count == 1 {
                assert!(checked.is_empty());
                assert_eq!(t.peeks, 1);
            } else {
                assert_eq!(checked, [count]);
            }
            assert_eq!(t.submitter, Some(std::thread::current().id()));
            assert_eq!(t.submits, if limit.is_some() { 2 } else { 1 });
            assert!(t.alive.upgrade().is_none());
            drop(t);
            batch.free()?;
            assert_eq!(f.engine.stats()?.inflight_bytes, 0);
        }
    }
    Ok(())
}

#[test]
fn short_buffered_read_group_preserves_each_cqe_and_destination_guard() -> Result<()> {
    let Some(dir) = directory("ORBITE_TMPFS_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    for ready in [true, false] {
        let (f, trace) = observed_at(&dir, b"abcdefgh", ready, true, false)?;
        warm(&f, &trace)?;
        // Restore the advertised range for admission. The ring factory
        // truncates it to three bytes after the requests have been prepared.
        fs::write(&f.path, b"abcdefgh")?;
        let requests = [f.request(1, 1, 4), f.request(9, 4, 2), f.request(17, 0, 3)];
        let workers = WORKER_STARTS.with(|n| n.get());
        let mut batch =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &requests, None, TIMEOUT)?;
        let status = batch.wait(TIMEOUT)?;
        assert!(status.locally_drained);
        assert_eq!((status.completed_tasks, status.transferred_bytes), (1, 5));
        let tasks = batch.task_statuses()?;
        for (task, (state, bytes)) in tasks.iter().zip([
            (TaskState::Failed, 2),
            (TaskState::Failed, 0),
            (TaskState::Completed, 3),
        ]) {
            assert_eq!(
                (task.state, task.transferred_bytes, task.locally_drained),
                (state, bytes, true)
            );
        }
        assert_eq!(
            WORKER_STARTS.with(|n| n.get()) - workers,
            usize::from(!ready)
        );
        assert_eq!(trace.lock().unwrap().submits, 1);
        let mut bytes = [0; 24];
        f.memory.read(0, &mut bytes)?;
        let mut expected = [0x9a; 24];
        expected[1..3].copy_from_slice(b"bc");
        expected[17..20].copy_from_slice(b"abc");
        assert_eq!(bytes, expected);
        batch.free()?;
        assert_eq!(f.engine.stats()?.inflight_bytes, 0);
    }
    Ok(())
}

#[test]
fn lost_group_worker_retains_only_native_effects_for_the_consumed_prefix() -> Result<()> {
    let Some(dir) = directory("ORBITE_TMPFS_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    for op in [TransferOp::Read, TransferOp::Write] {
        check_lost_group_worker(&dir, op)?;
    }
    Ok(())
}

fn check_lost_group_worker(dir: &Path, op: TransferOp) -> Result<()> {
    let (f, trace) = observed_at(dir, b"ABCDEFGH", false, false, false)?;
    warm(&f, &trace)?;
    trace.lock().unwrap().submit_limit = Some(2);
    FAIL_WORKER_START.with(|f| f.set(true));
    let requests = [f.request(0, 0, 1), f.request(2, 2, 1), f.request(4, 4, 1)];
    let batch = f
        .engine
        .submit_async(op, &f.segment, &requests, None, TIMEOUT)?;
    assert!(!batch.wait(TIMEOUT)?.locally_drained);
    for i in 0..2 {
        let task = batch.task_status(i)?;
        assert!(!task.locally_drained);
        let failure = task.failure.unwrap();
        assert!(matches!(
            failure.error,
            Error::Unquiesced {
                operation: "io_uring worker start",
                ..
            }
        ));
        assert_eq!(
            failure.remote_effect,
            match op {
                TransferOp::Read => RemoteEffect::None,
                TransferOp::Write => RemoteEffect::Unknown,
            }
        );
        assert!(matches!(
            f.memory.read(i * 2, &mut [0]),
            Err(Error::Unavailable(_))
        ));
        assert!(matches!(
            f.memory.write(i * 2, &[0]),
            Err(Error::Unavailable(_))
        ));
    }
    let tail = batch.task_status(2)?;
    assert!(tail.locally_drained);
    assert_eq!(tail.state, TaskState::Skipped);
    let mut byte = [0];
    f.memory.read(4, &mut byte)?;
    assert_eq!(byte, [0x9a]);
    f.memory.write(4, &[0x42])?;
    f.memory.read(4, &mut byte)?;
    assert_eq!(byte, [0x42]);
    let expected = match op {
        TransferOp::Read => *b"ABCDEFGH",
        TransferOp::Write => [0x9a, b'B', 0x9a, b'D', b'E', b'F', b'G', b'H'],
    };
    assert_eq!(fs::read(&f.path)?, expected);
    assert!(matches!(
        f.engine.close_file_segment(&f.segment, Duration::ZERO),
        Err(Error::Timeout)
    ));
    drop(batch);
    assert!(trace.lock().unwrap().alive.upgrade().is_some());
    assert_eq!(f.engine.stats()?.inflight_bytes, 2);
    Ok(())
}

#[test]
fn invalid_ring_receipts_keep_the_consumed_ranges_and_charges() -> Result<()> {
    let Some(dir) = directory("ORBITE_TMPFS_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    for invalid_sq_head in [false, true] {
        let (f, trace) = observed_at(&dir, b"ABCDEFGH", true, false, false)?;
        warm(&f, &trace)?;
        {
            let mut t = trace.lock().unwrap();
            t.submit_limit = Some(2);
            t.invalid_sq_head = invalid_sq_head;
            t.invalid_cqe = !invalid_sq_head;
        }
        let requests = [f.request(0, 0, 1), f.request(2, 2, 1), f.request(4, 4, 1)];
        let batch =
            f.engine
                .submit_async(TransferOp::Read, &f.segment, &requests, None, TIMEOUT)?;
        assert!(!batch.wait(TIMEOUT)?.locally_drained);
        let retained = if invalid_sq_head { 3 } else { 2 };
        for i in 0..retained {
            assert!(!batch.task_status(i)?.locally_drained);
            assert!(matches!(
                f.memory.read(2 * i, &mut [0]),
                Err(Error::Unavailable(_))
            ));
        }
        if !invalid_sq_head {
            assert!(batch.task_status(2)?.locally_drained);
            f.memory.write(4, &[0x42])?;
            let mut byte = [0];
            f.memory.read(4, &mut byte)?;
            assert_eq!(byte, [0x42]);
        }
        assert_eq!(f.engine.stats()?.inflight_bytes, retained);
    }
    Ok(())
}

#[test]
fn group_caller_excludes_cold_direct_and_oversized_work() -> Result<()> {
    if !kernel() {
        return Ok(());
    }
    for (var, op, count, size, cold) in [
        ("ORBITE_EXT4_DIR", TransferOp::Write, 2, 1, false),
        ("ORBITE_EXT4_DIR", TransferOp::Read, 2, 1, false),
        ("ORBITE_TMPFS_DIR", TransferOp::Write, 2, 1, true),
        ("ORBITE_TMPFS_DIR", TransferOp::Read, 2, 1, true),
        ("ORBITE_TMPFS_DIR", TransferOp::Write, 9, 1, false),
        ("ORBITE_TMPFS_DIR", TransferOp::Write, 8, 8193, false),
        ("ORBITE_TMPFS_DIR", TransferOp::Read, 9, 1, false),
        ("ORBITE_TMPFS_DIR", TransferOp::Read, 8, 8193, false),
    ] {
        let Some(dir) = directory(var) else { continue };
        let span = count * (size + 1);
        let (mut f, trace) = observed_at(&dir, &vec![0; span], true, false, false)?;
        if span > f.memory.len() {
            f.memory = f
                .engine
                .register_memory(vec![0x9a; span].into_boxed_slice(), Permission::LocalOnly)?;
        }
        if !cold {
            warm(&f, &trace)?;
        }
        let requests = (0..count)
            .map(|i| {
                let at = i * (size + 1);
                f.request(at, at as u64, size)
            })
            .collect::<Vec<_>>();
        let workers = WORKER_STARTS.with(|n| n.get());
        let mut batch = f
            .engine
            .submit_async(op, &f.segment, &requests, None, TIMEOUT)?;
        assert_eq!(batch.wait(TIMEOUT)?.completed_tasks, count);
        assert_eq!(WORKER_STARTS.with(|n| n.get()) - workers, 1);
        let t = trace.lock().unwrap();
        assert_ne!(t.submitter, Some(std::thread::current().id()));
        assert!(t.group_checks.is_empty());
        drop(t);
        batch.free()?;
    }
    Ok(())
}

#[test]
fn protected_scalar_reuses_one_drained_ring_and_retires_failed_ring() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    const SIZE: usize = 64 << 20;
    let image: Vec<u8> = (0..SIZE).map(|i| (i ^ (i >> 12)) as u8).collect();
    let (f, trace, start) = direct_fixture(&dir, &image, true)?;
    trace.lock().unwrap().allow_reuse = true;
    let original: Vec<u8> = (0..f.memory.len())
        .map(|i| (i.wrapping_mul(23) >> 4) as u8)
        .collect();
    let mut actual = vec![0; original.len()];
    for (index, expected_setups) in [1, 1, 1, 2].into_iter().enumerate() {
        f.memory.write(0, &original)?;
        let fail = index == 2;
        if fail {
            trace.lock().unwrap().read_bytes_before_eio = Some(SIZE - 1);
        }
        let mut batch = f.engine.submit_async(
            TransferOp::Read,
            &f.segment,
            &[f.request(start, 0, SIZE)],
            None,
            TIMEOUT,
        )?;
        let status = batch.wait(TIMEOUT)?;
        let task = batch.task_status(0)?;
        assert!(status.locally_drained && task.locally_drained);
        assert_eq!(task.transferred_bytes, if fail { 0 } else { SIZE });
        assert_eq!(status.completed_tasks, usize::from(!fail));
        if fail {
            assert!(matches!(task.failure.as_ref().map(|f| &f.error),
                Some(Error::Backend {code,..}) if *code == -libc::EIO));
        }
        batch.free()?;
        f.memory.read(0, &mut actual)?;
        assert_eq!(actual[..start], original[..start]);
        assert_eq!(actual[start + SIZE..], original[start + SIZE..]);
        assert!(
            actual[start..start + SIZE]
                == *if fail {
                    &original[start..start + SIZE]
                } else {
                    &image[..]
                }
        );
        let t = trace.lock().unwrap();
        assert_eq!(t.setups, expected_setups);
        assert_eq!((t.submits, t.reaps), (index + 1, index + 1));
        assert!(t.pushes.iter().all(|&n| n == 1));
    }
    eprintln!("PROTECTED_RING setups=1,1,1,2 one_sqe_per_read=1 failed_bytes=0");
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn scalar_ring_fd_pressure_does_not_cache_a_buffered_ext4_file() -> Result<()> {
    let Some(dir) = directory("ORBITE_EXT4_DIR") else {
        return Ok(());
    };
    if !kernel() {
        return Ok(());
    }
    // Limit descriptors only in a child process, including when the suite runs in parallel.
    const CHILD: &str = "ORBITE_SCALAR_READ_DIRECT_OPEN_FD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let run = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "transport::io_uring::tests::inline::group::scalar_ring_fd_pressure_does_not_cache_a_buffered_ext4_file", "--nocapture"])
            .env(CHILD, "1")
            .output()?;
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        return Ok(());
    }
    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: limit is initialized and this process runs only this control.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    const SIZE: usize = 64 << 20;
    let mut filler_count = None;
    for evict in [true, false] {
        let (f, trace, start) = direct_fixture(&dir, &vec![0x52; SIZE], true)?;
        trace.lock().unwrap().allow_reuse = true;
        assert!(
            f.run(TransferOp::Read, &[f.request(start, 0, SIZE)])?
                .is_complete()
        );
        assert_eq!(
            f.engine.file_segment_info(&f.segment)?.direct_io,
            Some(true)
        );
        let second_path = f.path.with_extension("second");
        let image = vec![0xac; PAGE];
        fs::write(&second_path, &image)?;
        let second = f.engine.open_file_segment(
            &format!("file://{}", second_path.display()),
            Permission::RemoteReadWrite,
        )?;
        // Pin only the ordinary fd. The first READ will probe the retained inode for O_DIRECT.
        assert_eq!(f.engine.file_segment_info(&second)?.direct_io, None);
        let mut held = Vec::new();
        loop {
            match fs::File::open("/dev/null") {
                Ok(fd) => held.push(fd),
                Err(e) if e.raw_os_error() == Some(libc::EMFILE) => break,
                Err(e) => return Err(e.into()),
            }
        }
        assert_eq!(*filler_count.get_or_insert(held.len()), held.len());
        if evict {
            assert!(
                f.engine
                    .io_uring
                    .as_ref()
                    .unwrap()
                    .idle_read
                    .lock()
                    .unwrap()
                    .evict()
            );
        }
        let requests = [f.request(start, 0, PAGE)];
        let report = f
            .engine
            .submit_and_wait(TransferOp::Read, &second, &requests, TIMEOUT)?;
        assert_eq!(
            (report.completed_requests, report.transferred_bytes),
            (0, 0)
        );
        assert!(report.locally_drained);
        assert!(matches!(report.failure.map(|failure| failure.error),
            Some(Error::Io(e)) if e.raw_os_error() == Some(libc::EMFILE)));
        // Eviction leaves one fd for O_DIRECT, but none for the next ring.
        // Keeping the idle fd exhausts the table at the earlier O_DIRECT open.
        assert_eq!(
            f.engine.file_segment_info(&second)?.direct_io,
            evict.then_some(true)
        );
        drop(held);
        assert!(
            f.engine
                .submit_and_wait(TransferOp::Read, &second, &requests, TIMEOUT)?
                .is_complete()
        );
        assert_eq!(f.engine.file_segment_info(&second)?.direct_io, Some(true));
        let mut bytes = vec![0; PAGE];
        f.memory.read(start, &mut bytes)?;
        assert_eq!(bytes, image);
        f.engine.close_file_segment(&second, TIMEOUT)?;
        f.engine.close(TIMEOUT)?;
        fs::remove_file(second_path)?;
    }
    Ok(())
}
