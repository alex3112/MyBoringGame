# Build 176 — native GPU planner and unrelated physical writers

## Build 175 evidence
In the late samples of launch(20261130-112921).log the resident routing
counter is zero. There are about 22–24 already native placed copies per
frame, about 4–5 ownership candidates and no accepted GPU-only ownership
copies. The ordinary card-steps planner still executes around 27 fills
per frame. These counters distinguish native copy commands from removing
their CPU mirrors. The logs do not establish which individual refusal
condition dominates.

Both card_steps and card_resident_fills have an unconditional early exit
when Line::physical_written is nonempty. Since build 169 the line includes
physical alias writes. Even an unrelated physical producer can disable
otherwise legal native promotion. Existing virtual-only holder checks
remain necessary.

## Change
Allow the existing planner to run when ALL projected physical-write
ranges are disjoint from ALL known submission accesses, including
refreshes, shader writes, copies/fills, texture ranges, placed copies,
host callbacks with explicit ranges, bottom-of-pipe writes and readbacks.
Include late-admitted alias spans. Refuse an empty projection, opaque
callback or any overlap. Keep the global refusal for VUM2 physical
experiment. No change to canonicalization, holder, private-memory proofs,
submission ordering, copy-back, or resource ownership itself.
No new GPU buffers, transfers or fences. The existing native prelude
continues to execute promoted copies/fills on GPU.

New default-on VICTORY_GPU_DISJOINT_PHYSICAL=1; 0 restores the old gate.
New GPU physical routing counter shows checks, conservative refusals,
overlaps/opaque refusals and disjoint submissions that reach the planner
(not accepted copies). Compare with GPU resident fill routing and
steps done on the card. The optimization is intentionally narrow:
physical dependencies themselves are not promoted. It may have zero
coverage if a submission touches a physical writer or a different
planner condition refuses it.

No Windows compilation or runtime test here. Same benchmark/settings
as 175; compare refresh and submission times, actual native copy
counts, FPS, and rendering correctness. The 34 ms refresh bottleneck
is not resolved by this patch alone.
