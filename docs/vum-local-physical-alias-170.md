# Build 170 — local physical alias correctness

Build 169 ran with 62 live alias views before a title-side null write
(0xc0000005, game image +0x23cf683). No alias-remap fail or explicit
D3D12 device removal was recorded. The causal instruction is not known.

Fixes:
- Alias views report their actual local backing class. Pending-write,
  stale-write and merge operations use the canonical Shadow and clipped
  canonical address range. Deferred writes remain canonical as in 169.
- Native descriptor bounds are the biased end of the proved alias slice,
  not the parent resource width. Descriptors whose logical range or
  alignment is incompatible fall back to the existing exact copy path.
  Preserve the selected home offset in SRV creation. Refuse ambiguous
  overlapping bindings of one resource to different byte offsets.
- A legacy exact/foreign copy can still share physical bytes with a
  canonical allocation. Project outstanding writer ranges by physical
  identity; before the submission preflight and native copy planner,
  settle flights if a different owner or CPU operation needs those
  bytes. Same-owner refresh/write does not trigger this new wait.
  Include in-landing writers and texture publications. Do not opt alias
  operands into the private-memory placed ownership/direct constant path.
- Log exact descriptor fallback, foreign alias settles, ambiguous
  bindings refused. The alias pilot remains opt-in, with the original
  remap failure guard and bounds.

Keep the build 169 launch settings, especially
VICTORY_VUM_PHYSICAL_ALIAS=1. A/B control = 0. Validate loading and
benchmark before judging performance; conservative foreign waits can
cost frame time. This is not a full shared physical page allocator and
does not solve all possible foreign writes within one joined submission.
The exact crash cause and Windows compile/runtime are not confirmed here.
