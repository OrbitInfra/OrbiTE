use std::path::PathBuf;
use std::time::Duration;

use super::discovery;
use crate::{Error, Result};

/// Host-memory registration policy.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdmaHostMemory {
    /// Register the actual host range. Registration errors never select staging.
    #[default]
    Direct,
    /// Isolate application bytes in private host staging until completion.
    Staged,
}

/// NVIDIA device-memory policy. Direct requires native GPU registration support.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdmaCudaMemory {
    #[default]
    /// Copy through retained pinned host chunks; the default CUDA policy.
    Staged,
    /// Register actual device ranges. Failure never silently selects staging.
    /// Set MLX5_SCATTER_TO_CQE=0 before process startup and keep it unchanged.
    Direct,
}

/// Native CUDA MR route. Auto prefers dma-buf, then a loaded NVIDIA/MLNX_OFED peermem
/// module. A failed native export/registration never retries the other route.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
pub enum GpuDirectRegistration {
    #[default]
    /// Prefer available dma-buf, otherwise available peermem; a failed attempt never changes route.
    Auto,
    /// Require driver export and the dma-buf verbs entry point; fail closed if absent.
    Dmabuf,
    /// Require an NVIDIA/MLNX_OFED peermem module; register the device pointer directly.
    Peermem,
}

/// Remote memory access security model for RDMA transfers.
///
/// `PersistentSlab` (default) registers persistent slab MRs once per active NIC
/// with static remote keys for 0-RTT one-sided RDMA READ/WRITE, matching
/// Mooncake TENT. `StrictWindow` isolates each transfer behind a single-use
/// Type-2B memory window (`ibv_alloc_mw` + `BIND` + `INVALIDATE`).
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RdmaSecurityMode {
    /// Persistent slab MR with static `rkey` and 0-RTT one-sided RDMA (default).
    #[default]
    PersistentSlab,
    /// Per-transfer Type-2B memory window bind/invalidate for strict isolation.
    StrictWindow,
}

/// Shared completion-queue progress policy. Polling is the default; both modes
/// keep posted work owned until completion or a physical retirement receipt.
/// This enum is non-exhaustive; consumers must handle unknown variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdmaProgressMode {
    #[default]
    /// Poll shared CQs on the existing transport workers; the default.
    Polling,
    /// Arm both CQs before polling; native events wake the existing data worker.
    EventDriven,
}

