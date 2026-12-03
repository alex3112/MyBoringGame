# Build 221 — native buffer consumers

The build 220 sample had a valid native shared ring, mapping epoch 1, but zero direct root CBVs. The reported ring route flag also includes the global physical-alias-live predicate; it is not evidence that the ring itself acquired a new alias. A table CBV and a root CBV are different consumers.

- Resolve sized, padded persistent CBVs from the canonical NRMB ring home before Shadow lookup, only inside the verified constant region, with the original exclusivity and mapping guards. Capture the physical mapping ticket. At recording and heap sweep, check the actual retained D3D12 resource, not just the address. Recordings retain the owner. The root route still requires the conservative 64 KiB interval.
- Vertex/index reads of explicit native UPLOAD resources bind the persistent mapping directly, with range and index-format alignment validation and owner retention. No new promotion to Shadow for these consumers.
- Preserve deferred scratch CBV snapshots, unknown/borrowed storage, GPU writes, copy/readback and mapping fallback paths. Do not infer a GPU-exclusive DEFAULT family from a tag or UAV bit. Existing local producer/fence machinery is unchanged.
- Distinguish root CBV requests, native ring descriptor creation, omitted legacy heap sweep entries, native recording binds and direct IA binds in memory audit. These are counts, not measured PCIe savings.
- Range tests include small views at the constant-region boundary, crossing, empty, oversized and overflow cases.

Remaining: source allocation and release replacement for ordinary DEFAULT/UAV buffers, semantic CPU access/publication and streaming. Windows compilation and runtime validation are required. No claim of an FPS gain before measurement.
