//! VUM 1: a dedicated XMem allocation backed by one committed section.
//! The CPU mapping and a single native buffer use the same physical pages.
//! Logical buffers/windows retain their bounds and share the native buffer.
//! VUM 2 adds generation-stable physical section identities and a bounded,
//! opt-in direct backing for committed pool segments. Normal remappable
//! pool rendering stays on the legacy path pending descriptor rebinding.

pub(crate) mod virtual_address;
pub(crate) mod homes;
pub(crate) mod demand;
pub(crate) mod placement;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::Memory as mem;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

const PAGE: usize = 64 << 10;
const MIN: usize = 1 << 20;
const MAX: usize = 64 << 20;
const LIMIT: u64 = 256 << 20;

static NEXT: AtomicU64 = AtomicU64::new(1);
static CHARGED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static COUNT: AtomicU64 = AtomicU64::new(0);
// allocation attempts, admitted, driver refusals, binding views,
// eliminated refresh requests and their logical bytes, published ranges.
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub(crate) use crate::nrmb_home::SharedBacking as Backing;

use crate::nrmb_home::{DedicatedView,PoolAdmission,REGISTRY};

fn enabled() -> bool {
    crate::toggled!("VICTORY_VUM")
}

fn capacity() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_VUM_MB").ok()
        .and_then(|v| v.parse::<u64>().ok()).map(|v| v.min(1024) << 20).unwrap_or(LIMIT))
}

/// No GPU initialization from a title allocator: only use an existing host.
/// If any operation fails, nothing is published and the caller uses its
/// old private allocation path.
pub fn allocate(size: usize, attributes: u64) -> Option<usize> {
    if !enabled() || !(MIN..=MAX).contains(&size) { return None; }
    allocate_dedicated(size, attributes, false)
}

/// A committed CPU-visible buffer chooses its canonical RAM backing before
/// calling the title allocator. No header or second staging allocation.
pub(crate) fn allocate_cpu_resource(size: usize, alignment: usize) -> Option<usize> {
    if !cpu_resource_enabled() || generic_physical_experiment() || crate::inplace::level() != 0
        || !(PAGE..=MAX).contains(&size) || alignment > PAGE {
        return None;
    }
    CPU_RESOURCE_STATS[0].fetch_add(1, Relaxed);
    let result = allocate_dedicated(size, 0, true);
    CPU_RESOURCE_STATS[if result.is_some() { 1 } else { 2 }].fetch_add(1, Relaxed);
    if result.is_some() { CPU_RESOURCE_STATS[3].fetch_add(size as u64, Relaxed); }
    result
}

pub(crate) fn cpu_resource_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PC_MEMORY").is_some_and(|v| v == "1"))
}

// Attempts, admitted, fallbacks and cumulative logical bytes admitted.
static CPU_RESOURCE_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

// NRMB source allocation shares the section-import primitive, not the
// legacy mirroring or refresh machinery. Ownership is recorded by nrmb_owned.
pub(crate) fn allocate_rage_shared(size:usize)->Option<usize>{
    allocate_dedicated(size,0,true)
}

fn allocate_dedicated(size: usize, attributes: u64, low_address: bool) -> Option<usize> {
    let bytes = size.checked_next_multiple_of(PAGE)?;
    if bytes > MAX { return None; }
    STATS[0].fetch_add(1, Relaxed);
    let host = crate::host::existing_host()?;
    CHARGED.fetch_update(Relaxed, Relaxed, |n| n.checked_add(bytes as u64).filter(|&v| v <= capacity())).ok()?;
    let make = || -> Option<(usize, usize, ID3D12Heap, ID3D12Resource)> {
        let handle = unsafe { mem::CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(),
            mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, bytes as u32, std::ptr::null()) };
        if handle.is_null() { return None; }
        let base = if low_address {
            // Guest addresses remain CPU pointers and must fit the title's
            // 40-bit address fields. Host GPU addresses are translated later.
            let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: (1usize << 32) as *mut _,
                HighestEndingAddress: ((1usize << 40) - 1) as *mut _,
                // Zero requests the system's 64 KiB allocation granularity.
                // MapViewOfFile3 may reject an explicit granularity here.
                Alignment: 0,
            };
            let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
            parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
            // SAFETY: fresh section, synchronous call; requirements and the
            // parameter remain live, and the OS chooses a free address.
            unsafe { mem::MapViewOfFile3(handle,
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
                std::ptr::null(), 0, bytes, 0, mem::PAGE_READWRITE, &mut parameter, 1) }.Value as usize
        } else {
            // SAFETY: map the fresh committed section read/write.
            unsafe { mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, bytes) }.Value as usize
        };
        if base == 0 {
            if low_address && CPU_RESOURCE_STATS[2].load(Relaxed) == 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(),
                    "PC memory: low CPU address mapping refused; compatibility allocation");
            }
            unsafe { CloseHandle(handle); }
            return None;
        }
        let native = crate::inplace::open(&host.device, crate::inplace::From::Section(handle as usize))
            .and_then(|heap| crate::inplace::place(&host.device, &heap, 0, bytes as u64).map(|buffer| (heap, buffer)));
        match native {
            Ok((heap, buffer)) => Some((base, handle as usize, heap, buffer)),
            Err(e) => {
                if STATS[2].fetch_add(1, Relaxed) == 0 {
                    tracing::warn!(error = %e, "VUM: driver refused section backing; legacy allocation");
                }
                unsafe {
                    mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: base as *mut _ });
                    CloseHandle(handle);
                }
                None
            }
        }
    };
    let Some((base, handle, heap, buffer)) = make() else {
        CHARGED.fetch_sub(bytes as u64, Relaxed);
        return None;
    };
    let id = NEXT.fetch_add(1, Relaxed);
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    crate::host::name(&buffer, || format!("VUM section {id} ({bytes:#x} bytes)"));
    let backing = Arc::new(Backing { id, base, bytes, heap, buffer, gpu, physical: None, nrmb_ring: false, charge:&CHARGED });
    // Register the CPU mapping with existing alias-aware guards so that a
    // legacy texture or crossing view can still observe updates.
    {
        let _mapping = crate::watch::title_memory_remapping();
        crate::watch::title_memory_remapped(base, bytes);
        crate::inplace::title_memory_section(handle, bytes as u64, true);
        crate::inplace::title_memory_view(base, bytes, handle, 0);
        let generation = crate::inplace::section_generation(handle);
        let installed = generation.is_some_and(|generation|
            REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).install_dedicated(base,
                DedicatedView{handle,generation,bytes,id,attributes},backing.clone()));
        if !installed {
            crate::watch::title_memory_unmapping(base, bytes);
            crate::inplace::title_memory_section_gone(handle);
            unsafe {
                mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: base as *mut _ });
                CloseHandle(handle as _);
            }
            tracing::warn!(id, "NRMB: dedicated home registration refused");
            return None;
        }
        LIVE.fetch_add(bytes as u64, Relaxed);
        COUNT.fetch_add(1, Relaxed);
    }
    STATS[1].fetch_add(1, Relaxed);
    tracing::info!(id, base = format_args!("{base:#x}"), bytes, attributes = format_args!("{attributes:#x}"), "NRMB: dedicated XMem shared home active");
    Some(base)
}

