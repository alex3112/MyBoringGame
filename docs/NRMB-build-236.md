# NRMB build 236 — DEFAULT ownership boundary and water pilot

Sources: RAGE-water-GPU-contracts.md, rage-water-contracts.h, water-admission.csv,
and the validated family ABI in rage-buffer-contracts.h. The user supplied
Codex's subsequent correction: 248CA90 and 248CBE0 use standard Dispatch
(type 2, stride 12, max 1, no separate count buffer for the two water calls).
248CD20 uses Xbox type 0x69; its unresolved semantics are not an admission
blocker for the two water calls. No change to unrelated signature translation.

## Implemented

- Exact non-alias DEFAULT resource bindings hold a NativeBufferView with the
  canonical NativeGpuStorage allocation identity, native offset and logical
  extent. The resource has a weak link to the existing compatibility adapter;
  the registered legacy entry still holds the adapter until device Drop.
  Containing/aliased/manual legacy bindings retain the old strong reference.
  No new D3D allocation or duplicate staging is introduced by this split.
- The source hook installer can identify the four documented water families
  at 1D952B0, using the validated Win64 constructor ABI and exact RVA/policy/
  count/variant checks. Post-constructor snapshots identify member objects;
  successful 6DC20 realization revalidates the family slot. Device Drop
  invalidates the device identity. Unknown or ambiguous identities are not
  promoted. Reverse lookups reject ambiguous object and device identities;
  a monotone negative filter avoids a registry lock for unrelated resources.
  The existing executable hash gate is BLAKE3, not the SHA256 in
  the research report; the hook retains the decoder/unwind refusal rules.
- Indirect observations check raw signature type 2, stride 12, count 1,
  null count buffer and the documented object-relative offsets (32/0),
  including the conditional modular 32-bit cookie addition.
- Optional bounded capture of type-2 enhanced buffer barrier records:
  VICTORY_NRMB_WATER_BARRIERS=1. THIN snapshots the 40-byte records
  before the original arrays expire, preserving numeric resource identity,
  candidate generation, sync/access and full offset/size. Same-state
  UAV ordering is retained. The existing conservative global UAV barrier
  and translation behaviour are unchanged. This is not a completion fence.
- All new counters are in memory_audit.csv; bounded sample messages use
  the existing launch log. No additional reference file is required.
  VICTORY_NRMB_WATER=0 disables the optional source hook; source hooks
  must already be enabled. Barrier capture is opt-in to avoid adding
  per-call OS reads to normal performance runs.

## Admission still refused

No water resource is switched to GPU-exclusive DEFAULT by this build.
The current adapter/CPU fallback, publication and synchronization remain
required. 1D952B0 membership, a UAV binding, or a zero Map count is not
proof that RAM can be removed. Need runtime shader-to-object joins,
initialization of all consumed bytes, CPU alias closure and queue/fence
lifetimes. Do not treat 0x69 as a water blocker, or change its unrelated
translation on this evidence. No unvalidated destructor ABI is hooked;
device drops are observations, not proof of final GPU completion.
Candidate observations do not confer physical ownership or retire RAM.

The view split is a prerequisite, not the final direct DEFAULT backend.
No Windows build or game test was performed by the authoring environment.
