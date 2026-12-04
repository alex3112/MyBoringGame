# NRMB build 237 — dynamic evidence for removing Shadows/VUM

Parent build 236: 14/14 water members observed, 136 live DEFAULT views.
Reference: consolidated NRMB-contracts.md / nrmb-contracts.h / NRMB-admission.csv,
4 Dec 2026. Target remains One Home at RAGE creation, replacement then deletion
of legacy Shadows and VUM. This is a diagnostic step, not an admission.

## Changes
- Distinguish Dispatch type 2 (12 bytes, offset 32/0) from the Draw type 0
  shape (16 bytes, offset 0) observed on Arguments96 in build 236.
  Draw shape is recorded separately, not silently counted as a proven producer.
  Other indirects, including type 0x69, remain unmatched.
- Actual host buffer-view preparation is joined to pilot device identity,
  shader hash, guest range, host GPU VA and legacy Shadow id. A same-stage
  guest table snapshot adds root slot, offset, handle, stride and dwords.
  These are observations, not an exhaustive descriptor execution history:
  cached, placed, dynamically indexed, raw-address and other views can escape.
- Host recordings get a monotone id held in Deferred and reset with the list.
  Indirect translation results and original enhanced barrier records are
  attached to that id. Actual late submission Signal result and completed
  direct host fence are captured. Sync path logs a batch boundary only.
  No new wait, barrier policy, resource placement or payload copy.
- Extra source hooks use the existing hash/ABI/relocation refusal gate.
  Observe Clear intent at 29187F0, destruction at 29186E0, successful Map
  and close hints, address exposure, storage moves. Release of a device or
  family is not a GPU completion; removal from diagnostic registry is not
  physical free. Unknown aliases and raw CPU dereferences are not closed.
- Raw bounded JSONL capture alongside memory_audit.csv:
  nrmb_water_trace.jsonl. Default on when source hooks and memory audit
  enabled; VICTORY_NRMB_WATER_TRACE=0 disables it. Barrier capture defaults
  on for this diagnostic (VICTORY_NRMB_WATER_BARRIERS=0 disables it).
  Maximum 131072 observations, losses counted, sampler flushes each second
  and normal contract shutdown flushes remaining records. No file I/O in
  the event recorder; no VEH instrumentation. End marker explicitly says
  coverage_complete=false. Trace absence is not admission proof.

## Raw schema (not Codex normalized admission-checker JSONL)
Header identifies schema/build/expected image; actual source hook installation
is in launch.log. Event keys seq/frame/thread/elapsed_ns/recording/data.
data holds 12 unsigned integers, unused positions zero. IDs run-local.
- candidate / device_drop_not_gpu_completion: generation,family,member offset,
  object,device,storage,count,stride,usage,attributes,cookie,source generation.
- rage_family_intent: generation,family,RVA,phase (0 before,1 after),member,object.
- rage_cpu_acquire / rage_cpu_close_hint: generation,object,record,address,
  bytes,mode,mapped device,written begin,written end. Map success only,
  not proof of actual payload access or pointer invalidation.
- rage_address_exposure: generation,object,device,RVA,address,aux.
- rage_storage_move: generation,object,other,phase.
- host_bound_view: generation,device,shader hash (hex parsed u64),kind
  (0 CBV,1 SRV,2 UAV),guest range start,bytes,host GPU VA,shadow id,host heap
  identity,slot. A prepared view is not proof of actual load/store.
- guest_table_snapshot: generation,device,shader hash,kind,root slot,
  dword offset,guest handle,shader stride,dwords. No register index inferred.
- host_indirect_result: generation,device,raw kind,stride,max,device offset,
  no count,dispatch match,draw shape match,member,ran,guest address.
- guest_barrier_record / barrier_without_host_recording: generation,device,
  packed sync pair,packed access pair,offset,size,guest list, same UAV.
  Existing global ordering still applies; this does not assert exact host
  per-resource barrier or completion.
- host_signal_recording / host_batch_boundary: batch,queue,fence,target,
  observed completed value,signal success. Sync boundary flag 0 means no
  per-group proof, not necessarily a failure.
- host_fence_completed: queue,fence,completed value. Direct host queue only;
  no interqueue dependency closure. End marker is not a fence.

## Remaining gates
Actual shader register mapping, generation-accurate final descriptor
incarnations, first Clear before consumers, other producers, indexed bounds,
CPU dereference/alias coverage and interqueue waits/last-use retirement remain
open. Do not remove any water backing based solely on a zero count. No resource
admission or Shadows/VUM removal in this build. No Windows compilation or
runtime tests in authoring environment.
