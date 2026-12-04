# Build 224 — source-owned allocator

The RAGE allocation hook now has an actual replacement path, not just
provenance instrumentation. Admission requires the checked raw size,
rounded buffer width, selector, placement flags and 16-byte alignment
from an owned create_buffer scope, and the original direct CALL from the
verified creator's unwind extent. Unrecognized or refused allocations
use the original allocator. Source free recognizes its own allocations
and does not call the title free routine.

* Small read-mostly and transfer-style owned buffers use a low-address
  section imported as one D3D12 shared heap. There is no second GPU
  allocation or shadow copy. Resource creation, SRV/CBV and IA bindings
  resolve this owner directly. Unsupported consumers can lazily request
  a compatibility adapter for the exact same physical allocation.
* Larger and UAV-capable owned buffers get independent 64 KiB
  source sections and stable guest addresses, allowing the existing
  native local producer, fault and release-on-send protocol to establish
  VRAM authority. Placement is not inferred to prove GPU exclusivity.
  Local resources still use the existing DEFAULT creation/Shadow
  coherence adapter, and may fall back on allocation or admission
  failure. This does not claim an independent GPU-local backend.
* Both paths honor the original creator's initialization, ownership bit
  and destruction order. The direct shared path keeps its COM owner
  through recording. Source-local free restores live guarded pages
  before closing sections; it can still incur legacy publication.

Scope: owned, non-extended buffer contracts, >=64 KiB, shared up to 64 MiB
and local up to 16 MiB, subject to physical and driver budgets. No texture
or externally borrowed storage substitution. The size/class policy is
provisional, not proof of actual dynamic/static usage. A small or
unknown allocation continues to use the original allocator. Existing
direct ring consumer counters now also include resolved source-shared
bindings. The new counters separately report actual source allocations,
live bytes, frees, direct resource bindings and adapter creation.

Set VICTORY_NRMB_SOURCE_ALLOCATOR=0 to disable the new source allocator.
No performance, device correctness, or Windows compilation is asserted
before validation. Full replacement of local coherence and the global
legacy descriptor/refresh/relay paths is not finished.
