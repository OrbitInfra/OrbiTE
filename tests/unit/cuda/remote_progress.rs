use super::*;
use crate::SourceEpoch;
use crate::runtime::control_plane::{ControlChannel, Operation, Reply, Request};

fn frame(channel: &mut ControlChannel<'_>, nonce: SourceEpoch, region: u64, operation: Operation) {
    channel
        .write_all(
            &Request {
                operation,
                epoch: nonce,
                region,
                offset: 0,
                length: 3,
            }
            .encode(),
        )
        .unwrap();
}

fn receipt(
    channel: &mut ControlChannel<'_>,
    nonce: SourceEpoch,
    operation: Operation,
    region: u64,
) -> Option<bool> {
    let progress = operation == Operation::QueryDelegate;
    assert_eq!(
        Reply::read(channel, nonce).unwrap().length,
        52 + u64::from(progress)
    );
    let mut bytes = [0; 52];
    channel.read_exact(&mut bytes).unwrap();
    let reply = Request::decode(&bytes).unwrap();
    assert!(reply.operation == operation && reply.epoch == nonce);
    assert_eq!((reply.region, reply.offset, reply.length), (region, 0, 3));
    progress.then(|| {
        let mut ready = [0];
        channel.read_exact(&mut ready).unwrap();
        assert!(ready[0] <= 1);
        ready[0] == 1
    })
}

#[test]
fn delegate_query_requires_current_pending_generation_and_full_scope() {
    for fault in [
        "early",
        "nonce",
        "region",
        "offset",
        "length",
        "cross",
        "unpin",
        "duplicate",
        "next-generation",
    ] {
        let source = super::requester_staging::engine(Transport::Tcp, 3, 1);
        let a = allocation(&[0x57; 12]);
        let gpu = memory(&a);
        let remote = source
            .register_cuda_memory_batch(&[(gpu.clone(), 0, 12)], Permission::RemoteReadWrite)
            .unwrap()
            .remove(0);
        let (mut channel, nonce) = super::remote_staging::pin(&source, &remote, false);
        a.query_hold.store(true, Ordering::Release);
        if fault != "early" {
            frame(&mut channel, nonce, remote.id(), Operation::Delegate);
            assert_eq!(
                receipt(&mut channel, nonce, Operation::Delegate, remote.id()),
                None
            );
            assert_eq!(a.event_queries.load(Ordering::Acquire), 0);
            for _ in 0..2 {
                frame(&mut channel, nonce, remote.id(), Operation::QueryDelegate);
                assert_eq!(
                    receipt(&mut channel, nonce, Operation::QueryDelegate, remote.id()),
                    Some(false)
                );
            }
            assert_eq!(source.stats().unwrap().staging.remote_delegates, 0);
        }
        let mut query = Request {
            operation: Operation::QueryDelegate,
            epoch: nonce,
            region: remote.id(),
            offset: 0,
            length: 3,
        };
        match fault {
            "nonce" => query.epoch = SourceEpoch::generate().unwrap(),
            "region" => query.region += 1,
            "offset" => query.offset = 3,
            "length" => query.length = 2,
            "cross" => query.operation = Operation::Cross,
            "unpin" => {
                query.operation = Operation::Unpin;
                query.offset = 8;
                query.length = 0;
            }
            "duplicate" | "next-generation" => {
                a.query_hold.store(false, Ordering::Release);
                frame(&mut channel, nonce, remote.id(), Operation::QueryDelegate);
                assert_eq!(
                    receipt(&mut channel, nonce, Operation::QueryDelegate, remote.id()),
                    Some(true)
                );
                assert_eq!(source.stats().unwrap().staging.remote_delegates, 1);
                if fault == "next-generation" {
                    query.offset = 3;
                }
            }
            _ => (),
        }
        let queries = a.event_queries.load(Ordering::Acquire);
        channel.write_all(&query.encode()).unwrap();
        a.query_hold.store(false, Ordering::Release);
        assert!(
            matches!(
                Reply::read(
                    &mut channel,
                    if fault == "cross" {
                        source.source_epoch()
                    } else {
                        nonce
                    }
                ),
                Err(Error::Protocol(_))
            ),
            "{fault}"
        );
        assert_eq!(
            a.event_queries.load(Ordering::Acquire),
            queries,
            "invalid query cannot touch CUDA: {fault}"
        );
        drop(channel);
        source.close(Duration::from_secs(3)).unwrap();
        assert_eq!(source.stats().unwrap().staging.remote_unpins, 0);
        assert!(a.pins.lock().unwrap().is_empty());
        let mut bytes = [0; 12];
        gpu.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0x57; 12]);
    }
}
