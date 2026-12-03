# Build 219 — NRMB consolidation: native physical ownership and root bindings

The NRMB Registry holds shared homes, local page homes and reverse
native tile claims under one transaction boundary. Admission checks
shared/local overlap both ways. Former VUM Backing ownership moves to
NRMB SharedBacking; a compatibility alias remains. Generic direct
physical pools no longer have a separate backing slot. Pool metadata
and XMem mapping indices remain.

A qualified, existing exclusive RAGE ring constant region can bind a
root CBV without creating or looking up a Shadow. An explicit native
UPLOAD allocation can do the same, without legacy promotion. Require
the entire maximum 64 KiB root range inside the verified logical region
and 256-byte native alignment. A recorded ring binding retains its
native owner and exact mapping ticket; remap validation includes it.
Existing compatibility path remains for all other cases. Table CBV
snapshots, root SRVs/UAVs and general buffer/texture handling remain.

Two audit columns count direct root CBV bindings and their logical
range, not physical transfers or RAM saved. There is no new RAM release
or streaming ownership claim. The guarded local producer still requires
its compatibility Shadow and demand engine. First consolidation, not
fully standalone NRMB. Windows compilation and in-game validation pending.

Second consolidation in the same commit: dedicated XMem view metadata,
pool admission metadata and bound view ranges now share the Registry
transaction. Dedicated publication inserts its metadata and native
home atomically; generic and RAGE pool retirements remove their home
and admission together. The standalone ALLOCATIONS, POOLS, POOL_VIEWS
and BINDINGS mutexes are removed. A weak adapter index replaces the
strong LocalHome-to-Shadow dependency. LocalHome owns a D3D12 resource
and optional NativeGpuStorage, offset and producer fence; it can be
constructed without a Shadow. Only VUM demand Page retains the strong
compatibility adapter needed by the old CPU publication/merge logic.
Rebind updates the actual native owner and the weak compatibility
reference together, retaining the existing copy/fence protocol.
The XMem page/VA mapping registry and legacy Page state still exist;
this commit does not claim their removal or general GPU-only streaming.

The resident Page source is now a tagged native LocalHome lease or an
immutable snapshot. Resident offset and fence exist only in LocalHome;
the old duplicated offset, optional home and snapshot-fence fields are
removed. The compatibility adapter remains solely for CPU publication.
Root CBV resolution is now a NRMB entrypoint; the ring's existing
source contract provides only its exact mapping ticket. Added boundary
test for complete 64 KiB constant ranges (not executed here).
