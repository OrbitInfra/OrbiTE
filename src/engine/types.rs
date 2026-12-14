//! Public transfer request, operation, transport selector, failure, and stats types.
#![deny(missing_docs)]

use std::sync::Arc;
use std::time::Instant;

use crate::runtime::admission_queue::RuntimeQueueStats;
use crate::runtime::transport_selector::SelectionResult;
use crate::{Error, NotificationStatus, RegisteredMemory, RemoteRegion, Result};

/// The payload operation contract is intentionally binary READ/WRITE.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::exhaustive_enums)]
pub enum TransferOp {
    /// Copy from the peer or file into the registered local destination.
    Read,
    /// Copy from the registered local source into the peer or file.
    Write,
}

/// Byte transport or policy selection. An explicit hint must be eligible for the first attempt.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Transport {
    /// CPU socket payloads; configured CUDA ranges use retained host staging.
    Tcp = 0,
    /// Persistent CPU socket lanes with request IDs and framed READ/WRITE replies.
    HpTcp = 1,
    /// Same-host CPU copies through source-granted shared mappings.
    Shm = 2,
    /// Linux verbs transport with direct or staged registered-memory owners.
    Rdma = 3,
    /// Cooperative same-host legacy CUDA IPC copies.
    Nvlink = 5,
    /// Cooperative CUDA fabric mappings, including optional host-NUMA memory.
    Mnnvl = 6,
    /// Linux io_uring for local regular files and registered memory.
    IoUring = 7,
    /// Local cuFile batch I/O.
    Gds = 8,
    /// Choose the first eligible transport in the matched policy.
    Unspec = 9,
}

impl Transport {
    /// Native metadata tag, independent of the Rust enum layout.
    pub(crate) fn wire_id(self) -> u8 {
        match self {
            Self::Unspec => 0,
            Self::Rdma => 1,
            Self::Mnnvl => 2,
            Self::Shm => 3,
            Self::Nvlink => 4,
            Self::Gds => 5,
            Self::IoUring => 6,
            Self::Tcp => 7,
            Self::HpTcp => 13,
        }
    }
    /// Return a transport represented by a Rust owner. Installation is checked separately.
    pub(crate) fn from_wire_id(id: u8) -> Option<Self> {
        Some(match id {
            0 => Self::Unspec,
            1 => Self::Rdma,
            2 => Self::Mnnvl,
            3 => Self::Shm,
            4 => Self::Nvlink,
            5 => Self::Gds,
            6 => Self::IoUring,
            7 => Self::Tcp,
            13 => Self::HpTcp,
            _ => return None,
        })
    }
}

/// Request priority; smaller discriminants are served first by RDMA workers.
/// High is the default. TCP and NVLink accept every priority as advisory.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
#[non_exhaustive]
pub enum Priority {
    #[default]
    /// First priority tier; the default.
    High = 0,
    /// Second priority tier.
    Medium = 1,
    /// Last priority tier.
    Low = 2,
}

/// One file-ordered element of a vectored READ or WRITE.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FileIoElement {
    /// A nonempty range in one local host or CUDA registration.
    Range {
        /// Absolute address in a retained local registration.
        address: u64,
        /// Nonzero extent in bytes.
        length: usize,
    },
    /// Write zeros or read and discard this many bytes. Needs no registration.
    Padding(usize),
}

impl From<(u64, usize)> for FileIoElement {
    fn from((address, length): (u64, usize)) -> Self {
        Self::Range { address, length }
    }
}

impl FileIoElement {
    pub(super) fn address(self) -> Option<u64> {
        match self {
            Self::Range { address, .. } => Some(address),
            Self::Padding(_) => None,
        }
    }

    pub(super) fn length(self) -> usize {
        match self {
            Self::Range { length, .. } | Self::Padding(length) => length,
        }
    }
}