/// Release the CPU view. The native heap is retained by recorded lists,
/// and the section remains alive through their native references.
pub fn release(base: usize) -> bool {
    let _mapping = crate::watch::title_memory_remapping();
    let allocation = REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).dedicated.remove(&base);
    let Some(allocation) = allocation else { return false; };
    let bytes = allocation.bytes;
    crate::watch::title_memory_unmapping(base, bytes);
    crate::shadow::in_place_let_go(base as u64, bytes as u64);
    let unmapped = unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: base as *mut _ }) };
    if unmapped == 0 {
        // Keep ownership rather than closing a section still mapped.
        crate::inplace::title_memory_view(base, bytes, allocation.handle, 0);
        REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).dedicated.insert(base, allocation);
        tracing::error!(base, "VUM: unable to unmap dedicated allocation");
        return false;
    }
    crate::inplace::title_memory_section_gone(allocation.handle);
    unsafe { CloseHandle(allocation.handle as _); }
    LIVE.fetch_sub(bytes as u64, Relaxed);
    COUNT.fetch_sub(1, Relaxed);
    tracing::debug!(id = allocation.id, attributes = format_args!("{:#x}", allocation.attributes), "NRMB: dedicated CPU view released");
    // title_memory_section_gone retires the canonical home; recorded lists
    // keep their own references until the existing GPU fences complete.
    true
}

pub(crate) fn place_for(start: u64, len: u64) -> Option<(crate::inplace::Placed, Arc<Backing>)> {
    if len == 0 { return None; }
    let start = usize::try_from(start).ok()?;
    let end = start.checked_add(usize::try_from(len).ok()?)?;
    let dedicated = if COUNT.load(Relaxed)==0{None}else{
        let resolved=REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).resolve_dedicated(start,len);
        if resolved.is_some(){crate::nrmb_home::XMEM_RESOLVES.fetch_add(1,Relaxed);}
        else{crate::nrmb_home::XMEM_MISSES.fetch_add(1,Relaxed);}
        resolved
    };
    let (backing, bias) = dedicated.or_else(|| pool_backing(start, end - start))?;
    let placed = crate::inplace::Placed { buffer: backing.buffer.clone(), heap: backing.heap.clone(),
        gpu: backing.gpu + bias, bias };
    STATS[3].fetch_add(1, Relaxed);
    Some((placed, backing))
}

pub(crate) fn overlaps(from: usize, to: usize) -> bool {
    if from >= to { return false; }
    if COUNT.load(Relaxed) != 0 {
        let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        if registry.dedicated.range(..to).next_back().is_some_and(|(&base,a)| base + a.bytes > from) {
            return true;
        }
    }
    // Generic VUM retains its conservative policy. NRMB-only mode
    // waits for a direct physical writer only on its actual physical
    // home, including aliases at other guest addresses.
    if POOL_COUNT.load(Relaxed) == 0 { return false; }
    if generic_physical_experiment() {
        return crate::inplace::shown_bytes(from,to-from).is_some_and(|n| n != 0);
    }
    let Some(r) = NRMB_RING_LAYOUT.get() else { return false; };
    if ring_fast() && from < r.end && r.start < to { return true; }
    crate::inplace::physical_intersects(from,to-from,r.section,r.generation,
        r.offset,(r.end-r.start) as u64)
}

pub(crate) fn intersections(ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    if COUNT.load(Relaxed) == 0 { return Vec::new(); }
    let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    let map=&registry.dedicated;
    let mut result = Vec::new();
    for &(from,to) in ranges {
        if from >= to { continue; }
        let first = map.range(..=from).next_back().map(|(&base,_)| base).unwrap_or(from);
        for (&base,a) in map.range(first..to) {
            let at = base.max(from);
            let end = (base + a.bytes).min(to);
            if at < end { result.push((at,end)); }
        }
    }
    result.sort_unstable();
    result
}

pub(crate) fn refresh_omitted(len: usize) {
    STATS[4].fetch_add(1, Relaxed);
    STATS[5].fetch_add(len as u64, Relaxed);
}

