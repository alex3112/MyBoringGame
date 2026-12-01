//! NRMB canonical physical homes, independent of guest virtual aliases.
//!
//! Consumers: the native shared-RAM RAGE ring and dedicated XMem shared
//! allocations. The XMem/inplace
//! mapping supplies a generation-stable section identity and byte offset.
//! The table owns the native allocation reference; resolving a different
//! guest alias of the same physical interval returns that same reference.
//! No RAM mirror, dirty journal or copy is created by this table.
//!
//! GPU-local homes use the existing guarded resident engine for actual
//! transfers, with canonical ownership and producer fence held here.
//! The CPU physical allocation is retained until a later release-on-send
//! phase; it is not the authoritative version while a GPU write is pending.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryClass {
    RageRing,
    XmemShared,
    GpuLocal,
}

struct Home<B> {
    section: usize,
    end: u64,
    backing_offset: u64,
    class: MemoryClass,
    backing: Arc<B>,
}

pub(crate) struct HomeTable<B> {
    // (section generation, first physical byte) -> authoritative home.
    homes: BTreeMap<(u64, u64), Home<B>>,
}

impl<B> HomeTable<B> {
    pub(crate) const fn new() -> Self {
        Self { homes: BTreeMap::new() }
    }

    /// Reject overlapping homes; no implicit replacement of live storage.
    /// The caller verifies the physical mapping and backing extent first.
    pub(crate) fn install(&mut self, generation: u64, section: usize,
        offset: u64, len: u64, backing_offset: u64, class: MemoryClass,
        backing: Arc<B>) -> bool
    {
        let Some(end) = offset.checked_add(len) else { return false; };
        if len == 0 || backing_offset.checked_add(len).is_none() {
            return false;
        }
        if self.homes.range((generation, 0)..=(generation, u64::MAX))
            .any(|(&(_, start), home)| home.section != section
                || (start < end && offset < home.end))
        {
            return false;
        }
        self.homes.insert((generation, offset), Home {
            section, end, backing_offset, class, backing,
        });
        true
    }

    /// Resolve a complete physical interval, never by guest address alone.
    /// A request spanning two homes, a hole or a retired generation fails.
    pub(crate) fn resolve(&self, generation: u64, section: usize,
        offset: u64, len: u64, class: MemoryClass) -> Option<(Arc<B>, u64)>
    {
        if len == 0 { return None; }
        let end = offset.checked_add(len)?;
        let (&(_, start), home) = self.homes
            .range((generation, 0)..=(generation, offset)).next_back()?;
        if home.section != section || home.class != class || end > home.end {
            return None;
        }
        let bias = home.backing_offset.checked_add(offset - start)?;
        Some((home.backing.clone(), bias))
    }

    pub(crate) fn overlaps(&self,generation:u64,offset:u64,len:u64)->bool {
        let Some(end)=offset.checked_add(len) else {return true;};
        len!=0 && self.homes.range((generation,0)..=(generation,u64::MAX))
            .any(|(&(_,start),home)|start<end && offset<home.end)
    }

    /// Return the owners so the caller can retire them behind GPU fences.
    pub(crate) fn remove_generation(&mut self, generation: u64) -> Vec<Arc<B>> {
        let keys: Vec<_> = self.homes.range((generation, 0)..=(generation, u64::MAX))
            .map(|(&key, _)| key).collect();
        keys.into_iter().filter_map(|key| self.homes.remove(&key))
            .map(|home| home.backing).collect()
    }
}

