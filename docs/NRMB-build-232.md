# Build 232 — native stream texture residence and direct-queue admission

Build 231 admitted only 11 textures; all 155 released pages were restored.
The new metadata query distinguishes logical residency from committed RAM
and never reads back or replays released source pages. Texture census,
residency inspection, and allocation selection use this query. Actual CPU
reads retain the existing publication/lease path.

CopyMemoryToMemoryX carries explicit source and destination ranges through
the deferred callback instead of draining every resident page. Unknown
callbacks retain the conservative fallback. Restoration counters distinguish
all thirteen publication routes.

RAGE creation intent is retained with the resource until its delayed
native texture creation. Explicit CPU transfer contracts are excluded;
ordinary resources still need exact immutable archive provenance and
complete physical page equality, not just a creation flag.

Both upload-ahead and normal graphics-queue uploads can establish native
ownership. The latter records only actual encoded texture copies, snapshots
a detile proof at submission, and processes it after the signalled fence
has completed. Stale epochs and expired staging/copy identities are refused.
The queue is bounded and does not keep a second permanent staging reference.
A candidate conversion uses a temporary immutable snapshot so the proof
hashes the bytes actually detiled.

An ordinary partial native mip chain and a reserved tiled texture with a
complete contiguous resident mip suffix may qualify. For reserved textures
all named mip levels must have native tiles, and the same logical residency
and mip judgement must remain current. A new mip arrival or changed mapping
falls back to the existing upload path. This is not arbitrary independent
per-mip ownership: disjoint mip groups, GPU-written/dynamic textures, and
incomplete or ambiguous physical pages retain compatibility paths.

The independently managed streaming portion remains 1024 MiB. Expanding it
before demonstrating sustained release would add mappings without evidence
of savings. The current RAM release budget and 16 MiB conversion bound remain.
No Windows build or gameplay test was performed.
