# Build 226 — native root read consumers and explicit UPLOAD SRVs

Remove the compatibility adapter at the consumer, before Shadow::find.
Root CBV/SRV reads can resolve a source-owned native shared or explicit
UPLOAD allocation by its logical extent. The ring path uses the existing
registered buffer extent and the existing exclusive canonical mapping
proof; it never broadens an unknown root view to the ring capacity.
The previous full 64 KiB root CBV path remains. Unaligned CBVs, biased
SRVs and unknown mappings still follow the old path.

Unbiased root SRV tables bind a raw descriptor of the real native resource,
reuse its dynamic slot within the list, and hold the owner using the
existing native list retention mechanism. The native slot cache is separate
from legacy root slots and cleared when dynamic ranges are returned.

Explicit UPLOAD buffer SRVs use the same validated primary/raw-twin layout
as the shared ring. Read preparation checks the actual retained COM
resource, and retains the native allocation rather than requesting refresh.
READBACK, UAV, unsupported layouts and promoted transfers stay on the
existing path. No new resource-admission rule or VUM-wide skip is added.

New cumulative counters: bounded root CBV, root SRV direct, root SRV table
direct, native UPLOAD SRV descriptor creation. Compare actual legacy
refresh work, adapter promotions, timings and memory on the same scene.
The current legacy GPU-local mixed-authority producer/merge machinery
is not removed by this patch. Windows compilation and gameplay not yet
validated in this environment. No FPS improvement is claimed.
