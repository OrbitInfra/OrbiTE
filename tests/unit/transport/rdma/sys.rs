#![allow(unsafe_code)]

use super::device::{endpoint_address, validate_gid_entry};
use super::*;

#[test]
fn device_enumeration_preserves_native_errno_and_sysfs_keeps_its_io_error() {
    use std::io;
    let native = |code| orbit_rdma::Error::DeviceList(io::Error::from_raw_os_error(code));
    for (code, expected) in [(libc::ENOMEM, libc::ENOMEM), (0, libc::EIO)] {
        assert!(matches!(
            device::device_list_error(native(code)),
            Error::Backend { operation: "ibv_get_device_list", code } if code == expected
        ));
    }
    assert!(matches!(
        provider_error(native(libc::ENOENT)),
        Error::Io(error) if error.raw_os_error() == Some(libc::ENOENT)
    ));
}

#[derive(Debug, PartialEq)]
struct SendRequest {
    id: u64,
    opcode: u32,
    flags: u32,
    address: u64,
    length: u32,
    lkey: u32,
    remote_address: u64,
    rkey: u32,
}

#[derive(Default)]
struct Posted {
    result: i32,
    requests: Vec<SendRequest>,
    bad_index: Option<usize>,
    foreign_bad: bool,
    bad_byte_offset: Option<usize>,
}

unsafe extern "C" fn capture_post(
    qp: *mut ffi::ibv_qp,
    wr: *mut ffi::ibv_send_wr,
    bad: *mut *mut ffi::ibv_send_wr,
) -> c_int {
    // CPU ABI control: consume only stable linked descriptors, never DMA.
    // SAFETY: The fixture installs Posted as qp_context; the submitted WR chain and writable bad-
    // WR slot live through the callback.
    unsafe {
        let state = &mut *(*qp).qp_context.cast::<Posted>();
        state.requests.clear();
        let mut pointer = wr;
        while !pointer.is_null() {
            let request = &*pointer;
            let sge = &*request.sg_list;
            if state.bad_index == Some(state.requests.len()) {
                *bad = pointer;
            }
            state.requests.push(SendRequest {
                id: request.wr_id,
                opcode: request.opcode,
                flags: request.send_flags,
                address: sge.addr,
                length: sge.length,
                lkey: sge.lkey,
                remote_address: request.wr.rdma.remote_addr,
                rkey: request.wr.rdma.rkey,
            });
            pointer = request.next;
        }
        if state.foreign_bad {
            *bad = std::ptr::dangling_mut();
        }
        if let Some(offset) = state.bad_byte_offset {
            *bad = wr.cast::<u8>().add(offset).cast();
        }
        state.result
    }
}

