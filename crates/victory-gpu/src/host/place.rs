//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;
use std::sync::atomic::AtomicU64;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
    /// Native source of a GPU-to-GPU copy, retained by its refresh too.
    source: Option<std::sync::Arc<Shadow>>,
}

impl Placed {
    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

// GPU ownership of a destination until its existing relay copy-back.
// The live Shadow ID identifies the exact native backing, not merely a
// guest address. The existing per-flight fence is the version boundary.
pub(super) struct Owned {
    pub(super) list: usize,
    pub(super) step: usize,
    pub(super) shadow: std::sync::Arc<Shadow>,
    pub(super) from: usize,
    pub(super) to: usize,
}

static OWNED_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn ownership_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_MEMORY_OWNERSHIP").is_none_or(|v| v != "0"))
}

pub(super) fn ownership_line(frames: f64) {
    let [candidates, taken, bytes] = OWNED_STATS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!("GPU memory ownership per frame (VICTORY_GPU_MEMORY_OWNERSHIP={}): {:.1} candidates, {:.1} GPU-only copies, {:.2} MiB eager CPU mirrors omitted",
        u8::from(ownership_on()), candidates, taken, bytes / 1048576.0);
}

fn overlaps(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < a.1 && b.0 < b.1 && a.0 < b.1 && b.0 < a.1
}

/// No CPU reader of the destination in the batch; no CPU writer of either
/// operand and no other backing that would need the destination's new
/// bytes before the GPU runs. Unknown steps fail closed. Same-list and
/// joined-list ordering is left untouched for all other copies.
fn conflicts(step: &Step, p: &Placed) -> bool {
    let dst = (p.dst, p.dst + p.len);
    let src = (p.src, p.src + p.len);
    let reads = |a, b| overlaps(dst, (a, b));
    let writes = |a, b| reads(a, b) || overlaps(src, (a, b));
    match step {
        &Step::Copy(d, s, n) => writes(d, d.saturating_add(n)) || reads(s, s.saturating_add(n)),
        &Step::Fill(_, s, n, _) => reads(s, s.saturating_add(n)),
        Step::Texture(staging) => {
            let (a, n) = staging.memory();
            reads(a, a.saturating_add(n))
        }
        &Step::Plane((a, n), _) => reads(a, a.saturating_add(n)),
        Step::Host(_, (a, b)) => reads(*a, *b),
        Step::Run(..) => true,
        Step::Placed(other) => writes(other.dst, other.dst.saturating_add(other.len))
            || reads(other.src, other.src.saturating_add(other.len)),
        Step::Refresh(s, a, n) | Step::NativeRead(s, a, n, _) | Step::GpuWrite(s, a, n) =>
            !std::sync::Arc::ptr_eq(s, &p.shadow) && reads(*a, a.saturating_add(*n)),
    }
}

