# Build 217 — RAGE source contract admission trace

Basis: RAGE-resource-creation.md, rage-resource-layouts.h,
RAGE-resource-CPU-access.md, rage-resource-cpu-access.h,
NRMB-resource-admission.csv, CPU-access-instrumentation.csv (2026-12-03).
No general DEFAULT-only family is admitted by these sources.

13 entry-hook candidates, each image-hash and complete-instruction gated.
Unknown instruction, incorrect observed boundary or unsupported unwind
metadata refuses that hook without guessing. Relative 32-bit operands
are relocated; registered unwind records cover the displaced prefix.
If a creation entry is refused, only the exact report call sites with
verified E8 targets (including the verified buffer JMP thunk) may be
instrumented instead. This fallback is explicitly partial coverage.
The original calls and returns remain authoritative. The installed/refused
rows must be checked before interpreting coverage. No new dependency.
Windows compilation and real-game tests have not run here.

Creation entry captures caller-stack RVA fingerprint, attributes, usage,
count/stride, packed texture description and initialization provenance;
return captures AL, storage, device identity and generation. RAGE
allocation calls and host device bindings within the original call are
correlated using a nested thread-local creation scope. Reuse creates a
new generation; shared device/storage identity is not treated as unique.
Track explicit CPU acquires, close hints, pair operations, view
publication/reset, address-only getters, known qword-read consumer,
ownership moves and guest device release. Release and Unmap are not
fence completion or proof of a closed CPU lease. No payload reads,
no memory/placement changes, no new readbacks. Builds 214/216 paths intact.

Default trace E:\GTA6PC\rage_resource_contracts.csv; set
VICTORY_NRMB_RESOURCE_CONTRACTS=0 for A/B. 1M rows max, reported lost
events/snapshot failures; no inference from a missing/truncated event.
Trace is diagnostic and may reduce FPS. Each CSV row carries generation
and raw semantic inputs. Zero generation means unattributed/ambiguous.
Caller stack is captured at creation and semantic CPU events, not every
address-only resolution. Address and device API observations are sampled
(up to eight distinct values per generation/site, repeated/capped events
counted separately). Device Map/Unmap rows record attempts/hints only;
for these API rows the address column contains the subresource index.

Coverage still missing: direct instruction-level cache publications
2913480, 4F4193A/4F4197D, 979B5B, 13363B0; Bink decoder leases and raw
dereferences; actual 51AAEF load completion; 52DD400/4F4210 copy endpoints
and host queue/fence linkage; deferred release drains. Pair close return
is not completion. No persistent lease closure or migration whitelist
is claimed. Use the resulting trace to prioritize creation sites by
measured footprint and positive consumer contract, then implement
actual substitution with fence/alias/lifetime correctness.
