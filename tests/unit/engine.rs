use super::*;

#[cfg(feature = "gds")]
#[path = "engine/file_retirement.rs"]
mod file_retirement;

#[test]
fn transport_identities_preserve_the_removed_variant_gap() {
    for (transport, discriminant, wire) in [
        (Transport::Tcp, 0, 7),
        (Transport::HpTcp, 1, 13),
        (Transport::Shm, 2, 3),
        (Transport::Rdma, 3, 1),
        (Transport::Nvlink, 5, 4),
        (Transport::Mnnvl, 6, 2),
        (Transport::IoUring, 7, 6),
        (Transport::Gds, 8, 5),
        (Transport::Unspec, 9, 0),
    ] {
        assert_eq!(transport as u8, discriminant);
        assert_eq!(transport.wire_id(), wire);
        assert_eq!(Transport::from_wire_id(wire), Some(transport));
    }
    assert_eq!(Transport::from_wire_id(16), None);
}

#[test]
fn source_close_is_permanent_and_timeout_is_not_a_drain_receipt() {
    let engine = TransferEngine::new(EngineConfig::default()).unwrap();
    let permit = engine.source.admit().unwrap();
    assert!(matches!(
        engine.close_source(Duration::ZERO),
        Err(Error::Timeout)
    ));
    assert!(matches!(engine.source.admit(), Err(Error::SourceClosed)));
    assert!(matches!(
        engine.register_memory(vec![0; 8].into_boxed_slice(), Permission::RemoteRead),
        Err(Error::SourceClosed)
    ));
    assert!(matches!(
        engine.register_host_memory_batch(&[], Permission::RemoteRead),
        Err(Error::SourceClosed)
    ));
    drop(permit);
    engine.close_source(Duration::ZERO).unwrap();
    engine.close_source(Duration::from_secs(1)).unwrap();
    engine.admit_batch(0).unwrap();
    engine.close(Duration::ZERO).unwrap();
    assert!(matches!(engine.admit_batch(0), Err(Error::RequesterClosed)));
}

#[cfg(target_os = "linux")]
#[test]
fn source_close_fences_shm_before_an_unrelated_admission_finishes() -> Result<()> {
    let mut c = EngineConfig::default();
    c.shm.enable = true;
    c.tcp = false;
    let src = TransferEngine::new(c.clone())?;
    let dst = TransferEngine::new(c)?;
    let host = src.allocate_shm_memory(8)?;
    let remote = src.register_host_memory(host.clone(), 0, 8, Permission::RemoteReadWrite)?;
    let local = dst.register_memory(vec![0xab; 8].into(), Permission::LocalOnly)?;
    let wait = crate::test_support::EVENTUAL_PROGRESS;
    let peer = dst.open_segment(src.endpoint(), src.source_epoch(), wait)?;
    let permit = src.source.admit()?;
    assert!(matches!(
        src.close_source(Duration::ZERO),
        Err(Error::Timeout)
    ));
    let q = TransferRequest::new(
        Transport::Shm,
        local.base_address() + 1,
        remote.base_address() + 2,
        4,
    );
    assert!(matches!(
        dst.submit_and_wait(TransferOp::Write, &peer, &[q], wait),
        Err(Error::RegionNotFound)
    ));
    let mut actual = [0xff; 8];
    host.read(0, &mut actual)?;
    assert_eq!(actual, [0; 8]);
    drop(permit);
    src.close_source(wait)?;
    Ok(())
}

#[test]
fn registration_batch_descriptor_limit_precedes_reference_changes() {
    let engine = TransferEngine::new(EngineConfig {
        max_batch_requests: 2,
        ..EngineConfig::default()
    })
    .unwrap();
    assert!(
        engine
            .register_host_memory_batch(&[], Permission::RemoteRead)
            .unwrap()
            .is_empty()
    );
    let allocation = Arc::new(HostMemory::new(vec![0; 8].into_boxed_slice()).unwrap());
    let original = engine
        .register_host_memory(Arc::clone(&allocation), 0, 8, Permission::RemoteRead)
        .unwrap();
    let ranges = vec![(allocation, 0, 8); 3];
    assert!(matches!(
        engine.register_host_memory_batch(&ranges, Permission::RemoteReadWrite),
        Err(Error::ResourceExhausted)
    ));
    engine.unregister_memory(&original).unwrap();
    assert!(matches!(
        engine.resolve_local_address(original.base_address(), 8),
        Err(Error::RegionNotFound)
    ));
}

