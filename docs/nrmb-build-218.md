# Build 218 — source-qualified streaming physical pool, sparse store

Basis: RAGE-streaming-ownership.md, rage-streaming-ownership.h and
streaming-interceptions.csv, 2026-12-03. 0x1E6C110 is the global pool
owner, not an individual borrowed texture. Exact XMem callsites
0x1E6C22D / 0x1E6C295, attributes 0x380, 63632 x 64 KiB = 3977 MiB
from build 217. No hardcoded virtual base. The retail image hash and
decoded CALL return PCs qualify both source operations. A real Windows
SEC_RESERVE / placeholder / alias / zero-fill probe gates admission.

The historic initial complete mapping commits all 3977 MiB at once.
This build selects a single section at the physical allocation source
before publishing page IDs, and maps its complete third store view
without committing every page. Guest PPNs, CPU/GPU alias mappings,
buddy/slabs, IO pins/status and release protocol are unchanged.
Ordinary alias maps and DirectStorage destinations commit their actual
pages before access, with single-count accounting. The selected owner
cannot be replaced by the historical first-map per-page section split. Raw read/write
faults in the verified store are served only for reserved MEM_MAPPED
pages, at 64 KiB granularity. Guest VirtualQuery preserves the logical
mapping view; explicit protect/commit materializes affected pages.
Fault-route invalidation precedes unmapping; surviving pieces on
partial unmap return to ordinary eager mapping. No bytes are discarded.
The old path remains on unknown source, OS probe failure or Wine.

This is an actual removal of eager physical RAM commitment at the
pool source, **not** release of populated texture mirrors. Once a page
has been committed it stays committed under the existing section
lifetime. No new GPU-only admission, no texture-layout reconstruction,
no DirectStorage-to-native-texture upload and no claim of reduced
refresh cost. The report does not establish a safe complete CPU/raw
padding restoration contract, and the existing VUM release path is
limited to independent buffer pages without multiple aliases. The
next stage must implement native storage/IO destination and exact
restore before releasing live texture pages. Do not treat 3977 MiB
capacity as guaranteed resident RAM savings.

13 audit columns report source selection, sparse store extent, actual
first materialization, faults, explicit materialization, fallbacks and
remaining uncommitted extent. The last is avoided initial commit,
not working set or VRAM. Defaults: VICTORY_NRMB_STREAM_POOL=1;
VICTORY_NRMB_RESOURCE_CONTRACTS=0 to avoid build 217 trace overhead;
the trace remains opt-in via its existing path variable.
No Windows compilation or in-game validation was performed here.
Validate startup, first full store mapping, actual remaining uncommitted
bytes, map/IO faults, streaming and shutdown against build 217.
