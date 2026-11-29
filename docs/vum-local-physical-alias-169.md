# Build 169 — local physical backing alias pilot

Build 168 found foreign-home publication conflicts on physical aliases,
often between small buffers and larger allocations. A copy through RAM
cannot emulate one shared GPU backing efficiently. This build introduces
a first **local physical alias** path, using the existing physical page
registry and the existing local Shadow (including its stable-VA buffer
when applicable).

- At first use of a registered buffer, look up other virtual views of
  its first physical page, then prove every page (including native
  padding) has the same SEC_RESERVE section generation and byte offset.
  Discontinuous physical runs are supported; a previously allocated
  local registered Shadow must contain the entire slice.
- The logical alias uses the same ID3D12Resource and a biased GPU VA,
  not a second resource or a CPU-mediated transfer. The alias retains its
  guest bounds. Deferred refresh/write declarations are translated into
  the owner's coordinates, with the owner's actual Arc and ID. This
  unifies dirty uploads, VUM residency, snapshots and relay baselines for
  those declarations. No D3D12 aliasing barrier between two resources is
  needed because there is only one native resource.
- The physical-flight index projects canonical writes onto guest aliases.
  Bindless picked UAVs are declared against the same owner. Persistent
  native descriptor resolution uses both resource identity and guest range.
- The pilot keeps admitted views and their owner alive for the process
  (maximum 512 views / 128 MiB logical alias bytes). It does not duplicate
  VRAM. A remap intersecting either guest slice stops with an explicit
  diagnostic **before** mutation. Retargeting closed native root addresses
  is not implemented. This is intentionally opt-in. Nonmatching ranges,
  incomplete proofs, existing distinct allocations, system heaps,
  and textures use their prior path. It is not a full tiled-page
  migration or a general physical allocator.

## Test

Keep the build 168 settings, add:
```cmd
set "VICTORY_VUM_PHYSICAL_ALIAS=1"
```
For a control run use 0 (default). The flag is incompatible with direct
VUM2 imported pools and in-place native RAM mappings. The existing
resident VUM can remain enabled. Do not mix multiple new settings.

Check "VUM local physical alias" for candidate/proof/admission counts,
actual admitted source/destination identities and canonical steps; compare
native FPS, VUM foreign publications, actual eager/demand readback bytes
and GPU queue idle. Duplicate logical backing avoided is not a measured
PCIe saving. An explicit local-physical-alias remap failure means this
pilot must be disabled until descriptor/recording rebinding is implemented.

The Windows build and runtime have not been tested here.
