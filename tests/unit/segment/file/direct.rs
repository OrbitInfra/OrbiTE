use std::fs;
use std::os::unix::fs::FileExt;

use super::*;
use crate::transport::io_uring::tests::{Fixture, kernel};
use crate::{EngineConfig, FileIoElement, TransferEngine, TransferRequest, Transport};

#[test]
fn padded_vectors_apply_device_memory_and_offset_alignment_independently() -> Result<()> {
    if !kernel() {
        return Ok(());
    }
    const BLOCK: usize = 4096;
    let image = |seed: u8| {
        (0..5 * BLOCK)
            .map(|i| seed + (i / BLOCK) as u8)
            .collect::<Vec<_>>()
    };
    let buffered = image(0x20);
    let direct = image(0x80);
    let f = Fixture::new(
        &std::env::temp_dir(),
        &buffered,
        TransferEngine::new(EngineConfig::default())?,
    )?;
    // Distinct bytes identify the fd submitted by the real READV/WRITEV.
    // Only the cached descriptor and its reported DIO geometry are injected.
    let marker_path = f.path.with_extension("geometry");
    let marker = Arc::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&marker_path)?,
    );
    fs::remove_file(marker_path)?;
    marker.write_all_at(&direct, 0)?;
    let entry = f.segment.0.upgrade().ok_or(Error::FileSegmentClosed)?;
    let geometry = |offset_alignment| -> Result<()> {
        entry.lock()?.direct = Some(DirectFile {
            file: Some(Arc::clone(&marker)),
            memory_alignment: 2 * BLOCK,
            offset_alignment,
        });
        Ok(())
    };
    geometry(BLOCK as u64)?;
    let base = f.memory.base_address();
    let address = base.next_multiple_of((2 * BLOCK) as u64);
    let start = (address - base) as usize;
    let middle = start + 2 * BLOCK;
    let request = TransferRequest::file_vectored(
        Transport::IoUring,
        0,
        &[
            (address, BLOCK).into(),
            FileIoElement::Padding(BLOCK),
            FileIoElement::Padding(BLOCK),
            (address + (2 * BLOCK) as u64, BLOCK).into(),
        ],
    )?;
    let requests = std::slice::from_ref(&request);
    assert!(f.run(TransferOp::Read, requests)?.is_complete());
    let mut expected = vec![0x9a; f.memory.len()];
    expected[start..start + BLOCK].copy_from_slice(&direct[..BLOCK]);
    expected[middle..middle + BLOCK].copy_from_slice(&direct[3 * BLOCK..4 * BLOCK]);
    let mut got = vec![0; expected.len()];
    f.memory.read(0, &mut got)?;
    assert!(
        got == expected,
        "direct READ must publish only its tagged range bytes"
    );

    // The packed padding addresses differ by 4 KiB. At least one fails the
    // 8 KiB memory alignment, so the writer must use the buffered descriptor.
    assert!(f.run(TransferOp::Write, requests)?.is_complete());
    let mut disk = buffered.clone();
    disk[..BLOCK].copy_from_slice(&direct[..BLOCK]);
    disk[BLOCK..3 * BLOCK].fill(0);
    disk[3 * BLOCK..4 * BLOCK].copy_from_slice(&direct[3 * BLOCK..4 * BLOCK]);
    assert!(
        fs::read(&f.path)? == disk,
        "WRITE must use the buffered file and zero both gaps"
    );
    let mut marker_bytes = vec![0; direct.len()];
    marker.read_exact_at(&mut marker_bytes, 0)?;
    assert!(
        marker_bytes == direct,
        "WRITE touched the direct descriptor"
    );

    fs::write(&f.path, &buffered)?;
    geometry((2 * BLOCK) as u64)?;
    // The complete vector is 16 KiB, but its 4 KiB elements violate the
    // reported length alignment. The first destination must see buffered bytes.
    assert!(f.run(TransferOp::Read, requests)?.is_complete());
    let mut first = vec![0; BLOCK];
    f.memory.read(start, &mut first)?;
    assert!(
        first == buffered[..BLOCK],
        "misaligned element length selected direct I/O"
    );

    // Every element now meets the length alignment, but the file offset doesn't.
    let request = TransferRequest::file_vectored(
        Transport::IoUring,
        BLOCK as u64,
        &[
            (address, 2 * BLOCK).into(),
            FileIoElement::Padding(2 * BLOCK),
        ],
    )?;
    assert!(f.run(TransferOp::Read, &[request])?.is_complete());
    f.memory.read(start, &mut first)?;
    assert!(
        first == buffered[BLOCK..2 * BLOCK],
        "misaligned file offset selected direct I/O"
    );
    Ok(())
}

