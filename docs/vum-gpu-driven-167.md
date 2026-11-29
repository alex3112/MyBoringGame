# Build 167 — GPU-driven VUM phase 1

Extend the resident VUM, not a third memory backend.

- At submission preflight, the existing resident CARD_STEPS planner may
  promote buffer copies as well as native fills (stage 2 only). A protected
  primary source must have exact resident coverage, or the source must be
  ordinary private memory with a local backing; destination must be
  ordinary private, local, nonoverlapping memory. Existing dependency,
  holder, mapping, placed-copy and foreign-shadow checks remain. The
  prelude supplies actual Refresh/GpuWrite dependencies. Only taken steps
  skip the legacy CPU copy/fill and corresponding CPU range publication.
  GPU copy destinations may still need eager publication: this does not
  add residency for ordinary private destination pages.
- A texture readback requests only Back::range(), not every resident page.
  Actual CPU access is leased again by the texture landing path. Opaque
  callbacks and uncertain dependencies retain conservative fallbacks.
- The budget of protected existing GPU homes and new admissions can be
  tuned independently of the 64-page physical readback batch. Defaults
  remain unchanged for a controlled comparison. No extra VRAM snapshot
  is allocated per resident page.
- Existing compare shaders, CPU dirty tracking and SCATTER are unchanged.
  Full GPU page-table management, GPU compaction and async compute are
  future work.

## A/B launch (Windows cmd)

Keep the other current launch settings identical and apply these before
starting the executable:
```cmd
set "VICTORY_INPLACE=0"
set "VICTORY_VUM_PHYSICAL=0"
set "VICTORY_VUM_PHYSICAL_DEMAND=0"
set "VICTORY_VUM_DEMAND=0"
set "VICTORY_VUM_RESIDENT=1"
set "VICTORY_USAGE_PLACEMENT=1"
set "VICTORY_RELAY=2"
set "VICTORY_CARD_STEPS=2"
set "VICTORY_VUM_RESIDENT_MIB=64"
set "VICTORY_VUM_ADMIT_PAGES=64"
set "VICTORY_GPU_DRIVEN_VUM=1"
```
For the baseline set VICTORY_GPU_DRIVEN_VUM=0; keep budget/limits
unchanged. Only after comparing, try 128 or 256 MiB and 128 admissions.
Allowed ranges: 4–512 MiB and 1–256 pages. The resident mode is still
opt-in; hybrid routing defaults on only when that mode is active.

Compare native FPS in the same static prologue scene, actual relay bytes
and demand bytes, preparation/relay fence wait, GPU queue idle
("the card's clock"), "GPU-driven VUM", "GPU resident fill routing",
"VUM resident publication origins", and allocation admissions. Routed
bytes and texture scope are logical counts, not measured PCIe savings.

Runtime/Windows compile validation is required. Do not remove protection,
alias checks or global opaque fallback to force admission.
