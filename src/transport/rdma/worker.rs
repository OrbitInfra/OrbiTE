//! Lock-free per-lane RDMA progress worker owning one `orbit_rdma::CqGroup`.
//!
//! All verbs calls (`post_send`, `bind_window`, `invalidate_window`, `poll`,
//! `close_member`) execute on the lane's dedicated owner thread with zero mutex
//! contention on the hot path. Consecutive payload posts targeting the same QP
//! are coalesced into a single `qp.post_send(&wrs, &mut tokens)` doorbell.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use orbit_rdma::{
    Completed, CompletionStatus, ConnectionParams, CqGroup, MemberId, MemoryWindow,
    ProtectionDomain, QpBuilder, QueueCapabilities, RemoteAccess, RemoteAddr, SendWr, Sge,
};

use super::{RdmaProgressMode, map_rdma_error, mr_pool::LocalMr};
use crate::memory::DmaLease;
use crate::{Error, RemoteEffect, Result, TransferOp};

const STATE_PENDING: u8 = 0;
const STATE_DONE: u8 = 1;

/// Completion synchronization handle for one posted RDMA work request.
pub(super) struct OpCompletion {
    state: AtomicU8,
    result: Mutex<Option<std::result::Result<usize, (Error, RemoteEffect)>>>,
    ready: Condvar,
}

impl OpCompletion {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(STATE_PENDING),
            result: Mutex::new(None),
            ready: Condvar::new(),
        })
    }

    #[inline]
    #[cfg(feature = "cuda")]
    pub(super) fn is_done(&self) -> bool {
        self.state.load(Ordering::Acquire) == STATE_DONE
    }

    pub(super) fn complete(&self, outcome: std::result::Result<usize, (Error, RemoteEffect)>) {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(outcome);
        self.state.store(STATE_DONE, Ordering::Release);
        self.ready.notify_all();
    }

    #[cfg(feature = "cuda")]
    pub(super) fn poll(&self) -> Option<std::result::Result<usize, (Error, RemoteEffect)>> {
        if !self.is_done() {
            return None;
        }
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    }

    pub(super) fn wait(
        &self,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> std::result::Result<usize, (Error, RemoteEffect)> {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(outcome) = slot.take() {
                return outcome;
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err((Error::Cancelled, RemoteEffect::Unknown));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err((Error::Timeout, RemoteEffect::Unknown));
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(2));
            let (guard, _) = self
                .ready
                .wait_timeout(slot, wait)
                .unwrap_or_else(|e| e.into_inner());
            slot = guard;
        }
    }
}

/// Token stored inside `orbit_rdma::SlotRing<PendingOp>` until CQE retirement.
pub(super) struct PendingOp {
    completion: Arc<OpCompletion>,
    /// Retained local DMA lease (dropped only after CQE retirement!).
    lease: Option<DmaLease>,
    /// Retained local MR set keeping the registered backing alive through CQE retirement.
    _mr: Option<Arc<Vec<LocalMr>>>,
    /// Retained Type-2B memory window (for `StrictWindow` bind/invalidate).
    _window: Option<Arc<MemoryWindow>>,
    bytes: usize,
    affects_remote: bool,
}

impl PendingOp {
    fn finish(self, status: CompletionStatus) {
        let outcome = match status {
            CompletionStatus::Success { .. } => {
                if let Some(lease) = &self.lease {
                    if let Err(err) = lease.complete() {
                        Err((err, RemoteEffect::None))
                    } else {
                        Ok(self.bytes)
                    }
                } else {
                    Ok(self.bytes)
                }
            }
            CompletionStatus::Error {
                status,
                remote_effect_unknown,
                ..
            } => Err((
                Error::Backend {
                    operation: "RDMA CQE",
                    code: status as i32,
                },
                if remote_effect_unknown && self.affects_remote {
                    RemoteEffect::Unknown
                } else {
                    RemoteEffect::None
                },
            )),
            CompletionStatus::Drained {
                remote_effect_unknown,
            } => Err((
                Error::Backend {
                    operation: "RDMA QP drained",
                    code: libc::ECONNRESET,
                },
                if remote_effect_unknown && self.affects_remote {
                    RemoteEffect::Unknown
                } else {
                    RemoteEffect::None
                },
            )),
        };
        // Drop DMA lease & MR handle BEFORE waking caller so memory is immediately usable.
        let completion = self.completion;
        drop(self.lease);
        drop(self._mr);
        drop(self._window);
        completion.complete(outcome);
    }
}

