# Build 229 — native source coverage, alias release and semantic descriptor binding

The source allocator now handles small GPU-writable RAGE buffers with
independent shared native sections. No UAV suballocation enters the
read-only slab. Existing explicit write publication remains necessary,
but a compatibility adapter must resolve the same physical native heap
instead of another mirror. Exact RAGE allocation callsite matching
remains unchanged.

The RAM release/publication engine now accepts all exact independently
mapped aliases of a managed physical page. It verifies the complete
current alias census and NOACCESS protections before releasing the
section, rolls back a partial OS unmap, and restores one shared section
at every original VA on actual demand. The same producer/CPU lease/fence
rules remain. The monolithic streaming pool still cannot use this
page-granular release path; it requires independent backing and a
texture-layout publication contract.

For registered local buffers and local loose memory windows, immutable
per-submission native uploads can replace permanent D3D12 staging
allocations. CPU baselines still exist for compatibility. Only the
previously qualified resource family can gain native storage authority
and sparse CPU baseline release. Windows are not considered exclusively
GPU-owned. A local VRAM allocation still follows existing budget
admission; no new unconditional VRAM reservation.

The verified mixed descriptor ring compares only tag/index/generation
for native view changes, not unrelated data or record tail bytes.
View creation, replacement and deletion remain visible. The stable
descriptor region and other heaps retain exact record comparison.
The ring change counter now counts semantic binding changes, not
arbitrary raw payload changes.

Explicit classic D3D12 UPLOAD/READBACK buffer creation can take the
existing native transfer path for the exact legal heap/state contract,
including calls outside the texture wrapper. Existing shape, alignment,
capacity and fallback checks remain.

Validation: compare real source allocations, Shadow count, native
baseline and GPU shared usage, released RAM, and submission/descriptor
times against build 228. CPU baseline bytes are not automatically
eliminated by removing permanent D3D12 staging. No claim is made that
the 3.88 GiB streaming pool is migrated or that a given FPS gain is
guaranteed. Windows compilation and runtime are not validated here.
