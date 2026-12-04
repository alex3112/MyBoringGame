# Build 239 — generic source contracts and transient physical bank

The source of the deferred-resource bank is the verified retail image's
5EB2780 allocation (flags 280h, PPN array at RVA 75EAEE0, 0x1290 or
0x2c60 pages). Register its single physical section and generation in the
existing NRMB registry before publishing PPNs. XMem retains its existing
mapping, alias, ownership and teardown rules; RAGE's plan is unmodified.
This is a CPU-visible reserved section, not a DEFAULT heap. No RAM is
released by the new bank route. Do not equate virtual reservation sums,
Shadow IDs, or disjoint logical lifetimes with physical residency/fences.
If source qualification or section creation fails, use existing policy.

The executable shared-UAV route now accepts any already-admitted,
dedicated, source-owned shared buffer with the structural writable
contract (usage bit 0x80, bit 0x10 clear, placement 0). The previous
64/96-byte pilot remains an optional subset; no new family whitelist.
No changes to the allocator's size/placement policy, no borrowed
storage, no slabs for these writable allocations, no UAV counters,
no descriptor widening. Exact owner, generation, bounds, raw twin and
native COM identity are required, and existing recording/fence and
publication paths retain the shared backing. Unknown layouts use the
existing compatibility adapter. Picked-write diagnostics still exclude
this path. This is shared RAM, not exclusive local VRAM.

LaunchGame enables VICTORY_NRMB_TRANSIENT_BANK and
VICTORY_NRMB_SHARED_UAV; each can be set to 0 independently. The source
image hash gate remains mandatory. Audit reports physical bank live
capacity separately from mapped bytes (which count aliases and repeated
mappings), and shared UAV allocations, bindings, promotions, accesses
and write ranges. Neither counter implies traffic saved or FPS gains.

Remaining: native DEFAULT/reserved resource realization of deferred
buffers and textures on physical bank pages; noncontiguous tile
mappings, native format/footprint compatibility, occupant versions,
CPU leases, actual GPU alias barriers and cross-queue retirement.
This build does not assert admission of the entire bank without RAM or
remove the legacy Shadow/VUM paths for unported resources. Windows
compilation and game validation are required.
