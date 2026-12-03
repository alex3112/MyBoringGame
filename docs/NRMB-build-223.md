# Build 223 — native consumer substitution

A canonical RAGE ring allocation is resolved via its physical generation,
section and interval. A read-only externally mapped DEFAULT buffer within
that exact home can retain the native shared owner at creation; metadata is
still registered for unsupported consumers. Table constants (including
aligned raw-only twins), exact ring SRVs and IA reads can now bind that home
directly. Their ordinary path does not allocate a scratch constant buffer
or call the Shadow refresh route. Only a slot retaining the same native COM
resource is eligible for the SRV refresh exclusion. The original periodic
descriptor validation remains: writer interception is not a proof of
complete notification coverage. Direct consumers retain mapping tickets
and the native owner through the existing submission lifetime.

Disable the new routes with VICTORY_NRMB_NATIVE_RING_CONSUMERS=0.
The existing root CBV and prior native paths remain unchanged.

CPU write closure publishes valid bounded explicit written hints to the
submission journal as well as the previous external-page notification.
Empty or invalid hints are not proof of writes. Guarded raw access and
existing fences still mediate CPU accesses.

GPU-local DEFAULT/UAV storage is not yet independent of the compatibility
adapter. Its ownership, pending writes, alias resolution and demand
restoration still use the existing protected-page engine; this build does
not remove the allocator or the global heap sweep. No claim of performance
or saved PCIe bytes is made until a benchmark validates the new routes.
