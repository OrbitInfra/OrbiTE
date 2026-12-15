---
myst:
  html_meta:
    description: OrbiTE is a High Performance Transfer Engine for LLM Inference.
---

# Welcome to OrbiTE

:::{raw} html
<div class="orbit-hero">
  <img class="orbit-logo-light dark-light" src="_static/orbite-logo.svg" alt="OrbiTE" width="600" height="144">
  <img class="orbit-logo-dark dark-light" src="_static/orbite-logo-dark.svg" alt="OrbiTE" width="600" height="144">
</div>
<p class="orbit-tagline"><strong>OrbiTE is a High Performance Transfer Engine for LLM Inference.</strong></p>
<p class="orbit-links">
  <a href="https://github.com/OrbitInfra/OrbiTE">GitHub</a> ·
  <a href="getting-started.html">Quick Start</a> ·
  <a href="architecture.html">Architecture</a>
</p>
:::

## Overview

OrbitKV is a High Performance KV Cache System for LLM Inference.
Its Cache Manager uses OrbiTE for local cache tiering and cross-node reuse.
OrbiTE replaced OrbitKV’s earlier Mooncake TENT dependency and moves KV data
between CPU memory, NVIDIA GPUs, local SSDs and peer hosts. The design follows
Mooncake TENT's engine, transport, context, buffer, endpoint and worker
boundaries, implemented in Rust with no Mooncake C++ dependency.

:::{image} _static/architecture.svg
:alt: OrbitKV’s high-performance KV cache system uses the OrbiTE high-performance transfer engine for transfers across CPU memory, NVIDIA GPUs, local SSDs and peer hosts.
:class: dark-light
:::

(updates)=
## Status

[Release notes](releases.md) cover the published beta and subsequent work on
`main`, including the **OrbitRDMA 0.4.0** zero-allocation core (default 0-RTT
persistent slab MRs and lock-free `CqGroup` workers), shared-read range leases,
and bounded `io_uring` ring pooling. Linux CI exercises CPU transfers over TCP,
HP-TCP, SHM and io_uring. Current GPU, RDMA and GDS profiles await hardware
qualification. The [capability matrix](capabilities.md) lists each path and its
limits. The [qualification records](qualification.md) identify the revisions
used for earlier H20 and RoCE tests.

## Documentation

:::{toctree}
:caption: Getting Started
:maxdepth: 1

getting-started
build
capabilities
:::

:::{toctree}
:caption: User Guides
:maxdepth: 1

cpu-tcp
hp-tcp
shm
storage
transport-selection
async-batches
metrics
diagnostics
rdma-cuda
cuda-ipc
local-copy
staging
:::

:::{toctree}
:caption: Design Documents
:maxdepth: 1

architecture
tent-parity
nixl-backend
:::

:::{toctree}
:caption: API Reference
:maxdepth: 1

rust-api
python
:::

:::{toctree}
:caption: Troubleshooting
:maxdepth: 1

troubleshooting
:::

:::{toctree}
:caption: Development and Validation
:maxdepth: 1

contributing
qualification
installed-host
native-cleanup
cpu-oracle
benchmarks
releases
completion-plan
:::