#[test]
fn chained_posts_preserve_generated_abi_offsets_ids_and_accepted_prefix_without_dereferencing_bad_wr()
 {
    let mut context = Box::new(ffi::ibv_context::default());
    let mut state = Posted::default();
    let mut qp = ffi::ibv_qp {
        context: &mut *context,
        qp_context: (&mut state as *mut Posted).cast(),
        ..ffi::ibv_qp::default()
    };
    let bytes = [0u8; 64];
    let mut mr = ffi::ibv_mr {
        addr: 32_usize as *mut _,
        length: bytes.len(),
        lkey: 0x01234567,
        ..ffi::ibv_mr::default()
    };
    let mut handles = ConnectionHandles {
        qp: (&mut qp as *mut ffi::ibv_qp).cast(),
        ..ConnectionHandles::default()
    };
    let memory = MemoryHandles {
        native: orbit_rdma::provider::Memory {
            mr: orbit_rdma::provider::RegisteredMr::from_raw(
                (&mut mr as *mut ffi::ibv_mr).cast(),
                bytes.as_ptr() as u64,
            ),
            ..Default::default()
        },
        ..Default::default()
    };
    let requests = [
        WorkRequest {
            signaled: true,
            id: 4,
            offset: 0,
            length: 7,
        },
        WorkRequest {
            signaled: true,
            id: 5,
            offset: 7,
            length: 9,
        },
        WorkRequest {
            signaled: true,
            id: 6,
            offset: 16,
            length: 16,
        },
    ];
    let mut result = PostResult::default();
    assert_eq!(
        // SAFETY: The test owns the QP, registration and call buffers and installs a synchronous
        // capture callback for this verbs operation.
        unsafe {
            post(
                &mut handles,
                &memory,
                requests.as_ptr(),
                requests.len(),
                bytes.as_ptr() as u64 + 16,
                32,
                0x123456789,
                0xabcdef,
                0,
                &mut result,
            )
        },
        libc::EOPNOTSUPP
    );
    assert_eq!((result.accepted, result.uncertain), (0, false));
    assert!(state.requests.is_empty());
    context.ops.post_send = Some(capture_post);
    for first_signaled in [true, false] {
        let mut requests = requests;
        requests[0].signaled = first_signaled;
        for write in [0, 1] {
            for (code, bad_index, foreign_bad, bad_byte_offset, expected, uncertain) in [
                (0, None, false, None, 3, false),
                // A contradictory success cannot release any suffix.
                (0, Some(1), false, None, 0, true),
                (libc::ENOMEM, Some(0), false, None, 0, false),
                (libc::ENOMEM, Some(1), false, None, 1, false),
                (libc::ENOMEM, Some(2), false, None, 2, false),
                (libc::EIO, None, false, None, 0, true),
                (libc::EIO, None, true, None, 0, true),
                (
                    libc::EIO,
                    None,
                    false,
                    Some(std::mem::size_of::<ffi::ibv_send_wr>() * requests.len()),
                    0,
                    true,
                ),
                (libc::EIO, None, false, Some(1), 0, true),
            ] {
                state.result = code;
                state.bad_index = bad_index;
                state.foreign_bad = foreign_bad;
                state.bad_byte_offset = bad_byte_offset;
                assert_eq!(
                    // SAFETY: The test owns the QP, registration and call buffers and installs a
                    // synchronous capture callback for this verbs operation.
                    unsafe {
                        post(
                            &mut handles,
                            &memory,
                            requests.as_ptr(),
                            requests.len(),
                            bytes.as_ptr() as u64 + 16,
                            32,
                            0x123456789,
                            0xabcdef,
                            write,
                            &mut result,
                        )
                    },
                    if code == 0 && uncertain {
                        libc::EPROTO
                    } else {
                        code
                    }
                );
                assert_eq!((result.accepted, result.uncertain), (expected, uncertain));
                assert_eq!(state.requests.len(), 3);
                for (request, actual) in requests.iter().zip(&state.requests) {
                    assert_eq!(
                        actual,
                        &SendRequest {
                            id: request.id,
                            opcode: if write == 0 {
                                ffi::IBV_WR_RDMA_READ
                            } else {
                                ffi::IBV_WR_RDMA_WRITE
                            },
                            flags: if request.signaled {
                                ffi::IBV_SEND_SIGNALED
                            } else {
                                0
                            },
                            address: bytes.as_ptr() as u64 + 16 + u64::from(request.offset),
                            length: request.length,
                            lkey: mr.lkey,
                            remote_address: 0x123456789 + u64::from(request.offset),
                            rkey: 0xabcdef
                        }
                    );
                }
            }
        }
    }
    state.requests.clear();
    for invalid in [
        WorkRequest {
            signaled: true,
            id: 1,
            offset: 31,
            length: 2,
        },
        WorkRequest {
            signaled: true,
            id: 1,
            offset: 0,
            length: 0,
        },
    ] {
        assert_eq!(
            // SAFETY: The test owns the QP, registration and call buffers and installs a
            // synchronous capture callback for this verbs operation.
            unsafe {
                post(
                    &mut handles,
                    &memory,
                    &invalid,
                    1,
                    bytes.as_ptr() as u64 + 16,
                    32,
                    0x100,
                    7,
                    0,
                    &mut result,
                )
            },
            libc::EINVAL
        );
        assert_eq!((result.accepted, result.uncertain), (0, false));
        assert!(state.requests.is_empty());
    }
    for (base, length) in [
        (bytes.as_ptr() as u64 - 1, 32),
        (bytes.as_ptr() as u64 + 48, 32),
        (bytes.as_ptr() as u64 + 16, 0),
    ] {
        state.requests.clear();
        assert_eq!(
            // SAFETY: The test owns the QP, registration and call buffers and installs a
            // synchronous capture callback for this verbs operation.
            unsafe {
                post(
                    &mut handles,
                    &memory,
                    requests.as_ptr(),
                    requests.len(),
                    base,
                    length,
                    0x100,
                    7,
                    0,
                    &mut result,
                )
            },
            libc::EINVAL
        );
        assert_eq!((result.accepted, result.uncertain), (0, false));
        assert!(state.requests.is_empty());
    }
}

