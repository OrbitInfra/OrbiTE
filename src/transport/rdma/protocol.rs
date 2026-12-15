//! Compact wire framing for 0-RTT slab rendezvous, QP connection exchange,
//! and optional Type-2B strict-window grants.
#![forbid(unsafe_code)]

use orbit_rdma::{ConnectionParams, Link};

use crate::runtime::control_plane::ControlChannel;
use crate::{Error, Result};

/// Fixed binary length of an RDMA path/endpoint [`Descriptor`].
pub(crate) const DESCRIPTOR_SIZE: usize = 40;

/// Fixed 40-byte RDMA path/endpoint descriptor compatible with `path.rs`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Descriptor {
    pub(crate) qpn: u32,
    pub(crate) psn: u32,
    pub(crate) lid: u16,
    pub(crate) mtu: u8,
    pub(crate) link_layer: u8,
    pub(crate) gid: [u8; 16],
    pub(crate) rkey: u32,
    pub(crate) address: u64,
}

impl Descriptor {
    pub(crate) fn encode(self) -> [u8; DESCRIPTOR_SIZE] {
        let mut out = [0u8; DESCRIPTOR_SIZE];
        out[0..4].copy_from_slice(&self.qpn.to_be_bytes());
        out[4..8].copy_from_slice(&self.psn.to_be_bytes());
        out[8..10].copy_from_slice(&self.lid.to_be_bytes());
        out[10] = self.mtu;
        out[11] = self.link_layer;
        out[12..28].copy_from_slice(&self.gid);
        out[28..32].copy_from_slice(&self.rkey.to_be_bytes());
        out[32..40].copy_from_slice(&self.address.to_be_bytes());
        out
    }

    pub(crate) fn decode_fields(bytes: &[u8; DESCRIPTOR_SIZE]) -> Self {
        let mut gid = [0u8; 16];
        gid.copy_from_slice(&bytes[12..28]);
        Self {
            qpn: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            psn: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            lid: u16::from_be_bytes([bytes[8], bytes[9]]),
            mtu: bytes[10],
            link_layer: bytes[11],
            gid,
            rkey: u32::from_be_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]),
            address: u64::from_be_bytes([
                bytes[32], bytes[33], bytes[34], bytes[35], bytes[36], bytes[37], bytes[38],
                bytes[39],
            ]),
        }
    }
}

/// Wire security mode tag.
pub(super) const MODE_PERSISTENT_SLAB: u8 = 1;
pub(super) const MODE_STRICT_WINDOW: u8 = 2;

/// Status tags in [`ConnectReply`].
pub(super) const REPLY_OK: u8 = 0;

/// Handshake completion frame tags (used in `StrictWindow` and staging synchronization).
pub(super) const FRAME_DONE: u8 = 3;
pub(super) const FRAME_ACK: u8 = 4;

fn encode_link(link: Link) -> u8 {
    match link {
        Link::InfiniBand => 1,
        Link::RoceV1 => 2,
        Link::RoceV2 => 3,
    }
}

fn decode_link(byte: u8) -> Result<Link> {
    match byte {
        1 => Ok(Link::InfiniBand),
        2 => Ok(Link::RoceV1),
        3 => Ok(Link::RoceV2),
        _ => Err(Error::Protocol("invalid RDMA link type")),
    }
}

/// Requester -> Source QP connect and/or remote key request (64 bytes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ConnectRequest {
    pub(super) security_mode: u8,
    pub(super) local_nic: u8,
    pub(super) remote_nic: u8,
    pub(super) qp_index: u8,
    pub(super) reuse_qp: bool,
    pub(super) params: ConnectionParams,
}

pub(super) const CONNECT_REQUEST_SIZE: usize = 36;

impl ConnectRequest {
    pub(super) fn encode(&self) -> [u8; CONNECT_REQUEST_SIZE] {
        let mut out = [0u8; CONNECT_REQUEST_SIZE];
        out[0] = self.security_mode;
        out[1] = self.local_nic;
        out[2] = self.remote_nic;
        out[3] = self.qp_index;
        out[4] = u8::from(self.reuse_qp);
        out[5] = encode_link(self.params.link);
        out[6] = self.params.mtu;
        out[7] = self.params.initiator_depth;
        out[8] = self.params.responder_depth;
        out[9] = 0;
        out[10..12].copy_from_slice(&self.params.lid.to_be_bytes());
        out[12..16].copy_from_slice(&self.params.qpn.to_be_bytes());
        out[16..20].copy_from_slice(&self.params.psn.to_be_bytes());
        out[20..36].copy_from_slice(&self.params.gid);
        out
    }

