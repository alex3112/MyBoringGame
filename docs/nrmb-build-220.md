# Build 220 — operational RAGE source contracts and native ownership

The architectural target is a single NRMB allocation authority for guest resources, not NRMB layered on VUM and Shadow. Historical managers remain compatibility clients during replacement.

- The verified RAGE creation hooks (193DE10 and 6DC20, with existing checked callsite fallback) run independently of optional detailed CSV tracing. LaunchGame enables them. A scoped nested thread-local creation contract carries the source object, generation and route into D3D12 creation. The original routines still execute; unknown, external and ordinary DEFAULT allocations are not assumed GPU-exclusive.
- Explicit UPLOAD/READBACK ownership now lives in the canonical NRMB registry rather than an independent table. Promotion and destruction are serialized without invoking Shadow under the registry mutex.
- The classic committed resource API can admit a native transfer allocation when the source explicitly declares the matching heap and initial state; the existing enhanced committed route remains supported. Full descriptor validation remains mandatory.
- Native UPLOAD CBVs can bind their actual persistent D3D12 resource directly. The heap sweep does not repeatedly queue a confirmed native CBV as an unresolved Shadow. Recorded lists retain the owner. Deferred table snapshots remain unchanged, because live binding is not equivalent to snapshot semantics.
- Four audit counters distinguish source-hook creations, explicit transfer contracts and successful native allocations reached in those scopes.

Remaining: general native buffer/texture ownership, RAGE allocation and free replacement, access/publication hooks, streaming physical lifetime, and complete elimination of Shadow/VUM/legacy consumers. No blanket GPU-only inference from a missing CPU access. No change to streaming commitment policy in this build. Windows compilation and runtime validation required.
