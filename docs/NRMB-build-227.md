# Build 227 — source buffer allocator and native residency migration

This build replaces the 64 KiB minimum of the exact RAGE source allocator
for shared/read-mostly buffers with native 1 MiB slabs. Every allocation
has its own logical bounds, 256-byte alignment and native resource offset.
A freed range is not recycled while the slab is live. Last logical free
retires the section through the existing mapping/COM lifetime protocol.
Unsupported source contracts and UAV buffers below one page remain on
the old allocation path. No second per-resource shadow is needed for
directly bound shared read-only resources. A compatibility adapter can
still reference the exact same native section for unsupported consumers.

The local source allocator accepts up to 128 MiB per exact owned buffer,
and reserves independent sections only when the complete request fits
the live source-page budget. Registered aligned external DEFAULT buffers
with partial tails can use native local storage; partial pages cannot
gain resident authority. The old hardcoded guest-address whitelist is
removed from LaunchGame.cmd; the source, explicit device resource bounds,
physical identity, guard and fence checks remain. Budgets are configurable
and higher than the pilots, not evidence that bytes have been saved.

Resident publication is now indexed by actual producer intervals.
Only intersecting resident pages of the declared owner receive the
submission fence, and a separate set contains newly admitted read leases.
A full resident-page sweep is no longer part of every NRMB send.
Legacy non-NRMB mode retains its old search.

Cold read leases on managed independent sections can now release the
guest physical section after 120 frames, a completed fence, a discarded
private baseline, an exclusive alias proof and the existing lease
checks. A subsequent actual CPU publication copies back the native
page before restoring the original guest VA. Read leases that have not
released guest RAM still revoke without a readback. GPU writes promote
a read lease to a producer as before.

Benchmark: source-owned live logical bytes and slab live capacity;
actual shared-resource bindings and legacy promotions; local native
storage and baseline bytes; released/restored read pages; submission
time, legacy refreshes, RAM/private commit and DXGI memory. The slab
does not recycle ranges until all its live allocations retire, so
fragmentation must be measured, not inferred from logical bytes.
The 3.88 GiB streaming store and texture inverse-layout/CPU contracts
are not migrated by this build. Neither full GPU-local coherence
removal nor 30 FPS is claimed. Windows compilation and gameplay are
not validated in the connector environment.
