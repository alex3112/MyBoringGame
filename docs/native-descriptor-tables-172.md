# Build 172 — native descriptor table pilot and PS5 comparison

## Findings

VIctory already uses shader-visible persistent heaps with title slot indices
(descriptor/host.rs) and has recording-local FreshTable reuse (draw.rs).
Build 141/156 templates are CPU-only and still copy into a new native
dynamic range. A wholesale bindless rewrite would duplicate part of this
architecture. Fresh tables are mainly needed for CBVs or slots past the
native cap; an SRV-only pilot may consequently have little coverage.

Comparative source inspection (design inspiration only; no external code
copied):
- [KytyPS5 U59 notes](https://github.com/Jetsku/KytyPS5/blob/main/docs/CHANGES-U59.md)
  and [descriptors.cpp](https://github.com/Jetsku/KytyPS5/blob/main/src/graphics/host_gpu/renderer/pipeline/descriptors.cpp):
  descriptor/state reuse, texture binding memos with revalidation, and
  shader resource materialization. Vulkan descriptor-set semantics are not
  identical to D3D12 shader-visible heaps.
- [Regaliant draw.rs](https://github.com/SulphurS16/Regaliant/blob/main/crates/runtime/src/gpu/exec/draw.rs)
  and [Vulkan backend](https://github.com/SulphurS16/Regaliant/blob/main/crates/runtime/src/gpu/vk/mod.rs):
  per-bind-point push descriptor state, descriptor layout construction,
  indexed image tables and draw-data tables. Not a complete audit of all
  renderer paths or evidence of equivalent performance on our PC.

## Pilot

Opt-in VICTORY_NATIVE_TABLES=1. It is intentionally inactive while
VICTORY_VUM_PHYSICAL_ALIAS or the physical-import experiment is enabled.
Do not change the crash reproduction settings of 171 to validate this
pilot. Default behavior is the previous path.

- Cache complete native SRV-only registered-buffer tables of 1–32 entries,
  per host heap, keyed by exact ordered descriptor record words and live
  Shadow IDs. Re-resolve every entry on every acquisition. Exclude CBV,
  UAV, texture, placed, loose, alias, in-place, and computed selections.
- On a hit, reuse the existing shader-visible range without copying or
  rewriting its descriptors, raw twins, or stride entries. Keep normal
  per-list resource preparation and guest slot accounting. Do not cache
  readiness or bypass refresh across recordings.
- A recording lease is returned through the same range retirement path
  used by normal dynamic tables. Only idle entries can be evicted. Bound
  retained ranges to 128 tables and 2048 slots per heap, not additional
  heap allocations. Retained resource ownership follows existing slot
  semantics; a cache reservation may delay reuse of its slots.
- On a miss, validate each created descriptor against the current native
  resource; failed validation falls back to the existing path. Concurrent
  duplicate builds remain private. No cache lock is held during descriptor
  creation, resource refresh or allocation. No new waits or shader ABI
  changes. No change to physical alias or VUM logic. Existing limitations
  around a command list executed again after retirement remain.
- The diagnostic line "native immutable tables per frame" gives coverage,
  hits, builds, reused slots, failed builds, evictions and private builds;
  active=0 means the physical experiments prevent the pilot.

## Validation

First resolve the alias crash with build 171/172 using the existing
settings. Only on a stable non-physical configuration, compare opt-in
0/1 using the same stationary prologue. A low candidate count means
the next design must separate variable constants from stable SRV
bindings (shader ABI and table layout), not increase cache size blindly.
No gain is asserted. Unit tests cover exact identity, overlapping
recording leases, duplicate admission and idle-only eviction. Windows
compilation, unit test execution and gameplay have not been performed.