#[test]
fn batch_admission_bounds_concurrent_operations_and_restores_capacity() {
    let engine = TransferEngine::new(EngineConfig {
        max_inflight_batches: 1,
        max_inflight_bytes: 8,
        ..EngineConfig::default()
    })
    .unwrap();
    assert!(matches!(
        engine.admit_batch(9),
        Err(Error::ResourceExhausted)
    ));
    let permit = engine.admit_batch(8).unwrap();
    assert!(matches!(
        engine.admit_batch(0),
        Err(Error::ResourceExhausted)
    ));
    assert!(matches!(
        engine.open_segment(
            engine.endpoint(),
            engine.source_epoch(),
            Duration::from_secs(1)
        ),
        Err(Error::ResourceExhausted)
    ));
    assert_eq!(engine.stats().unwrap().inflight_bytes, 8);
    drop(permit);
    assert_eq!(engine.stats().unwrap().inflight_batches, 0);
    engine.admit_batch(8).unwrap();
}

#[test]
fn invalid_configuration_fails_before_binding_or_spawning_threads() {
    let mut configs = vec![EngineConfig::default(); 14];
    configs[0].handler_threads = 0;
    configs[1].max_registered_regions = 4097;
    configs[2].max_transfer_bytes = (64 << 20) + 1;
    configs[3].max_inflight_bytes = 0;
    configs[4].handler_timeout = Duration::ZERO;
    configs[5].handler_timeout = Duration::from_secs(301);
    configs[6].max_pending_notifications = 0;
    configs[7].max_notification_bytes = (64 << 10) + 1;
    configs[8].max_pending_notification_bytes = 0;
    configs[9].max_pending_notification_bytes = 1024;
    configs[10].max_allocated_batches = 0;
    configs[11].max_allocated_requests = 0;
    configs[12].runtime_queue = Some(crate::RuntimeQueueConfig {
        max_dispatch_owners: 0,
        ..Default::default()
    });
    configs[13].runtime_queue = Some(crate::RuntimeQueueConfig {
        max_dispatch_bytes: 0,
        ..Default::default()
    });
    for config in configs {
        assert!(matches!(
            TransferEngine::new(config),
            Err(Error::InvalidConfig(_))
        ));
    }
}

