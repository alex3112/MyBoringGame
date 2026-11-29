# Build 171 — targeted GPU fatal capture

The build 169/170 crashes reach the same title-side intentional null
write. A build 170 minidump contains the fatal instruction, but lacks
the caller function code. Do not patch the instruction, skip assertions,
or disable physical aliasing as a substitute for debugging.

The trace is enabled by default when VICTORY_VUM_PHYSICAL_ALIAS=1.
Optional VICTORY_GPU_CRASH_TRACE=0 disables it. It is diagnostic only;
no new waits, no descriptor changes or memory publications.
VICTORY_GPU_CRASH_RVA is an optional hexadecimal image-relative address
to select a first-chance exception. Without it, an explicit absolute
32-bit immediate store at address zero in the main image triggers the
capture; an unhandled main-image exception also triggers it.

At the first matching exception, write gpu-crash-<pid>.txt beside
crashes.log (path printed when armed and saved). The file contains:
- bounded submission, native fence/landing and title fence histories;
- admitted alias addresses and GPU VAs; declared writer samples,
  selected relay fetch ranges, completed merge byte counts and
  demand publications; a selected fetch is not proof of publication;
- potential overlapping different-owner accesses in one submission,
  compared by exact offsets of each admitted alias pair;
- register values and readable memory windows, stack bytes, and
  function code for up to 16 unwind frames in the mapped main image
  (full functions up to 16 KiB, otherwise entry/call-site windows).

Code and register windows use ReadProcessMemory without changing
protection. The trace rings never wait for another producer; contention
drops and unavailable rings are reported. Conflict checks are capped at
2048 access ranges, 128 clipped ranges per view, 16384 pair comparisons, and 16 detailed
candidates per submission. They are diagnostic candidates, not a proof
of GPU command ordering; other guest aliases and implicit shader
accesses may be missed. Diagnostics builds keep up to eight recent command notes per list even
with DRED disabled; the submission trace includes samples of those notes.
There is no new GPU marker stream. Trace collection
can perturb timing; no FPS conclusions from this run. Output is checked
against the no-game-data-in-repo policy and never committed.

Keep 170 launch settings. Reproduce the crash and send
gpu-crash-<pid>.txt plus launch.log and memory_audit.csv.
The Windows build and runtime have not been tested here.