/// Called only after the actual native fence completes, before publishing
/// the guest fence. The bytes are already in the CPU mapping; only old
/// fallback copies/texture views need a journal notification. Never mark
/// a recycled virtual address from an old flight.
pub(crate) fn landed(backing: &Backing, guest_start: u64, bias: u64, ranges: &[(usize, usize)]) {
    let _mapping = crate::watch::title_memory_reading();
    if let Some((section,generation)) = backing.physical {
        // Use the physical coordinates captured by the recording, not the
        // mapping currently visible at its original guest address.
        let mut aliases = Vec::new();
        for &(from,to) in ranges {
            let from = (from as u64).max(guest_start);
            if from >= to as u64 { continue; }
            let Some(offset) = bias.checked_add(from-guest_start) else { continue; };
            let len = (to as u64-from).min((backing.bytes as u64).saturating_sub(offset));
            aliases.extend(crate::inplace::physical_aliases(section,generation,offset,len));
        }
        aliases.sort_unstable();
        let mut joined: Vec<(usize,usize)> = Vec::new();
        for (a,b) in aliases {
            if let Some(last) = joined.last_mut() && a <= last.1 { last.1 = last.1.max(b); }
            else { joined.push((a,b)); }
        }
        for (a,b) in joined {
            crate::watch::wrote(a,b-a);
            crate::descriptor::host::remapped(a,b-a);
            POOL_STATS[5].fetch_add(1, Relaxed);
        }
        return;
    }
    let current = REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).dedicated
        .get(&backing.base).is_some_and(|a| a.id == backing.id);
    if !current { return; }
    let mut spans = ranges.to_vec();
    spans.sort_unstable();
    let mut joined: Vec<(usize,usize)> = Vec::new();
    for (from,to) in spans {
        let from = from.max(backing.base);
        let to = to.min(backing.base + backing.bytes);
        if from >= to { continue; }
        if let Some(last) = joined.last_mut() && from <= last.1 {
            last.1 = last.1.max(to);
        } else { joined.push((from,to)); }
    }
    for (from,to) in joined {
        let pages: Vec<usize> = (from / 4096..to.div_ceil(4096)).collect();
        crate::watch::landed_beside(&pages, &[(from,to-from)]);
        STATS[6].fetch_add(1, Relaxed);
    }
}

// Separate budget: pool segments must not evict dedicated VUM1 allocations.
// Only the experiment creates committed pool segments and admits them.
static POOL_CHARGED: AtomicU64 = AtomicU64::new(0);
static POOL_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static POOL_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn generic_physical_experiment() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| enabled() && std::env::var_os("VICTORY_VUM_PHYSICAL").is_some_and(|v| v == "1"))
}

// Enable the existing generation/alias/fence safeguards whenever a
// native NRMB ring may bind. The public HLE allocation switch below is
// deliberately kept separate: it must not admit unrelated pools.
pub fn physical_experiment() -> bool {
    generic_physical_experiment() || NRMB_RING_LAYOUT.get().is_some()
}

pub fn physical_budget() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_VUM_PHYSICAL_MB").ok()
        .and_then(|v| v.parse::<u64>().ok()).map(|n| n.min(512) << 20).unwrap_or(128 << 20))
}

/// Register only committed segments deliberately created by XMem, not the
/// dedicated VUM1 allocations or the legacy multi-GiB reserved sections.
pub fn register_pool(section: usize, bytes: u64) {
    if !generic_physical_experiment() { return; }
    let Some(generation) = crate::inplace::section_generation(section) else { return; };
    REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).pools.insert(generation,
        PoolAdmission { section, bytes, refused: false, nrmb_ring: false });
    POOL_COUNT.fetch_add(1, Relaxed);
    POOL_STATS[0].fetch_add(1, Relaxed);
}


const NRMB_RING_LIMIT: u64 = 256 << 20;
static NRMB_RING_CHARGED: AtomicU64 = AtomicU64::new(0);
static NRMB_RING_STATS: [AtomicU64; 17] = [const { AtomicU64::new(0) }; 17];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RingLayout {
    start: usize,
    end: usize,
    constant_end: usize,
    aux_a: usize,
    aux_b: usize,
    section: usize,
    generation: u64,
    offset: u64,
}
static NRMB_RING_LAYOUT: std::sync::OnceLock<RingLayout> = std::sync::OnceLock::new();

// The initializer proves the complete canonical range once. A mapping
// mutation touching it invalidates that proof for the rest of the run.
// Never reset the epoch: old GPU addresses may still be in closed lists.
static RING_EPOCH: AtomicU64 = AtomicU64::new(1);
// A separate proof for the virtual-only copy planner: every physical
// byte of the ring must have precisely its original guest view.
static RING_EXCLUSIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RING_ROUTE_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(crate) fn ring_route() -> bool {
    ring_fast() && RING_EXCLUSIVE.load(std::sync::atomic::Ordering::Acquire)
        && !crate::shadow::physical_alias_live()
}

// Only canonical, bounded accesses can be routed. A whole-heap UAV
// remains a whole-heap writer; these classes describe consumers, not
// guessed write bounds.
/// Source qualification only; native ownership is resolved by NRMB.
pub(crate) fn ring_constant_ticket(address:u64)->Option<MappingTicket>{
    ring_constant_range_ticket(address,64<<10)
}

// A descriptor has a known padded byte extent, unlike a root CBV.
// Do not require 64 KiB for a small CBV near the end of the constant region.
pub(crate) fn ring_constant_range_ticket(address:u64,len:u64)->Option<MappingTicket>{
    if !ring_fast() || !RING_EXCLUSIVE.load(std::sync::atomic::Ordering::Acquire){return None;}
    NRMB_RING_LAYOUT.get()?.constant_range_ticket(address,len)
}

