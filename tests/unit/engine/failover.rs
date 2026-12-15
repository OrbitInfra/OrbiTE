use super::*;
use crate::Permission;
use crate::test_support::EVENTUAL_PROGRESS as WAIT;

#[test]
fn missing_descriptor_refreshes_once_in_the_original_epoch_before_admission() -> Result<()> {
    let source = TransferEngine::new(Default::default())?;
    let requester = TransferEngine::new(Default::default())?;
    let empty = requester.open_segment(source.endpoint(), source.source_epoch(), WAIT)?;
    let snapshot = empty.clone();
    let remote =
        source.register_memory(vec![8, 1, 2, 3, 4, 9].into(), Permission::RemoteReadWrite)?;
    let local = requester.register_memory(vec![0xee; 6].into(), Permission::LocalOnly)?;
    let r = TransferRequest::new(
        Transport::Tcp,
        local.base_address() + 1,
        remote.base_address() + 1,
        4,
    );
    assert!(
        requester
            .submit_and_wait(TransferOp::Read, &empty, std::slice::from_ref(&r), WAIT)?
            .is_complete()
    );
    let mut bytes = [0; 6];
    local.read(0, &mut bytes)?;
    assert_eq!(bytes, [0xee, 1, 2, 3, 4, 0xee]);
    for peer in [&empty, &snapshot] {
        assert!(peer.regions().is_empty());
        assert!(matches!(
            peer.resolve_address(remote.base_address(), remote.len()),
            Err(Error::RegionNotFound)
        ));
    }
    let refreshed = requester.open_segment(source.endpoint(), source.source_epoch(), WAIT)?;
    let (region, offset) = refreshed.resolve_address(remote.base_address(), remote.len())?;
    assert_eq!((region.id(), offset), (remote.id(), 0));
    assert_eq!(refreshed.source_epoch(), empty.source_epoch());
    let mut stale = empty.clone();
    stale.epoch = SourceEpoch::generate()?;
    requester.bind_test_peer(&mut stale)?;
    assert!(matches!(
        requester.submit_and_wait(TransferOp::Write, &stale, &[r], WAIT),
        Err(Error::EpochMismatch)
    ));
    remote.read(0, &mut bytes)?;
    assert_eq!(bytes, [8, 1, 2, 3, 4, 9]);
    Ok(())
}

#[test]
fn missing_address_refresh_resolves_the_whole_batch_before_binding_registrations() -> Result<()> {
    let source = TransferEngine::new(Default::default())?;
    let requester = TransferEngine::new(Default::default())?;
    let backing = Arc::new(HostMemory::new(vec![0x45; 6].into())?);
    let old = source.register_host_memory(backing.clone(), 0, 6, Permission::RemoteRead)?;
    let peer = requester.open_segment(source.endpoint(), source.source_epoch(), WAIT)?;
    source.unregister_memory(&old)?;
    let replacement = source.register_host_memory(backing, 0, 6, Permission::RemoteRead)?;
    let added = source.register_memory(vec![0x93; 6].into(), Permission::RemoteRead)?;
    assert_ne!(old.id(), replacement.id());
    let local = requester.register_memory(vec![0xee; 12].into(), Permission::LocalOnly)?;
    let requests = [
        TransferRequest::new(
            Transport::Tcp,
            local.base_address() + 1,
            old.base_address() + 1,
            4,
        ),
        TransferRequest::new(
            Transport::Tcp,
            local.base_address() + 7,
            added.base_address() + 1,
            4,
        ),
    ];
    let report = requester.submit_and_wait(TransferOp::Read, &peer, &requests, WAIT)?;
    assert!(report.is_complete());
    assert_eq!(
        (report.completed_requests, report.transferred_bytes),
        (2, 8)
    );
    let mut bytes = [0; 12];
    local.read(0, &mut bytes)?;
    assert_eq!(
        bytes,
        [
            0xee, 0x45, 0x45, 0x45, 0x45, 0xee, 0xee, 0x93, 0x93, 0x93, 0x93, 0xee
        ]
    );
    assert_eq!(
        peer.resolve_address(old.base_address(), old.len())?.0.id(),
        old.id()
    );
    assert!(matches!(
        peer.resolve_address(added.base_address(), added.len()),
        Err(Error::RegionNotFound)
    ));
    Ok(())
}

#[test]
fn a_refresh_cannot_rebind_an_admitted_write_to_a_replaced_registration() -> Result<()> {
    let src = TransferEngine::new(Default::default())?;
    let dst = TransferEngine::new(Default::default())?;
    let backing = Arc::new(HostMemory::new(vec![0x45; 8].into())?);
    let old = src.register_host_memory(backing.clone(), 0, 8, Permission::RemoteReadWrite)?;
    let peer = dst.open_segment(src.endpoint(), src.source_epoch(), WAIT)?;
    src.unregister_memory(&old)?;
    let new = src.register_host_memory(backing, 0, 8, Permission::RemoteReadWrite)?;
    assert_ne!(old.id(), new.id());
    let local = dst.register_memory(vec![0x17; 8].into(), Permission::LocalOnly)?;
    let r = TransferRequest::new(
        Transport::Tcp,
        local.base_address() + 2,
        old.base_address() + 2,
        4,
    );
    let f = dst
        .submit_and_wait(TransferOp::Write, &peer, &[r], WAIT)?
        .failure
        .unwrap();
    assert!(matches!(f.error, Error::RegionNotFound));
    assert_eq!(f.remote_effect, RemoteEffect::None);
    let mut bytes = [0; 8];
    new.read(0, &mut bytes)?;
    assert_eq!(bytes, [0x45; 8]);
    Ok(())
}

