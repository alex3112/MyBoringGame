# Build 243 — allocation-owned NRMB coherence and shared lifecycle

Measured 241/242 regressed descriptor CPU time. Remove their per-slot
binding records, sparse record directory, dependency caches and arc-swap
dependency. The 240 descriptor mechanism remains for lifetime safety,
with exact native root UAV and fixed UPLOAD-to-READBACK routes retained
from 241, plus non-ring mapping validation at send.

Qualified DEFAULT native allocations now own the actual CPU fallback
Home (baseline, dirty state, upload history and publication proofs),
producer marker, merge hash state and coherence epoch. Shadow borrows
that Home; it does not allocate or retain a separate one. Allocation
retirement rather than adapter destruction accounts for the native
buffer. Each authority-bit transition advances the owner epoch; an
in-progress transition is not a valid positive read proof. Fully proven
native producers bypass the global page partition, and mixed merge
planning excludes same-owner spans directly from the native allocation.
Foreign or unproven CPU gaps retain the existing safe lease protocol.

The existing resident page / guarded CPU publication engine is now
owned by nrmb_residency, not VUM. Native callers use its actual entry
points; VUM's demand compatibility alias forwards to the same engine.
The shared physical section allocator, free and publication operations
are likewise moved to nrmb_shared; RAGE-owned allocations no longer
invoke VUM allocation/free. Legacy VUM users share the same primitives.
There is no second resident registry. The ring and RAGE shared allocation
lookup caches retain weak, exact allocation identities, not per-slot
bindings. A dead source or mismatched generation cannot satisfy a cache
hit. Ring proof is never used for non-ring recordings.

The admitted DEFAULT resources still use Shadow compatibility adapters
for CPU journal gaps, unresolved aliases and fallback transfers; the
legacy texture conversion/upload pipeline remains. This is not complete
elimination of all Shadow/VUM behavior. Moving a module alone is not
counted as a performance improvement. The operational owner state and
direct routing changes are the actual substitutions. No GPU-exclusive
assumption is inferred from RAGE usage flags. Compile and runtime tests
remain required.