pub(super) struct PostSpec {
    pub(super) member: MemberId,
    pub(super) op: TransferOp,
    pub(super) local: Sge,
    pub(super) remote: RemoteAddr,
    pub(super) lease: Option<DmaLease>,
    pub(super) mr: Arc<Vec<LocalMr>>,
    pub(super) completion: Arc<OpCompletion>,
}

enum WorkerCmd {
    CreateQp {
        send_depth: u32,
        recv_depth: u32,
        read_depth: u8,
        signal_interval: u32,
        reply: mpsc::SyncSender<Result<(MemberId, ConnectionParams, QueueCapabilities)>>,
    },
    ConnectQp {
        member: MemberId,
        remote: ConnectionParams,
        reply: mpsc::SyncSender<Result<()>>,
    },
    PostRdma(PostSpec),
    BindWindow {
        member: MemberId,
        window: Arc<MemoryWindow>,
        mrs: Arc<Vec<LocalMr>>,
        device_id: usize,
        offset: usize,
        len: usize,
        access: RemoteAccess,
        completion: Arc<OpCompletion>,
    },
    InvalidateWindow {
        member: MemberId,
        rkey: u32,
        window: Arc<MemoryWindow>,
        completion: Arc<OpCompletion>,
    },
    CloseQp {
        member: MemberId,
        reply: mpsc::SyncSender<Result<()>>,
    },
    Shutdown {
        reply: mpsc::SyncSender<Result<()>>,
    },
}

/// Handle to one lock-free RDMA progress lane pinned to a single RNIC `ProtectionDomain`.
pub(super) struct LaneHandle {
    tx: mpsc::SyncSender<WorkerCmd>,
    join: Mutex<Option<JoinHandle<()>>>,
}

pub(super) struct BindWindowSpec {
    pub(super) member: MemberId,
    pub(super) window: Arc<MemoryWindow>,
    pub(super) mrs: Arc<Vec<LocalMr>>,
    pub(super) device_id: usize,
    pub(super) offset: usize,
    pub(super) len: usize,
    pub(super) access: RemoteAccess,
}

impl LaneHandle {
    pub(super) fn spawn(
        pd: ProtectionDomain,
        cq_depth: u32,
        mode: RdmaProgressMode,
        lane_id: usize,
    ) -> Result<Arc<Self>> {
        let with_channel = mode == RdmaProgressMode::EventDriven;
        let group = pd
            .create_cq_group::<PendingOp>(cq_depth, with_channel)
            .map_err(map_rdma_error)?;
        let (tx, rx) = mpsc::sync_channel::<WorkerCmd>(1024);
        let handle = thread::Builder::new()
            .name(format!("orbite-rdma-{lane_id}"))
            .spawn(move || run_worker(group, rx, mode))
            .map_err(|_| Error::ResourceExhausted)?;
        Ok(Arc::new(Self {
            tx,
            join: Mutex::new(Some(handle)),
        }))
    }

