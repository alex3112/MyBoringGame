# Build 240 — physical bank backing lifetime

Build 239 captured one source bank (4752 pages, 297 MiB) but its
monolithic SEC_RESERVE section could not be retired page by page.
Use independent managed 64 KiB sections at the exact same XMem source,
before PPNs escape. Both observed mode sizes are supported. The central
registry holds one bank generation with ordered member offsets; member
generations remain stable for all existing physical page, alias, local
GPU authority, mapping ticket and CPU restoration mechanisms. The last
member retires the bank. Prevent generic first-map backing substitution
from breaking this identity even on monolithic fallback.

The actual existing GPU-resident authority engine is used for release:
the page must have a proven native producer or admitted read lease,
completed fence, matching full aliases, independent placeholders,
and no outstanding CPU lease. The shared global release budget and
demand publication protocol are unchanged. Only then may the section
handle and its physical RAM be closed. An access restores the same
member identity and all guest views. There is no assumption of
permanent GPU-only residency, no per-asset rule, no new shadow copy.
The ordinary streaming/private source quotas are not spent by bank
members; a separate ceiling of 11360 independently owned sections
bounds this source. Actual live released bytes still share the global
release budget. The entire independent plan is rolled back on failure;
one reserved bank is the fallback before any guest PPN is published.

LaunchGame enables VICTORY_NRMB_TRANSIENT_RELEASE (0 preserves build
239's monolithic route). Bank census includes independent live capacity
and actual released/restored pages, separate from cumulative mapped
bytes. No FPS estimate or residency savings are claimed before capture.

Limitations: resource realization still uses the existing local GPU
buffer/tile engine and compatibility adapters. This change makes the
source RAM physically releasable; it does not yet allocate a single
native DEFAULT heap for all transient buffers/textures or remove
Shadow/VUM submission/descriptor routes. Textures with incompatible
native layouts, arbitrary shared GPU tile placement, resource occupant
versions and cross-queue alias barriers still need direct realization.
Windows compile and game validation required.