    pub(super) fn decode(bytes: &[u8; CONNECT_REQUEST_SIZE]) -> Result<Self> {
        let security_mode = bytes[0];
        if !matches!(security_mode, MODE_PERSISTENT_SLAB | MODE_STRICT_WINDOW) {
            return Err(Error::Protocol("invalid RDMA security mode"));
        }
        let reuse_qp = match bytes[4] {
            0 => false,
            1 => true,
            _ => return Err(Error::Protocol("invalid RDMA reuse flag")),
        };
        let mut gid = [0u8; 16];
        gid.copy_from_slice(&bytes[20..36]);
        Ok(Self {
            security_mode,
            local_nic: bytes[1],
            remote_nic: bytes[2],
            qp_index: bytes[3],
            reuse_qp,
            params: ConnectionParams {
                qpn: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                psn: u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
                link: decode_link(bytes[5])?,
                lid: u16::from_be_bytes([bytes[10], bytes[11]]),
                gid,
                mtu: bytes[6],
                initiator_depth: bytes[7],
                responder_depth: bytes[8],
            },
        })
    }

    pub(super) fn write(&self, channel: &mut ControlChannel<'_>) -> Result<()> {
        channel.write_all(&self.encode())
    }

    pub(super) fn read(channel: &mut ControlChannel<'_>) -> Result<Self> {
        let mut buf = [0u8; CONNECT_REQUEST_SIZE];
        channel.read_exact(&mut buf)?;
        Self::decode(&buf)
    }
}

/// Source -> Requester QP connect reply + remote slab/window descriptor (56 bytes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ConnectReply {
    pub(super) status: u8,
    pub(super) remote_nic: u8,
    pub(super) params: ConnectionParams,
    pub(super) rkey: u32,
    pub(super) remote_addr: u64,
    pub(super) region_base: u64,
    pub(super) region_len: u64,
}

pub(super) const CONNECT_REPLY_SIZE: usize = 60;

impl ConnectReply {
    pub(super) fn encode(&self) -> [u8; CONNECT_REPLY_SIZE] {
        let mut out = [0u8; CONNECT_REPLY_SIZE];
        out[0] = self.status;
        out[1] = self.remote_nic;
        out[2] = encode_link(self.params.link);
        out[3] = self.params.mtu;
        out[4] = self.params.initiator_depth;
        out[5] = self.params.responder_depth;
        out[6..8].copy_from_slice(&self.params.lid.to_be_bytes());
        out[8..12].copy_from_slice(&self.params.qpn.to_be_bytes());
        out[12..16].copy_from_slice(&self.params.psn.to_be_bytes());
        out[16..32].copy_from_slice(&self.params.gid);
        out[32..36].copy_from_slice(&self.rkey.to_be_bytes());
        out[36..44].copy_from_slice(&self.remote_addr.to_be_bytes());
        out[44..52].copy_from_slice(&self.region_base.to_be_bytes());
        out[52..60].copy_from_slice(&self.region_len.to_be_bytes());
        out
    }

    pub(super) fn decode(bytes: &[u8; CONNECT_REPLY_SIZE]) -> Result<Self> {
        let mut gid = [0u8; 16];
        gid.copy_from_slice(&bytes[16..32]);
        Ok(Self {
            status: bytes[0],
            remote_nic: bytes[1],
            params: ConnectionParams {
                qpn: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                psn: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                link: decode_link(bytes[2])?,
                lid: u16::from_be_bytes([bytes[6], bytes[7]]),
                gid,
                mtu: bytes[3],
                initiator_depth: bytes[4],
                responder_depth: bytes[5],
            },
            rkey: u32::from_be_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]),
            remote_addr: u64::from_be_bytes([
                bytes[36], bytes[37], bytes[38], bytes[39], bytes[40], bytes[41], bytes[42],
                bytes[43],
            ]),
            region_base: u64::from_be_bytes([
                bytes[44], bytes[45], bytes[46], bytes[47], bytes[48], bytes[49], bytes[50],
                bytes[51],
            ]),
            region_len: u64::from_be_bytes([
                bytes[52], bytes[53], bytes[54], bytes[55], bytes[56], bytes[57], bytes[58],
                bytes[59],
            ]),
        })
    }

    pub(super) fn write(&self, channel: &mut ControlChannel<'_>) -> Result<()> {
        channel.write_all(&self.encode())
    }

    pub(super) fn read(channel: &mut ControlChannel<'_>) -> Result<Self> {
        let mut buf = [0u8; CONNECT_REPLY_SIZE];
        channel.read_exact(&mut buf)?;
        Self::decode(&buf)
    }
}

pub(super) fn write_tag(channel: &mut ControlChannel<'_>, tag: u8) -> Result<()> {
    channel.write_all(&[tag])
}

pub(super) fn read_tag(channel: &mut ControlChannel<'_>, expected: u8) -> Result<()> {
    let mut byte = [0u8; 1];
    channel.read_exact(&mut byte)?;
    if byte[0] != expected {
        return Err(Error::Protocol("unexpected RDMA handshake tag"));
    }
    Ok(())
}