/// Automatic or pinned NIC discovery and bounded request-level rail selection.
#[derive(Clone, Debug)]
#[non_exhaustive]
#[derive(serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RdmaConfig {
    /// None discovers an accessible provider device; Some is a strict pin.
    /// Default None; names must contain 1..=128 bytes with no slash or NUL at construction.
    pub device: Option<String>,
    /// None prefers active ports but retains valid paused ports; zero is invalid.
    /// Default None; a pinned value must be nonzero and exist on the selected device.
    pub port: Option<u8>,
    /// None ranks valid GIDs again on recovery; Some(0) strictly pins GID zero.
    /// Default None; a pin must identify a usable GID at provider installation.
    pub gid_index: Option<u8>,
    /// Applied before opening a device. A nonempty whitelist supersedes blacklist.
    /// Default empty; device names obey the same construction-time bounds as device.
    pub rdma_whitelist: Vec<String>,
    /// Excluded devices; empty by default, ignored when the whitelist is nonempty.
    pub rdma_blacklist: Vec<String>,
    /// Location -> [preferred NIC names, available NIC names] JSON, at most 1 MiB.
    /// Defaults to None. Overrides custom topology input and resolves once against
    /// discovery; it changes routing ranks, not physical NIC identity.
    pub priority_matrix: Option<String>,
    /// Priority-matrix or nics/mems JSON file (at most 1 MiB); None by default.
    /// Overrides ranks while preserving discovered NIC IDs and physical metadata.
    pub custom_json_path: Option<PathBuf>,
    /// Immutable topology JSON captured before construction, at most 1 MiB.
    /// Defaults to None; overrides custom_json_path when priority_matrix is absent.
    pub custom_topology_json: Option<String>,
    /// Explicit memory-location hint; discovery never assumes allocation placement.
    /// Default None; any u32 hint. This does not place or migrate allocations.
    pub preferred_numa_node: Option<u32>,
    /// Exclude known cross-NUMA NICs when true; false by default. Unknown locality
    /// remains eligible; device masks still apply independently.
    pub strict_local_numa: bool,
    /// Allowed topology NIC IDs for dispatch (up to 64); never compacts context slots.
    /// Default all bits set; zero is rejected at construction.
    pub device_mask: u64,
    /// Errors within rail_error_window that open a local/remote NIC pair's circuit.
    /// Must be positive; defaults to 3. Opening a rail does not release in-flight work.
    pub rail_error_threshold: u32,
    /// Error accumulation window per rail; defaults to 10 seconds.
    /// JSON `rail_error_window_us`; Duration is applied at installation.
    #[serde(
        rename = "rail_error_window_us",
        deserialize_with = "crate::config::json::duration"
    )]
    pub rail_error_window: Duration,
    /// Initial exclusion period before probing a failed rail; defaults to 30 seconds.
    /// Recovery backoff is capped at 300 seconds and never reuses an uncertain QP.
    /// JSON `rail_cooldown_us`; Duration is applied at installation.
    #[serde(
        rename = "rail_cooldown_us",
        deserialize_with = "crate::config::json::duration"
    )]
    pub rail_cooldown: Duration,
    /// Minimum interval between recovery probes; defaults to one second.
    /// JSON `rail_probe_interval_us`; Duration is applied at installation.
    #[serde(
        rename = "rail_probe_interval_us",
        deserialize_with = "crate::config::json::duration"
    )]
    pub rail_probe_interval: Duration,
    /// Maximum retained active or unhealthy rail identities; positive, default 4096.
    pub max_rail_pairs: usize,
    /// Optional rail topology JSON with all/direct named NIC pairs, at most 1 MiB.
    /// Defaults to None, using discovered routes.
    pub rail_topology: Option<String>,
    /// Bandwidth-aware NIC selection and the separate payload transmit-rate meter.
    /// Defaults to SchedulingParams::default; numeric bounds are validated at construction.
    #[serde(deserialize_with = "crate::runtime::config::object")]
    pub scheduling: super::SchedulingParams,
    /// Reorder ready payloads within a priority
    /// tier and NIC by predicted completion time / remaining deadline. Off by default.
    pub deadline_bw_arbitration: bool,
    /// Priority aging threshold from the original enqueue; defaults to 10 ms.
    /// Must fit in u64 nanoseconds. Promotion changes order, not retained charges.
    /// JSON `priority_promotion_timeout_us`; zero allows immediate promotion.
    #[serde(
        rename = "priority_promotion_timeout_us",
        deserialize_with = "crate::config::json::duration"
    )]
    pub priority_promotion_timeout: Duration,
    /// False (the default) promotes only the tier head; true checks every queued entry.
    pub priority_promotion_per_entry: bool,
    /// Optional POSIX shared-memory name, e.g. /orbite-rdma-slots. Disabled by default.
    /// A nonempty name is checked at construction; all local participants must share slot timing.
    pub shared_quota_shm_path: Option<String>,
    /// Shared High / High+Medium / all rotation; matching participants must agree.
    /// Default 2 ms; positive and representable in u64 nanoseconds at construction.
    /// JSON: `slot_rotation_interval_us`.
    #[serde(
        rename = "slot_rotation_interval_us",
        deserialize_with = "crate::config::json::duration"
    )]
    pub slot_rotation_interval: Duration,
    /// CQ progress strategy; defaults to Polling, fixed when the provider is installed.
    pub progress_mode: RdmaProgressMode,
    /// Remote memory security model; defaults to 0-RTT PersistentSlab.
    pub security_mode: RdmaSecurityMode,
    /// Transport workers and send/receive completion-queue pairs per context.
    /// Defaults to 1; range 1..=64. Each lane owns its posted work through drain.
    pub num_lanes: usize,
    /// Link service level, default 0, valid 0..=15 at construction; pools can override it.
    pub service_level: u8,
    /// Traffic class, default 0, valid 0..=255; pools can override it.
    pub traffic_class: u8,
    /// Global route hop limit, default 1; must be nonzero at construction.
    pub hop_limit: u8,
    /// Aggregate physical QP limit, independent of grant concurrency.
    /// Default 64; valid 1..=4096 at construction.
    pub max_endpoints: usize,
    /// Whole-parent grant slots, retained until every child drains (1..=4096).
    /// Default 64; checked at construction.
    pub max_grants: usize,
    /// Retained host staging byte budget; default 64 MiB, positive at construction.
    pub max_staging_bytes: usize,
    /// Host registration strategy; defaults to Direct, fixed at installation.
    pub host_memory: RdmaHostMemory,
    /// Reuse host source QPs with exact type-2B windows. Defaults to true.
    /// Disable to isolate each direct host grant on a fresh QP and private PD.
    pub host_source_reuse: bool,
    /// Device registration strategy; defaults to Staged, fixed at installation.
    pub cuda_memory: RdmaCudaMemory,
    /// Registration route for Direct CUDA memory; Auto by default. This does not
    /// enable Direct mode or change the staged-memory policy.
    pub gpu_direct_registration: GpuDirectRegistration,
    /// Probe exact-range, revocable provider keys for one-sided GPU source reuse.
    /// Disabled by default. Direct GPU sources use isolated per-grant PDs unless opted in.
    pub gpu_source_reuse: bool,
    /// Disable direct device registration. An explicit Direct policy then fails validation.
    /// Default false; checked against cuda_memory at construction.
    pub disable_gpu_direct_rdma: bool,
    /// Log the selected local and peer NIC for each planned slice at debug level.
    /// Default false; has no effect on scheduling or retained ownership.
    pub log_slice_affinity: bool,
    /// Retained direct-range byte budget; default 64 MiB, positive at construction.
    pub max_direct_bytes: usize,
    /// Base slice size in bytes; defaults to 64 KiB, range 1..=64 MiB.
    /// Large requests use larger slices to stay within the bounded slice count.
    pub block_size: usize,
    /// Maximum unresolved sends per QP (1..=64). RQ depth uses max_cqes.
    /// Default 16; checked at construction and clamped to provider capability.
    pub max_send_wr: usize,
    /// Signal every Nth payload WR and the tail of every post. Capped at half the SQ depth.
    /// Default 1 (every WR); positive at construction, capped at QP creation.
    pub signal_interval: usize,
    /// Initiator and responder READ depths, clamped to the local HCA at QP creation.
    /// Default 16; zero disables initiator READ depth. Provider-clamped at QP creation.
    pub max_rd_atomic: u8,
    /// Responder READ depth, default 16; zero disables it, provider-clamped at QP creation.
    pub max_dest_rd_atomic: u8,
    /// Each CQ capacity and aggregate SQ/RQ debt limits (1..=4096), charged separately.
    /// Default 1024; checked at construction.
    pub max_cqes: usize,
    /// Aggregate physical MR copies, including usable paused contexts/capabilities.
    /// Published host Direct registrations are pinned until unregister or close.
    /// Default 64; positive at construction. Unquiesced MRs retain their slots.
    pub max_cached_mrs: usize,
    /// Aggregate full-view bytes of every physical MR copy.
    /// Default 64 MiB; positive at construction, charged until deregistration succeeds.
    pub max_cached_mr_bytes: usize,
    /// Historical MW and named GPU key indices retained until the PD is destroyed.
    /// Default 65536; valid 1..=16777216 at construction.
    pub max_window_key_indices: usize,
}

