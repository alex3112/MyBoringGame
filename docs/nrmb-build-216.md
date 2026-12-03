# Build 216 — original display arena contract

Restore original RAGE XMem calls on the qualified display creation path.
The verified retail image, creation stack, original XMem dispatcher and
arena callback authorize a thread-local reserve-only terminal allocation.
The callback itself consumes guest footprint bytes; assertions remain intact.
Native texture creation precedes logical consumption. The four expected
claims total 80.625 MiB in an 82 MiB arena; 1.375 MiB remains.

Native owners hold shared arena leases. Guest release calls original
XMemFree at guest object destruction; the terminal free drops the arena's
active reference before any heap header read. Last retained lease releases
the reservation. Individual subranges never release it. Mixed compatibility
resources explicitly commit their subrange before initialization.
If the provider returns ordinary RAM, reuse the returned allocation instead
of consuming the same guest request again. Failure after logical
consumption is reported, not retried. Conservative Map/GetGPUVA promotion
remains; it is not a readback. General DEFAULT resources remain unchanged.

Twelve audit counters distinguish logical consumption, reservation and
CPU commitment. Verify startup, recreation, gameplay and shutdown.
Windows compilation and real-game tests remain pending.
