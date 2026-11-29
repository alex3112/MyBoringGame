# Build 168 — foreign-home admission policy and refresh proof

Build 167's static prologue log showed ~11 FPS, ~42 MiB/frame eager
relay traffic, ~1.15 MiB/frame demand traffic and ~6.7 ms/frame waiting
for demand publication. Most publications were preflight foreign-home
conflicts rather than direct CPU accesses. Do not repeatedly admit pages
whose next GPU consumer cannot yet use the authoritative native home.

- Classify preflight publications by physical page: explicit CPU
  consumers take priority. For a confirmed foreign-only publication,
  cool down that physical identity for 120 title frames by default
  (legacy 8 frames). No page is made accessible before publication.
- Log actual source/target native IDs, same virtual address vs physical
  alias, and whether a foreign GPU write overlaps the request. These are
  page relations, not unique transferred pages. Bound census size.
- Coalesce touching consecutive preflight requests with the same owner.
- Refine resident presence for short requests with a second hash of
  armed 64 KiB pages. The existing coarse active access handshake and
  state lock remain authoritative; collisions only cause extra work.
- Use complete-range copy stamps with the existing guard/retained
  write-watch and journal block maxima before acquiring the copied-page
  lock. On any failure use the old exact proof. Skip constructing
  redundant ahead range vectors when the submission's asking is kept.

The foreign-home direct GPU-to-GPU transfer itself is NOT implemented:
the current distinct native buffers have independent CPU mirrors,
dirty uploads and compare baselines. Copying native bytes without
updating those proofs can overwrite newer bytes or lose writes. This
build avoids the observed repeated costly transitions, and supplies
the route census for a safe transfer or shared-backing implementation.

## Launch settings

Keep the build 167 resident settings for the first run. New switches
default on:
```cmd
set "VICTORY_VUM_FOREIGN_BACKOFF=1"
set "VICTORY_VUM_FOREIGN_RETRY_FRAMES=120"
set "VICTORY_VUM_EXACT_PRESENCE=1"
set "VICTORY_REFRESH_RANGE_PROOF=1"
```
For A/B set the three boolean switches to 0; the old 8-frame foreign
retry applies when backoff is off. Retry is bounded 8–600 frames.

Compare native FPS, GPU queue idle, actual relay/demand traffic, demand
fence wait, "VUM foreign policy", "VUM foreign route", "full refresh
range proof", and existing preparing/refresh timings. The policy may
increase eager relay traffic while avoiding slower forced demand waits.
Do not infer PCIe savings from the number of skipped proofs.

Windows compilation, tests and gameplay have not been run here.