// Only the already established canonical ring is eligible for the new
// direct consumers. Never infer a native home from a guest VA alone.
pub(crate) fn direct_ring_on()->bool {
    static ON:std::sync::OnceLock<bool>=std::sync::OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_NATIVE_RING_CONSUMERS").is_none_or(|v|v!="0"))
        && ring_fast() && RING_EXCLUSIVE.load(std::sync::atomic::Ordering::Acquire)
}
pub(crate) fn ring_buffer_ticket(address:u64,len:u64)->Option<MappingTicket>{
    if !direct_ring_on(){return None;}
    let r=NRMB_RING_LAYOUT.get()?;
    if !r.canonical(address,len){return None;}
    Some(MappingTicket{section:r.section,generation:r.generation,start:address,len,
        offset:r.offset.checked_add(address-r.start as u64)?})
}

pub(crate) fn ring_range(at: usize, len: usize) -> bool {
    NRMB_RING_LAYOUT.get().is_some_and(|r| r.canonical(at as u64,len as u64))
}

pub(crate) fn ring_alias_added(at: usize,len: usize,section: usize,offset: u64) {
    let Some(r) = NRMB_RING_LAYOUT.get() else { return; };
    if section != r.section || len == 0 { return; }
    let from = offset.max(r.offset);
    let to = offset.saturating_add(len as u64).min(r.offset + (r.end-r.start) as u64);
    if from >= to { return; }
    if (at as u64).checked_add(from-offset) != (r.start as u64).checked_add(from-r.offset) {
        if RING_EXCLUSIVE.swap(false,std::sync::atomic::Ordering::AcqRel) {
            crate::descriptor::host::native_generation_gone(r.generation);
            tracing::warn!(at,len,offset,"NRMB ring acquired an extra guest alias; native copy routing disabled");
        }
    }
}

pub(crate) fn ring_route_note(at:usize,len:usize,copy:bool) {
    let Some(r)=NRMB_RING_LAYOUT.get() else { return; };
    let end=at.saturating_add(len);
    let class=if at>=r.start && end<=r.constant_end {0}
        else if at>=r.aux_a && end<=r.end {1}
        else {2};
    RING_ROUTE_STATS[class].fetch_add(1,Relaxed);
    RING_ROUTE_STATS[3].fetch_add(len as u64,Relaxed);
    if copy { RING_ROUTE_STATS[4].fetch_add(1,Relaxed); }
}
pub(crate) const NRMB_RING_ROUTE_COLUMNS: &[&str] = &[
    "nrmb_ring_exclusive_guest_view",
    "nrmb_ring_gpu_constant_reads_cumulative",
    "nrmb_ring_gpu_aux_reads_cumulative",
    "nrmb_ring_gpu_other_reads_cumulative",
    "nrmb_ring_gpu_snapshot_bytes_cumulative",
    "nrmb_ring_gpu_source_copies_cumulative",
];
pub(crate) fn nrmb_ring_route_audit() -> [u64;6] {
    let [constants,aux,other,bytes,copies]=RING_ROUTE_STATS.each_ref().map(|n|n.load(Relaxed));
    [u64::from(ring_route()),constants,aux,other,bytes,copies]
}
static RING_FAST_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn ring_fast() -> bool {
    !generic_physical_experiment() && NRMB_RING_LAYOUT.get().is_some()
        && RING_EPOCH.load(std::sync::atomic::Ordering::Acquire) == 1
}

pub(crate) fn full_mapping_validation() -> bool {
    physical_experiment() && !ring_fast()
}

fn invalidate_ring() {
    // Saturation is intentional: no wrap to the initial valid epoch.
    let old = RING_EPOCH.fetch_update(
        std::sync::atomic::Ordering::AcqRel, Relaxed,
        |v| Some(v.saturating_add(1))).unwrap_or_else(|v| v);
    if old == 1 {
        if let Some(r)=NRMB_RING_LAYOUT.get(){
            crate::descriptor::host::native_generation_gone(r.generation);
        }
        tracing::warn!("NRMB ring mapping changed: exact validation restored for this run");
    }
}

// Call on actual view replacement/removal, including the full removed
// view, not merely the requested subrange. The registry writer orders
// the notification before the mapping metadata changes.
pub(crate) fn ring_mapping_changed(at: usize, len: usize) {
    if len != 0 && NRMB_RING_LAYOUT.get().is_some_and(|r|
        at < r.end && r.start < at.saturating_add(len))
    { invalidate_ring(); }
}

pub(crate) fn ring_section_changed(section: usize) {
    if NRMB_RING_LAYOUT.get().is_some_and(|r| r.section == section) {
        invalidate_ring();
    }
}

pub(crate) fn ring_fast_recording() { RING_FAST_STATS[0].fetch_add(1, Relaxed); }
pub(crate) fn ring_fast_heap() { RING_FAST_STATS[1].fetch_add(1, Relaxed); }
pub(crate) fn ring_fast_send() { RING_FAST_STATS[2].fetch_add(1, Relaxed); }

pub(crate) const NRMB_RING_FAST_COLUMNS: &[&str] = &[
    "nrmb_ring_mapping_epoch",
    "nrmb_ring_fast_recording_passes_cumulative",
    "nrmb_ring_fast_heap_passes_cumulative",
    "nrmb_ring_fast_sends_cumulative",
];
pub(crate) fn nrmb_ring_fast_audit() -> [u64; 4] {
    [if NRMB_RING_LAYOUT.get().is_some() { RING_EPOCH.load(Relaxed) } else { 0 },
        RING_FAST_STATS[0].load(Relaxed), RING_FAST_STATS[1].load(Relaxed),
        RING_FAST_STATS[2].load(Relaxed)]
}

