# Build 249 — Native RAGE streaming demand (startup)

Independent streaming demand policy over the existing RAGE pager and NRMB
physical ownership. No second pager, no new Shadow or VUM dependency.

The same-image hook table in [larp](https://github.com/gamingwithhomie/larp/blob/main/crates/larp-game/src/hooks.rs)
identifies the global pool budget, usage and ten category budgets; its
[pager](https://github.com/gamingwithhomie/larp/blob/main/crates/larp-gpu/src/pager.rs)
scales them before first hand-out. NRMB-contracts independently establishes
the pager initializer ABI and physical-page allocation contract.

The detour checks original BLAKE3, instruction prefix, mapped writable data,
zero prior usage/window, and agreement between physical argument and stock
budget. The original initializer receives the selected physical size and
unchanged virtual size. All ten category budgets are scaled from original
values. All Series S sparse-store admission, bounds, faults and mapping
extent checks now use the same selected capacity; exact source provenance
is still required. Series X keeps its existing physical allocator route.
Guard failures preserve stock. Original AL is preserved.

## Controls

- VICTORY_RAGE_STREAM_BUDGET=auto (default): read free physical RAM,
  available commit and actual selected adapter's DXGI local budget/use at
  initialization. Reserve 2048 MiB RAM/commit and 1536 MiB local VRAM for
  later work. Use the minimum room with a policy floor of 1536 MiB, never
  enlarge stock. Missing metrics keep stock. This heuristic does not
  guarantee playability under severe pressure.
- VICTORY_RAGE_STREAM_BUDGET=3000: manual MiB ceiling, rounded down to
  16 MiB, capped at stock. Range 1536..6236.
- VICTORY_RAGE_STREAM_BUDGET=stock (or 0): no detour, original behavior.

Runtime category-only adaptation remains blocked on proving the read-side
synchronization and fit/eviction contracts. The physical pool cannot be
resized behind live page IDs. Do not write live budget globals from a
monitoring or frame thread. This build changes startup demand; it does not
implement ongoing hysteresis or GPU-direct streaming.

## Validation

Rust policy tests cover alignment, no enlargement, RAM/VRAM bottlenecks,
missing metrics, the floor, and all ten category budgets. Audit CSV adds
original and selected capacity, initial RAM/commit and local DXGI figures,
and init status (0 unobserved, 1 initializing, 2 initialized, 3 failed,
4 refused). Log records category tables and original return status.
These are capacity values, not measured memory savings.

On Windows, verify the hook and pool selection at the same extent; compare
memory_audit.csv against stock and exercise long streaming, quality,
stability and scene transitions. Windows compilation/gameplay validation
is not claimed here.