pub(crate) static TABLE: Mutex<HomeTable<crate::vum::Backing>> =
    Mutex::new(HomeTable::new());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BufferPlacement {
    #[default]
    Compatibility,
    CpuVisible,
    LocalWriteCandidate,
}
impl BufferPlacement {
    pub(crate) fn from_intent(intent:crate::vum::placement::Intent,start:u64,len:u64)->Self {
        use crate::vum::placement::Intent;
        match intent {
            Intent::CpuUpload | Intent::CpuReadback => Self::CpuVisible,
            Intent::GpuWritable if start.is_multiple_of(LOCAL_PAGE) && len>=LOCAL_PAGE
                => Self::LocalWriteCandidate,
            _ => Self::Compatibility,
        }
    }
}
static POLICY_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) fn register_buffer(intent:crate::vum::placement::Intent,start:u64,len:u64)->BufferPlacement {
    if !crate::vum::demand::nrmb_on() || !crate::vum::placement::on() {
        return BufferPlacement::Compatibility;
    }
    let placement=BufferPlacement::from_intent(intent,start,len);
    if placement==BufferPlacement::LocalWriteCandidate {
        POLICY_STATS[0].fetch_add(1,Relaxed);
        POLICY_STATS[1].fetch_add(len,Relaxed);
    }
    placement
}
pub(crate) fn note_local_backing(bytes:u64) { POLICY_STATS[2].fetch_add(bytes,Relaxed); }
pub(crate) fn note_initial_candidate(admitted:bool) {
    POLICY_STATS[if admitted{4}else{3}].fetch_add(1,Relaxed);
}
pub(crate) fn note_scoped_fallback(published:usize,retained:usize) {
    POLICY_STATS[5].fetch_add(published as u64,Relaxed);
    POLICY_STATS[6].fetch_add(retained as u64,Relaxed);
}
pub(crate) const POLICY_COLUMNS:&[&str]=&[
    "nrmb_registered_local_candidates_cumulative",
    "nrmb_registered_local_candidate_bytes_cumulative",
    "nrmb_creation_policy_local_bytes_cumulative",
    "nrmb_initial_producer_candidates_cumulative",
    "nrmb_initial_producer_admissions_cumulative",
    "nrmb_scoped_fallback_pages_published_cumulative",
    "nrmb_scoped_fallback_page_retention_events_cumulative",
];
pub(crate) fn policy_audit()->[u64;7] {
    POLICY_STATS.each_ref().map(|n|n.load(Relaxed))
}

pub(crate) const COLUMNS: &[&str] = &[
    "nrmb_home_ring_count", "nrmb_home_ring_bytes",
    "nrmb_home_xmem_count", "nrmb_home_xmem_bytes",
    "nrmb_home_xmem_resolves_cumulative", "nrmb_home_xmem_misses_cumulative",
    "nrmb_home_vram_reserved_pages", "nrmb_home_vram_authoritative_bytes",
    "nrmb_home_vram_admissions_cumulative", "nrmb_home_vram_submissions_cumulative",
    "nrmb_home_vram_restored_pages_cumulative", "nrmb_home_vram_revoked_pages_cumulative",
];
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
pub(crate) static XMEM_RESOLVES: AtomicU64 = AtomicU64::new(0);
pub(crate) static XMEM_MISSES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn audit() -> [u64; 12] {
    let table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = [0; 12];
    for (&(_, start), home) in &table.homes {
        let index = match home.class {
            MemoryClass::RageRing => 0,
            MemoryClass::XmemShared => 2,
            MemoryClass::GpuLocal => unreachable!("local homes use the resident index"),
        };
        result[index] += 1;
        result[index+1] += home.end - start;
    }
    result[4] = XMEM_RESOLVES.load(Relaxed);
    result[5] = XMEM_MISSES.load(Relaxed);
    drop(table);
    let local = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
    for home in local.values() {
        if home.fence() == 0 { result[6] += 1; }
        else { result[7] += LOCAL_PAGE; }
    }
    result[8..].copy_from_slice(&LOCAL_STATS.each_ref().map(|n| n.load(Relaxed)));
    result
}

// The physical home registry has two typed indices: shared buffers and
// guarded device-local pages. The latter is not a second GPU allocation.
// A lease pins the existing D3D12 Shadow; the fence is the sole version
// authority for this page. Reservation (0) means RAM is still current.
const LOCAL_PAGE: u64 = 64 << 10;
type LocalKey = (u64, u64);
static LOCAL: Mutex<BTreeMap<LocalKey, Arc<LocalHome>>> = Mutex::new(BTreeMap::new());
static LOCAL_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) struct LocalHome {
    key: LocalKey,
    pub(crate) shadow: Arc<crate::shadow::Shadow>,
    pub(crate) offset: u64,
    fence: AtomicU64,
    class: MemoryClass,
}
impl LocalHome {
    pub(crate) fn fence(&self) -> u64 { self.fence.load(std::sync::atomic::Ordering::Acquire) }
    // Called under the resident engine STATE lock at a producer boundary.
    pub(crate) fn submitted(&self, fence: u64) {
        debug_assert!(fence != 0 && self.class == MemoryClass::GpuLocal);
        self.fence.store(fence, std::sync::atomic::Ordering::Release);
        LOCAL_STATS[1].fetch_add(1, Relaxed);
    }
    // Only after the GPU copy completed and all CPU aliases were restored.
    pub(crate) fn restored(&self) {
        let mut local = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
        assert!(local.get(&self.key).is_some_and(|h| std::ptr::eq(h.as_ref(), self)));
        local.remove(&self.key);
        LOCAL_STATS[if self.fence() == 0 { 3 } else { 2 }].fetch_add(1, Relaxed);
    }
}