struct NativeCq {
    calls: usize,
    limit: c_int,
    sentinel: bool,
    count: i32,
    bytes: [u8; 48],
}

unsafe extern "C" fn capture_poll(
    cq: *mut ffi::ibv_cq,
    limit: c_int,
    completion: *mut ffi::ibv_wc,
) -> c_int {
    // A native-layout fixture writes the published binding's private CQ fields.
    // This is a CPU ABI control, not an emulated completion or device receipt.
    // SAFETY: The fixture keeps NativeCq in cq_context; the polling caller provides writable
    // completion entries.
    unsafe {
        let state = &mut *(*cq).cq_context.cast::<NativeCq>();
        state.calls += 1;
        state.limit = limit;
        state.sentinel = (*completion).status == ffi::IBV_WC_GENERAL_ERR
            && (*completion).opcode == ffi::IBV_WC_LOCAL_INV;
        if (1..=limit).contains(&state.count) {
            for i in 0..state.count as usize {
                let wc = completion.add(i);
                std::ptr::copy_nonoverlapping(state.bytes.as_ptr(), wc.cast(), 48);
                if i != 0 {
                    (*wc).wr_id += i as u64;
                }
            }
        }
        state.count
    }
}

#[test]
fn poll_dispatch_decodes_native_cqes_and_only_reads_error_valid_fields() {
    assert_eq!(std::mem::size_of::<ffi::ibv_wc>(), 48);
    let mut context = Box::new(ffi::ibv_context::default());
    let mut state = NativeCq {
        calls: 0,
        limit: 0,
        sentinel: false,
        count: 0,
        bytes: [0; 48],
    };
    let mut cq = ffi::ibv_cq {
        context: &mut *context,
        cq_context: (&mut state as *mut NativeCq).cast(),
        ..ffi::ibv_cq::default()
    };
    let mut handles = ConnectionHandles {
        cq: (&mut cq as *mut ffi::ibv_cq).cast(),
        ..ConnectionHandles::default()
    };
    let mut output = Completion::default();
    assert_eq!(
        // SAFETY: The test owns the CQ handles, its callback state and the writable completion
        // output.
        unsafe { poll(&mut handles, &mut output, 1) },
        -libc::EOPNOTSUPP
    );
    context.ops.poll_cq = Some(capture_poll);
    for (count, expected) in [(0, 0), (-libc::EIO, -libc::EIO), (2, -libc::EPROTO)] {
        state.count = count;
        // SAFETY: The test owns the CQ handles, its callback state and the writable completion
        // output.
        assert_eq!(unsafe { poll(&mut handles, &mut output, 1) }, expected);
        assert_eq!(output.id, 0);
        assert!(state.sentinel);
    }
    state.count = 1;
    for (status, opcode, length, vendor) in [
        (ffi::IBV_WC_SUCCESS, ffi::IBV_WC_RDMA_READ, 16, 0),
        (ffi::IBV_WC_SUCCESS, ffi::IBV_WC_RDMA_WRITE, 0, 0),
        (
            ffi::IBV_WC_SUCCESS,
            ffi::IBV_WC_RECV,
            super::super::COMPLETION_MESSAGE_SIZE as u32,
            0,
        ),
        (ffi::IBV_WC_REM_ACCESS_ERR, u32::MAX, u32::MAX, 0x83),
    ] {
        // libibverbs' native ibv_wc prefix: wr_id, status, opcode, vendor_err,
        // byte_len, plus the error-valid QP number used by shared CQ routing.
        state.bytes[..8].copy_from_slice(&7u64.to_ne_bytes());
        for (index, field) in [status, opcode, vendor, length].into_iter().enumerate() {
            state.bytes[8 + index * 4..12 + index * 4].copy_from_slice(&field.to_ne_bytes());
        }
        let flags = std::mem::offset_of!(ffi::ibv_wc, wc_flags);
        state.bytes[flags..flags + 4].copy_from_slice(&WITH_INVALIDATE.to_ne_bytes());
        let key = std::mem::offset_of!(ffi::ibv_wc, __bindgen_anon_1);
        state.bytes[key..key + 4].copy_from_slice(&0x01020304u32.to_ne_bytes());
        let qpn = std::mem::offset_of!(ffi::ibv_wc, qp_num);
        state.bytes[qpn..qpn + 4].copy_from_slice(&0x12345u32.to_ne_bytes());
        // SAFETY: The test owns the CQ handles, its callback state and the writable completion
        // output.
        assert_eq!(unsafe { poll(&mut handles, &mut output, 1) }, 1);
        assert_eq!(
            (output.id, output.status, output.vendor_error, output.qpn),
            (7, status, vendor, 0x12345)
        );
        let expected = if status == 0 {
            (opcode, length)
        } else {
            (0, 0)
        };
        assert_eq!((output.opcode, output.length), expected);
        assert_eq!(
            (output.flags, output.invalidated_rkey),
            if status == 0 {
                (WITH_INVALIDATE, 0x01020304)
            } else {
                (0, 0)
            }
        );
    }
    state.count = 3;
    let before = state.calls;
    let mut batch = [Completion::default(); 5];
    // SAFETY: the test owns this live CQ and five writable CQE slots.
    let count = unsafe { poll(&mut handles, batch.as_mut_ptr(), batch.len()) };
    assert_eq!(count, 3);
    assert_eq!((state.calls - before, state.limit), (1, 5));
    assert_eq!(batch.map(|wc| wc.id), [7, 8, 9, 0, 0]);
}

