//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at % 4 == 0 && len % 4 == 0
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

// Compact scatter: a group expands one changed range of up to 64 words.
// Tiny ranges still use the original dense pair lanes. Both layouts run
// in the same dispatch per destination, with no intermediate GPU buffer.
const PACKED_SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) {
    uint pair_at; uint pair_words; uint run_at;
    uint pair_groups; uint first_group; uint run_count;
};
ByteAddressBuffer payload : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint lane : SV_GroupIndex) {
    uint g = first_group + group.x;
    if (g < pair_groups) {
        uint i = g * 64u + lane;
        if (i < pair_words) {
            uint2 p = payload.Load2(pair_at + i * 8u);
            card.Store(p.x, p.y);
        }
    } else {
        uint r = g - pair_groups;
        if (r >= run_count) return;
        uint3 header = payload.Load3(run_at + r * 12u);
        if (lane < header.z)
            card.Store(header.x + lane * 4u, payload.Load(header.y + lane * 4u));
    }
}
"#;

fn packed_requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_PACKED_SCATTER").is_none_or(|v| v != "0"))
}

// Only replace word pairs when a header + raw payload is smaller.
fn packed_short(at: usize, len: usize) -> bool {
    short(at, len) && len >= 16
}

fn packed_bytes(pair_words: u64, run_count: u64, run_words: u64) -> u64 {
    (pair_words * 8).next_multiple_of(16)
        + (run_count * 12 + run_words * 4).next_multiple_of(16)
}

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    packed: bool,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let make = |source: &str, packed: bool| -> Option<Pass> {
        let code = compile(source, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
        // SAFETY: the code lives through the calls; the root signature is
        // inside it.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || if packed { "victory: packed changed ranges expanded on the card".into() }
                else { "victory: changed words sent to the card".into() });
            Some(Pass { root, pso, packed })
        }
        };
        if packed_requested() {
            if let Some(pass) = make(PACKED_SCATTER, true) {
                tracing::info!("GPU packed scatter pipeline active (VICTORY_GPU_PACKED_SCATTER=1)");
                return Some(pass);
            }
            tracing::warn!("GPU packed scatter pipeline unavailable; using legacy word pairs");
        }
        make(SCATTER, false)
    })
    .as_ref()
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// At most this much is kept (of the card's memory, with [`on_card`]).
fn kept() -> u64 {
    if on_card() { 256 << 20 } else { 768 << 20 }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let fit = spare.iter().enumerate().filter(|(_, m)| m.size >= size).min_by_key(|(_, m)| m.size).map(|(i, _)| i);
        if let Some(i) = fit {
            return Some(spare.swap_remove(i));
        }
    }
    // By doubles, so that the next of about this size finds it: what
    // submissions send differs from frame to frame.
    let size = size.max(8 << 20).next_power_of_two();
    let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    name(&buffer, || "bytes a submission sends up".into());
    Some(Memory {
        buffer,
        data: data as usize,
        size,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    spare.push(memory);
    spare.sort_by_key(|m| std::cmp::Reverse(m.size));
    while spare.iter().map(|m| m.size).sum::<u64>() > kept() {
        spare.remove(0);
    }
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
    // (destination offset, immutable payload offset, byte length).
    packed: Vec<(usize, u64, usize)>,
    headers: u64,
}

impl Copy {
    fn scatter(&self) -> bool { self.pairs.1 != 0 || !self.packed.is_empty() }
}

// Ranges expanded by the card, words expanded by the card, saved bytes
// in the upload layout (including per-destination alignment).
static PACKED_STATS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

pub(super) fn packed_line(frames: f64) {
    let v = PACKED_STATS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0));
    tracing::info!("GPU packed scatter per frame (VICTORY_GPU_PACKED_SCATTER={}): {:.0} ranges, {:.0} words expanded by GPU, {:.2} KiB upload layout saved",
        u8::from(packed_requested()), v[0], v[1], v[2] / 1024.0);
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Option<Own> {
    let began = std::time::Instant::now();
    let packed_pipeline = pass(host)?.packed;
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let short = |&(a, b): &(usize, usize)| short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    let mut packed_totals = [0u64; 3];
    for (_, ranges) in dirty {
        let mut runs = Vec::new();
        let mut words = 0u64;
        let mut run_words = 0u64;
        let mut run_count = 0u64;
        for &(a, b) in ranges {
            let len = b - a;
            if !short(&(a, b)) {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
            } else {
                words += (len / 4) as u64;
                if packed_pipeline && packed_short(a, len) {
                    run_words += (len / 4) as u64;
                    run_count += 1;
                }
            }
        }
        let old_bytes = (words * 8).next_multiple_of(16);
        let new_bytes = packed_bytes(words - run_words, run_count, run_words);
        // Keep the legacy encoding whenever packing does not shrink the
        // complete aligned layout. Never increase bytes of upload storage.
        let use_packed = run_count != 0 && new_bytes < old_bytes;
        if !use_packed { run_words = 0; run_count = 0; }
        let pairs = (at, (words - run_words) as u32);
        at += ((words - run_words) * 8).next_multiple_of(16);
        let headers = at;
        let mut packed = Vec::new();
        if use_packed {
            let mut payload = headers + run_count * 12;
            for &(a, b) in ranges.iter().filter(|&&(a,b)| packed_short(a,b-a)) {
                packed.push((a, payload, b - a));
                payload += (b - a) as u64;
            }
            at = payload.next_multiple_of(16);
            packed_totals[0] += run_count;
            packed_totals[1] += run_words;
            packed_totals[2] += old_bytes - new_bytes;
        }
        copies.push(Copy { runs, pairs, packed, headers });
    }
    if at == 0 {
        return None;
    }
    let memory = memory(host, at)?;
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut work: Vec<(usize, &[(usize, usize)], usize, bool)> = Vec::new();
    for ((shadow, ranges), copy) in dirty.iter().zip(&copies) {
        let from = shadow.card_data() as usize;
        moves.extend(copy.runs.iter().map(|&(a, to, n)| (from + a, memory.data + to as usize, n)));
        // (80,000 runs of some words a frame: in pieces of work.)
        let compact = !copy.packed.is_empty();
        for (i, &(a, payload, len)) in copy.packed.iter().enumerate() {
            // Header contains only metadata; the raw data is copied once
            // from the CPU mirror to this submission's immutable storage.
            let header = memory.data + copy.headers as usize + i * 12;
            // SAFETY: the layout above reserves this header and payload,
            // and all source/destination offsets are dword-aligned.
            unsafe { (header as *mut [u32; 3]).write_unaligned([a as u32, payload as u32, (len / 4) as u32]); }
            moves.push((from + a, memory.data + payload as usize, len));
        }
        let mut to = memory.data + copy.pairs.0 as usize;
        for ranges in ranges.chunks(RUNS_AT_A_TIME) {
            let words: usize = ranges.iter().filter(|&&(a,b)| short(&(a,b)) && !(compact && packed_short(a,b-a))).map(|r| (r.1 - r.0) / 4).sum();
            if words > 0 {
                work.push((from, ranges, to, compact));
                to += words * 8;
            }
        }
    }
    let one = |i: usize| {
        let (from, ranges, to, compact) = work[i];
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|&&(a,b)| short(&(a,b)) && !(compact && packed_short(a,b-a))) {
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    crate::land::each_under(work.len(), &one);
    STATS[0].fetch_add(copies.iter().flat_map(|c| c.runs.iter()).map(|r| r.2 as u64).sum(), Ordering::Relaxed);
    STATS[1].fetch_add(copies.iter().map(|c| c.runs.len() as u64).sum(), Ordering::Relaxed);
    STATS[2].fetch_add(copies.iter().map(|c| u64::from(c.pairs.1)).sum::<u64>() + packed_totals[1], Ordering::Relaxed);
    for (counter, value) in PACKED_STATS.iter().zip(packed_totals) { counter.fetch_add(value, Ordering::Relaxed); }
    crate::shadow::copy_all(moves);
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own { memory, copies })
}

