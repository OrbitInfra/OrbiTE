<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/_static/orbite-logo-dark.svg">
    <img src="docs/_static/orbite-logo.svg" width="60%" alt="OrbiTE">
  </picture>
  <h2>OrbiTE is a High Performance Transfer Engine for LLM Inference.</h2>
  <a href="https://orbitinfra.github.io/OrbiTE/"><strong>Documentation</strong></a>
  | <a href="https://orbitinfra.github.io/OrbiTE/getting-started.html"><strong>Quick Start</strong></a>
  | <a href="https://orbitinfra.github.io/OrbiTE/architecture.html"><strong>Architecture</strong></a>
  <br><br>

  [![CI](https://github.com/OrbitInfra/OrbiTE/actions/workflows/ci.yml/badge.svg)](https://github.com/OrbitInfra/OrbiTE/actions/workflows/ci.yml)
  [![Crates.io](https://img.shields.io/crates/v/orbite.svg)](https://crates.io/crates/orbite)
  [![PyPI](https://img.shields.io/pypi/v/orbite.svg)](https://pypi.org/project/orbite/)
  [![Docs](https://img.shields.io/badge/docs-online-blue.svg)](https://orbitinfra.github.io/OrbiTE/)
</div>

OrbiTE moves KV bytes between NVIDIA GPU memory, DRAM, local SSDs and peer hosts over
RDMA/GPUDirect, NVLink/MNNVL, TCP, io_uring and GDS, in Rust with a Python API.
Memory, registrations and staging stay retained until [physical retirement](docs/architecture.md#engine-and-transport-boundary) proves the hardware has stopped accessing them.
OrbitKV is a High Performance KV Cache System for LLM Inference.
Its Cache Manager is OrbiTE’s first consumer and uses it for cache tiering and
cross-node reuse. [OrbitKV architecture](https://github.com/OrbitInfra/OrbitKV/blob/main/docs/architecture.md).

<div align="center">
  <img src="docs/_static/architecture.svg" width="95%" alt="OrbitKV’s high-performance KV cache system uses the OrbiTE high-performance transfer engine for transfers across CPU memory, NVIDIA GPUs, local SSDs and peer hosts.">
</div>

## Supported paths

| Transport | Memory | Current qualification |
| --- | --- | --- |
| TCP | DRAM; CUDA staging | DRAM: Linux CI; CUDA: unqualified |
| HP-TCP | DRAM | Linux loopback CI |
| SHM | Same-host DRAM | Linux CI; CXL unqualified |
| RDMA | DRAM; CUDA direct or staged | Unqualified |
| NVLink / MNNVL | CUDA; pinned or host-NUMA DRAM | Unqualified |
| io_uring / GDS | DRAM/CUDA ↔ local SSD | DRAM io_uring: Linux CI; CUDA/GDS: unqualified |

## Quick Start

Install the published beta on Linux with Rust 1.85+ or CPython 3.10–3.14.

<!-- installed-quickstart-start -->

```sh
cargo install orbite --version 0.1.0-beta.1 --locked --features io-uring --example orbite-quickstart
orbite-quickstart
```

```sh
# Or Python, in a virtual environment:
python -m pip install orbite==0.1.0b1
python -I -m orbite.quickstart
```

<!-- installed-quickstart-end -->

Both programs verify two-process TCP READ/WRITE and DRAM↔file io_uring bytes
and guards, without a GPU. Linux must permit io_uring; an unavailable kernel
is an error. [Source and prerequisites](docs/getting-started.md#installed-quickstart).

## Status

[Beta.1 was published November 12, 2026.](docs/releases.md) Current `main` runs on the **OrbitRDMA 0.4.0** zero-allocation core with default 0-RTT persistent slab MRs (`RdmaSecurityMode::PersistentSlab`), lock-free per-lane `CqGroup` workers, shared-read / exclusive-write range leases, bounded `io_uring` ring pooling, and a unified `TransportBackend` contract. Linux CI covers the CPU paths above. Current GPU, RDMA and GDS profiles await hardware qualification. [Qualification records](docs/qualification.md)
APIs may break between betas; the 0.1.x API and wire freeze begins at 0.1.0.

## License

[Apache-2.0](LICENSE). [Contributing](docs/contributing.md).
[Mooncake TENT](https://github.com/OrbitInfra/Mooncake/tree/e1ea5d31bb5e46ff2df9f90e7c2fbaf52fcdee8c/mooncake-transfer-engine/tent) is the design reference.