struct WindowPost {
    bind: bool,
    code: i32,
    foreign: bool,
    address: u64,
    length: u64,
    mr: *mut ffi::ibv_mr,
    mw: *mut ffi::ibv_mw,
}
unsafe extern "C" fn capture_window(
    qp: *mut ffi::ibv_qp,
    wr: *mut ffi::ibv_send_wr,
    bad: *mut *mut ffi::ibv_send_wr,
) -> c_int {
    // SAFETY: The fixture installs WindowPost in qp_context and keeps the posted WR and bad-WR
    // slot live.
    unsafe {
        let s = &*(*qp).qp_context.cast::<WindowPost>();
        let w = &*wr;
        assert_eq!(w.wr_id, 65);
        assert_eq!(w.num_sge, 0);
        assert!(w.sg_list.is_null() && w.next.is_null());
        assert_eq!(w.send_flags, ffi::IBV_SEND_SIGNALED);
        if s.bind {
            assert_eq!(w.opcode, ffi::IBV_WR_BIND_MW);
            let b = w.__bindgen_anon_2.bind_mw;
            assert_eq!((b.mw, b.rkey, b.bind_info.mr), (s.mw, 0x123456ff, s.mr));
            assert_eq!(
                (b.bind_info.addr, b.bind_info.length),
                (s.address, s.length)
            );
            assert_eq!(b.bind_info.mw_access_flags, ffi::IBV_ACCESS_REMOTE_WRITE);
        } else {
            assert_eq!(w.opcode, ffi::IBV_WR_LOCAL_INV);
            assert_eq!(w.__bindgen_anon_1.invalidate_rkey, 0x123456ff);
        }
        if s.code != 0 || s.foreign {
            *bad = if s.foreign {
                wr.cast::<u8>().add(1).cast()
            } else {
                wr
            };
        }
        s.code
    }
}
#[test]
fn type2_window_posts_preserve_native_union_fields_and_unknown_post_debt() {
    for bind in [true, false] {
        for (code, foreign) in [(0, false), (0, true), (libc::EIO, false), (libc::EIO, true)] {
            let mut context = Box::new(ffi::ibv_context::default());
            context.ops.post_send = Some(capture_window);
            let mut mr = ffi::ibv_mr::default();
            let mut mw = ffi::ibv_mw::default();
            let mut state = WindowPost {
                bind,
                code,
                foreign,
                address: 0x123456781000,
                length: 4097,
                mr: &mut mr,
                mw: &mut mw,
            };
            let mut qp = ffi::ibv_qp {
                context: &mut *context,
                qp_context: (&mut state as *mut WindowPost).cast(),
                ..Default::default()
            };
            let mut handles = ConnectionHandles {
                qp: (&mut qp as *mut ffi::ibv_qp).cast(),
                ..Default::default()
            };
            let mut memory = MemoryHandles {
                native: orbit_rdma::provider::Memory {
                    mr: orbit_rdma::provider::RegisteredMr::from_raw(
                        (&mut mr as *mut ffi::ibv_mr).cast(),
                        state.address,
                    ),
                    mw: (&mut mw as *mut ffi::ibv_mw).cast(),
                    remote_mr: false,
                    window_key: 0x123456ff,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut result = PostResult::default();
            assert_eq!(
                // SAFETY: The test owns the QP, registration and call buffers and installs a
                // synchronous capture callback for this verbs operation.
                unsafe {
                    window(
                        &mut handles,
                        &mut memory,
                        65,
                        state.address,
                        state.length as usize,
                        2,
                        bind,
                        &mut result,
                    )
                },
                if code == 0 && foreign {
                    libc::EPROTO
                } else {
                    code
                }
            );
            assert_eq!(
                (result.accepted, result.uncertain),
                (usize::from(code == 0 && !foreign), foreign)
            );
        }
    }
}

struct MessagePost {
    invalidate: bool,
    code: i32,
    foreign_bad: bool,
    calls: usize,
    address: u64,
    lkey: u32,
}

unsafe extern "C" fn capture_receive(
    qp: *mut ffi::ibv_qp,
    wr: *mut ffi::ibv_recv_wr,
    bad: *mut *mut ffi::ibv_recv_wr,
) -> c_int {
    // SAFETY: The fixture installs MessagePost in qp_context; receive WRs and their SGEs live
    // through this callback.
    unsafe {
        let state = &mut *(*qp).qp_context.cast::<MessagePost>();
        let request = &*wr;
        state.calls += 1;
        assert_eq!(request.wr_id, 0x1234567812345601);
        assert!(request.next.is_null());
        assert_eq!(request.num_sge, 1);
        let sge = &*request.sg_list;
        assert_eq!(
            (sge.addr, sge.length, sge.lkey),
            (
                state.address,
                super::super::COMPLETION_MESSAGE_SIZE as u32,
                state.lkey
            )
        );
        if state.code != 0 {
            *bad = if state.foreign_bad {
                wr.cast::<u8>().add(1).cast()
            } else {
                wr
            };
        }
        state.code
    }
}

unsafe extern "C" fn capture_message(
    qp: *mut ffi::ibv_qp,
    wr: *mut ffi::ibv_send_wr,
    bad: *mut *mut ffi::ibv_send_wr,
) -> c_int {
    // SAFETY: The fixture installs MessagePost in qp_context; the send WR and its embedded
    // message SGE live through the call.
    unsafe {
        let state = &mut *(*qp).qp_context.cast::<MessagePost>();
        let request = &*wr;
        state.calls += 1;
        assert_eq!(request.wr_id, 0x1234567812345601);
        assert!(request.next.is_null());
        assert_eq!(request.num_sge, 1);
        assert_eq!(
            request.opcode,
            if state.invalidate {
                ffi::IBV_WR_SEND_WITH_INV
            } else {
                ffi::IBV_WR_SEND
            }
        );
        assert_eq!(
            request.send_flags,
            ffi::IBV_SEND_FENCE | ffi::IBV_SEND_SIGNALED
        );
        assert_eq!(
            request.__bindgen_anon_1.invalidate_rkey,
            if state.invalidate { 0x01020304 } else { 0 }
        );
        let sge = &*request.sg_list;
        assert_eq!(
            (sge.addr, sge.length, sge.lkey),
            (
                state.address,
                super::super::COMPLETION_MESSAGE_SIZE as u32,
                state.lkey
            )
        );
        if state.code != 0 {
            *bad = if state.foreign_bad {
                wr.cast::<u8>().add(1).cast()
            } else {
                wr
            };
        }
        state.code
    }
}

#[test]
fn receive_and_fenced_invalidation_preserve_native_message_abi_and_unknown_post_ownership() {
    let length = super::super::COMPLETION_MESSAGE_SIZE;
    for (receive, invalidate) in [(true, false), (false, true), (false, false)] {
        let mut context = Box::new(ffi::ibv_context::default());
        context.ops.post_recv = Some(capture_receive);
        context.ops.post_send = Some(capture_message);
        let bytes = vec![0u8; length];
        let mut state = MessagePost {
            invalidate,
            code: 0,
            foreign_bad: false,
            calls: 0,
            address: bytes.as_ptr() as u64,
            lkey: 0xa0b0c0d0,
        };
        let mut qp = ffi::ibv_qp {
            context: &mut *context,
            qp_context: (&mut state as *mut MessagePost).cast(),
            ..Default::default()
        };
        let mut mr = ffi::ibv_mr {
            addr: 32_usize as *mut _,
            length,
            lkey: state.lkey,
            ..Default::default()
        };
        let mut handles = ConnectionHandles {
            qp: (&mut qp as *mut ffi::ibv_qp).cast(),
            ..Default::default()
        };
        let memory = MemoryHandles {
            native: orbit_rdma::provider::Memory {
                mr: orbit_rdma::provider::RegisteredMr::from_raw(
                    (&mut mr as *mut ffi::ibv_mr).cast(),
                    bytes.as_ptr() as u64,
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        for (code, foreign_bad) in [(0, false), (libc::ENOMEM, false), (libc::EIO, true)] {
            state.code = code;
            state.foreign_bad = foreign_bad;
            let mut result = PostResult::default();
            // SAFETY: The test owns the QP, registration and call buffers and installs a
            // synchronous capture callback for this verbs operation.
            let actual = unsafe {
                if receive {
                    post_receive(
                        &mut handles,
                        &memory,
                        0x1234567812345601,
                        state.address,
                        length,
                        &mut result,
                    )
                } else {
                    send_completion(
                        &mut handles,
                        &memory,
                        0x1234567812345601,
                        state.address,
                        length,
                        0x01020304,
                        invalidate,
                        &mut result,
                    )
                }
            };
            assert_eq!(actual, code);
            assert_eq!(
                (result.accepted, result.uncertain),
                (usize::from(code == 0), foreign_bad)
            );
        }
        assert_eq!(state.calls, 3);
        for (id, address, size) in [
            (0, state.address, length),
            (1, state.address - 1, length),
            (1, state.address + 1, length),
            (1, state.address, length - 1),
        ] {
            let mut result = PostResult::default();
            // SAFETY: The test owns the QP, registration and call buffers and installs a
            // synchronous capture callback for this verbs operation.
            let actual = unsafe {
                if receive {
                    post_receive(&mut handles, &memory, id, address, size, &mut result)
                } else {
                    send_completion(
                        &mut handles,
                        &memory,
                        id,
                        address,
                        size,
                        0x01020304,
                        invalidate,
                        &mut result,
                    )
                }
            };
            assert_eq!(actual, libc::EINVAL);
            assert_eq!((result.accepted, result.uncertain), (0, false));
        }
        assert_eq!(
            state.calls, 3,
            "invalid descriptors never reach the provider"
        );
    }
}

#[test]
fn native_gid_identity_checks_type_interface_port_index_and_bytes_independently() {
    let address = RdmaAddress {
        link_speed_mbps: None,
        effective_speed_mbps: None,
        effective_speed_query_failures: 0,
        effective_speed_query_failing: false,
        device: "mlx5_0".into(),
        port: 1,
        active: true,
        gid_index: 3,
        gid_type: discovery::GidType::RoceV2,
        net_device: Some("eth0".into()),
        net_device_index: 7,
        descriptor: Descriptor {
            gid: [3; 16],
            link_layer: 2,
            mtu: 3,
            ..Default::default()
        },
    };
    for field in 0..7 {
        let mut entry = provider::GidEntry {
            gid: address.descriptor.gid,
            gid_index: 3,
            port_num: 1,
            gid_type: ffi::IBV_GID_TYPE_ROCE_V2,
            ndev_ifindex: 7,
        };
        match field {
            0 => {}
            1 => entry.gid[15] ^= 1,
            2 => entry.gid_type = ffi::IBV_GID_TYPE_ROCE_V1,
            3 => entry.ndev_ifindex += 1,
            4 => entry.port_num += 1,
            5 => entry.gid_index += 1,
            _ => entry.gid_type = u32::MAX,
        }
        assert_eq!(
            validate_gid_entry(&entry, &address).is_ok(),
            field == 0,
            "{field}"
        );
    }
    let ib = RdmaAddress {
        gid_type: discovery::GidType::InfiniBand,
        net_device: None,
        net_device_index: 0,
        descriptor: Descriptor {
            link_layer: 1,
            ..address.descriptor
        },
        ..address
    };
    let entry = provider::GidEntry {
        gid: ib.descriptor.gid,
        gid_index: 3,
        port_num: 1,
        gid_type: ffi::IBV_GID_TYPE_IB,
        ndev_ifindex: 0,
    };
    validate_gid_entry(&entry, &ib).unwrap();
}

#[test]
fn endpoint_requery_errors_are_route_faults_even_when_the_old_tuple_returns() {
    let address = Descriptor {
        gid: [3; 16],
        lid: 1,
        mtu: 3,
        link_layer: 2,
        ..Default::default()
    };
    assert_eq!(endpoint_address(Ok(address), &address).unwrap(), address);
    for code in [libc::ENETDOWN, libc::EADDRNOTAVAIL, libc::EIO] {
        assert_eq!(endpoint_address(Err(code), &address), Err(libc::ESTALE));
    }
    assert_eq!(
        endpoint_address(Ok(Descriptor { mtu: 4, ..address }), &address),
        Err(libc::ESTALE)
    );
}

type AddressRead = Result<(RdmaAddress, provider::GidEntry)>;
thread_local! {
    static ADDRESS_READ: std::cell::RefCell<Option<(usize, AddressRead)>> = const { std::cell::RefCell::new(None) };
}
struct AddressReadGuard;
impl Drop for AddressReadGuard {
    fn drop(&mut self) {
        ADDRESS_READ.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

pub(super) fn take_address_read(device: *const DeviceHandles) -> Option<AddressRead> {
    ADDRESS_READ.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|(owner, _)| *owner == device as usize)
        {
            slot.take().map(|(_, value)| value)
        } else {
            None
        }
    })
}

#[test]
fn real_address_query_consumes_native_gid_proof_before_accepting_the_route() {
    let name = std::ffi::CString::new("lo").unwrap();
    // SAFETY: The CString remains NUL-terminated for the interface lookup.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    assert_ne!(index, 0, "Linux loopback interface must have an index");
    let handles = DeviceHandles::default();
    let address = RdmaAddress {
        link_speed_mbps: None,
        effective_speed_mbps: None,
        effective_speed_query_failures: 0,
        effective_speed_query_failing: false,
        device: "fixture".into(),
        port: 1,
        active: true,
        gid_index: 3,
        gid_type: discovery::GidType::RoceV2,
        net_device: Some("lo".into()),
        net_device_index: index,
        descriptor: Descriptor {
            gid: [3; 16],
            link_layer: 2,
            mtu: 3,
            ..Default::default()
        },
    };
    for field in 0..8 {
        let mut observed = address.clone();
        let mut entry = provider::GidEntry {
            gid: address.descriptor.gid,
            gid_index: 3,
            port_num: 1,
            gid_type: ffi::IBV_GID_TYPE_ROCE_V2,
            ndev_ifindex: index,
        };
        match field {
            0 => {}
            1 => entry.gid[15] ^= 1,
            2 => entry.gid_type = ffi::IBV_GID_TYPE_ROCE_V1,
            3 => entry.ndev_ifindex += 1,
            4 => entry.port_num += 1,
            5 => entry.gid_index += 1,
            6 => observed.net_device = Some("different-name".into()),
            _ => {
                observed.net_device_index = u32::MAX;
                entry.ndev_ifindex = u32::MAX;
            }
        }
        ADDRESS_READ.with(|slot| {
            assert!(
                slot.borrow_mut()
                    .replace((
                        &handles as *const DeviceHandles as usize,
                        Ok((observed, entry))
                    ))
                    .is_none()
            );
        });
        let _reset = AddressReadGuard;
        // SAFETY: The locked device owner retains its context and selected address for the
        // synchronous query.
        let result = unsafe { (REAL.query_address)(&handles, &address, Some(address.gid_index)) };
        assert_eq!(result.is_ok(), field == 0, "{field}: {result:?}");
        ADDRESS_READ.with(|slot| {
            assert!(
                slot.borrow().is_none(),
                "the actual query must consume native/sysfs facts"
            )
        });
    }
}

unsafe extern "C" fn capture_notify(cq: *mut ffi::ibv_cq, solicited_only: c_int) -> c_int {
    assert_eq!(
        solicited_only, 0,
        "ordinary data completions must wake the worker"
    );
    // SAFETY: The test installs a live, exclusively borrowed counter in cq_context for the
    // synchronous callback.
    let calls = unsafe { &mut *(*cq).cq_context.cast::<usize>() };
    *calls += 1;
    libc::ENOMEM
}

#[test]
fn notification_dispatch_uses_generated_context_ops_and_all_completion_types() {
    let mut context = Box::new(ffi::ibv_context::default());
    let mut calls = 0usize;
    let mut cq = ffi::ibv_cq {
        context: &mut *context,
        cq_context: (&mut calls as *mut usize).cast(),
        ..ffi::ibv_cq::default()
    };
    let native = REAL.completion.unwrap();
    assert_eq!(
        // SAFETY: The mock CQ and its installed notification callback remain live for this
        // synchronous call.
        unsafe { (native.arm)((&mut cq as *mut ffi::ibv_cq).cast()) },
        libc::EOPNOTSUPP
    );
    context.ops.req_notify_cq = Some(capture_notify);
    assert_eq!(
        // SAFETY: The mock CQ and its installed notification callback remain live for this
        // synchronous call.
        unsafe { (native.arm)((&mut cq as *mut ffi::ibv_cq).cast()) },
        libc::ENOMEM
    );
    assert_eq!(calls, 1);
}

#[test]
fn r1b_no_qp_grant_authorizes_remote_atomics() {
    let read = ffi::IBV_ACCESS_REMOTE_READ;
    let write = ffi::IBV_ACCESS_REMOTE_WRITE;
    for (permission, allowed) in [(0, 0), (1, read), (2, write), (3, read | write)] {
        assert_eq!(provider::grant_access(permission), allowed);
        assert_eq!(
            provider::grant_access(permission) & ffi::IBV_ACCESS_REMOTE_ATOMIC,
            0
        );
    }
}

#[test]
fn real_install_is_lazy_and_reports_missing_libraries_in_an_isolated_process() {
    const CHILD: &str = "ORBITE_TEST_NO_NATIVE_RUNTIME";
    if std::env::var_os(CHILD).is_some() {
        let engine = crate::TransferEngine::new(crate::EngineConfig::default()).unwrap();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        assert!(!maps.contains("libibverbs.so"));
        drop(engine);
        let config = crate::EngineConfig {
            rdma: Some(super::RdmaConfig::default()),
            ..Default::default()
        };
        assert!(
            matches!(crate::TransferEngine::new(config), Err(Error::Unavailable(message)) if message.starts_with("libibverbs.so.1:"))
        );
        return;
    }
    // The clean-container gate sets this explicit requirement. Other hosts
    // exercise a missing library and every missing export with local fixtures.
    if std::env::var_os("ORBITE_REQUIRE_NO_NATIVE_LIBRARIES").is_some() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "transport::rdma::sys::tests::real_install_is_lazy_and_reports_missing_libraries_in_an_isolated_process", "--nocapture"])
            .env(CHILD, "1")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}
