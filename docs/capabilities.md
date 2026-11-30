# Capabilities

This page summarizes current `main`, including unreleased documentation updates.
`0.1.0-beta.1` was published on November 12, 2026; its API remains unstable.
Source updates do not retroactively change that artifact's evidence; see
[release notes](releases.md).

| Status | Meaning |
| --- | --- |
| **Accepted** | A bounded installed hardware profile passed and an independent reviewer accepted it. Only that recorded profile is covered |
| **Qualified** | The exact artifact passed its stated Linux CI or installed hardware profile; evidence does not extend beyond that profile |
| **Implemented** | Source and CPU controls pass; the current source has no installed hardware result |
| **Planned** | Not implemented yet; the stage is listed in the [completion plan](completion-plan.md) |

[Qualification](qualification.md) records the exact artifacts, cases and limits
behind each CI and hardware result. Historical hardware acceptance below applies
only to its recorded artifact; every current beta GPU/RDMA/GDS/MNNVL/CXL
profile remains unqualified. The [v0.3.14 delta](tent-parity.md#v0314-delta)
records the source alignment. The [design-reference map](tent-parity.md) identifies the corresponding owners.

## Transports

| Path | Status | Limits |
| --- | --- | --- |
| CPU DRAM over TCP | Qualified on Linux CI | Loopback and multi-process checks cover bounded epoch-scoped TCP reuse and dirty-stream retirement. The [interrupted READ](cpu-oracle.md#interrupted-read-reply) compares committed bytes and guards against frozen TENT. The [same-endpoint restart](cpu-oracle.md#same-endpoint-source-restart) checks retired handles and fresh READ bytes. Physical two-host qualification is open. [CI jobs](qualification.md#linux-ci-release-profiles), [CPU and TCP](cpu-tcp.md) |
| Host DRAM over RDMA | Historical bounded RoCE profile accepted | OrbitRDMA 0.3.0 handles native verbs and independent [shared host windows](installed-host.md#shared-host-windows). The default Direct path retires each exact range with a local invalidation and private MR deregistration. The installed [private host grant gate](installed-host.md#private-host-grants) checks READ/WRITE and per-grant PD and QP retirement on providers with limited invalidation receipts. Its physical two-host run is pending. Earlier two-host RoCEv2 runs cover READ/WRITE, restart, cleanup and in-flight DMA faults. InfiniBand and physical link or device loss are unqualified. See [RDMA and CUDA](rdma-cuda.md) |
| GPUDirect RDMA | Accepted (H20/RoCE, with limits) | Host/GPU READ/WRITE and two-rail slices. The H20 evidence covers private GPU source grants on peermem. The current dma-buf/peermem registration policy and route evidence are implemented; both installed route profiles are unqualified. See [registration routes](rdma-cuda.md#gpu-direct-registration-routes). Opt-in GPU source QP/MR reuse is implemented; installed profile unqualified. Host-wide context non-growth is unqualified |
| CUDA IPC / NVLink on one host | Accepted (H20, cooperative profiles) | GPU/GPU, pinned host/GPU, subbatch reuse and a fixed-working-set import cache. Direct and cached exports share one grant format. Grouped completion, stream pool, native batch copy, cache reclamation and the single-task synchronous path await installed verification. See [CUDA IPC](cuda-ipc.md) |
| Local CUDA staging over TCP/RDMA | Accepted (H20, healthy) | Shared pinned chunks; physical CUDA faults are unqualified. See [staging](staging.md) |
| Remote CUDA staging | Accepted (H20, serial and pipeline) | Pin/Delegate/Unpin with up to 16 slots. Source control isolation and later nonblocking progress are implemented; their installed profiles are unqualified. See [remote pipeline](staging.md#bounded-remote-pipeline) |
| Local CUDA ↔ pinned DRAM on a caller stream | Implemented; installed profile unqualified | Coalesced 1D/2D and batched DMA, intent-aware Auto, capped mapped-host kernel and event-owned range loans. CTA/threshold calibration and compute interference await PCIe Hopper and Grace C2C runs. [Local copies](local-copy.md) |
| Mixed GPU Direct and staged batches | Implemented; installed profile unqualified | GPU Direct and local or remote staged legs keep public order. Compatible aliases within a leg share one dispatch and release receipt. See [batch contract](async-batches.md#mixed-gpu-direct-and-staged-submissions) |
| DRAM ↔ local file (io_uring) | Qualified on Linux CI | Direct ext4 and buffered tmpfs I/O with ordered host gather/scatter and padding. Small buffered groups and consecutive aligned direct READs can complete on the caller, up to eight requests and 64 KiB. Direct READ groups can reuse one drained ring per engine and copy only the kernel-confirmed prefix into registered destinations. A lost drain worker retains native owners and charges as `Unquiesced`. [File ownership tests](qualification.md#local-file-segments) · [Direct READ measurements](benchmarks.md#eight-contiguous-direct-reads) · [64 MiB READ CPU and memory limits](benchmarks.md#preparing-reclaimed-pages) |
| CUDA ↔ local file (io_uring) | Implemented; installed profile unqualified | CUDA shim and real files exercise multi-registration gather/scatter, bounded proxy chunks and optional pinned slots. See [file staging](storage.md#cuda-transfers-through-pinned-host-memory) |
| GDS / cuFile | Implemented, installed native gate unrun | Lazy, runtime-disablable cuFile, aligned vector I/O, terminal cookies and quarantine. See [GDS](storage.md#gds-with-cufile) |
| [HP-TCP](hp-tcp.md) | Qualified on Linux loopback | Least-loaded single-operation lanes, striped READs and joined-session close controls on loopback IPv4 rails. Physical rail gate unrun |
| [SHM](shm.md) | Qualified on same-host Linux CI | Guarded two-process READ/WRITE over `/dev/shm`. The file-backed path is tested on tmpfs. Physical CXL is unqualified |
| [MNNVL / EGM](cuda-ipc.md#multi-node-nvlink-and-egm) | Implemented; installed profile unqualified | CUDA VMM fabric handles, GPU and host-NUMA exports, bounded imports and checked close. The multi-node device and EGM gates are unrun |
| MPComm | Deferred (P8.1) | No consumer; provider unavailable |

## Memory and batches

| Capability | Status | Limits |
| --- | --- | --- |
| Request construction | Implemented | `TransferRequest::new` with builders. The `rdma` and `cuda` features require Linux. See [Rust API](rust-api.md) |
| Owned and external host registration | Implemented | Transactional batches, duplicate references, aliases and retained backing. [TCP lifetime controls](qualification.md#linux-ci-release-profiles) retain distinct synchronous, queued-cancel/deadline and detached-batch cases while sharing socket setup |
| Remote memory descriptors | Implemented | Immutable requester snapshots, explicit same-epoch reopen and one logical refresh when any batch address is missing; preparation then resolves the whole batch from the current description. Prepared registration IDs stay fixed. No shared descriptor cache or update subscriptions. See [descriptor ownership](architecture.md#peer-retirement) |
| Local file segments | Implemented | Core `file://` descriptors, checked offsets and close with pending I/O. Real-file controls cover fd retention and release. See [file segments](storage.md) |
| Async batches and notifications | Implemented | Explicit progress, event-driven batch wakes, deferred free, bounded TCP/RPC notifications and per-target delivery. See [async batches](async-batches.md#explicit-progress) |
| NVIDIA allocations, pinned host memory and copy streams | Qualified (H20 local copy) | Stream and event reuse; failure retention has CPU controls only |
| GPU and pinned-host producer readiness | Implemented | Caller-stream capture before payload access, with a CPU-blocking wait. See [pinned handoff](rdma-cuda.md#pinned-host-producer-handoff) |
| Memory type and location | Implemented | Owner-backed CPU/CUDA locations; unknown pointers never select CPU access. See [memory location](rust-api.md#memory-type-and-location) |
| Host staging location | Implemented | GPU-near or explicit NUMA staging buffers; residency and performance are unqualified. See [staging location](staging.md#host-staging-location) |

## Routing and scheduling

| Capability | Status | Limits |
| --- | --- | --- |
| Transport selection | Implemented | First-match and named rules consume intent, boot identity, priority and size. RDMA dispatch honors per-request NIC masks and endpoint QP pools. Physical routing awaits the installed two-RNIC gate. See [transport selection](transport-selection.md) |
| Discovery, port recovery and multirail slicing | Accepted (RoCE) | Automatic discovery matches a separate host inventory; two-rail accounting verifies exact bytes. Physical loss is unqualified |
| RDMA rail health | Implemented; installed profile unqualified | Policy-masked slices refresh local paths and prefer a healthy mapped peer for wildcard targets. A real link-fault and two-RNIC gate is queued. See [rail health](rdma-cuda.md#rail-health) |
| CUDA topology, custom priority matrices, bandwidth-aware rails | Implemented | Installed routing and throughput are unqualified. See [bandwidth-aware selection](rdma-cuda.md#bandwidth-aware-rdma-selection) |
| Request priority and NIC arbitration | Implemented | RDMA orders High/Medium/Low with aging and opt-in deadline urgency; whole-worker snapshot and late-registration controls use CPU shims, not installed RNICs. TCP and NVLink treat priority as advisory. See [priority](rdma-cuda.md#request-priority-and-bandwidth-arbitration) |
| RDMA selective signaling and HCA READ depth | Implemented; installed profile unqualified | OrbitRDMA tracks posted SQ prefixes, selective signal groups, RQ credits and flush retirement. OrbiTE applies the QP depth and lane budgets. See [RDMA ownership](rdma-cuda.md#failure-drain-and-resource-ownership) |
| Adaptive congestion core | Implemented, CPU controls | Opt-in callable device and route domains with off/observe/enforce. TENT and OrbiTE workers leave live policy to the caller. |
| RDMA quota accounting | Implemented, installed gate unrun | Per-NIC smart inflight bytes and exact slice charges. A POSIX shared-memory name enables host-wide priority slots. See [shared slots](rdma-cuda.md#priority-promotion-and-shared-slots) |
| Runtime FIFO/EDF admission | Implemented | Merged memory requests, public alias status, physical dispatch windows, staging reserves and transport-aware deadline drops. [Merge eligibility controls](qualification.md#linux-ci-release-profiles) retain 14 input/outcome pairs through real TCP submission; table consolidation changes no merge behavior. See [dispatch window](async-batches.md#runtime-admission-and-dispatch-window) |
| QoS contracts | Implemented | Global, tenant and intent fields resolve to one local byte/request budget. Delay and reject execute. Unsupported actions return a field-specific error. See [QoS](async-batches.md#qos-contracts) |
| Receiver credits | Implemented | Four named cumulative grants, configured receiver windows and drain-fenced epoch retirement. See [credits](async-batches.md#receiver-credit-gating) |
| Transport failover | Implemented | Bounded physical retries, epoch-pinned Describe and release evidence. Installed RNIC profile unqualified. See [transport attempts](async-batches.md#transport-attempts) |
| Offline version diagnostics | Implemented | Packaged CLI and Rust API. See [diagnostics](diagnostics.md). |
| OrbiTE metrics, request/attempt accounting and exporter health | Implemented (P6, opt-in) | OrbiTE names, HELP text and reporter logs; unchanged types, labels and buckets. [Metrics](metrics.md) |

## Failure handling

The [frozen tebench byte gate](cpu-oracle.md#frozen-tebench-byte-checks) exercises
a completed native TCP read with a wrong payload byte and checks recovery after
the target restores it.

The [CPU result manifest](cpu-oracle.md#cpu-result-manifest) identifies the
drivers and byte receipts required for each correctness profile.
The [CPU workload thresholds](benchmarks.md#cpu-workload-thresholds) define
reference and revision comparisons for all six measured host profiles.
The [single-block tmpfs retest](benchmarks.md#singleton-tmpfs-tail-latency)
also reports tails by process launch order for buffered file READ and WRITE.
The [64 MiB TCP READ profile](benchmarks.md#process-memory-for-a-64-mib-read)
attributes peak process RSS to the public caller and TCP reply buffers.
The [64 MiB file READ profile](benchmarks.md#peak-memory-for-a-64-mib-file-read)
separates the io_uring completion from the caller's file and registration checks.
For [large direct READs](benchmarks.md#large-direct-reads), the completion
owner publishes only the CQE-confirmed prefix from private storage. A negative
CQE publishes no bytes for that request. The [external-vector controls](qualification.md#local-file-segments)
exercise this rule across independent registrations, including unregistration
while a real completion is held. For explicit padding, a direct host READ
advances over the gap in its private buffer. A 64 MiB scalar direct READ
uses one private range and one native completion. Eligible files accept a
64 KiB iovec layout across that range.
The public 64 MiB direct READ
meets its CPU and RSS limits with resident-page reuse on two x86 hosts.
Rust 1.85 missed the throughput and p99 limits on one host. The [single- and two-extent measurements](benchmarks.md#preparing-reclaimed-pages)
report the submission and publication costs. The
[single-read CPU budget](benchmarks.md#cpu-budget-for-a-single-native-read)
compares resident and reclaimed scratch pages.
[CPU benchmark and fault fixtures](benchmarks.md) cover verified size/batch
sweeps and the software backend lifetime matrix. They add no hardware
qualification; GPU/RDMA/GDS installed fault fixtures remain queued.

| Capability | Status | Limits |
| --- | --- | --- |
| Native failure retention | Accepted (RoCE fault profiles) | QP errors, lost CQEs, QP/MR/MW faults and CQ/channel/PD cleanup failures keep their owners and charges. Device-close errors have CPU controls only. See [native cleanup](native-cleanup.md) |

## APIs and operations

| Capability | Status | Limits |
| --- | --- | --- |
| Rust API | Current beta surface inventoried; breaking changes allowed before 0.1.0 | [Surface inventory and decisions](rust-api.md#api-decisions); [documentation closure](rust-api.md#documentation-closure) covers all Rust feature sets and the installed Python public surface with fatal omission checks |
| NIXL backend and native bridge | Planned; design only | [South Bound API and owner mapping](nixl-backend.md). No plugin or C bridge is implemented or qualified. The [implementation prerequisites](completion-plan.md#current-focus) include upstream explicit cancel/lifetime agreement and current-artifact hardware evidence before the formal RFC. |
| TENT C ABI (S19) | Removed; out of scope | No installed C interface |
| TENT C++ and classic TE (S20) | Removed; out of scope | No source adapters or classic-TE shim |
| Device plugin ABI (S22/F03) | Removed; out of scope | CPU and CUDA use built-in owners |
| OrbiTE Python API | Qualified on Linux CI (CPU/TCP only) | [Installed wheels](python.md) for CPython 3.10–3.14, Linux x86_64/aarch64. The [shared trace](cpu-oracle.md#installed-python-wheel) checks 29 observations and independent batch receipts. Additional cases cover [two pending READs and exporter retention](cpu-oracle.md#pending-read-across-two-peers), [full or zero committed bytes after an interrupted TCP reply](cpu-oracle.md#interrupted-read-reply) and [stale-epoch rejection after restart](cpu-oracle.md#same-endpoint-source-restart). PyO3 0.29 requires the GIL. Blocking calls release it. Guarded TCP and retained host/CAI/DLPack exporters. [Qualification by profile](qualification.md#python-wheels). Native GPU/RDMA Python profiles remain unqualified |
| OrbiTE configuration and P2P self-description | Qualified on Linux CI (configuration and CPU handshake) | [Exact jobs and cases](qualification.md#linux-ci-release-profiles). Strict JSON, file or `ORBITE_CONF` capture [one engine configuration](rust-api.md#configuration-loading). Discovery, membership, KV indexes and external metadata stores belong to the consumer; non-P2P configuration is rejected. Rust `close_segment(endpoint, epoch, timeout)` fences and drains one peer; live descriptor/operation references bound the identity table, while failed native cleanup stays charged. CPU sockets/SHM are exercised on Linux; RNIC/CUDA retirement is shim-only, installed profile unqualified |
| TENT wire interoperability | Out of scope by design (S23) | See the [wire and consumer boundary](tent-parity.md#wire-and-consumer-boundaries) |

## Provider selection

Explicit CPU/TCP routing works without configuration. `Transport::Unspec` uses
[eligible transport selection](transport-selection.md). `rdma` and `cuda` are
independent Cargo features. [Selector CPU controls](qualification.md#linux-ci-release-profiles)
retain 26 size/hint, priority, owner-capability and staging checks in two test
entry points; table consolidation changes no routing behavior. Enabling a
feature makes its provider code
available; runtime use still requires the actual device, driver and resources. A combined-feature wheel does not link libibverbs; the configured RDMA install loads the host runtime and reports a named unavailable error if it is absent. See [build isolation](build.md#host-rdma).

`RdmaConfig::new("mlx5_0")` strictly pins that device, port 1 and GID index 0.
`RdmaConfig::default()` enables automatic discovery with optional strict pins
and whitelist/blacklist filters. `device_mask` limits dispatch by stable NIC
IDs. See [RDMA configuration](rdma-cuda.md#device-port-gid-and-memory-topology-discovery)
for selection and resource ownership.

## Scope of support

The target is CPU DRAM, NVIDIA GPUs and local SSDs: OrbitKV hands every
end-to-end cache transfer, including GPU↔DRAM and GPU↔SSD, to OrbiTE. Storage
transports use the opt-in Linux `io-uring` and `gds` features. A network/memory-only
build loads no storage libraries. Other accelerators are outside the selected
scope. Architectural correspondence with frozen TENT does not establish full
behavior or wire compatibility.

Hardware gates are paused while no GPU or RDMA machine is available. New work
is implemented with CPU controls, and its installed gates wait in the
[qualification](qualification.md) verification queue. OrbitKV integration
resumes in [P11](completion-plan.md#p11--consumers-performance-and-release).