#[cfg(feature = "cuda")]
pub(crate) fn staging_fixture(
    config: EngineConfig,
    proxy: Arc<crate::runtime::proxy_manager::ProxyManager>,
    #[cfg(feature = "rdma")] rdma: Option<crate::transport::rdma::RdmaTransport>,
) -> TransferEngine {
    config.validate().unwrap();
    let epoch = SourceEpoch::generate().unwrap();
    let source = Arc::new(Source {
        #[cfg(target_os = "linux")]
        shm: None,
        metadata: SegmentMetadata {
            max_transfer_bytes: config.max_transfer_bytes as u64,
            #[cfg(feature = "rdma")]
            rdma: rdma.is_some(),
            remote_staging: config.remote_staging,
            ..Default::default()
        },
        credit_issuer: config.receiver_credit.map(ReceiverCreditIssuer::new),
        remote_staging: config.remote_staging,
        staging_pipeline_depth: config.staging_pipeline_depth,
        proxy,
        nvlink: None,
        epoch,
        #[cfg(feature = "rdma")]
        rdma: rdma.map(Arc::new),
        registry: MemoryRegistry::new(
            epoch,
            config.max_registered_regions,
            config.max_registered_bytes,
        ),
        tcp_notifications: config.tcp_notifications,
        notifications: NotificationInbox::new(8, 4096, 1024),
        admission: Mutex::new(SourceAdmission {
            open: true,
            active: 0,
        }),
        drained: Condvar::new(),
    });
    let control = ControlService::start(Arc::clone(&source), &config).unwrap();
    let runtime_queue = config.runtime_queue.map(LocalTransferAdmissionQueue::new);
    let allocations = Arc::new(AllocationBudget::new());
    let progress_worker =
        TransferEngine::start_progress(&config, &allocations, &runtime_queue, &source).unwrap();
    let engine = TransferEngine {
        tcp: TcpTransport::new(config.max_peer_segments),
        hp_tcp: None,
        #[cfg(feature = "metrics")]
        metrics: None,
        notification_routes: NotificationRoutes::new(&config),
        peers: SegmentManager::new(config.max_peer_segments),
        progress_worker,
        files: FileSegments::default(),
        #[cfg(feature = "io-uring")]
        io_uring: None,
        #[cfg(feature = "gds")]
        gds: None,
        receiver_credits: None,
        qos: config
            .qos
            .as_ref()
            .map(|qos| QosContractResolver::new(qos, runtime_queue.as_ref()))
            .transpose()
            .unwrap(),
        runtime_queue,
        selector: TransferEngine::compile_selector(
            &config,
            &TransferEngine::qp_layout(&config).unwrap(),
            #[cfg(feature = "rdma")]
            source.rdma.as_deref(),
        )
        .unwrap(),
        config,
        source,
        control,
        batches: Arc::default(),
        allocations,
    };
    #[cfg(feature = "metrics")]
    let engine = {
        let cfg = engine.config.metrics.clone();
        engine.install_metrics(&cfg).unwrap()
    };
    engine
}

impl TransferEngine {
    pub(crate) fn notification_inbox_for_test(&self) -> &NotificationInbox {
        &self.source.notifications
    }
}

