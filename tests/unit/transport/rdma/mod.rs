//! Unit tests for OrbiTE's OrbitRDMA v0.4 `core`-native RDMA transport.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use orbit_rdma::{ConnectionParams, Link};

use super::*;
use crate::runtime::segment_manager::PeerKey;
use crate::{Error, SourceEpoch};

#[test]
fn rdma_config_defaults_to_0rtt_persistent_slab_and_parses_security_mode_json() {
    let default_cfg = RdmaConfig::default();
    assert_eq!(default_cfg.security_mode, RdmaSecurityMode::PersistentSlab);
    assert!(default_cfg.validate().is_ok());

    let slab: RdmaConfig = serde_json::from_str(r#"{"security_mode":"persistent_slab"}"#).unwrap();
    assert_eq!(slab.security_mode, RdmaSecurityMode::PersistentSlab);

    let strict: RdmaConfig = serde_json::from_str(r#"{"security_mode":"strict_window"}"#).unwrap();
    assert_eq!(strict.security_mode, RdmaSecurityMode::StrictWindow);
}

#[test]
fn protocol_descriptor_and_connect_frames_roundtrip_and_reject_invalid_tags() {
    let desc = Descriptor {
        qpn: 0x0012_3456,
        psn: 0x00ab_cdef,
        lid: 42,
        mtu: 5,
        link_layer: 2,
        gid: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        rkey: 0xdead_beef,
        address: 0x0000_7f00_0001_0000,
    };
    let encoded = desc.encode();
    assert_eq!(encoded.len(), DESCRIPTOR_SIZE);
    assert_eq!(Descriptor::decode_fields(&encoded), desc);

    let params = ConnectionParams {
        qpn: 0x0000_0100,
        psn: 0x0000_0077,
        link: Link::RoceV2,
        lid: 0,
        gid: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 1],
        mtu: 5,
        initiator_depth: 16,
        responder_depth: 16,
    };
    let req = protocol::ConnectRequest {
        security_mode: protocol::MODE_PERSISTENT_SLAB,
        local_nic: 1,
        remote_nic: 2,
        qp_index: 3,
        reuse_qp: false,
        params,
    };
    let mut raw = req.encode();
    assert_eq!(protocol::ConnectRequest::decode(&raw).unwrap(), req);
    raw[0] = 99;
    assert!(matches!(
        protocol::ConnectRequest::decode(&raw),
        Err(Error::Protocol(_))
    ));

    let reply = protocol::ConnectReply {
        status: protocol::REPLY_OK,
        remote_nic: 2,
        params,
        rkey: 0x1234_5678,
        remote_addr: 0x1000_2000,
        region_base: 0x1000_0000,
        region_len: 0x0001_0000,
    };
    let reply_raw = reply.encode();
    assert_eq!(protocol::ConnectReply::decode(&reply_raw).unwrap(), reply);
}

#[test]
fn remote_slab_resolves_checked_offsets_and_session_pool_isolates_peers() {
    let slab = session::RemoteSlab {
        rkey: 0xfeed_face,
        base_addr: 0x1000_0000,
        len: 4096,
    };
    assert_eq!(slab.resolve(512, 1024).unwrap(), (0x1000_0200, 0xfeed_face));
    assert!(matches!(slab.resolve(4000, 128), Err(Error::InvalidRange)));
    assert!(matches!(slab.resolve(0, 0), Err(Error::InvalidRange)));

    let pool = session::SessionPool::new();
    let peer_a = PeerKey {
        endpoint: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9001),
        epoch: SourceEpoch([1; 16]),
    };
    let peer_b = PeerKey {
        endpoint: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9002),
        epoch: SourceEpoch([2; 16]),
    };
    let key_a = session::SlabKey {
        peer: peer_a,
        region_id: 1,
        remote_nic: 0,
    };
    let key_b = session::SlabKey {
        peer: peer_b,
        region_id: 1,
        remote_nic: 0,
    };
    pool.insert_slab(key_a, slab).unwrap();
    pool.insert_slab(key_b, slab).unwrap();

    // Retiring peer A must evict ONLY peer A's cached slabs without touching peer B.
    pool.close_peer(peer_a).unwrap();
    assert!(pool.get_slab(key_a).unwrap().is_none());
    assert_eq!(pool.get_slab(key_b).unwrap(), Some(slab));
}

#[test]
fn rdma_transport_initializes_lazily_and_handles_missing_runtime_cleanly() {
    match RdmaTransport::new(
        RdmaConfig::default(),
        None,
        #[cfg(feature = "cuda")]
        crate::runtime::proxy_manager::ProxyManager::new(4096, 1, crate::StagingLocation::Any)
            .unwrap(),
    ) {
        Ok(transport) => {
            // Lazy init: topology and NIC stats are empty before first native use.
            assert!(transport.topology().unwrap().is_none());
            assert!(transport.nic_load_stats().unwrap().is_empty());
            let stats = transport.stats().unwrap();
            assert_eq!(stats.active_devices, 0);
            assert_eq!(stats.active_endpoints, 0);
            transport
                .close(std::time::Instant::now() + std::time::Duration::from_secs(1))
                .unwrap();
        }
        Err(Error::Unavailable(msg)) => {
            assert!(
                msg.contains("libibverbs.so.1"),
                "unexpected unavailable error: {msg}"
            );
        }
        Err(other) => panic!("unexpected RDMA init error: {other:?}"),
    }
}
