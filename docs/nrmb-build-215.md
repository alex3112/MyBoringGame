# Build 215 — independent native DEFAULT display ownership

Source: RAGE-resource-creation.md (2026-12-03), section 5, committed
DEFAULT branch of 0x193DE10. This branch calls 0x3f8 with heap=DEFAULT
and heap_flags=8 without allocating RAGE texture storage or preparing
it on CPU in that branch. The build 212 trace contains four matching
display targets, two 3840x2160 and two 1920x1080, total Xbox footprint
84,541,440 bytes (80.625 MiB).

The exact supported display family (2D RGBA8, one mip/layer/sample,
RT+UAV, default heap, flags=8, no protected session/castable list)
now creates the native DEFAULT texture immediately in the existing
device interception before Memory::for_resource. No allocation of a
CPU mirror or zeroing by the compatibility allocator. The owner
reserves a logical address range without committing RAM. The native
COM resource and its address-shaped logical identity are not CPU
pointers. HostTexture retains the same owner across recorded lists,
descriptor references and existing fence retirement; there is no
second native texture created lazily. Identity consumers and actual
CPU storage consumers are distinguished. A reserved address is not
read as texels. Configured CPU texture-readback kinds are excluded.

The report has not qualified all guest GPU-address-to-CPU-pointer
conversions. An external Map or GetGPUVirtualAddress request therefore
conservatively commits the same reserved range and restores the
original zero-initialized compatibility RAM behavior for this owner;
it does NOT implement a correct synchronous readback of live GPU texels.
Such a promotion is logged and removes its footprint from the saved
RAM counter. A request for identity inside the port never commits it.
If reserve/native creation fails, use the previous creation path.
The ordinary created-at-address texture/buffer routes, externally
owned storage, other committed resources and CPU-readback textures
are unchanged. Existing transfer owners of build 214 remain active.

Memory audit adds ten counters including actual native display creation,
live uncommitted mirror bytes, committed compatibility bytes and
external pointer requests. These are guest footprint bytes, not
estimated DXGI savings or observed physical working-set savings.
VICTORY_NRMB_DIRECT_DEFAULT=0 independently disables the path.
No increase in FPS is claimed.

Next qualification needed for the majority family: correlate RAGE
creation caller/tag, initialization and ownership with consumer paths
for 0x193DE10 ordinary RT/DS/UAV and 0x6DC20. Identify all direct CPU
storage exposures (including +0x18 loads, 0x4FD2940/0x4FD2980 and
cached CPU views from 0x1FE2E30), distinguish identity from actual
load/store, and identify release/alias routes and last CPU use.
A raw address returned by the allocator is not proof of GPU-only use.
Do not migrate these families by simply treating placement bits as
a universal heap classification. Windows build and in-game validation
remain required.