#[test]
fn hp_worker_failure_preserves_an_already_completed_batch() -> Result<()> {
    let config = || EngineConfig {
        tcp: false,
        hp_tcp: crate::HpTcpConfig {
            enable: true,
            worker_count: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let src = TransferEngine::new(config())?;
    let dst = Arc::new(TransferEngine::new(config())?);
    let source = src.register_memory(vec![0xa5, 1, 2, 3, 0xa5].into(), Permission::RemoteRead)?;
    let local = dst.register_memory(vec![0xee; 5].into(), Permission::LocalOnly)?;
    let peer = dst.open_segment(
        src.endpoint(),
        src.source_epoch(),
        crate::test_support::EVENTUAL_PROGRESS,
    )?;
    let req = TransferRequest::new(
        Transport::HpTcp,
        local.base_address() + 1,
        source.base_address() + 1,
        3,
    );
    let mut batch = dst.submit_async(
        TransferOp::Read,
        &peer,
        std::slice::from_ref(&req),
        None,
        crate::test_support::EVENTUAL_PROGRESS,
    )?;
    batch.wait(crate::test_support::EVENTUAL_PROGRESS)?;
    assert_eq!(dst.hp_tcp.as_ref().unwrap().outstanding_on_lanes(), 0);
    dst.hp_tcp.as_ref().unwrap().fail_worker_for_test();
    let task = batch.task_status(0)?;
    assert_eq!(task.state, crate::TaskState::Completed);
    assert_eq!(task.transferred_bytes, 3);
    let mut got = [0; 5];
    local.read(0, &mut got)?;
    assert_eq!(got, [0xee, 1, 2, 3, 0xee]);
    source.read(0, &mut got)?;
    assert_eq!(got, [0xa5, 1, 2, 3, 0xa5]);
    batch.free()?;
    assert!(matches!(
        dst.submit_and_wait(
            TransferOp::Read,
            &peer,
            &[req],
            crate::test_support::EVENTUAL_PROGRESS
        ),
        Err(Error::Internal(_))
    ));
    assert!(matches!(
        dst.close(crate::test_support::EVENTUAL_PROGRESS),
        Err(Error::Internal(_))
    ));
    dst.close(crate::test_support::EVENTUAL_PROGRESS)?;
    Ok(())
}

impl TransferEngine {
    pub(crate) fn hp_transport_for_test(&self) -> &crate::transport::hp_tcp::HpTcpTransport {
        self.hp_tcp.as_ref().unwrap()
    }

    pub(crate) fn retired_hp_sessions_for_test(&self) -> usize {
        self.hp_tcp
            .as_ref()
            .unwrap()
            .retired_sessions
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

#[test]
fn rejected_hp_submissions_leave_no_lane_load() -> Result<()> {
    let config = EngineConfig {
        tcp: false,
        hp_tcp: crate::HpTcpConfig {
            enable: true,
            worker_count: 1,
            connections_per_peer: 2,
            max_outstanding_bytes: 4,
            ..Default::default()
        },
        ..Default::default()
    };
    let src = TransferEngine::new(config.clone())?;
    let dst = TransferEngine::new(config)?;
    let remote = src.register_memory(vec![0x5a; 16].into(), Permission::RemoteReadWrite)?;
    let local = dst.register_memory(vec![0xee; 16].into(), Permission::LocalOnly)?;
    let wait = crate::test_support::EVENTUAL_PROGRESS;
    let peer = dst.open_segment(src.endpoint(), src.source_epoch(), wait)?;
    let req = |i| {
        TransferRequest::new(
            Transport::HpTcp,
            local.base_address() + i,
            remote.base_address() + i,
            4,
        )
    };
    let load = || dst.hp_tcp.as_ref().unwrap().outstanding_on_lanes();
    for other in [9, 100] {
        assert!(
            dst.submit_and_wait(TransferOp::Read, &peer, &[req(1), req(other)], wait)
                .is_err()
        );
        assert_eq!(load(), 0);
    }
    assert!(
        dst.submit_and_wait(TransferOp::Read, &peer, &[req(1)], wait)?
            .is_complete()
    );
    assert_eq!(load(), 0);
    let mut got = [0; 16];
    local.read(0, &mut got)?;
    let mut want = [0xee; 16];
    want[1..5].fill(0x5a);
    assert_eq!(got, want);
    Ok(())
}

#[test]
fn tcp_failed_retirement_keeps_actual_backing_and_admission_without_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn fail(_: &std::net::TcpStream) -> std::io::Result<()> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }
    CALLS.store(0, Ordering::SeqCst);
    let wait = crate::test_support::EVENTUAL_PROGRESS;
    let source = TransferEngine::new(EngineConfig::default()).unwrap();
    let remote = source
        .register_memory(vec![0x72; 8].into(), Permission::RemoteRead)
        .unwrap();
    let mut engine = TransferEngine::new(EngineConfig::default()).unwrap();
    engine.tcp.set_shutdown(fail);
    let peer = engine
        .open_segment(source.endpoint(), source.source_epoch(), wait)
        .unwrap();
    source.unregister_memory(&remote).unwrap();
    let fixture = crate::test_support::external_memory(&[0xcd; 10]);
    let memory = fixture.memory.clone();
    let local = engine
        .register_host_memory(fixture.memory, 0, 10, Permission::LocalOnly)
        .unwrap();
    let request = TransferRequest::new(
        Transport::Tcp,
        local.base_address() + 1,
        remote.base_address(),
        8,
    );
    let report = engine
        .submit_and_wait(TransferOp::Read, &peer, &[request], wait)
        .unwrap();
    assert!(!report.locally_drained);
    assert_eq!(report.completed_requests, 0);
    assert!(matches!(
        report.failure.unwrap().error,
        Error::Unquiesced {
            operation: "TCP socket retirement",
            ..
        }
    ));
    engine.unregister_memory(&local).unwrap();
    drop(local);
    assert_eq!(engine.stats().unwrap().inflight_bytes, 8);
    assert_eq!(engine.stats().unwrap().active_peer_operations, 1);
    assert!(matches!(
        engine.close_segment(peer.endpoint, peer.epoch, Duration::ZERO),
        Err(Error::Unquiesced { .. })
    ));
    let mut bytes = [0; 10];
    memory.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0xcd; 10]);
    drop((memory, peer, engine));
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert!(fixture.owner.upgrade().is_some());
    assert_eq!(fixture.drops.load(Ordering::SeqCst), 0);
}