/// Transfer only already-recorded native copies of ordinary registered
/// private memory. Physical-page views, overlapping operands, other
/// backings and unknown CPU consumers retain eager mirroring. In-flight
/// conflicts still use the existing exact relay path.
pub(super) fn plan_ownership(runs: &[&HostList], air: &[(usize, usize)]) -> Vec<Owned> {
    if !ownership_on() || !relay_exact() || card_steps::stage() < 2 { return Vec::new(); }
    let mut owned = Vec::new();
    for list in runs {
        let list_key = std::ptr::from_ref(*list) as usize;
        // Never hold a Deferred lock while acquiring another (a list can
        // appear more than once in a submission).
        let candidates: Vec<_> = {
            let deferred = list.deferred();
            deferred.copies.iter().enumerate().filter_map(|(i, s)| {
                let Step::Placed(p) = s else { return None; };
                let source = p.source.as_ref()?;
                // Gameplay has many KiB-sized native copies, not MiB
                // ones. Keep the existing private-memory proof and require
                // genuine device-local backing for the new smaller tier.
                let small=crate::vum::placement::on() && p.shadow.card_local() && source.card_local();
                let minimum=if small {4096} else {1<<20};
                if p.len < minimum || p.from.is_some() || !p.shadow.carded()
                    || p.shadow.is_physical_alias() || source.is_physical_alias()
                    || !source.carded() || std::sync::Arc::ptr_eq(source, &p.shadow)
                    || overlaps((p.src, p.src.saturating_add(p.len)), (p.dst, p.dst.saturating_add(p.len)))
                    || touches(air, p.src, p.src.saturating_add(p.len))
                    || touches(air, p.dst, p.dst.saturating_add(p.len)) { return None; }
                Some((i, Placed { dst: p.dst, src: p.src, len: p.len, shadow: p.shadow.clone(),
                    from: None, source: p.source.clone() }))
            }).collect()
        };
        for (i, p) in candidates {
            OWNED_STATS[0].fetch_add(1, Ordering::Relaxed);
            if owned.len() >= 8 { return owned; }
            if runs.iter().filter(|l| std::ptr::from_ref(**l) as usize == list_key).count() != 1
                || !crate::inplace::private_whole(p.src, p.len)
                || !crate::inplace::private_whole(p.dst, p.len)
                || !crate::shadow::peek(p.dst as u64, p.len as u64).is_some_and(|s| std::sync::Arc::ptr_eq(&s, &p.shadow))
                || !crate::shadow::peek(p.src as u64, p.len as u64).is_some_and(|s| p.source.as_ref().is_some_and(|f| std::sync::Arc::ptr_eq(&s, f)))
            { continue; }
            if runs.iter().any(|other| {
                let other_key = std::ptr::from_ref(*other) as usize;
                other.deferred().copies.iter().enumerate().any(|(j, step)| {
                    (other_key != list_key || j != i) && conflicts(step, &p)
                })
            }) { continue; }
            OWNED_STATS[1].fetch_add(1, Ordering::Relaxed);
            OWNED_STATS[2].fetch_add(p.len as u64, Ordering::Relaxed);
            owned.push(Owned { list: list_key, step: i, shadow: p.shadow, from: p.dst, to: p.dst + p.len });
        }
    }
    owned
}

#[cfg(test)]
#[test]
fn ownership_intervals_are_half_open() {
    assert!(!overlaps((0, 4), (4, 8)));
    assert!(overlaps((0, 5), (4, 8)));
    assert!(!overlaps((4, 4), (0, 8)));
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads one of `ranges` on the CPU.
pub(super) fn read_by(runs: &[&HostList], mut ranges: Vec<(usize, usize)>) -> bool {
    join_ranges(&mut ranges, []);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(_, src, len) | &Step::Fill(_, src, len, _) => touches(&ranges, src, src + len),
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                touches(&ranges, at, at + len)
            }
            &Step::Plane((at, len), _) => touches(&ranges, at, at.saturating_add(len)),
            Step::Host(_, (from, to)) => touches(&ranges, *from, *to),
            Step::Placed(p) => p.from.is_some() && touches(&ranges, p.src, p.src + p.len),
            _ => false,
        })
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    let enhanced = *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    });
    // SAFETY: the caller's.
    unsafe {
        if enhanced && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.written() && !s.in_place())
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        self.place_copy_bound(dst,src,len,None,None)
    }

    pub(crate) fn place_copy_bound(&self,dst:usize,src:usize,len:usize,
        bound_dst:Option<std::sync::Arc<Shadow>>,bound_src:Option<std::sync::Arc<Shadow>>)->bool
    {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = bound_dst.or_else(||crate::shadow::peek(dst as u64,len as u64)).filter(|s|!s.in_place()) else {
            return false;
        };
        // A bound source may still require a CPU upload (e.g. data
        // initialized by the title). Preserve the existing placed-copy
        // ordering and fallback; never substitute a different overlapping
        // allocation when the object itself supplied a native identity.
        let own=match bound_src {
            Some(s)=>(s.written() && !s.in_place()).then_some(s),
            None=>shaders_own(src,len),
        };
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64, false) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        unsafe { wait_for_all(host, &self.list) };
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        wait_for_all(host, &self.list);
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        unsafe { wait_for_all(host, &self.list) };
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
            source: own,
        }));
        deferred.title_written();
        self.changed_something();
        true
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for_all(host, &self.list);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let buffer = host.uav_buffer(len.next_multiple_of(1 << 16))?;
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}