/// A registered local address and a peer address or zero-based file byte offset.
/// Submission resolves and retains the local backing before any network I/O.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TransferRequest {
    /// Optional absolute owner deadline, capped by the submission timeout.
    pub deadline: Option<Instant>,
    /// Bind to exactly this policy and segment type. Resolved during preparation.
    pub policy_name: Option<crate::PolicyName>,
    /// Business intent for automatic policy selection, independent of QoS.
    pub intent: crate::IntentType,
    /// Pre-resolved engine-bound contract. None uses the engine's default/unspec
    /// contract, with `priority` as its fallback. Some captures its own requested
    /// priority at resolution and replaces this request's legacy priority.
    pub qos: Option<crate::EffectiveQosPolicy>,
    /// Priority for transport policy matching and RDMA payload dispatch.
    /// TCP, HP-TCP and NVLink accept all priorities and treat them as advisory.
    /// This does not reorder requests within a batch or preempt posted DMA.
    pub priority: Priority,
    /// Use Pin/Delegate/Unpin for the remote CUDA range over TCP or RDMA.
    /// The source must enable EngineConfig::remote_staging. False uses the
    /// selected transport's ordinary memory policy, including local staging.
    pub remote_staging: bool,
    /// Explicit route, or Unspec for compiled selection; eligibility is checked before admission.
    pub transport: Transport,
    /// Absolute address within a local registration, resolved and retained before I/O.
    pub local_address: u64,
    pub(crate) file_ranges: Option<Arc<[FileIoElement]>>,
    pub(crate) require_cancellation: bool,
    /// Absolute peer address or zero-based local-file byte offset.
    pub remote_address: u64,
    /// Total payload bytes, including vector padding; must fit the configured transfer budget.
    pub length: usize,
}

impl TransferRequest {
    /// Request an ordinary transfer at the default priority without a QoS override.
    ///
    /// # Examples
    /// A CPU/TCP READ retains both registrations until the completion receipt.
    /// ```
    /// # fn main() -> orbite::Result<()> {
    /// use orbite::{EngineConfig, Permission, TransferEngine, TransferOp, TransferRequest, Transport};
    /// use std::time::Duration;
    /// let timeout = Duration::from_secs(5);
    /// let source = TransferEngine::new(EngineConfig::default())?;
    /// let exported = source.register_memory(b"KV".to_vec().into_boxed_slice(), Permission::RemoteRead)?;
    /// let requester = TransferEngine::new(EngineConfig::default())?;
    /// let local = requester.register_memory(vec![0; 2].into_boxed_slice(), Permission::LocalOnly)?;
    /// let peer = requester.open_segment(source.endpoint(), source.source_epoch(), timeout)?;
    /// let request = TransferRequest::new(Transport::Tcp, local.base_address(), exported.base_address(), 2);
    /// let result = requester.submit_and_wait(TransferOp::Read, &peer, &[request], timeout)?;
    /// assert!(result.is_complete() && result.locally_drained);
    /// let mut bytes = [0; 2];
    /// local.read(0, &mut bytes)?;
    /// assert_eq!(&bytes, b"KV");
    /// requester.close(timeout)?;
    /// source.close(timeout)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(
        transport: Transport,
        local_address: u64,
        remote_address: u64,
        length: usize,
    ) -> Self {
        Self {
            transport,
            local_address,
            file_ranges: None,
            require_cancellation: false,
            remote_address,
            length,
            deadline: None,
            policy_name: None,
            intent: crate::IntentType::Unspec,
            qos: None,
            priority: Priority::default(),
            remote_staging: false,
        }
    }

    /// Require a direct route that can cancel unposted native work after submission.
    /// Internal callers own dispatch and disable transport retries.
    #[doc(hidden)]
    pub fn requiring_post_submit_cancellation(mut self) -> Self {
        self.require_cancellation = true;
        self
    }

    /// Gather on WRITE or scatter on READ, in list order, starting at a file byte offset.
    /// Accepts registered `(address, length)` pairs or [`FileIoElement`]s with explicit
    /// padding. Every element must be nonempty. All elements, including padding, count
    /// toward the 1024-element limit, the engine's descriptor budget and the file extent.
    ///
    /// # Errors
    /// Returns [`Error::InvalidRange`] for empty elements or overflowing addresses/lengths,
    /// and [`Error::ResourceExhausted`] above the vector limit. Registration, permission
    /// and file bounds are checked at submission, before any payload I/O.
    pub fn file_vectored(
        transport: Transport,
        file_offset: u64,
        elements: &[impl Copy + Into<FileIoElement>],
    ) -> Result<Self> {
        if elements.is_empty() {
            return Err(Error::InvalidRange);
        }
        if elements.len() > 1024 {
            return Err(Error::ResourceExhausted);
        }
        let elements: Arc<[FileIoElement]> = elements.iter().copied().map(Into::into).collect();
        let length = elements.iter().try_fold(0usize, |sum, element| {
            let len = element.length();
            if len == 0
                || element
                    .address()
                    .is_some_and(|a| a.checked_add(len as u64).is_none())
            {
                return Err(Error::InvalidRange);
            }
            sum.checked_add(len).ok_or(Error::InvalidRange)
        })?;
        file_offset
            .checked_add(length as u64)
            .ok_or(Error::InvalidRange)?;
        let local = elements.iter().find_map(|e| e.address()).unwrap_or(0);
        let mut request = Self::new(transport, local, file_offset, length);
        request.file_ranges = Some(elements);
        Ok(request)
    }

    /// Set an absolute monotonic deadline; submission also applies its own timeout.
    /// Expiry never authorizes release or replay.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Bind to a named selector rule. Allocate the bounded name at request construction.
    ///
    /// # Errors
    /// Returns [`Error::InvalidConfig`] for an empty name or one longer than 256 bytes.
    /// An unknown name is rejected as [`Error::TransportPolicy`] during preparation.
    pub fn with_policy_name(mut self, name: impl AsRef<str>) -> Result<Self> {
        self.policy_name = Some(crate::PolicyName::new(name.as_ref())?);
        Ok(self)
    }

    /// Set the existing intent vocabulary used by compiled selection and merge eligibility.
    #[must_use]
    pub fn with_intent(mut self, intent: crate::IntentType) -> Self {
        self.intent = intent;
        self
    }

    /// Use an engine-resolved policy, or clear it to use the default contract.
    #[must_use]
    pub fn with_qos(mut self, policy: impl Into<Option<crate::EffectiveQosPolicy>>) -> Self {
        self.qos = policy.into();
        self
    }

    /// Set the requested priority used in the absence of a QoS override.
    #[must_use]
    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    /// Select whether to stage the remote CUDA range over TCP or RDMA.
    #[must_use]
    pub fn with_remote_staging(mut self, enabled: bool) -> Self {
        self.remote_staging = enabled;
        self
    }
}