pub(crate) const NRMB_RING_COLUMNS: &[&str] = &[
    "nrmb_ring_candidate_bytes_cumulative",
    "nrmb_ring_layout_validated",
    "nrmb_ring_native_bytes",
    "nrmb_ring_open_failures_cumulative",
    "nrmb_ring_native_binds_cumulative",
    "nrmb_ring_refreshes_omitted_cumulative",
    "nrmb_ring_refresh_bytes_omitted_cumulative",
    "nrmb_ring_init_entered",
    "nrmb_ring_origin_unavailable",
    "nrmb_ring_reservation_outside_origin",
    "nrmb_ring_reservation_matched",
    "nrmb_ring_physical_calls_outside_origin",
    "nrmb_ring_physical_calls_matched",
    "nrmb_ring_selected_physical_pages",
    "nrmb_ring_init_finished",
    "nrmb_ring_initial_reordered_pages",
    "nrmb_ring_initial_blocked_pages",
];

pub fn nrmb_ring_event(event: usize, value: u64) {
    if event < 10 { NRMB_RING_STATS[7 + event].fetch_add(value, Relaxed); }
}

pub(crate) fn nrmb_ring_audit() -> [u64; 17] {
    let mut result = NRMB_RING_STATS.each_ref().map(|n| n.load(Relaxed));
    result[2] = NRMB_RING_CHARGED.load(Relaxed);
    result
}

pub fn nrmb_register_ring_section(section: usize, bytes: u64) {
    if bytes == 0 || bytes > NRMB_RING_LIMIT { return; }
    let Some(generation) = crate::inplace::section_generation(section) else { return; };
    REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).pools.insert(generation,
        PoolAdmission { section, bytes, refused: false, nrmb_ring: true });
    POOL_COUNT.fetch_add(1, Relaxed);
    NRMB_RING_STATS[0].fetch_add(bytes, Relaxed);
}

fn ring_bounds(base: usize, size: usize, layout: [usize; 7]) -> Option<(usize, usize)> {
    let [main, descriptors, cpu, gpu, constants, aux_a, aux_b] = layout;
    let end = base.checked_add(size)?;
    let constant_end = cpu.checked_add(constants)?;
    if main != base || descriptors == 0 || constants == 0
        || main.checked_add(descriptors)? != cpu || cpu != gpu
        || cpu % PAGE != 0 || end % PAGE != 0
        || constant_end > aux_a || aux_a > aux_b || aux_b >= end
        || size as u64 > NRMB_RING_LIMIT
    {
        return None;
    }
    Some((cpu, end))
}

/// Bind no memory on the basis of size alone. RAGE's actual globals and
/// a generation-stable, committed, contiguous physical run must agree.
pub fn nrmb_ring_layout(base: usize, size: usize, section: usize, layout: [usize; 7], inferred: bool,
    admitted_bytes: u64) {
    let Some((start, end)) = ring_bounds(base, size, layout) else {
        tracing::warn!(base = format_args!("{base:#x}"), size, ?layout,
            "NRMB ring fallback: incompatible RAGE layout");
        return;
    };
    // The descriptor prefix is not a native buffer. Its mapping is
    // irrelevant to the proof of the actual constant + auxiliary resource.
    // All bytes of that resource must still be a single committed run
    // of the selected section and lie within the pages admitted at source.
    // The HLE initializer has returned from its mapping calls. Pin the
    // mapping registry through proof publication so no writer can change
    // the canonical run between the proof and enabling the fast path.
    let _mapping = crate::watch::title_memory_reading();
    let Some(run) = crate::inplace::physical_run(start, end - start) else {
        tracing::warn!(start = format_args!("{start:#x}"), bytes = end-start,
            coverage = ?crate::inplace::physical_coverage(start, end-start),
            first = ?crate::inplace::physical_run(start, PAGE),
            last = ?crate::inplace::physical_run(end-PAGE, PAGE),
            "NRMB ring fallback: resource is not a single physical run");
        return;
    };
    if !run.committed || run.section != section || run.bytes > NRMB_RING_LIMIT
        || !run.offset.checked_add((end-start) as u64).is_some_and(|end| end <= admitted_bytes)
    {
        tracing::warn!(?run, admitted_bytes, "NRMB ring fallback: candidate section does not own the ring");
        return;
    }
    let candidate = REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).pools
        .get(&run.generation).is_some_and(|p| p.nrmb_ring && p.section == section);
    if !candidate { return; }
    let value = RingLayout { start, end, constant_end:start+layout[4],
        aux_a:layout[5], aux_b:layout[6], section, generation: run.generation, offset: run.offset };
    let exclusive=crate::inplace::physical_aliases(section,run.generation,run.offset,(end-start) as u64)
        == vec![(start,end)];
    // The mapping read lock is held through publication. No re-enable
    // after a later alias or remap invalidates the initial proof.
    if NRMB_RING_LAYOUT.get().is_none() {
        RING_EXCLUSIVE.store(exclusive,std::sync::atomic::Ordering::Release);
    }
    if NRMB_RING_LAYOUT.set(value).is_ok() {
        tracing::info!(exclusive,constant_bytes=value.constant_end-start,
            aux_a=value.aux_a,aux_b=value.aux_b,"NRMB ring logical regions");
        NRMB_RING_STATS[1].store(1, Relaxed);
        tracing::info!(?value, inferred, bytes = end-start, "NRMB ring physical layout validated");
    }
}

impl RingLayout {
    fn constant_ticket(&self,address:u64)->Option<MappingTicket>{
        self.constant_range_ticket(address,64<<10)
    }
    fn constant_range_ticket(&self,address:u64,len:u64)->Option<MappingTicket>{
        if len==0 || len>64<<10 || address<self.start as u64 || address.checked_add(len)?>self.constant_end as u64{return None;}
        Some(MappingTicket{section:self.section,generation:self.generation,start:address,len,
            offset:self.offset.checked_add(address-self.start as u64)?})
    }
    fn canonical(&self, start: u64, len: u64) -> bool {
        len != 0 && start >= self.start as u64
            && start.checked_add(len).is_some_and(|end| end <= self.end as u64)
    }