    pub(super) fn create_qp(
        &self,
        send_depth: u32,
        recv_depth: u32,
        read_depth: u8,
        signal_interval: u32,
    ) -> Result<(MemberId, ConnectionParams, QueueCapabilities)> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::CreateQp {
                send_depth,
                recv_depth,
                read_depth,
                signal_interval,
                reply: reply_tx,
            })
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?
    }

    pub(super) fn connect_qp(&self, member: MemberId, remote: ConnectionParams) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::ConnectQp {
                member,
                remote,
                reply: reply_tx,
            })
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?
    }

    pub(super) fn post_rdma(&self, spec: PostSpec) -> Result<()> {
        self.tx
            .send(WorkerCmd::PostRdma(spec))
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))
    }

    pub(super) fn bind_window(&self, spec: BindWindowSpec) -> Result<Arc<OpCompletion>> {
        let completion = OpCompletion::new();
        self.tx
            .send(WorkerCmd::BindWindow {
                member: spec.member,
                window: spec.window,
                mrs: spec.mrs,
                device_id: spec.device_id,
                offset: spec.offset,
                len: spec.len,
                access: spec.access,
                completion: Arc::clone(&completion),
            })
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?;
        Ok(completion)
    }

    pub(super) fn invalidate_window(
        &self,
        member: MemberId,
        rkey: u32,
        window: Arc<MemoryWindow>,
    ) -> Result<Arc<OpCompletion>> {
        let completion = OpCompletion::new();
        self.tx
            .send(WorkerCmd::InvalidateWindow {
                member,
                rkey,
                window,
                completion: Arc::clone(&completion),
            })
            .map_err(|_| Error::Unavailable("RDMA progress worker stopped"))?;
        Ok(completion)
    }

    pub(super) fn close_qp(&self, member: MemberId) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(WorkerCmd::CloseQp {
                member,
                reply: reply_tx,
            })
            .is_err()
        {
            return Ok(());
        }
        reply_rx.recv().unwrap_or(Ok(()))
    }

    pub(super) fn shutdown(&self) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let result = if self
            .tx
            .send(WorkerCmd::Shutdown { reply: reply_tx })
            .is_ok()
        {
            reply_rx.recv().unwrap_or(Ok(()))
        } else {
            Ok(())
        };
        if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        result
    }
}

fn run_worker(
    mut group: CqGroup<PendingOp>,
    rx: mpsc::Receiver<WorkerCmd>,
    mode: RdmaProgressMode,
) {
    let mut in_flight: usize = 0;
    let mut failed_members: HashSet<MemberId> = HashSet::new();
    let mut pending_posts: Vec<PostSpec> = Vec::with_capacity(32);
    let mut empty_spins: u32 = 0;

    loop {
        // When idle (no in-flight CQEs), block cleanly with 0% CPU until the next command.
        if in_flight == 0 {
            match rx.recv() {
                Ok(WorkerCmd::Shutdown { reply }) => {
                    let res = close_group(group);
                    let _ = reply.send(res);
                    return;
                }
                Ok(cmd) => {
                    handle_cmd(
                        cmd,
                        &mut group,
                        &mut failed_members,
                        &mut pending_posts,
                        &mut in_flight,
                    );
                }
                Err(_) => {
                    let _ = close_group(group);
                    return;
                }
            }
        }

        // Drain all immediately queued commands so consecutive posts coalesce into one doorbell.
        while pending_posts.len() < 32 {
            match rx.try_recv() {
                Ok(WorkerCmd::Shutdown { reply }) => {
                    flush_posts(
                        &mut group,
                        &mut failed_members,
                        &mut pending_posts,
                        &mut in_flight,
                    );
                    let res = close_group(group);
                    let _ = reply.send(res);
                    return;
                }
                Ok(cmd) => {
                    handle_cmd(
                        cmd,
                        &mut group,
                        &mut failed_members,
                        &mut pending_posts,
                        &mut in_flight,
                    );
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    flush_posts(
                        &mut group,
                        &mut failed_members,
                        &mut pending_posts,
                        &mut in_flight,
                    );
                    let _ = close_group(group);
                    return;
                }
            }
        }

        if !pending_posts.is_empty() {
            flush_posts(
                &mut group,
                &mut failed_members,
                &mut pending_posts,
                &mut in_flight,
            );
        }

        // Poll CQEs in O(1) via CqGroup tag-indexed array dispatch (zero locks, zero HashMap).
        if in_flight > 0 {
            match group.poll(|member, done: Completed<PendingOp>| {
                in_flight = in_flight.saturating_sub(1);
                if !matches!(done.status, CompletionStatus::Success { .. }) {
                    failed_members.insert(member);
                }
                done.token.finish(done.status);
            }) {
                Ok(n) if n > 0 => {
                    empty_spins = 0;
                }
                Ok(_) => {
                    empty_spins = empty_spins.saturating_add(1);
                    if mode == RdmaProgressMode::EventDriven {
                        thread::sleep(Duration::from_micros(50));
                    } else if empty_spins < 64 {
                        std::hint::spin_loop();
                    } else if empty_spins < 256 {
                        thread::yield_now();
                    } else {
                        thread::sleep(Duration::from_micros(10));
                    }
                }
                Err(_) => {
                    // CQ-level failure: drain remaining members cleanly on next close.
                    empty_spins = empty_spins.saturating_add(1);
                    thread::sleep(Duration::from_micros(50));
                }
            }
        }
    }
}