impl Default for RdmaConfig {
    fn default() -> Self {
        Self {
            device: None,
            port: None,
            gid_index: None,
            rdma_whitelist: Vec::new(),
            rdma_blacklist: Vec::new(),
            priority_matrix: None,
            custom_json_path: None,
            custom_topology_json: None,
            preferred_numa_node: None,
            strict_local_numa: false,
            device_mask: u64::MAX,
            rail_error_threshold: 3,
            rail_error_window: Duration::from_secs(10),
            rail_cooldown: Duration::from_secs(30),
            rail_probe_interval: Duration::from_secs(1),
            max_rail_pairs: 4096,
            rail_topology: None,
            scheduling: Default::default(),
            deadline_bw_arbitration: false,
            priority_promotion_timeout: Duration::from_millis(10),
            priority_promotion_per_entry: false,
            shared_quota_shm_path: None,
            slot_rotation_interval: Duration::from_millis(2),
            progress_mode: RdmaProgressMode::Polling,
            security_mode: RdmaSecurityMode::PersistentSlab,
            num_lanes: 1,
            service_level: 0,
            traffic_class: 0,
            hop_limit: 1,
            max_endpoints: 64,
            max_grants: 64,
            max_staging_bytes: 64 << 20,
            host_memory: RdmaHostMemory::Direct,
            host_source_reuse: true,
            cuda_memory: RdmaCudaMemory::Staged,
            gpu_direct_registration: GpuDirectRegistration::Auto,
            gpu_source_reuse: false,
            disable_gpu_direct_rdma: false,
            log_slice_affinity: false,
            max_direct_bytes: 64 << 20,
            block_size: 64 << 10,
            max_send_wr: 16,
            signal_interval: 1,
            max_rd_atomic: 16,
            max_dest_rd_atomic: 16,
            max_cqes: 1024,
            max_cached_mrs: 64,
            max_cached_mr_bytes: 64 << 20,
            max_window_key_indices: 65_536,
        }
    }
}

