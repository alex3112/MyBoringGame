# Build 174 — GPU expansion of compact changed ranges

## Evidence from build 173

The stable tail of launch(20261130-104659).log shows about 65 ms/frame
with the card idle behind the submission thread and about 34–35% card
busy by the queue clock proxy. It also shows GPU compare already active
(roughly 13k pieces checked on the card per frame). The 9 GB/frame
checked by CPU write trackers are logical ranges, not GPU-ready bytes:
uploading those merely to compare them would defeat the goal. Windows
write-watch/guard faults and D3D12 object creation cannot be moved wholesale
to compute shaders.

The existing send::take expands short dirty runs to per-word (offset,
value) pairs on CPU; around 6k–44k words/frame in late active samples,
with 2.6–2.9 ms/frame for the **whole** submission-owned upload capture
(including large memcpy). This is a bounded first GPU-driven change,
not the principal 34–36 ms refresh bottleneck. The saved wall time may
be small or negative if new dispatch groups cost more than the CPU work
removed.

## Implementation

- A new compute shader expands compact run headers and immutable contiguous
  word data on GPU; for the small runs that are cheaper as individual
  pairs the original lanes remain. One dispatch per destination except
  the existing D3D12 group-count split.
- Each compact run is aligned, 16–256 bytes; a 12-byte header specifies
  destination byte offset, data byte offset and count. The 64 threads
  each store one word. Raw bytes come from the same submission-owned
  staging allocation, never the live title RAM or a later submission.
- Choose packing only if the total per-destination aligned upload
  footprint is strictly smaller than the old pair layout. No new
  buffer, fence, readback or synchronization. Preserve existing
  copy/UAV/SRV transitions and long or unaligned copy commands.
- The legacy shader remains the fallback if compilation/creation fails;
  VICTORY_GPU_PACKED_SCATTER=0 selects it explicitly. New path default on.
- Existing GPU comparison, demand residency, alias canonicalization
  and CPU dirty detection semantics are unchanged.
- The existing send statistics continue counting copy commands and
  scatter words. New "GPU packed scatter per frame" line reports
  compact ranges, words expanded on GPU, aligned upload layout bytes
  saved (not necessarily physical PCIe or allocator savings).
- Tests check the compact eligibility and alignment arithmetic. Windows
  compilation, shader creation and runtime testing not performed here.

## Test

Keep the same build 173 configuration and benchmark. Verify the pipeline
active message and nonzero compact words; compare the old/new upload
capture time, queue idle time, native FPS and rendering correctness.
A/B with VICTORY_GPU_PACKED_SCATTER=0 if needed. If coverage is low,
prioritize a larger native-GPU data path, not increasing the upload
volume or repeating CPU-only tuning. In particular inspect foreign
native backing transfers and texture detiling of already-accessible
GPU data; the current change does not solve the overall memory wall.