fn close_group(group: CqGroup<PendingOp>) -> Result<()> {
    match group.close() {
        Ok(drained) => {
            for done in drained {
                done.token.finish(done.status);
            }
            Ok(())
        }
        Err(err) => Err(map_rdma_error(err)),
    }
}

fn handle_cmd(
    cmd: WorkerCmd,
    group: &mut CqGroup<PendingOp>,
    failed_members: &mut HashSet<MemberId>,
    pending_posts: &mut Vec<PostSpec>,
    in_flight: &mut usize,
) {
    match cmd {
        WorkerCmd::PostRdma(spec) => {
            pending_posts.push(spec);
        }
        other => {
            if !pending_posts.is_empty() {
                flush_posts(group, failed_members, pending_posts, in_flight);
            }
            match other {
                WorkerCmd::CreateQp {
                    send_depth,
                    recv_depth,
                    read_depth,
                    signal_interval,
                    reply,
                } => {
                    let builder = QpBuilder::new()
                        .send_depth(send_depth)
                        .recv_depth(recv_depth)
                        .read_depth(read_depth)
                        .signal_interval(signal_interval);
                    let res = group
                        .add(builder)
                        .and_then(|id| Ok((id, group.params(id)?, group.capabilities(id)?)))
                        .map_err(map_rdma_error);
                    let _ = reply.send(res);
                }
                WorkerCmd::ConnectQp {
                    member,
                    remote,
                    reply,
                } => {
                    let res = group.connect(member, &remote).map_err(map_rdma_error);
                    let _ = reply.send(res);
                }
                WorkerCmd::BindWindow {
                    member,
                    window,
                    mrs,
                    device_id,
                    offset,
                    len,
                    access,
                    completion,
                } => {
                    if failed_members.contains(&member) {
                        completion.complete(Err((
                            Error::Unavailable("RDMA QP quarantined"),
                            RemoteEffect::None,
                        )));
                        return;
                    }
                    let Some(local_mr) = mrs.iter().find(|m| m.device_id == device_id) else {
                        completion.complete(Err((Error::RegionNotFound, RemoteEffect::None)));
                        return;
                    };
                    let token = PendingOp {
                        completion: Arc::clone(&completion),
                        lease: None,
                        _mr: Some(Arc::clone(&mrs)),
                        _window: Some(Arc::clone(&window)),
                        bytes: 0,
                        affects_remote: false,
                    };
                    match group.qp_mut(member) {
                        Ok(qp) => {
                            match qp.bind_window(&window, &local_mr.mr, offset, len, access, token)
                            {
                                Ok(_) => *in_flight += 1,
                                Err((err, tok)) => {
                                    failed_members.insert(member);
                                    tok.completion
                                        .complete(Err((map_rdma_error(err), RemoteEffect::None)));
                                }
                            }
                        }
                        Err(err) => {
                            completion.complete(Err((map_rdma_error(err), RemoteEffect::None)));
                        }
                    }
                }
                WorkerCmd::InvalidateWindow {
                    member,
                    rkey,
                    window,
                    completion,
                } => {
                    if failed_members.contains(&member) {
                        completion.complete(Err((
                            Error::Unavailable("RDMA QP quarantined"),
                            RemoteEffect::None,
                        )));
                        return;
                    }
                    let token = PendingOp {
                        completion: Arc::clone(&completion),
                        lease: None,
                        _mr: None,
                        _window: Some(window),
                        bytes: 0,
                        affects_remote: false,
                    };
                    match group.qp_mut(member) {
                        Ok(qp) => match qp.invalidate_window(rkey, token) {
                            Ok(_) => *in_flight += 1,
                            Err((err, tok)) => {
                                failed_members.insert(member);
                                tok.completion
                                    .complete(Err((map_rdma_error(err), RemoteEffect::None)));
                            }
                        },
                        Err(err) => {
                            completion.complete(Err((map_rdma_error(err), RemoteEffect::None)));
                        }
                    }
                }
                WorkerCmd::CloseQp { member, reply } => {
                    failed_members.remove(&member);
                    let res = match group.close_member(member) {
                        Ok(drained) => {
                            for done in drained {
                                *in_flight = in_flight.saturating_sub(1);
                                done.token.finish(done.status);
                            }
                            Ok(())
                        }
                        Err(err) => Err(map_rdma_error(err)),
                    };
                    let _ = reply.send(res);
                }
                WorkerCmd::Shutdown { .. } | WorkerCmd::PostRdma(_) => unreachable!(),
            }
        }
    }
}