#[test]
fn foreground_and_worker_describe_a_same_port_restart_only_with_its_new_epoch() -> Result<()> {
    if crate::test_ports::isolated().is_some() {
        return Ok(());
    }
    let requester = TransferEngine::new(Default::default())?;
    // Keep the restart port outside automatic allocation and reserved against
    // other restart fixtures for the entire drop/rebind interval.
    let (listener, _port_guard) = crate::test_ports::guarded_port();
    let endpoint = listener.local_addr()?;
    drop(listener);
    let config = EngineConfig {
        bind_addr: endpoint,
        ..Default::default()
    };
    let (endpoint, old) = {
        let source = TransferEngine::new(config.clone())?;
        (source.endpoint(), source.source_epoch())
    };
    let source = TransferEngine::new(config.clone())?;
    assert_eq!(source.endpoint(), endpoint);
    assert_ne!(source.source_epoch(), old);
    let remote = source.register_memory(vec![1, 3, 5, 7].into(), Permission::RemoteReadWrite)?;
    std::thread::scope(|s| -> Result<()> {
        let read = || -> Result<()> {
            assert!(matches!(
                requester.open_segment(endpoint, old, WAIT),
                Err(Error::EpochMismatch)
            ));
            let peer = requester.open_segment(endpoint, source.source_epoch(), WAIT)?;
            assert_eq!(peer.regions()[0].id(), remote.id());
            Ok(())
        };
        let worker = s.spawn(read);
        read()?;
        worker.join().unwrap()
    })?;
    let mut bytes = [0; 4];
    remote.read(0, &mut bytes)?;
    assert_eq!(bytes, [1, 3, 5, 7]);
    Ok(())
}

#[test]
fn r1c_poll_and_wake_cannot_publish_a_task_before_its_submission() -> Result<()> {
    use std::io::{Read, Write};
    let e = Arc::new(TransferEngine::new(EngineConfig {
        enable_progress_worker: true,
        ..Default::default()
    })?);
    let source = TransferEngine::new(Default::default())?;
    let remote = source.register_memory(vec![8, 1, 2, 3, 4, 9].into(), Permission::RemoteRead)?;
    let local = e.register_memory(vec![0xcc; 6].into(), Permission::LocalOnly)?;
    let peer = e.open_segment(source.endpoint(), source.source_epoch(), WAIT)?;
    let req = TransferRequest::new(
        Transport::Tcp,
        local.base_address() + 1,
        remote.base_address() + 1,
        4,
    );
    let mut pending = peer.clone();
    pending.regions.clear();
    let barrier = std::net::TcpListener::bind("127.0.0.1:0")?;
    pending.endpoint = barrier.local_addr()?;
    e.bind_test_peer(&mut pending)?;
    let mut batch = e.allocate_batch(1)?;
    let id = batch.id()?;
    std::thread::scope(|s| -> Result<()> {
        let submit = s.spawn(|| {
            batch.submit(
                TransferOp::Read,
                &pending,
                std::slice::from_ref(&req),
                None,
                WAIT,
            )
        });
        let (mut conn, _) = barrier.accept()?;
        conn.set_read_timeout(Some(WAIT))?;
        conn.read_exact(&mut [0; crate::runtime::control_plane::REQUEST_SIZE])?;
        // Preparation is inside descriptor refresh. Polling must observe the
        // previous group set and leave this future task entirely unpublished.
        let before = e.progress_batch(id)?;
        conn.write_all(&[0; crate::runtime::control_plane::REPLY_SIZE])?;
        assert!(submit.join().unwrap().is_err());
        assert_eq!(
            (before.submitted_tasks, before.completed_tasks, before.state),
            (0, 0, crate::BatchState::Open)
        );
        Ok(())
    })?;
    assert!(batch.task_status(0).is_err());
    batch.submit(TransferOp::Read, &peer, &[req], None, WAIT)?;
    batch.seal()?;
    let status = batch.wait(WAIT)?;
    assert_eq!(
        (
            status.submitted_tasks,
            status.completed_tasks,
            status.transferred_bytes
        ),
        (1, 1, 4)
    );
    let mut seen = [0; 6];
    local.read(0, &mut seen)?;
    assert_eq!(seen, [0xcc, 1, 2, 3, 4, 0xcc]);
    batch.free()?;
    Ok(())
}
