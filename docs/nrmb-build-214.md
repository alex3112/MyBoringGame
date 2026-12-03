# Build 214 — native committed transfer owners

First independent backing, based on the RAGE resource-creation report
(2026-12-03, 0x193DE10 transfer branch). The device's existing 0x3f8
CreateCommittedResource3 interception already receives the translated
heap kind, exact resource description and heap flags. No new guessed
inline-hook prologue or ABI is required for this restricted branch.

A plain committed UPLOAD/READBACK buffer with zero heap flags and no
resource flags is created in the corresponding real D3D12 heap before
the compatibility allocator is consulted. Its persistent mapping is the
CPU storage and guest logical address, as in the original guest contract
for CPU-visible storage. Native GPU address is separate. No Shadow,
VUM backing or separate RAM allocation is made at creation.

Normal compatible buffer-to-texture and texture-to-buffer copies use
the same native resource directly. Offset, pitch and bounds are checked.
Direct readbacks stay in the existing submission/fence range accounting
but no CPU copy from a second readback buffer occurs at landing.
Incompatible pitches use the old temporary staging/repack, not a second
permanent allocation. Mixed buffer copies and synthetic CPU query writes
retain their old execution path, keeping the native mapping alive.
Unexpected legacy GPU bindings explicitly promote that exact mapping to
compatibility registration, retain its owner and turn off subsequent
direct texture transfers for it. No assumption of shader-compatible
UPLOAD UAV or READBACK SRV. Resource destruction removes the registration;
recorded lists and fallback Shadows retain the mapping through use.

The native table is independent of the historical Home/Shadow table.
Creation failures or incompatible mapping alignment fall back before
publication. A native mapping is not a GPU VA cast to a CPU pointer.

No DEFAULT textures or ordinary externally allocated buffers are migrated
by this build. The committed DEFAULT display branch does not allocate RAGE
CPU storage, but the port still uses CPU-shaped texture identities,
texback/alias consumers and Map; their replacement requires a coherent
logical-identity and actual CPU-exposure path, not an inaccessible token.
Do not infer GPU exclusivity from flags or missing Map calls. The build
212 provenance trace has only 17 committed transfer buffers among 31
committed creations, so this is a first end-to-end migration, not a claim
of a material frame-time gain or global VUM removal.

VICTORY_NRMB_DIRECT_TRANSFER=0 disables this path independently for A/B.
New memory audit columns count actual admission, live mapped native
capacity, compatibility promotions, direct texture transfers and copy
fallbacks. A successful allocation alone is not evidence that the hot
copy path used it. Compare same scene and check these counters.
Windows compilation and real-game tests remain required.