fn flush_posts(
    group: &mut CqGroup<PendingOp>,
    failed_members: &mut HashSet<MemberId>,
    pending_posts: &mut Vec<PostSpec>,
    in_flight: &mut usize,
) {
    while !pending_posts.is_empty() {
        let member = pending_posts[0].member;
        let end = pending_posts
            .iter()
            .take_while(|spec| spec.member == member)
            .count();
        if failed_members.contains(&member) {
            for spec in pending_posts.drain(0..end) {
                spec.completion.complete(Err((
                    Error::Unavailable("RDMA QP quarantined"),
                    RemoteEffect::None,
                )));
            }
            continue;
        }

        let mut wrs: Vec<SendWr<'static>> = Vec::with_capacity(end);
        let mut tokens: Vec<Option<PendingOp>> = Vec::with_capacity(end);
        for spec in pending_posts.drain(0..end) {
            let wr = match spec.op {
                TransferOp::Read => SendWr::read(spec.local, spec.remote),
                TransferOp::Write => SendWr::write(spec.local, spec.remote),
            };
            wrs.push(wr);
            tokens.push(Some(PendingOp {
                completion: spec.completion,
                lease: spec.lease,
                _mr: Some(spec.mr),
                _window: None,
                bytes: spec.local.len as usize,
                affects_remote: spec.op == TransferOp::Write,
            }));
        }

        match group.qp_mut(member) {
            Ok(qp) => match qp.post_send(&wrs, &mut tokens) {
                Ok(outcome) => {
                    *in_flight += outcome.accepted;
                    if outcome.rejected > 0 || outcome.uncertain {
                        failed_members.insert(member);
                        for tok in tokens.into_iter().flatten() {
                            tok.completion.complete(Err((
                                Error::Backend {
                                    operation: "ibv_post_send",
                                    code: outcome.code,
                                },
                                RemoteEffect::None,
                            )));
                        }
                    }
                }
                Err(err) => {
                    failed_members.insert(member);
                    let mapped = map_rdma_error(err);
                    for tok in tokens.into_iter().flatten() {
                        tok.completion
                            .complete(Err((mapped.for_report(), RemoteEffect::None)));
                    }
                }
            },
            Err(err) => {
                let mapped = map_rdma_error(err);
                for tok in tokens.into_iter().flatten() {
                    tok.completion
                        .complete(Err((mapped.for_report(), RemoteEffect::None)));
                }
            }
        }
    }
}