    fn proves(&self, ticket: MappingTicket) -> bool {
        self.canonical(ticket.start, ticket.len)
            && ticket.section == self.section && ticket.generation == self.generation
            && self.offset.checked_add(ticket.start - self.start as u64) == Some(ticket.offset)
    }

    fn contains(&self, run: crate::inplace::PhysicalRun, len: usize) -> bool {
        run.section == self.section && run.generation == self.generation
            && run.offset >= self.offset
            && run.offset.checked_add(len as u64).is_some_and(|end|
                end <= self.offset + (self.end - self.start) as u64)
    }
}

pub(crate) fn nrmb_ring_refresh_omitted(len: usize) {
    NRMB_RING_STATS[5].fetch_add(1, Relaxed);
    NRMB_RING_STATS[6].fetch_add(len as u64, Relaxed);
}

#[cfg(test)]
#[test]
fn nrmb_ring_layout_rejects_relocation_and_outside_auxiliary_regions() {
    let base = 0x10000000;
    let size = 185 << 20;
    let cpu = base + (11 << 20);
    let aux_a = cpu + (128 << 20);
    let aux_b = aux_a + (16 << 20);
    let layout = [base, 11 << 20, cpu, cpu, 128 << 20, aux_a, aux_b];
    assert_eq!(ring_bounds(base, size, layout), Some((cpu, base + size)));
    let mut bad = layout;
    bad[3] += PAGE;
    assert_eq!(ring_bounds(base, size, bad), None);
    bad = layout;
    bad[6] = base + size;
    assert_eq!(ring_bounds(base, size, bad), None);
    bad = layout;
    bad[4] = size;
    assert_eq!(ring_bounds(base, size, bad), None);
}

pub(crate) fn pool_gone(generation: u64) {
    if POOL_COUNT.load(Relaxed) == 0 && COUNT.load(Relaxed) == 0 { return; }
    // Pool admission and native ownership retire together. The driver
    // references are retired outside the registry lock.
    let (gone, homes)={
        let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        let gone=registry.pools.remove(&generation);
        let homes=registry.remove_generation(generation);
        (gone,homes)
    };
    if gone.is_some() { POOL_COUNT.fetch_sub(1, Relaxed); }
    if !homes.is_empty(){crate::descriptor::host::native_generation_gone(generation);}
    for backing in homes { crate::host::retire(backing); }
}

fn pool_backing(start: usize, len: usize) -> Option<(Arc<Backing>, u64)> {
    if POOL_COUNT.load(Relaxed) == 0 || !physical_experiment() { return None; }
    // In NRMB-only mode no noncanonical alias can become a native
    // recording ticket. Aliases still have the ordinary copy path and
    // physical dependency/publication tracking. Generic VUM is unchanged.
    if !generic_physical_experiment()
        && !NRMB_RING_LAYOUT.get().is_some_and(|r| r.canonical(start as u64,len as u64))
    { return None; }
    let run = crate::inplace::physical_run(start,len)?;
    if !run.committed { return None; }
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    let entry=registry.pools.get(&run.generation).copied()?;
    if entry.section!=run.section || entry.bytes!=run.bytes || entry.refused{return None;}
    let class=if entry.nrmb_ring {crate::nrmb_home::MemoryClass::RageRing}
        else {crate::nrmb_home::MemoryClass::PhysicalShared};
    let (offset,extent)=if entry.nrmb_ring {
        let layout=NRMB_RING_LAYOUT.get()?;
        if run.bytes>NRMB_RING_LIMIT || !layout.contains(run,len){return None;}
        if !generic_physical_experiment() && !layout.proves(MappingTicket{
            section:run.section,generation:run.generation,start:start as u64,len:len as u64,offset:run.offset
        }){return None;}
        (layout.offset,(layout.end-layout.start) as u64)
    }else{
        if !generic_physical_experiment() || run.bytes>MAX as u64{return None;}
        (0,run.bytes)
    };
    let existing=registry.resolve(run.generation,run.section,run.offset,len as u64,class);
    if entry.nrmb_ring && existing.is_none(){
        let layout=NRMB_RING_LAYOUT.get()?;
        if start!=layout.start || len!=layout.end-layout.start{return None;}
    }
    let charged = if entry.nrmb_ring { &NRMB_RING_CHARGED } else { &POOL_CHARGED };
    let budget = if entry.nrmb_ring { NRMB_RING_LIMIT } else { physical_budget() };
    let (backing, bias) = if let Some((backing, bias)) = existing {
        POOL_STATS[3].fetch_add(1, Relaxed);
        (backing, bias)
    } else {
        let host = crate::host::existing_host()?;
        POOL_STATS[1].fetch_add(1, Relaxed);
        charged.fetch_update(Relaxed, Relaxed, |n| n.checked_add(run.bytes)
            .filter(|&v| v <= budget)).ok()?;
        let native = crate::inplace::open(&host.device, crate::inplace::From::Section(run.section))
            .and_then(|heap| crate::inplace::place(&host.device, &heap, 0, run.bytes).map(|buffer| (heap,buffer)));
        let (heap, buffer) = match native {
            Ok(native) => native,
            Err(e) => {
                charged.fetch_sub(run.bytes, Relaxed);
                if entry.nrmb_ring {
                    NRMB_RING_STATS[3].fetch_add(1, Relaxed);
                    tracing::warn!(error = %e, "NRMB ring fallback: native D3D12 backing refused");
                }
                if let Some(p)=registry.pools.get_mut(&run.generation){p.refused=true;}
                POOL_STATS[2].fetch_add(1, Relaxed);
                tracing::warn!(error = %e, generation = run.generation, "VUM 2: native physical segment refused");
                return None;
            }
        };
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let id = NEXT.fetch_add(1, Relaxed);
        let backing = Arc::new(Backing { id, base: 0, bytes: run.bytes as usize, heap,buffer,gpu,
            physical: Some((run.section,run.generation)), nrmb_ring: entry.nrmb_ring,charge:charged });
        if !registry.install(run.generation,run.section,offset,extent,offset,class,backing.clone()){
            if let Some(p)=registry.pools.get_mut(&run.generation){p.refused=true;}
            tracing::warn!(generation=run.generation,"NRMB shared pool: conflicting native home");
            return None;
        }
        tracing::info!(id,generation=run.generation,bytes=run.bytes,home_offset=offset,home_bytes=extent,
            ring=entry.nrmb_ring,"NRMB shared physical home installed");
        (backing, run.offset)
    };
    registry.pool_views.entry(start).and_modify(|end|*end=(*end).max(start+len)).or_insert(start+len);
    drop(registry);
    POOL_STATS[4].fetch_add(1, Relaxed);
    if backing.nrmb_ring { NRMB_RING_STATS[4].fetch_add(1, Relaxed); }
    Some((backing, bias))
}

