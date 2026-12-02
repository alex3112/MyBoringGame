# Direct PC RAM backing, introduced in build 203

Build 204 removes the separate play launcher and uses this backend in the
native process dependency. See [native executable](native-executable.md).
The legacy `run` command can enable this path with VICTORY_PC_MEMORY=1.

## Direct RAM at resource creation

Committed buffers explicitly created in CPU upload or readback heaps can
receive one canonical shared RAM allocation before the title allocator is
called. Eligible allocations are 64 KiB to 64 MiB with alignment at most
64 KiB. They share the existing dedicated section budget (256 MiB unless
VICTORY_VUM_MB overrides it). An existing D3D12 device is required; the
allocator does not initialize a device recursively. The general physical
experiment and generic inplace mode exclude this path.

The CPU view is allocated by Windows between 4 GiB and the 40-bit address
limit, keeping the guest pointer representation. The same section is opened
as a native D3D12 heap and buffer before the resource object is handed out.
It is a shared RAM custom heap with UAV capability, not a local VRAM heap
and not an emulation of a Windows UPLOAD heap that illegally supports UAV.
Windows supplies the initial zeroed bytes. There is no separate guest data
allocation or compatibility staging copy for an admitted native view.

Explicit CPU heap intent takes priority over an additional UAV capability
when selecting the placement class. This avoids classifying a CPU buffer
as exclusively GPU-written solely because it can have a writable view.

The existing canonical Home Table, mapping generations, shared buffer
binding, visibility notifications and fences remain responsible for alias
identity and CPU/GPU coherence. Drop releases the mapped section through
its actual owner instead of the title allocator or Rust dealloc. Recorded
native COM references retain GPU storage through their ordinary lifetime.

Driver, budget, address-space and eligibility refusals keep the existing
allocation path. The diagnostics log reports attempts, admissions,
fallbacks and admitted logical bytes under
`PC memory CPU-visible buffers allocated at creation (cumulative)`.
These are allocation counters, not PCIe traffic savings.

## Scope and validation

This is a partial PC memory backend. GPU-local candidates still use the
existing guarded NRMB early-allocation and residency paths. The executable
does not yet eliminate all guest RAM mirrors, Shadow::data, Page::mirror,
texture conversion, CPU access faults or real CPU readbacks. No whole-game
conversion to GPU-only resources or performance gain is implied.

The targeted D3D12 test uses synthetic committed upload/readback buffers,
checks that interior views resolve the same native home, performs actual
GPU copies in both directions, verifies the CPU pointer sees the result,
and checks that releasing the resource removes its canonical mapping:

```powershell
$env:VICTORY_PC_MEMORY='1'
$env:VICTORY_D3D12_WARP='1'
cargo test --release --locked -p victory-gpu --features diagnostics `
  pc_cpu_committed_buffers_use_one_native_ram_home -- --ignored --nocapture
```

Gameplay validation must still confirm admissions, rendering and streaming
on the user's adapter. Compare actual GPU transfer counters and native
frametimes under the same settings; zero admissions means this new path
was not used by that scene.
