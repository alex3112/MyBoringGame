# Build 173 — canonicalize asynchronous bindless refreshes

## Confirmed regression from 169

The 172 capture gpu-crash-26480.txt has 57 alias admissions and 285
alias_overlap_candidate events. All 285 compare an admitted view ID with
its own canonical owner ID (e54/e1c, ea3/c1, e83/be, etc.). They are not
evidence of 285 distinct native resource conflicts. The audit uses
Shadow IDs, not native resource identity.

Build 169 canonicalized record_refresh and record_gpu_write. It missed
HostList::take_coming: the asynchronous heap scan inserts Step::Refresh
directly from its returned logical Shadow. The synchronous scan goes
through Shadow::refresh and record_refresh.

Consequences: one native allocation is represented by two different Arc
identities in the submission index, refresh coverage and Batch. The
canonical write flushes the owner's pending refresh, not the separate
alias refresh. Parallel preparation can also refresh the same underlying
owner twice; alias virtual addresses can cause false foreign-owner
dependencies. Shadow::update routing alone occurs too late to fix this.

## Fix

Use one canonical_access helper for explicit refreshes, GPU writes and
async heap refresh insertion. Clip alias ranges to the logical view;
translate to owner VA and Arc before any submission index or hazard
analysis. Preserve the asynchronous insertion point and do not reuse
recording-time dedup coverage (it includes steps recorded after that
point). Non-alias steps preserve their old behavior. No alias experiment
switch changes, no watchdog change and no added GPU wait. Added a debug
invariant at Batch::add and a unit test for range clipping.

## Verification

Run the same build 172 settings with the physical alias experiment still
enabled. No new environment variable. The line "VUM async heap alias
projection per frame" should show the formerly missed refreshes.
Compare "VUM local alias safety" and, if a crash persists, the
alias_overlap_candidate pairs: logical alias IDs should no longer occur
as refresh or declared-write identities. This fixes a proven path
inconsistency; whether it is sufficient to prevent the title crash is
not established. Distinct pre-existing native copies of overlapping
physical pages and other ordering issues remain separate questions.
Windows compilation, tests and gameplay were not run in this environment.