#[test]
fn scalar_direct_readv_partitions_only_at_valid_device_boundaries() -> Result<()> {
    if !kernel() {
        return Ok(());
    }
    let Some(dir) = std::env::var_os("ORBITE_EXT4_DIR") else {
        assert_ne!(std::env::var("ORBITE_REQUIRE_IO_URING").as_deref(), Ok("1"));
        eprintln!("set ORBITE_EXT4_DIR to exercise scalar direct READV geometry");
        return Ok(());
    };
    const SIZE: usize = 64 << 20;
    const SPAN: usize = 64 << 10;
    const COARSE: usize = 2 * SPAN;
    let mut image = vec![0; SIZE];
    for (i, block) in image.chunks_exact_mut(SPAN).enumerate() {
        block.fill((i % 251) as u8);
    }
    let mut f = Fixture::new(
        std::path::Path::new(&dir),
        &image,
        TransferEngine::new(EngineConfig {
            max_transfer_bytes: SIZE,
            ..EngineConfig::default()
        })?,
    )?;
    let owner = f.segment.0.upgrade().ok_or(Error::FileSegmentClosed)?;
    // Keep the real O_DIRECT fd for this inode; only the advertised device
    // geometry changes. The transfer still submits and drains a real READV.
    let file = Arc::new(
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&f.path)?,
    );
    f.engine.unregister_memory(&f.memory)?;
    f.memory = f.engine.register_memory(
        vec![0xa5; SIZE + 2 * COARSE + 1].into_boxed_slice(),
        Permission::LocalOnly,
    )?;
    let base = f.memory.base_address() as usize;
    let start = base.next_multiple_of(COARSE) - base + COARSE;
    let mut block = vec![0xa5; SPAN];
    for (address_alignment, length_alignment, segments) in [
        (4096, COARSE, 1),
        (COARSE, 4096, 1),
        (SPAN, SPAN, SIZE / SPAN),
    ] {
        owner.lock()?.direct = Some(DirectFile {
            file: Some(file.clone()),
            memory_alignment: address_alignment,
            offset_alignment: length_alignment as u64,
        });
        block.fill(0xa5);
        for at in (0..SIZE).step_by(SPAN) {
            f.memory.write(start + at, &block)?;
        }
        let spans = f.scalar_readv_geometry(start, SIZE)?;
        assert_eq!(
            spans.len(),
            segments,
            "device geometry {address_alignment}/{length_alignment}"
        );
        let source = spans[0].0;
        assert!(source + SIZE <= base + start || base + start + SIZE <= source);
        let mut next = source;
        for (address, length) in spans {
            assert_eq!(address, next);
            assert_eq!(address % address_alignment, 0);
            assert_eq!(length % length_alignment, 0);
            assert_eq!(length, SIZE / segments);
            next += length;
        }
        assert_eq!(next, source + SIZE);
        for at in (0..SIZE).step_by(SPAN) {
            f.memory.read(start + at, &mut block)?;
            assert!(block == image[at..at + SPAN], "bad READV data at {at}");
        }
        for guard in [start - 1, start + SIZE] {
            f.memory.read(guard, &mut block[..1])?;
            assert_eq!(block[0], 0xa5);
        }
    }
    Ok(())
}