#[derive(Clone)]
pub(crate) struct PreparedTransfer {
    #[cfg(target_os = "linux")]
    pub(crate) shm: Option<Arc<crate::transport::shm::Lease>>,
    pub(crate) hp_cancel: Option<tokio::sync::watch::Sender<bool>>,
    #[cfg(feature = "rdma")]
    pub(crate) priority: Priority,
    #[cfg(feature = "rdma")]
    pub(crate) rdma_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(feature = "cuda")]
    pub(crate) remote_staging: bool,
    pub(crate) selection: SelectionResult,
    pub(crate) local: RegisteredMemory,
    pub(crate) local_offset: usize,
    pub(crate) remote: RemoteRegion,
    pub(crate) remote_offset: usize,
    pub(crate) length: usize,
}

/// Whether the failed request may have modified remote memory.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RemoteEffect {
    /// No remote payload effect from this failed attempt; local drain is separate.
    None,
    /// A WRITE body was attempted but its final acknowledgement was not received.
    /// Do not automatically replay it or treat a timeout as remote quiescence.
    Unknown,
}

/// Failure of a physical owner or affected span, with an explicit WRITE replay boundary.
#[derive(Debug)]
#[non_exhaustive]
pub struct TransferFailure {
    /// First affected public request index in the submitted slice.
    pub request_index: usize,
    /// Consecutive requests affected by the failure, beginning at request_index.
    /// For concurrent file I/O the span includes later requests submitted to the kernel.
    pub affected_requests: usize,
    /// Logical failure cause; Unquiesced additionally reports retained native ownership.
    pub error: Error,
    /// Unknown prohibits replay, even if the local caller has timed out or cancelled.
    pub remote_effect: RemoteEffect,
}

