# Build 231 — immutable streamed texture source ownership

DirectStorage now retains immutable source recipes (file lifetime, byte offset,
compression type, output offset and complete-page BLAKE3 digest), not decoded
payloads. Raw file, zlib, BCPack and combined requests are supported. Only full
64 KiB managed streaming pages receive recipes. Memory-source requests and
incomplete pages remain on compatibility paths.

The completed ahead upload is the ownership boundary. Its complete detile
records the digest of the bytes actually uploaded. After a successful GPU
fence, the admission transaction checks every physical section identity,
complete alias list, current page digest, texture digest, guard and active CPU
lease. The existing physical placeholder backend frees each qualified RAM
section. No new Shadow, GPU buffer or persistent CPU mirror is created.

A texture-wide proof permits bypassing ordinary staging allocation and refresh.
All known foreign buffer/copy, mapping, physical CPU access and guard-fault
routes revoke the proof and regenerate the original Xbox bytes using the exact
file/decode recipe; replay data is temporary. Page digests are revalidated
before publication. The existing texture eviction path can discard the native
texture because the immutable source can be replayed for a new upload.

This first route deliberately uses immutable archive reconstruction instead of
a texture readback: it reconstructs the complete Xbox page, including padding.
GPU-written or partially resident tiled textures, incomplete mip coverage,
non-replayable/mutable source pages and ambiguous aliases remain unchanged.
The readback/retiling path for GPU-written textures is not implemented here.

Limits: source/destination requests <=16 MiB; only the 1 GiB independently
managed part of build 230 is eligible; existing release budget applies. Source
records do not count as savings. Check the live released byte counter, replay
count, native owner and bypass counters and RAM/FPS, not candidate count.
VICTORY_NRMB_STREAM_TEXTURES=0 disables this new route.
No Windows compile or runtime test was run.
