# Build 225 — native descriptor lifetime and refresh exclusion

Successful direct shared CBV/SRV creation removes the persistent slot from
the periodic legacy buffer registry. The native index records the exact
descriptor key and mapping generation, and maintains reverse indices for
lifetime invalidation. An enrollment racing a retired mapping or invalid
view generation is refused and requeued. The old cached refresh span is
removed on the next dirty sweep; native slots are not included in
subsequent periodic shards. RHI descriptor publications and the existing
raw record comparison detect changes. Resource destruction invalidates
the old descriptor key; ring alias/remap and native section retirement
invalidate the affected generation. Invalidated slots are requeued and
rebuilt during ordinary heap synchronization. No notification-only
replacement of the still necessary raw-copy fallback is assumed.

Fully submitted native VRAM ranges now bypass legacy refresh workers
using the allocation-local authority projection, including the refresh
batch created by the heap sweep and individual write boundaries.
Mixed or revoked ownership still uses the existing coherence path.

No new resource admission criteria or memory size limits are introduced.
The local DEFAULT/UAV producer, CPU baseline, copy/readback and
synchronization engine remains dependent on Shadow where CPU/GPU
authority is mixed. The raw-descriptor sync pass and legacy buffer
registry for non-native slots remain. This is a real removal from the
periodic sweep for the direct shared class, not completion of the
independent VRAM backend.

Set VICTORY_NRMB_NATIVE_DESCRIPTOR_LIFETIME=0 to retain the old sweep
membership. New CSV counters report live excluded slots, enrollment,
write/destruction/mapping invalidations, rebuilds and actual sweep exits.
The existing storage fast-read and native refresh counters report local
authority omissions. Windows compilation and gameplay not validated here.

## Final integration

The periodic registry tracks SRV/UAV buffer slots by stride, not CBVs.
Direct native SRVs now leave that registry; CBVs keep their existing direct
route. Changes detected by the raw scanner use the record snapshot.
An invalidated native slot that now names a legacy resource retains the
ordinary deferred upload/descriptor publication path. Notification routing
is independent of the descriptor audit switch.

Asynchronous heap-produced shared refreshes now retain the backing and
omit the refresh Step, matching the ordinary recording path. At the final
Batch execution boundary, a native mixed-read ticket partitions the
coalesced interval again: a single worker executes only the CPU gaps,
without feeding them back through Batch::add. If the owner epoch changes,
the whole original interval is retried conservatively. Full native
intervals bypass the worker as before. The new native batch counters
distinguish removed shared Steps, mixed partitions, logical GPU bytes
excluded, and revoked plans. This is not a new local authority engine:
unowned intervals still require existing CPU journal/coherence operations.