/// Only used by the experimental direct pool path. Remove VA associations
/// on remap, but retain the physical backing itself and in-flight resources.
pub(crate) fn pool_remapping(at: usize,len: usize) -> bool {
    if !physical_experiment() || len == 0 { return false; }
    let end = at.saturating_add(len);
    if !generic_physical_experiment()
        && !NRMB_RING_LAYOUT.get().is_some_and(|r| at < r.end && r.start < end)
    { return false; }
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    let bound=&mut registry.pool_views;
    let old: Vec<usize> = bound.range(..end).filter(|(_,b)| **b > at).map(|(&a,_)| a).collect();
    if old.is_empty() { return false; }
    for a in old { bound.remove(&a); }
    if POOL_STATS[6].fetch_add(1, Relaxed) == 0 {
        tracing::warn!("VUM 2 experimental: a bound pool view was remapped; old recorded GPU addresses are not retargeted");
    }
    true
}

/// Immutable identity of a GPU binding, including its actual offset in
/// the native buffer. Never resolve a recorded GPU address from its VA
/// alone: a remap can keep the same resource but change the offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MappingTicket {
    pub(crate) section: usize,
    pub(crate) generation: u64,
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) offset: u64,
}

impl MappingTicket {
    pub(crate) fn current(self) -> bool {
        if ring_fast() && NRMB_RING_LAYOUT.get().is_some_and(|r| r.proves(self)) {
            return true;
        }
        crate::inplace::physical_run(self.start as usize,self.len as usize)
            .is_some_and(|r| r.section == self.section && r.generation == self.generation && r.offset == self.offset)
    }
    pub(crate) fn span(self, from: usize, to: usize) -> Option<PhysicalSpan> {
        let a = (from as u64).max(self.start);
        let b = (to as u64).min(self.start.checked_add(self.len)?);
        if a >= b { return None; }
        Some(PhysicalSpan { section:self.section,generation:self.generation,
            from:self.offset.checked_add(a-self.start)?, to:self.offset.checked_add(b-self.start)? })
    }
}

#[test]
fn ring_proof_requires_exact_canonical_mapping() {
    let r = RingLayout {start:0x10000,end:0x40000,constant_end:0x20000,
        aux_a:0x20000,aux_b:0x30000,section:7,generation:9,offset:0x20000};
    let t = MappingTicket {section:7,generation:9,start:0x20000,len:0x10000,offset:0x30000};
    assert!(r.proves(t));
    assert!(!r.proves(MappingTicket{offset:0x20000,..t}));
    assert!(!r.proves(MappingTicket{generation:10,..t}));
    assert!(!r.proves(MappingTicket{section:8,..t}));
    assert!(!r.proves(MappingTicket{start:0x80000,..t}));
    assert!(!r.proves(MappingTicket{len:0x30000,..t}));
    assert!(!r.proves(MappingTicket{len:0,..t}));
}

