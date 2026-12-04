# Build 230 — source-owned streaming pool

The exact RAGE streaming physical allocation now creates independent 64 KiB
releasable sections for the first 1024 MiB by default, and 32 MiB sections
for the remaining logical pool. All physical page IDs and guest store
addresses remain unchanged. No GPU-only placement is inferred from this
allocation shape. The existing verified RAGE source and mapping callsites
still gate admission. Set VICTORY_NRMB_STREAM_MANAGED_MIB=0 to restore the
single sparse section; up to 3977 MiB may be selected explicitly.

The sparse store registry tracks individual views. Remaps invalidate only
intersecting runs; the fault handler distinguishes never-committed pages
from released pages owned by the GPU. The existing fenced NRMB producer/
read lease engine can release independent managed pages even with multiple
exact aliases (build 229). CPU publication restores the same logical page
and every alias. The actual released/restored streaming bytes are counted
separately. DirectStorage uses the registry-owned hidden view under its
physical CPU lease rather than creating a permanent second view. The
section and hidden-view registries use indexed lookups rather than linear
scans. A failed pool creation falls back before publishing page IDs.

Limitations: this is a source/backing migration, not full texture ownership.
The existing texture layout conversion and CPU contract still require
compatibility data; only qualified native buffer owners can release these
pages today. The first 1 GiB is prepared, not automatically saved. The
additional Windows mapping/handle overhead and DirectStorage multi-section
fallback can increase loading cost. Existing release caps and native
ownership proofs remain in force. No Windows build or game test was run.