pub(crate) fn reserve_local(generation: u64, physical: u64,
    shadow: Arc<crate::shadow::Shadow>, offset: u64, fence: u64) -> Option<Arc<LocalHome>>
{
    if physical%LOCAL_PAGE != 0 || offset.checked_add(LOCAL_PAGE).is_none() { return None; }
    let key = (generation,physical);
    // Shared RAM and local VRAM indices describe mutually exclusive
    // authority. Keep TABLE before LOCAL (same order as audit).
    let table=TABLE.lock().unwrap_or_else(|e|e.into_inner());
    if table.overlaps(generation,physical,LOCAL_PAGE) { return None; }
    let mut local = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
    if local.contains_key(&key) { return None; }
    let home = Arc::new(LocalHome { key, shadow, offset, fence: AtomicU64::new(fence),
        class: MemoryClass::GpuLocal });
    local.insert(key, home.clone());
    LOCAL_STATS[0].fetch_add(1, Relaxed);
    Some(home)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLASS: MemoryClass = MemoryClass::RageRing;

    #[test]
    fn creation_intent_is_a_hint_and_requires_complete_aligned_pages() {
        use crate::vum::placement::Intent;
        use BufferPlacement::*;
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10000,0x10000),LocalWriteCandidate);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10004,0x10000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10000,0x8000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuReadMostly,0x10000,0x10000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::CpuUpload,0x10000,0x10000),CpuVisible);
        assert_eq!(BufferPlacement::from_intent(Intent::CpuReadback,0x10000,0x10000),CpuVisible);
    }

    #[test]
    fn aliases_resolve_one_backing_with_exact_offsets() {
        let mut table = HomeTable::new();
        let backing = Arc::new(7);
        assert!(table.install(1, 4, 64, 128, 64, CLASS, backing.clone()));
        let (a, offset_a) = table.resolve(1, 4, 80, 16, CLASS).unwrap();
        let (b, offset_b) = table.resolve(1, 4, 96, 16, CLASS).unwrap();
        assert!(Arc::ptr_eq(&a, &backing) && Arc::ptr_eq(&a, &b));
        assert_eq!((offset_a, offset_b), (80, 96));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.resolve(1, 4, 191, 2, CLASS).is_none());
        assert!(table.resolve(1, 5, 80, 1, CLASS).is_none());
        assert!(table.resolve(2, 4, 80, 1, CLASS).is_none());
        assert!(table.resolve(1, 4, u64::MAX, 2, CLASS).is_none());
        assert!(table.resolve(1, 4, 80, 1, MemoryClass::XmemShared).is_none());
    }

    #[test]
    fn overlapping_homes_are_refused_and_generations_retire_independently() {
        let mut table = HomeTable::new();
        let backing = Arc::new(1);
        assert!(table.install(1, 4, 0, 64, 0, CLASS, backing.clone()));
        assert!(!table.install(1, 4, 32, 64, 32, CLASS, Arc::new(2)));
        assert!(!table.install(1, 5, 64, 64, 64, CLASS, Arc::new(2)));
        assert!(table.install(1, 4, 64, 64, 0, CLASS, Arc::new(3)));
        assert!(table.overlaps(1,63,2));
        assert!(!table.overlaps(1,128,64));
        assert!(!table.overlaps(2,63,2));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.install(2, 4, 0, 64, 0, CLASS, Arc::new(4)));
        assert_eq!(table.remove_generation(1).len(), 2);
        assert!(table.resolve(1, 4, 0, 1, CLASS).is_none());
        assert_eq!(*table.resolve(2, 4, 0, 1, CLASS).unwrap().0, 4);
    }
}