#[test]
fn root_constant_ticket_requires_complete_constant_region(){
    let r=RingLayout{start:0x10000,end:0x50000,constant_end:0x30000,
        aux_a:0x30000,aux_b:0x40000,section:7,generation:9,offset:0x80000};
    let t=r.constant_ticket(0x20000).unwrap();
    assert_eq!((t.offset,t.len),(0x90000,0x10000));
    assert!(r.proves(t));
    assert!(r.constant_ticket(0x20001).is_none());
    assert!(r.constant_ticket(0xffff).is_none());
    assert!(r.constant_ticket(u64::MAX).is_none());
    let small=r.constant_range_ticket(0x2ff00,256).unwrap();
    assert_eq!((small.offset,small.len),(0x9ff00,256));
    assert!(r.proves(small));
    assert!(r.constant_range_ticket(0x2ff00,512).is_none());
    assert!(r.constant_range_ticket(0x20000,0).is_none());
    assert!(r.constant_range_ticket(0x10000,65537).is_none());
    assert!(r.constant_range_ticket(u64::MAX,256).is_none());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PhysicalSpan {
    section: usize,
    generation: u64,
    from: u64,
    to: u64,
}
impl PhysicalSpan {
    pub(crate) fn canonical_ring(self) -> bool {
        NRMB_RING_LAYOUT.get().is_some_and(|r| self.section==r.section
            && self.generation==r.generation && self.from>=r.offset && self.from<self.to
            && self.to<=r.offset+(r.end-r.start) as u64)
    }
    pub(crate) fn aliases(self) -> Vec<(usize,usize)> {
        crate::inplace::physical_aliases(self.section,self.generation,self.from,self.to-self.from)
    }
    pub(crate) fn from_run(section:usize,generation:u64,from:u64,to:u64)->Self {
        Self{section,generation,from,to}
    }
    pub(crate) fn intersects(self,other:Self)->bool {
        self.section==other.section && self.generation==other.generation
            && self.from<other.to && other.from<self.to
    }
}

pub(crate) fn join_physical(spans: &mut Vec<PhysicalSpan>) {
    spans.sort_unstable();
    let mut kept = 0;
    for i in 0..spans.len() {
        let next = spans[i];
        if kept != 0 && spans[kept-1].section == next.section
            && spans[kept-1].generation == next.generation && next.from <= spans[kept-1].to {
            spans[kept-1].to = spans[kept-1].to.max(next.to);
        } else {
            spans[kept] = next;
            kept += 1;
        }
    }
    spans.truncate(kept);
}

pub(crate) fn ticket(backing: &Backing,start: u64,len: u64,bias: u64) -> Option<MappingTicket> {
    let (section,generation) = backing.physical?;
    Some(MappingTicket { section,generation,start,len,offset:bias })
}

pub(crate) fn mapping_current(backing: &Backing, start: u64, len: u64, bias: u64) -> bool {
    ticket(backing,start,len,bias).is_none_or(MappingTicket::current)
}

// Exact capture from descriptor creation, not a second guest lookup.
// Only persistent heap descriptors use this capture. Dynamic slots are
// private to their recording; their retained shadows are validated below.
thread_local! {
    static CAPTURE: std::cell::Cell<Option<MappingTicket>> = const { std::cell::Cell::new(None) };
}
pub(crate) fn capture_begin() { CAPTURE.set(None); }
pub(crate) fn capture_ticket(ticket: Option<MappingTicket>) { CAPTURE.set(ticket); }
pub(crate) fn capture_end() -> Option<MappingTicket> { CAPTURE.take() }

static REMAP_STATS: [AtomicU64;4] = [const { AtomicU64::new(0) };4];
pub(crate) fn checked(n: usize) { REMAP_STATS[0].fetch_add(n as u64,Relaxed); }
pub(crate) fn rebound(n: usize) { REMAP_STATS[1].fetch_add(n as u64,Relaxed); }
pub(crate) fn alias_ranges(n: usize) { REMAP_STATS[2].fetch_add(n as u64,Relaxed); }
pub(crate) fn rejected() { REMAP_STATS[3].fetch_add(1,Relaxed); }

#[cfg(test)]
#[test]
fn physical_ranges_join_only_within_the_same_generation() {
    let t = MappingTicket { section:7,generation:3,start:100,len:100,offset:200 };
    let a = t.span(90,140).unwrap();
    let b = t.span(130,300).unwrap();
    let other = PhysicalSpan { generation:4,..a };
    assert!(t.span(200,201).is_none());
    let mut ranges = vec![other,b,a];
    join_physical(&mut ranges);
    assert_eq!(ranges, vec![PhysicalSpan { section:7,generation:3,from:200,to:300 },other]);
}

pub(crate) fn log(frames: f64) {
    if cpu_resource_enabled() {
        let [attempts, admitted, fallback, logical_bytes] = CPU_RESOURCE_STATS.each_ref().map(|n| n.load(Relaxed));
        tracing::info!(attempts, admitted, fallback, logical_bytes,
            "PC memory CPU-visible buffers allocated at creation (cumulative)");
    }
    virtual_address::log(frames);
    let n = STATS.each_ref().map(|v| v.swap(0, Relaxed) as f64 / frames);
    tracing::info!("VUM 1 per frame (VICTORY_VUM={}): {} live sections, {:.2} MiB live / {:.2} MiB charged; {:.2} alloc attempts, {:.2} admitted, {:.2} driver refusals, {:.2} logical views, {:.0} refresh steps omitted ({:.2} MiB requested), {:.0} GPU visibility notifications",
        u8::from(enabled()), COUNT.load(Relaxed), LIVE.load(Relaxed) as f64 / 1048576.0,
        CHARGED.load(Relaxed) as f64 / 1048576.0, n[0],n[1],n[2],n[3],n[4],n[5]/1048576.0,n[6]);
    let [candidate, validated, native, refused, binds, omitted, bytes,
        entered, origin_unavailable, outside_reservation, matched_reservation,
        outside_physical, matched_physical, selected_pages, finished,
        initial_reordered_pages, initial_blocked_pages] = nrmb_ring_audit();
    if entered != 0 {
        tracing::info!(candidate, validated, native, refused, binds, omitted, bytes,
            entered, origin_unavailable, outside_reservation, matched_reservation,
            outside_physical, matched_physical, selected_pages, finished,
            initial_reordered_pages, initial_blocked_pages,
            "NRMB ring totals");
    }
    let p = POOL_STATS.each_ref().map(|n| n.swap(0,Relaxed) as f64 / frames);
    tracing::info!("VUM 2 physical (VICTORY_VUM_PHYSICAL={}): {} committed candidate segments, {:.2} MiB native charged; per frame {:.2} registered, {:.2} opens, {:.2} refusals, {:.2} backing reuses, {:.2} binds, {:.2} alias publications, {:.2} bound remaps",
        u8::from(generic_physical_experiment()), POOL_COUNT.load(Relaxed), POOL_CHARGED.load(Relaxed) as f64/1048576.0,
        p[0],p[1],p[2],p[3],p[4],p[5],p[6]);
    if NRMB_RING_LAYOUT.get().is_some() {
        let [epoch,recordings,heaps,sends] = nrmb_ring_fast_audit();
        tracing::info!(epoch, recordings, heaps, sends, fast=ring_fast(), "NRMB ring stable mapping totals");
    }
    let q = REMAP_STATS.each_ref().map(|n| n.swap(0,Relaxed) as f64 / frames);
    tracing::info!("VUM 2 mapping validation per frame: {:.0} tickets checked, {:.0} persistent descriptors rebound, {:.0} projected dependency ranges, {:.0} rejected stale recordings",
        q[0],q[1],q[2],q[3]);
}
