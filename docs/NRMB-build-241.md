# Build 241 — native descriptor ownership and transfer consumers

Replaces per-recording re-resolution of already-native shared/RING/UPLOAD
descriptors with a creation-time access record. The same record is carried
from actual host descriptor creation into persistent heap slots, dynamic
slots and per-recording CPU descriptor copies. It names the D3D12 owner,
logical range, mapping ticket, access direction and source lifetime.

Persistent descriptors leave the historical buffer refresh sweep. Their
reverse index tracks object view key, section generation, logical source
allocation (including frees inside a still-live slab), or transfer ID.
Transfer promotion/detach invalidates old descriptors. Dynamic entries
are removed before slot reuse. Object-bound native DEFAULT descriptors
retain their actual storage identity and exact range, including the
CPU-only template cache and shader-visible table cache. Their existing
native read-ticket/producer engine still handles CPU gaps: these slots
are not incorrectly removed from the buffer refresh sweep. The weak
compatibility adapter is not an allocation owner. CBV lifetime tracking
is independent of stride/sweep membership. The CPU descriptor cache refuses stale
native captures. Native access consumers no longer reconstruct typed/raw
view layouts or search the guest allocation registry to identify the
already-bound D3D12 owner; they retain the captured owner and validate
the original mapping/lifetime. GPU writes use the existing completion
publication protocol. Direct root UAVs use the same source-owned exact
range and bypass Shadow. Fixed-state UPLOAD-to-READBACK buffer copies
are recorded directly and publish the existing destination after fences.

This is a functional replacement of native shared/transfer descriptor
consumption, not yet a replacement of all DEFAULT buffer/texture
coherence. Unclassified DEFAULT resources still require the existing
CPU/GPU coherence and texture-layout conversion engines. No unsafe
exclusive-GPU assumption is made from RAGE usage bits alone. The Windows
build and runtime require validation. No FPS estimate is claimed.
