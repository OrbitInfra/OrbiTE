use super::*;

fn info() -> DeviceInfo {
    let info = DeviceInfo::new(SchedulingParams {
        bandwidth_learning_rate: 0.0,
        transmit_bandwidth_learning_rate: 0.0,
        ..Default::default()
    });
    info.set_bandwidth(Some(100_000));
    info
}

#[test]
fn actual_payload_completions_learn_selection_and_exclude_idle_time_from_transmit() {
    let info = info();
    let t = Instant::now();
    for (start, end) in [
        (t, t + Duration::from_millis(10)),
        (t + Duration::from_millis(30), t + Duration::from_millis(40)),
    ] {
        let generation = info.posted(25_000_000, false, start);
        info.ended(25_000_000, true, end);
        info.observe(25_000_000, end.duration_since(start), generation);
        info.sample(end);
    }
    let stats = info.snapshot(2, "nic2", 99, 0);
    assert_eq!(
        (
            stats.completed_bytes,
            stats.posted_bytes,
            stats.inflight_bytes
        ),
        (50_000_000, 0, 99)
    );
    assert_eq!((stats.selection_samples, stats.transmit_samples), (2, 2));
    assert_eq!(stats.busy_time, Duration::from_millis(20));
    assert_eq!(stats.ewma_bandwidth_bps, 2.5e9);
    assert_eq!(
        stats.transmit_bandwidth_bps, 2.5e9,
        "20 ms of idle time is not link work"
    );
}

#[test]
fn failed_payloads_invalidate_generation_and_never_teach_rates() {
    let info = info();
    let t = Instant::now();
    let gen0 = info.posted(16_000_000, false, t);
    info.ended(8_000_000, false, t + Duration::from_millis(5));
    info.observe(8_000_000, Duration::from_millis(5), gen0);
    info.sample(t + Duration::from_millis(5));
    let mid = info.snapshot(0, "nic0", 0, 0);
    assert_eq!(mid.posted_bytes, 8_000_000);
    assert_eq!(mid.selection_samples, 0);
    assert_eq!(mid.transmit_samples, 0);

    info.ended(8_000_000, false, t + Duration::from_millis(10));
    let after = info.snapshot(0, "nic0", 0, 0);
    assert_eq!(after.posted_bytes, 0);
    assert_eq!(after.completed_bytes, 0);
    assert_eq!(after.selection_samples, 0);
    assert_eq!(after.transmit_samples, 0);
}
