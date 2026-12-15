//! Classification is evidence for a window epoch. Rail recovery remains with RailMonitor.

/// Standard InfiniBand verbs `ibv_wc_status` ABI constants.
pub(crate) mod wc_status {
    pub(crate) const SUCCESS: u32 = 0;
    pub(crate) const LOC_LEN_ERR: u32 = 1;
    pub(crate) const LOC_QP_OP_ERR: u32 = 2;
    pub(crate) const LOC_EEC_OP_ERR: u32 = 3;
    pub(crate) const LOC_PROT_ERR: u32 = 4;
    pub(crate) const WR_FLUSH_ERR: u32 = 5;
    pub(crate) const MW_BIND_ERR: u32 = 6;
    pub(crate) const BAD_RESP_ERR: u32 = 7;
    pub(crate) const LOC_ACCESS_ERR: u32 = 8;
    pub(crate) const REM_INV_REQ_ERR: u32 = 9;
    pub(crate) const REM_ACCESS_ERR: u32 = 10;
    pub(crate) const REM_OP_ERR: u32 = 11;
    pub(crate) const RETRY_EXC_ERR: u32 = 12;
    pub(crate) const RNR_RETRY_EXC_ERR: u32 = 13;
    pub(crate) const LOC_RDD_VIOL_ERR: u32 = 14;
    pub(crate) const REM_INV_RD_REQ_ERR: u32 = 15;
    pub(crate) const REM_ABORT_ERR: u32 = 16;
    pub(crate) const INV_EECN_ERR: u32 = 17;
    pub(crate) const INV_EEC_STATE_ERR: u32 = 18;
    pub(crate) const RESP_TIMEOUT_ERR: u32 = 20;
}

/// Standard InfiniBand verbs `ibv_event_type` ABI constants.
pub(crate) mod async_event {
    pub(crate) const CQ_ERR: u32 = 0;
    pub(crate) const QP_FATAL: u32 = 1;
    pub(crate) const QP_REQ_ERR: u32 = 2;
    pub(crate) const QP_ACCESS_ERR: u32 = 3;
    pub(crate) const PATH_MIG_ERR: u32 = 6;
    pub(crate) const DEVICE_FATAL: u32 = 7;
    pub(crate) const PORT_ERR: u32 = 10;
    pub(crate) const SRQ_ERR: u32 = 12;
    pub(crate) const WQ_FATAL: u32 = 19;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    Success,
    Congestion,
    ReceiverPressure,
    RouteTimeout,
    LocalConfiguration,
    RemoteMetadata,
    DerivedFlush,
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureScope {
    Operation,
    Qp,
    Cq,
    Route,
    Port,
    Device,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Classification {
    pub outcome: Outcome,
    pub scope: FailureScope,
    pub root_failure: bool,
    pub vendor_error: u32,
}

pub fn classify_completion(status: u32, vendor_error: u32) -> Classification {
    use FailureScope::*;
    use Outcome::*;
    let (outcome, scope) = match status {
        wc_status::SUCCESS => (Success, Operation),
        wc_status::RNR_RETRY_EXC_ERR => (ReceiverPressure, Qp),
        wc_status::RETRY_EXC_ERR | wc_status::RESP_TIMEOUT_ERR => (RouteTimeout, Qp),
        wc_status::LOC_LEN_ERR
        | wc_status::LOC_PROT_ERR
        | wc_status::MW_BIND_ERR
        | wc_status::LOC_ACCESS_ERR => (LocalConfiguration, Operation),
        wc_status::LOC_QP_OP_ERR
        | wc_status::LOC_EEC_OP_ERR
        | wc_status::LOC_RDD_VIOL_ERR
        | wc_status::INV_EECN_ERR
        | wc_status::INV_EEC_STATE_ERR => (LocalConfiguration, Qp),
        wc_status::BAD_RESP_ERR
        | wc_status::REM_INV_REQ_ERR
        | wc_status::REM_ACCESS_ERR
        | wc_status::REM_OP_ERR
        | wc_status::REM_INV_RD_REQ_ERR
        | wc_status::REM_ABORT_ERR => (RemoteMetadata, Operation),
        wc_status::WR_FLUSH_ERR => (DerivedFlush, Qp),
        _ => (Fatal, Qp),
    };
    Classification {
        outcome,
        scope,
        root_failure: !matches!(outcome, Success | DerivedFlush),
        vendor_error,
    }
}

pub fn classify_async_event(event: u32) -> Option<Classification> {
    let scope = match event {
        async_event::QP_FATAL
        | async_event::QP_REQ_ERR
        | async_event::QP_ACCESS_ERR
        | async_event::WQ_FATAL
        | async_event::SRQ_ERR => FailureScope::Qp,
        async_event::CQ_ERR => FailureScope::Cq,
        async_event::PATH_MIG_ERR => FailureScope::Route,
        async_event::PORT_ERR => FailureScope::Port,
        async_event::DEVICE_FATAL => FailureScope::Device,
        _ => return None,
    };
    Some(Classification {
        outcome: Outcome::Fatal,
        scope,
        root_failure: true,
        vendor_error: 0,
    })
}
