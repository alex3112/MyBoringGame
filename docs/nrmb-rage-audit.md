# Build 212 — RAGE allocation provenance trial

Based on the supplied RAGE-hook-ABI.md and rage-hooks.h (2 December 2026).
This is a runtime validation build, not a change to RAM/VRAM placement.
The two hooks use the normalized Win64 signatures from the ABI report and
delegate all calls to the original routines. Ring reference recycling,
allocator metadata and original failure policy remain with the title.

The retail hash and mapped instruction shapes are checked before patching.
The allocation trampoline relocates the short conditional branch; the free
trampoline registers unwind metadata for its displaced stack operations.
No title threads may be running at installation. Unexpected signatures or
installation failures stop startup when this audit is requested.

LaunchGame.cmd enables the audit by default, writing rage_allocations.csv
next to the launcher. Set VICTORY_NRMB_RAGE_AUDIT=0 to disable it, or set
the variable to another path. The file is overwritten each launch.

The CSV records begin/end events with a call ID, thread ID, raw flags,
selector, requested size/alignment and returned or freed pointer. The
selector is not a GPU/CPU classification. Free events are requests and
returns, not physical releases. A null result does not mean success.
Events are serialized only for logging; the original allocator calls
execute outside the audit lock. Buffered output is flushed every 256
events and on normal title return; an abrupt termination can lose a tail.
The first runtime trial is intended to establish correctness and collect
provenance, not measure a clean performance baseline.

Return launch.log, memory_audit.csv and rage_allocations.csv. Compare
startup and rendering against build 211. The next step is correlation
with native resource creation, alias identity, and actual CPU/GPU usage.
No class is promoted to DEFAULT storage solely because of its selector.
