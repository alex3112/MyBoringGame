//! Canonical NRMB shared-memory section lifecycle. Native callers do not
//! enter the VUM allocator or landing engine. Legacy callers share these
//! same primitives; there is never a second physical allocation.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::Memory as mem;
use windows_sys::Win32::Foundation::{CloseHandle,INVALID_HANDLE_VALUE};
use crate::nrmb_home::{DedicatedView,SharedBacking as Backing,REGISTRY};
const PAGE:usize=64<<10;
const MAX:usize=64<<20;
const LIMIT: u64 = 256 << 20;

pub(crate) static NEXT: AtomicU64 = AtomicU64::new(1);
pub(crate) static CHARGED: AtomicU64 = AtomicU64::new(0);
pub(crate) static LIVE: AtomicU64 = AtomicU64::new(0);
pub(crate) static COUNT: AtomicU64 = AtomicU64::new(0);
// allocation attempts, admitted, driver refusals, binding views,
// eliminated refresh requests and their logical bytes, published ranges.
pub(crate) static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

fn capacity() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_VUM_MB").ok()
        .and_then(|v| v.parse::<u64>().ok()).map(|v| v.min(1024) << 20).unwrap_or(LIMIT))
}

// Attempts, admitted, fallbacks and cumulative logical bytes admitted.
pub(crate) static CPU_RESOURCE_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

// NRMB source allocation shares the section-import primitive, not the
// legacy mirroring or refresh machinery. Ownership is recorded by nrmb_owned.
pub(crate) fn allocate_rage_shared(size:usize)->Option<usize>{
    allocate_dedicated(size,0,true)
}

pub(crate) fn allocate_dedicated(size: usize, attributes: u64, low_address: bool) -> Option<usize> {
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
                    tracing::warn!(error = %e, "NRMB: driver refused section backing; legacy allocation");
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
    crate::host::name(&buffer, || format!("NRMB section {id} ({bytes:#x} bytes)"));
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
        tracing::error!(base, "NRMB: unable to unmap dedicated allocation");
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
            crate::nrmb_mapping::note_pool_landed();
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

