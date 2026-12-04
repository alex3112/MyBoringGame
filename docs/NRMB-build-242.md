# Build 242 — indexed NRMB bindings and recording dependencies

The previous build published the real native resource but looked up
persistent and dynamic access records through a heap-wide mutex and
BTreeMap on every read. This build replaces both reader paths with a
sparse, slot-indexed directory of atomically published Arc snapshots.
Pages are initialized only when used. Atomic Arc replacement ensures
readers retain the exact old generation without use-after-free. The
reverse index is mutation-only, and encoded constants/placed descriptors
no longer enter the object-generation reverse index. The unchanged
record path does not acquire its mutation lock. The dynamic table cache
retains immutable captures across hits; the per-list CPU descriptor
cache publishes the same capture into each copied dynamic descriptor.

The captured access caches positive exact mapping proofs, invalidated
by inplace's mapping epoch (the ring keeps its canonical proof). Native
descriptor use no longer repeats a physical-run lookup while the epoch
is unchanged. Per-translator recording dependency caching uses exact
binding ID, globally unique recording or coherency epoch and access
direction. Direct shared/UPLOAD references remain valid until reset;
native DEFAULT dependencies are re-declared after mutations of title
memory. Existing native read tickets, producer/write declaration and
GPU completion code retain ordering and CPU-gap fallback. No GPU-only
claim is made from RAGE usage flags. The default access path consumes the
captured adapter instead of repeating its lookup for sweep and draw.

New dependency arc-swap 1.9.3 (locked with rustversion 1.0.22) provides
atomic reference reclamation without introducing custom unsafe Arc
pointer handling. Counters are sharded on the read path. Tests cover
sparse allocation, reverse-index reuse and declaration epoch/access
identity. Compilation and in-game validation are required. The DEFAULT
adapter and texture-layout conversion are still used where needed;
this change does not constitute complete removal of Shadow/VUM.

The guest record generation table and immutable placed-view shapes use the
same sparse atomic directory. The old RwLock remains exclusively for
creation/deduplication/destruction; view_at no longer locks it. Cached
copies check the generation without resolving the entire view. Native
DEFAULT table construction selects the exact object's binding before
using any legacy VA registry. Declaration counters separate actual
records and reuse for direct and DEFAULT consumers. Non-ring shared
mapping tickets are checked at the actual send boundary even when the
ring's fast proof is valid.
