# Build 238 — real source-owned One Home pilot for water arguments

The objective remains complete replacement of Shadows and VUM by NRMB.
The build 237 capture has 8 tiny argument objects (96/64 bytes) sharing
one legacy RAM page. 15 indirects were translated and their host fences
completed. CPU payload closure remains incomplete (only 5 active water
frames captured). The consolidated NRMB admission matrix has no proven
GPU-exclusive DEFAULT admission for water.

This build deliberately chooses **one shared native physical home** as a
first executable substitution for the small argument buffers, rather
than guessing that the CPU will never dereference them. This is system
RAM visible to D3D12 through an imported section, not local VRAM.
No separate CPU mirror or staging buffer is created for the normal path.

- Scope the verified RAGE constructor 1D952B0 by the 4 known instances.
- At 6DC20, accept only the two exact argument shapes (24 or 16 DWORDs,
  usage 0x90, selector 1, placement 0, no initial data or supplied storage);
  additionally require the existing exact allocator request and validated
  RAGE storage callsite. All other allocations use existing policy.
- Replace the original allocation via nrmb_owned with a dedicated shared
  D3D12 UAV-capable resource and CPU mapping of the same physical bytes.
  No shared slab with unrelated allocations. 8*64 KiB maximum dedicated
  extent if all 8 are admitted; logical payload 640 bytes. Driver refusal
  leaves the original allocation untouched.
- The device creation recognizes that exact source owner, so no
  Shadow registration is performed on that route. SRV and indirect reads
  use existing native shared bindings. Direct UAV descriptor creation and
  binding validate view bounds, layout, raw twin, current generation and
  the actual host COM buffer. No implicit widened range. No UAV counters.
- Retain mapping tickets and owners in the command recording until
  existing completion/fence machinery retires it. Declare direct shared
  writes by exact view range; reuse mapped-write range accounting, with
  visibility publication by original mapping identity after the fence.
  Preserve existing UAV barriers and indirect clamping.
- Unsupported consumers still request an explicit zero-copy compatibility
  adapter through nrmb_owned::promote; no second physical backing. Count
  such promotions separately. Disable pilot under picked-write diagnostic
  mode because that route still relies on the legacy view scan.
- Source free uses the existing native section retirement path. The
  imported heap and visibility primitive still live in vum.rs; therefore
  this does NOT delete the VUM module or its remaining dependencies.
  Full DEFAULT local placement and CPU materialization on demand remain
  separate work. Unknown CPU synchronization, alias paths, dynamic
  indexing and reconstruction require runtime validation.
- VICTORY_NRMB_WATER_SHARED=1 explicitly enables this experimental pilot
  when source hooks and the existing NRMB source allocator are enabled.
  The default is off until the runtime validation closes the remaining gaps.
  No change to generic usage 0x10 exclusion or other family placement.

New audit columns: nrmb_water_one_home_created_cumulative, live,
logical_bytes_live, device_bindings_cumulative,
compat_promotions_cumulative, uav_descriptors_cumulative,
uav_accesses_cumulative, write_ranges_cumulative. A fully successful
pilot has actual source allocations/device bindings/direct accesses,
nonzero native indirect counts in the existing counters and zero
compatibility promotions for its argument buffers. Zero promotions alone
are not proof that every consumer or alias route has been covered.
Unexpected same-list CPU copies of GPU-produced data still need validation.
No FPS target can
be inferred from 640 logical bytes. No Windows build/test executed here.