// Pipeline or packed-scatter preparation may be unavailable. A native
// storage allocation has no persistent GPU-visible staging to fall back
// to. Record ordinary copies from the same fence-retired upload pool.
// Never omit dirty bytes or reuse storage while a submission is in flight.
pub(super) fn take_raw(host:&Host,dirty:&[(std::sync::Arc<Shadow>,Vec<(usize,usize)>)])->Option<Own> {
    let mut at=0u64;
    let mut copies=Vec::with_capacity(dirty.len());
    for (_,ranges) in dirty {
        let mut runs=Vec::new();
        for &(a,b) in ranges {
            let len=b.checked_sub(a)?;
            if len==0 {continue;}
            runs.push((a,at,len));
            at=at.checked_add((len as u64).checked_next_multiple_of(16)?)?;
        }
        copies.push(Copy{runs,pairs:(0,0),packed:Vec::new(),headers:0});
    }
    if at==0 {return None;}
    let memory=memory(host,at)?;
    let data=memory.data;
    let moves:Vec<_>=dirty.iter().zip(&copies).flat_map(|((shadow,_),copy)|{
        let from=shadow.card_data() as usize;
        copy.runs.iter().map(move |&(a,to,n)|(from+a,data+to as usize,n))
    }).collect();
    STATS[0].fetch_add(copies.iter().flat_map(|c|c.runs.iter()).map(|r|r.2 as u64).sum(),Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64,Ordering::Relaxed);
    crate::shadow::copy_all(moves);
    Some(Own{memory,copies})
}

impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            for &(a, from, n) in &copy.runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, &self.memory.buffer, from, n as u64) };
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if copy.scatter() {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.scatter())
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(&first);
            }
            if let Some(pass) = pass(host)
                && self.copies.iter().any(Copy::scatter)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(1, self.memory.buffer.GetGPUVirtualAddress());
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| c.scatter()) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                    let (at, words) = copy.pairs;
                    if pass.packed {
                        let pair_groups = words.div_ceil(64);
                        let run_count = copy.packed.len() as u32;
                        let groups = pair_groups + run_count;
                        let mut done = 0;
                        while done < groups {
                            let n = (groups - done).min(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION);
                            let constants = [at as u32, words, copy.headers as u32, pair_groups, done, run_count];
                            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
                            list.Dispatch(n, 1, 1);
                            done += n;
                        }
                    } else {
                        const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                        let mut done = 0;
                        while done < words {
                            let n = (words - done).min(MOST);
                            let constants = [at as u32 + done * 8, n];
                            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                            list.Dispatch(n.div_ceil(64), 1, 1);
                            done += n;
                        }
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(&last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.memory
    }
}

#[cfg(test)]
mod packed_tests {
    use super::*;
    #[test]
    fn only_aligned_short_runs_are_packed() {
        assert!(!packed_short(0, 12));
        assert!(packed_short(0, 16));
        assert!(packed_short(4, 256));
        assert!(!packed_short(2, 256));
        assert!(!packed_short(0, 260));
    }

    #[test]
    fn packing_counts_headers_payload_and_alignment() {
        assert_eq!(packed_bytes(0, 1, 4), 32);
        assert_eq!(packed_bytes(0, 1, 64), 272);
        assert_eq!(packed_bytes(1, 1, 64), 288);
        assert_eq!(packed_bytes(0, 2, 8), 64);
        assert!(packed_bytes(16, 5, 80) < ((16 + 80) * 8u64).next_multiple_of(16));
    }
}