/// Counts and bytes cover the consecutive fully successful requests before the
/// first failure. A later file SQE may have completed inside the affected span.
/// Async task status reports its individual result and exact transferred bytes.
#[derive(Debug)]
#[non_exhaustive]
pub struct BatchReport {
    /// Consecutive fully successful public requests preceding the first failure.
    pub completed_requests: usize,
    /// Bytes in that fully successful request prefix; not a sum of later completed SQEs.
    pub transferred_bytes: usize,
    /// First failed owner or span; None means payload completion succeeded.
    pub failure: Option<TransferFailure>,
    /// Independent delivery outcome; enqueue success is not application consumption.
    pub notification: NotificationStatus,
    /// False means native work/resources are retained and free/drain must wait.
    pub locally_drained: bool,
}

impl BatchReport {
    /// Whether all data transfers completed; inspect `notification` separately.
    pub fn is_complete(&self) -> bool {
        self.failure.is_none()
    }
}

/// Independently sampled resource counters, including unregistered allocations
/// still retained by local handles or admitted handlers. Not a global snapshot.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct EngineStats {
    /// Freed batches awaiting physical completion, and batches with no safe release path.
    pub deferred_batches: usize,
    /// Batches retained because no safe physical-release path remains.
    pub quarantined_batches: usize,
    /// Device name entries missing or outside the policy mask at construction.
    pub unresolved_policy_devices: usize,
    /// cuFile mode, registration, completion and retained-owner counters.
    #[cfg(feature = "gds")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gds")))]
    pub gds: crate::GdsStats,
    /// IPC cache and slot charges, when an NVLink or MNNVL owner is installed.
    #[cfg(feature = "cuda")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cuda")))]
    pub nvlink: Option<crate::NvlinkStats>,
    /// Ring, staging and completion counters, when the file provider is installed.
    #[cfg(feature = "io-uring")]
    #[cfg_attr(docsrs, doc(cfg(feature = "io-uring")))]
    pub io_uring: Option<crate::IoUringStats>,
    /// Lazy CUDA staging pool capacity and outstanding borrowers.
    #[cfg(feature = "cuda")]
    #[cfg_attr(docsrs, doc(cfg(feature = "cuda")))]
    pub staging: crate::StagingStats,
    /// Reserved batch handles, including deferred retirement.
    pub allocated_batches: usize,
    /// Public task capacity reserved by those batch handles.
    pub allocated_requests: usize,
    /// Live per-batch workers; zero does not prove all native owners retired.
    pub requester_workers: usize,
    /// Verbs-owner counters, when RDMA is installed.
    #[cfg(feature = "rdma")]
    #[cfg_attr(docsrs, doc(cfg(feature = "rdma")))]
    pub rdma: Option<crate::transport::rdma::RdmaStats>,
    /// Registered ranges whose backing is still charged, including retired views.
    pub retained_regions: usize,
    /// Backing bytes charged to retained registrations.
    pub retained_bytes: usize,
    /// Admitted source handlers that have not released their ownership.
    pub active_source_operations: usize,
    /// Whole-submission dispatch reservations; None when the queue is disabled.
    pub runtime_queue: Option<RuntimeQueueStats>,
    /// Charged endpoint/epoch identities (live plus retired).
    pub peer_segments: usize,
    /// Identities currently open for admission.
    pub live_peer_segments: usize,
    /// Fenced identities still referenced or awaiting physical cleanup.
    pub retired_peer_segments: usize,
    /// Retired identities with a timed-out drain or sticky cleanup failure.
    pub unquiesced_peer_segments: usize,
    /// Identities reclaimed after their last reference and any required cleanup.
    pub reclaimed_peer_segments: u64,
    /// Submission, Describe and notification owners that have not drained.
    pub active_peer_operations: usize,
    /// Outgoing submission charges, including queued or unquiesced work.
    pub inflight_batches: usize,
    /// Outgoing bytes charged until physical retirement.
    pub inflight_bytes: usize,
    /// Complete messages currently available in the inbox.
    pub queued_notifications: usize,
    /// Queued messages plus incoming bodies that reserved inbox capacity.
    pub retained_notifications: usize,
    /// Inbox bytes including incoming bodies that reserved capacity.
    pub retained_notification_bytes: usize,
}
