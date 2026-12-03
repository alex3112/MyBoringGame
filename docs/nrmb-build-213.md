# Build 213 — source-correlated native substitution

The build 212 runtime trial exercised both RAGE hooks. The source ledger now
tracks successful allocation returns by unique call ID and exact normalized
extent; a free request invalidates the association before the original free.
Repeated live starts are ambiguous. This is diagnostic provenance, not the
physical Home Table or proof of CPU/GPU exclusivity. Exact externally mapped
DEFAULT buffer creations capture that provenance in their registration;
subsequent native storage creation is counted only if the source ID remains
current. Unknown, aliased or mismatched extents are not inferred from VA.

Selector 1 is the first source-correlated eager binding candidate within the
existing native family. Small buffers still need full aligned pages, the
existing local-storage path, live cap, ordinary DXGI admission and alias
checks. There is no new GPU-only classification or allocator replacement.
The original RAGE allocation and free contracts, including ring references
and failure handling, remain intact. Resource creation and guard-managed
native storage remain distinct from allocator storage.

The existing allocation-local submitted authority proof now skips the
legacy update, stale-under-writes and merge-under-writes entry paths for
complete positive ranges (after canonical alias handling). In particular
the pending-write journal and CPU version/merge queries are not entered
for such ranges. The same allocation-local proof was already used by the
build 211 recording and clean-read paths. Mixed and foreign ranges, CPU
revocations and missing proof retain the old paths. Nothing disables the
global VUM or the guard/fence and CPU publication machinery. Set
VICTORY_NRMB_SUBSTITUTE=0 to retain the build 212 entry paths and lazy
small-resource policy; keep other settings fixed for comparison.

The default launcher now selects summary RAGE mode (no detailed event
file and no per-event writer lock) and disables verbose resource
provenance logging. The original full trace can be enabled using
VICTORY_NRMB_RAGE_AUDIT=<path> and VICTORY_NRMB_PROVENANCE=1.
The memory audit adds source/creation counters and separate update,
stale-check and merge bypass counters, with exact requested bytes
covered by each skipped operation (not necessarily copied bytes).
Counters are cumulative and may overlap; never add them as saved PCIe
traffic or physical RAM. Default launcher enables the existing native
family options if unset, matching the intended build 211/212 test mode.

Compare the same prologue scene using launch.log and memory_audit.csv.
Check actual bypass counts and frame time as well as native storage,
readback, and CPU publication counters. If the counters do not move,
this change is not an established performance win. Windows build and
real-game verification remain required. Texture families and unknown
CPU-access contracts are not migrated by this build.