impl RdmaConfig {
    /// Preserve explicit device/port 1/GID 0 selection. Use Default for discovery.
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: Some(device.into()),
            port: Some(1),
            gid_index: Some(0),
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.disable_gpu_direct_rdma && self.cuda_memory == RdmaCudaMemory::Direct {
            return Err(Error::InvalidConfig(
                "disable_gpu_direct_rdma conflicts with direct CUDA memory",
            ));
        }
        if self.signal_interval == 0 {
            return Err(Error::InvalidConfig(
                "RDMA signal_interval must be positive",
            ));
        }
        if self.rail_error_threshold == 0
            || self.max_rail_pairs == 0
            || self
                .rail_topology
                .as_ref()
                .is_some_and(|s| s.len() > 1 << 20)
        {
            return Err(Error::InvalidConfig("invalid RDMA rail health limits"));
        }
        self.scheduling.validate()?;
        if self.priority_promotion_timeout.as_nanos() > u64::MAX as u128
            || self.slot_rotation_interval.is_zero()
            || self.slot_rotation_interval.as_nanos() > u64::MAX as u128
        {
            return Err(Error::InvalidConfig("invalid RDMA priority timing"));
        }
        if let Some(name) = self
            .shared_quota_shm_path
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            super::shared_quota::SharedSlotManager::validate(name, self.slot_rotation_interval)?;
        }
        if self.cuda_memory == RdmaCudaMemory::Direct
            && std::env::var_os("MLX5_SCATTER_TO_CQE").as_deref() != Some(std::ffi::OsStr::new("0"))
        {
            return Err(Error::InvalidConfig(
                "CUDA direct RDMA requires MLX5_SCATTER_TO_CQE=0 at process startup",
            ));
        }

        let valid_name = |name: &str| {
            !name.is_empty()
                && name.len() <= 128
                && !name.contains(['\0', '/'])
                && !matches!(name, "." | "..")
        };
        if self.device.as_deref().is_some_and(|name| !valid_name(name))
            || self
                .rdma_whitelist
                .iter()
                .chain(&self.rdma_blacklist)
                .any(|name| !valid_name(name))
            || self
                .device
                .as_deref()
                .is_some_and(|name| !discovery::permitted(self, name))
            || self.device_mask == 0
            || !(1..=64).contains(&self.num_lanes)
            || self.port == Some(0)
            || self.service_level > 15
            || self.hop_limit == 0
            || self.max_cached_mrs == 0
            || self.max_cached_mr_bytes == 0
            || !(1..=1 << 24).contains(&self.max_window_key_indices)
            || !(1..=4096).contains(&self.max_cqes)
            || !(1..=4096).contains(&self.max_endpoints)
            || !(1..=4096).contains(&self.max_grants)
            || self.max_staging_bytes == 0
            || self.max_direct_bytes == 0
            || !(1..=64 << 20).contains(&self.block_size)
            || !(1..=64).contains(&self.max_send_wr)
        {
            return Err(Error::InvalidConfig(
                "RDMA needs valid selectors, a nonzero hop limit and positive budgets",
            ));
        }
        Ok(())
    }
}
