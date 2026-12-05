//! `xmem.dll`: console memory, served from host memory. The GPU side works
//! from CPU addresses (unified memory), so memory types and bandwidth
//! classes change nothing here; what constrains addresses (alignment,
//! 2 MiB pages, address-bit limits) is honoured.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_COMMITMENT_LIMIT, HANDLE, INVALID_HANDLE_VALUE, SetLastError,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3,
    MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualQueryEx,
    VirtualProtect, VirtualProtectEx, MEM_PRIVATE,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use crate::{HleModule, hle_export};

const MIB: usize = 1 << 20;

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// Standard memory the title has handed to the system.
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
const PAGES_2M: u32 = 0x2000_0000;
/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
const HOST_PROTECTION: u32 = 0x1ff;
/// XMem flags of memory both processors reach: all of ours.
const GRAPHICS: u64 = 3;
/// XMem flag bit of 32-bit graphics memory.
const ADDRESS_32BIT: u64 = 4;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;

// The title also reserves private memory through ordinary Windows APIs.
// XMemVirtualAlloc already requests MEM_WRITE_WATCH; the native path
// previously did not. A large GPU-visible buffer from that path therefore
// took the whole-copy fallback on every refresh.
const NATIVE_WATCH_MIN: usize = MIB;
const WATCHED_HEAP_HEADER: usize = 1usize << (usize::BITS - 1);
const VUM_HEAP_HEADER: usize = 1usize << (usize::BITS - 2);
const DEMAND_HEAP_HEADER: usize = 1usize << (usize::BITS - 3);
static NATIVE_WATCHED: LazyLock<Mutex<BTreeMap<usize, usize>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
static NATIVE_WATCH_COUNT: AtomicU64 = AtomicU64::new(0);
static NATIVE_WATCH_BYTES: AtomicU64 = AtomicU64::new(0);

fn native_write_watch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_WRITE_WATCH").is_none_or(|v| v != "0"))
}

// Only ordinary, host-chosen, private reservations. Never add write
// watching to placeholders, physical/large pages, executable memory,
// special allocation types, or an existing reservation.
fn native_watch_eligible(base: *const c_void, size: usize, kind: u32, protect: u32) -> bool {
    native_write_watch() && base.is_null() && size >= NATIVE_WATCH_MIN
        && (kind == MEM_RESERVE || kind == (MEM_RESERVE | MEM_COMMIT))
        && (protect == PAGE_READWRITE || kind == MEM_RESERVE && protect == PAGE_NOACCESS)
}

fn note_native_reservation(at: usize, size: usize, committed: bool) {
    let end = at.saturating_add(size);
    NATIVE_WATCHED.lock().unwrap_or_else(|e| e.into_inner()).insert(at, end);
    let n = NATIVE_WATCH_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    let bytes = NATIVE_WATCH_BYTES.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
    if n.is_power_of_two() {
        tracing::info!(n, bytes, address = format_args!("{at:#x}"), size, committed,
            "native private allocation with CPU write tracking (VICTORY_NATIVE_WRITE_WATCH)");
    }
    if committed {
        victory_gpu::title_memory_native_committed(at, size);
    }
}

fn note_native_commit(at: usize, size: usize) {
    if size == 0 { return; }
    let tracked = {
        let map = NATIVE_WATCHED.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=at).next_back().is_some_and(|(_, &end)| at.saturating_add(size) <= end)
    };
    if tracked {
        victory_gpu::title_memory_native_committed(at, size);
    }
}

fn note_native_release(at: usize) {
    if NATIVE_WATCH_COUNT.load(Ordering::Relaxed) != 0 {
        NATIVE_WATCHED.lock().unwrap_or_else(|e| e.into_inner()).remove(&at);
    }
}

// Guest import only: calls below are to the host API, not this wrapper.
extern "system" fn title_virtual_alloc(base: *const c_void, size: usize, kind: u32, protect: u32) -> *mut c_void {
    if let Some(at)=nrmb_pool_recommit(base,size,kind,protect) {return at;}
    if kind==MEM_COMMIT && stream_materialize(base as usize,size)==Some(false){return std::ptr::null_mut();}
    if native_watch_eligible(base, size, kind, protect) {
        // SAFETY: the title's original arguments; WRITE_WATCH is legal for
        // a private reservation, and no existing pages change protection.
        let at = unsafe { VirtualAlloc(base, size, kind | MEM_WRITE_WATCH, protect) };
        if !at.is_null() {
            note_native_reservation(at as usize, size, kind & MEM_COMMIT != 0);
            return at;
        }
    }
    // Preserve the original API if the optional watched reservation fails.
    let at = unsafe { VirtualAlloc(base, size, kind, protect) };
    if !at.is_null() && kind == MEM_COMMIT {
        note_native_commit(at as usize, size);
    }
    at
}

extern "system" fn title_virtual_alloc2(process: HANDLE, base: *const c_void, size: usize, kind: u32,
    protect: u32, params: *mut MEM_EXTENDED_PARAMETER, count: u32) -> *mut c_void
{
    // Do not change remote-process allocations or extended parameters.
    let local = process == unsafe { GetCurrentProcess() };
    if local && let Some(at)=nrmb_pool_recommit(base,size,kind,protect) {
        if count==0 {return at;}
        nrmb_pool_unsupported("VirtualAlloc2 extended parameters",base as usize,size);
        return std::ptr::null_mut();
    }
    if local && kind==MEM_COMMIT && stream_materialize(base as usize,size)==Some(false){return std::ptr::null_mut();}
    if local && count == 0 && native_watch_eligible(base, size, kind, protect) {
        let at = unsafe { VirtualAlloc2(process, base, size, kind | MEM_WRITE_WATCH, protect, params, count) };
        if !at.is_null() {
            note_native_reservation(at as usize, size, kind & MEM_COMMIT != 0);
            return at;
        }
    }
    let at = unsafe { VirtualAlloc2(process, base, size, kind, protect, params, count) };
    if local && !at.is_null() && kind == MEM_COMMIT {
        note_native_commit(at as usize, size);
    }
    at
}

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (
/// the title's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    (1 << 32, (1 << bits) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (the title's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            // Part of a placeholder the title split: it stays one.
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        // The GPU side copies only the pages the title wrote since its last
        // copy (`victory_gpu`, decision 0007); placeholders cannot be
        // watched (their physical-page views are copied whole).
        if kind & MEM_RESERVE_PLACEHOLDER == 0 {
            kind |= MEM_WRITE_WATCH;
        }
    }
    if let Some(at)=nrmb_pool_recommit(base,size,kind,protect) {return at;}
    if kind==MEM_COMMIT && stream_materialize(base as usize,size)==Some(false){return std::ptr::null_mut();}
    // An explicitly selected, fully committed graphics pool gets real
    // NRMB section identities at allocation time. No live private pages
    // are moved or overwritten. A failed transactional setup falls back.
    if nrmb_private_pool_selected(constrained, size, kind, flags, asked, protect) {
        if let Some(at)=nrmb_private_pool_allocate(size,&mut parameter) {
            victory_gpu::memory_audit::VIRTUAL_COMMIT_CALL_BYTES.fetch_add(size as u64,Ordering::Relaxed);
            note_protection(asked,kind,flags,at as usize,size);
            return at;
        }
    }
    // SAFETY: the title's own arguments, cleaned of console bits; the
    // parameter points at `requirements`, which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            kind,
            protect,
            if constrained {
                &mut parameter
            } else {
                std::ptr::null_mut()
            },
            constrained.into(),
        )
    };
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() && kind & MEM_COMMIT != 0 {
        victory_gpu::memory_audit::VIRTUAL_COMMIT_CALL_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    }
    if !at.is_null() && !placeholder {
        victory_gpu::title_memory_allocated(at as usize, size);
    }
    // The title can pass the native placeholder bit directly, without
    // the Xbox 64 KiB page-size encoding. Check the effective host flags.
    // Split/replace shortcuts above do not create a new reservation.
    if kind & MEM_RESERVE_PLACEHOLDER != 0 && kind & MEM_COMMIT == 0 && !at.is_null() {
        nrmb_ring_reservation(at as usize, size, flags);
    }
    note_protection(asked, kind, flags, at as usize, size);
    at
}

/// What the title asks its memory to be (the console's protection, with the
/// bits that say how each processor reaches it: 0x200 uncached, 0x400
/// write-combined, 0x800 and on the GPU's): said for the 1st, 2nd, 4th.. time of
/// each, with how much so far. (For placing it: memory the CPU reaches
/// uncached or write-combined is memory it does not read.)
fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen.get_or_insert_with(Default::default).entry((protect, kind, flags)).or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

// shortcut: every committed page reports graphics memory and no tag, since
// all of it is GPU-reachable here (the title's BVH builder, the
// only caller, wants graphics memory); remember the flags of
// `XMemVirtualAlloc` regions if a title tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if title_query(process,address,out.cast(),size) == 0 {
            return 0;
        }
        let info = &mut *out;
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
/// Our block header: the block's size and alignment, just below the
/// pointer handed out.
const HEADER: usize = 2 * size_of::<usize>();

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    // An alignment of at least 16 leaves room for the header.
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (the title does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes==0x30808000 && matches!(size,0x4000000|0x5200000)
        && let Some(base)=crate::runtime::main_image()
        && matches!(hooks()[0],at if at==base+0x4DEB420 || at==base+0x4DEB430)
        && let Some(at)=victory_gpu::nrmb_display_reserve_terminal(size,attributes)
    {return at;}
    if attributes & ALLOC_32BIT != 0 {
        return XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    // VUM uses the allocator whose full-allocation lifetime we own. No
    // ordinary VirtualAlloc or physical-page remapping semantics change.
    if size >= NATIVE_WATCH_MIN && layout.align() <= PAGE {
        if let Some(base) = victory_gpu::vum_demand_allocate(layout.size(), attributes) {
            let base = base as *mut u8;
            unsafe {
                let user = base.add(layout.align());
                user.sub(HEADER).cast::<[usize; 2]>()
                    .write([layout.size(), layout.align() | DEMAND_HEAP_HEADER]);
                victory_gpu::memory_audit::TITLE_HEAP.add(layout.size() as u64);
                return user.cast();
            }
        }
        if let Some(base) = victory_gpu::vum_allocate(layout.size(), attributes) {
            let base = base as *mut u8;
            unsafe {
                let user = base.add(layout.align());
                user.sub(HEADER).cast::<[usize; 2]>()
                    .write([layout.size(), layout.align() | VUM_HEAP_HEADER]);
                victory_gpu::memory_audit::TITLE_HEAP.add(layout.size() as u64);
                return user.cast();
            }
        }
    }
    // Large XMemAllocDefault allocations that would otherwise come from
    // an untracked host heap get their own ordinary watched reservation.
    // The existing header and alignment contract are retained; the high
    // bit distinguishes VirtualFree from Rust's allocator in the free path.
    if native_write_watch() && size >= NATIVE_WATCH_MIN && layout.align() <= PAGE {
        if let Some(bytes) = layout.size().checked_next_multiple_of(PAGE) {
            let base = unsafe { VirtualAlloc(std::ptr::null(), bytes,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) }.cast::<u8>();
            if !base.is_null() {
                note_native_reservation(base as usize, bytes, true);
                // SAFETY: VirtualAlloc aligns to the allocation granularity;
                // the allocation holds at least layout.size() bytes.
                unsafe {
                    let user = base.add(layout.align());
                    user.sub(HEADER).cast::<[usize; 2]>()
                        .write([layout.size(), layout.align() | WATCHED_HEAP_HEADER]);
                    victory_gpu::memory_audit::TITLE_HEAP.add(layout.size() as u64);
                    return user.cast();
                }
            }
        }
    }
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (the title uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    // SAFETY: the layout has a non-zero size.
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align()]);
        victory_gpu::memory_audit::TITLE_HEAP.add(layout.size() as u64);
        user.cast()
    }
}

/// Frees what [`XMemAllocDefault`] returned, given the same attributes.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    // Logical display reservations have no RAM allocation header.
    if victory_gpu::nrmb_display_free_terminal(address as usize,attributes){return;}
    // SAFETY: the address came from `XMemAlloc` with these attributes: a
    // whole reservation, or a header-prefixed block.
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        if align & DEMAND_HEAP_HEADER != 0 {
            let base = user.sub(align & !DEMAND_HEAP_HEADER);
            if victory_gpu::vum_demand_release(base as usize) {
                victory_gpu::memory_audit::TITLE_HEAP.remove(size as u64);
            }
            return;
        }
        if align & VUM_HEAP_HEADER != 0 {
            let base = user.sub(align & !VUM_HEAP_HEADER);
            if victory_gpu::vum_release(base as usize) {
                victory_gpu::memory_audit::TITLE_HEAP.remove(size as u64);
            }
            return;
        }
        if align & WATCHED_HEAP_HEADER != 0 {
            let align = align & !WATCHED_HEAP_HEADER;
            let base = user.sub(align);
            victory_gpu::title_memory_freed(base as usize, 0);
            if VirtualFree(base.cast(), 0, MEM_RELEASE) != 0 {
                note_native_release(base as usize);
                victory_gpu::memory_audit::TITLE_HEAP.remove(size as u64);
            }
            return;
        }
        victory_gpu::memory_audit::TITLE_HEAP.remove(size as u64);
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

// Physical pages: on the console, 64 KiB frames a title maps into its own
// reservations, at more than one address if it likes. Here each allocation
// is a pagefile-backed section, its pages are 64 KiB slices of it, and a
// mapping is a view of consecutive slices in place of a host placeholder.

const PAGE: usize = 64 << 10;

struct Section {
    // The original handle is owned by nrmb_ram when managed is Some.
    // It may be closed/replaced; do not use it as an OS handle then.
    handle: HANDLE,
    managed:Option<usize>,
    pages: usize,
    /// A view of the whole section, kept ([`Section::window`]); 0 if the
    /// host gave none.
    window: std::sync::OnceLock<usize>,
    /// A bit per page: committed, as far as [`Section::window`] asked.
    committed: Box<[std::sync::atomic::AtomicU64]>,
    /// Bytes charged to the separate VUM physical segment admission budget.
    vum_charge: u64,
    nrmb_ring: bool,
    transient_bank:bool,
    // The independently qualified global streaming pool. Its store view
    // is mapped without initially committing every physical page.
    stream_pool: bool,
    stream_offset:usize,
    // A selected physical offset becomes immutable before any slice can
    // escape the page-table lock (including DirectStorage private views).
    ring_seen: Box<[AtomicBool]>,
}

impl Section {
    fn id(&self)->usize {self.managed.unwrap_or(self.handle as usize)}
    fn note_commit(&self,first:usize,n:usize){
        let mut added=0u64;
        for p in first..(first+n).min(self.pages){
            let bit=1u64<<(p%64);
            if self.committed[p/64].fetch_or(bit,Ordering::AcqRel)&bit==0 {added+=PAGE as u64;}
        }
        if added!=0{
            victory_gpu::memory_audit::TITLE_SECTION_COMMIT.add(added);
            if self.stream_pool{victory_gpu::nrmb_stream_pool::materialized(added);}
        }
    }
    // Call only under a physical CPU access or mapping lease.
    fn native_handle(&self)->Option<HANDLE> {
        victory_gpu::nrmb_ram_handle(self.id()).map(|h|h as HANDLE)
    }
    /// Where bytes of `n` pages from page `index` on can be written,
    /// whether or not the pages are mapped anywhere, committed.
    ///
    /// Every DirectStorage write mapped a view of its pages, committed it,
    /// faulted each of its 4 KiB pages in and unmapped it again, all of it
    /// under the process's one address-space lock, with 24 workers, the
    /// title's own mapping calls (about 100,000 views of one page) and our
    /// guards asking for the same lock. One view of the section, kept,
    /// costs that once per page.
    /// `VICTORY_SECTION_WINDOW=0`: a view for each write, as before.
    fn window(&self, index: usize, n: usize) -> Option<usize> {
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        static ON: LazyLock<bool> =
            LazyLock::new(|| std::env::var_os("VICTORY_SECTION_WINDOW").is_none_or(|v| v != "0"));
        // A releasable section must never have a persistent HLE view.
        if self.managed.is_some() {
            if !(self.stream_pool||self.transient_bank) || index!=0 || n!=1{return None;}
            // Physical CPU lease is held by write_physical/page_window.
            // Use the registry's releasable hidden alias, never a second
            // permanent HLE view that would pin the physical section.
            let base=victory_gpu::nrmb_stream_window(self.id())?;
            if !self.commit_shown(0,base,PAGE){return None;}
            return Some(base);
        }
        if !*ON || index + n > self.pages {return None;}
        let base = *self.window.get_or_init(|| {
            // SAFETY: the whole of a section we own.
            unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value as usize
        });
        if base == 0 {
            return None;
        }
        let missing = |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
        let mut page = index;
        while page < index + n {
            if !missing(page) {
                page += 1;
                continue;
            }
            let run = (page..index + n).take_while(|&p| missing(p)).count();
            if run == 0 {
                continue; // another worker committed it meanwhile
            }
            if !commit(base + page * PAGE, run * PAGE) {
                return None;
            }
            self.note_commit(page,run);
            page += run;
        }
        Some(base + index * PAGE)
    }
}

impl Section {
    /// Commits the pages from `index` on that a view at `base` shows, unless
    /// all of them are ([`lean`]): committed for one view is for all.
    fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
        use std::sync::atomic::Ordering;
        let pages = index..(index + len / PAGE).min(self.pages);
        let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
        let done = || {
            pages.clone().all(|p| {
                let (word, bit) = bit(p);
                word.load(Ordering::Acquire) & bit != 0
            })
        };
        if self.nrmb_ring || self.vum_charge != 0 || lean() && done() {
            return true;
        }
        if !counted(Call::Commit, || commit(base, len)) {
            return false;
        }
        self.note_commit(index,pages.len());
        true
    }
}

// SAFETY: a section handle may be used from any thread.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        if let Some(&base) = self.window.get()
            && base != 0
        {
            // SAFETY: our view; whoever writes through it holds the section.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: base as *mut c_void,
                })
            };
        }
        victory_gpu::title_memory_section_gone(self.id());
        let committed: u64 = self.committed.iter().map(|w| u64::from(w.load(Ordering::Relaxed).count_ones())).sum();
        victory_gpu::memory_audit::TITLE_SECTION_COMMIT.remove(committed * PAGE as u64);
        victory_gpu::memory_audit::TITLE_SECTION_RESERVED.remove((self.pages * PAGE) as u64);
        if self.stream_pool{
            let last=STREAM_SEGMENTS.fetch_sub(1,Ordering::AcqRel)==1;
            victory_gpu::nrmb_stream_pool::destroyed((self.pages*PAGE) as u64,committed*PAGE as u64,self.managed.is_some(),last);
            if last{STREAM_CHOSEN.store(false,Ordering::Release);}
        }
        if self.vum_charge != 0 { VUM_POOL_RESERVED.fetch_sub(self.vum_charge, Ordering::Relaxed); }
        if let Some(token)=self.managed {victory_gpu::nrmb_ram_destroy(token);}
        else {
            // SAFETY: our handle; views keep the section alive on their own.
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

impl Slice {
    // Must run under PAGES read/write lock before returning a slice.
    fn expose(&self) {
        if let Some(seen) = self.section.ring_seen.get(self.index) {
            seen.store(true, Ordering::Release);
        }
    }

    fn exposed_clone(&self) -> Self {
        self.expose();
        self.clone()
    }
}

#[derive(Default)]
struct Physical {
    /// Mapped views by address: their length and what they show.
    views: BTreeMap<usize, (usize, Slice)>,
    /// Placeholders that are some view's own, left by its unmapping: address
    /// and length. The title may have joined one with others since.
    holes: HashMap<usize, usize>,
}

impl Physical {
    /// What the page at `at` shows.
    fn slice_at(&self, at: usize) -> Option<Slice> {
        self.views
            .range(..=at)
            .next_back()
            .filter(|(base, (size, _))| at < *base + size)
            .map(|(base, (_, s))| Slice {
                index: s.index + (at - base) / PAGE,
                section: s.section.clone(),
            })
    }
}

/// The title's pages by number.
struct Pages {
    next_page: usize,
    pages: HashMap<usize, Slice>,
}

/// Where the title sees its pages: [`Physical::views`] the other way.
/// Locked apart from them, and only for a moment ([`PAGES`]).
#[derive(Default)]
struct Shown {
    /// The addresses that show a page, by the page's section and index.
    /// Views of more than [`SHORT`] pages are in `long`.
    pages: HashMap<(usize, usize), Vec<usize>>,
    /// Address, bytes, section, first page.
    long: Vec<(usize, usize, usize, usize)>,
}

/// Pages of a view noted page by page in [`Shown::pages`].
const SHORT: usize = 64;

/// Taken after [`PHYSICAL`] where both are.
static SHOWN: LazyLock<RwLock<Shown>> = LazyLock::new(Default::default);

fn shown_mut() -> RwLockWriteGuard<'static, Shown> {
    SHOWN.write().unwrap_or_else(|e| e.into_inner())
}

impl Shown {
    fn note(&mut self, base: usize, len: usize, slice: &Slice) {
        let section = Arc::as_ptr(&slice.section) as usize;
        if len / PAGE > SHORT {
            self.long.push((base, len, section, slice.index));
            return;
        }
        for k in 0..len / PAGE {
            self.pages.entry((section, slice.index + k)).or_default().push(base + k * PAGE);
        }
    }

    fn forget(&mut self, base: usize, len: usize, slice: &Slice) {
        if len / PAGE > SHORT {
            self.long.retain(|view| view.0 != base);
            return;
        }
        let section = Arc::as_ptr(&slice.section) as usize;
        for k in 0..len / PAGE {
            let key = (section, slice.index + k);
            if let Some(at) = self.pages.get_mut(&key) {
                at.retain(|&at| at != base + k * PAGE);
                if at.is_empty() {
                    self.pages.remove(&key);
                }
            }
        }
    }

    /// Where the title sees the page at `slice`: addresses and bytes.
    fn at(&self, slice: &Slice) -> Vec<(usize, usize)> {
        let section = Arc::as_ptr(&slice.section) as usize;
        let mut out: Vec<(usize, usize)> =
            self.pages.get(&(section, slice.index)).into_iter().flatten().map(|&at| (at, PAGE)).collect();
        for &(base, len, of, index) in &self.long {
            if of == section && (index..index + len / PAGE).contains(&slice.index) {
                out.push((base + (slice.index - index) * PAGE, PAGE));
            }
        }
        out
    }
}

/// See [`pages_written`].
pub(crate) fn stream_notice() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_NOTICE").is_none_or(|v| v != "0"));
    *ON
}

/// The views, changed by the title's mapping calls; held for as long as
/// those take (the host maps, commits and unmaps under it).
static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

fn physical() -> MutexGuard<'static, Physical> {
    PHYSICAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's pages. Apart from the views: DirectStorage looks pages up at
/// every request, from 24 workers, and used to wait there for the title's
/// mapping calls (12,000 waits of 1 to 170 ms in a load of 90 s). Written
/// only where the title allocates or frees pages. Taken after [`PHYSICAL`]
/// where both are.
static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        // Page numbers are opaque to titles; 0 stays unused.
        next_page: 0x10_0000,
        pages: HashMap::new(),
    })
});

fn page_table() -> RwLockReadGuard<'static, Pages> {
    PAGES.read().unwrap_or_else(|e| e.into_inner())
}

fn page_table_mut() -> RwLockWriteGuard<'static, Pages> {
    PAGES.write().unwrap_or_else(|e| e.into_inner())
}

static VUM_POOL_RESERVED: AtomicU64 = AtomicU64::new(0);

fn physical_section(n: usize, committed: bool, charge: u64, nrmb_ring: bool) -> Option<Arc<Section>> {
    physical_section_with(n,committed,charge,nrmb_ring,false)
}
fn physical_section_with(n:usize,committed:bool,charge:u64,nrmb_ring:bool,release:bool)->Option<Arc<Section>> {
    physical_section_kind(n,committed,charge,nrmb_ring,release,false,false)
}
fn physical_section_kind(n:usize,committed:bool,charge:u64,nrmb_ring:bool,release:bool,stream:bool,transient:bool)->Option<Arc<Section>> {
    let size = n.checked_mul(PAGE)?;
    let handle = unsafe {
        CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(),
            PAGE_READWRITE | if committed { SEC_COMMIT } else { SEC_RESERVE },
            (size as u64 >> 32) as u32, size as u32, std::ptr::null())
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(n, committed, %error, "physical section allocation failed");
        return None;
    }
    let managed=if release && n==1 && !committed && charge==0 && !nrmb_ring {
        if stream{victory_gpu::nrmb_ram_register_stream(handle as usize)}
        else if transient{victory_gpu::nrmb_ram_register_transient(handle as usize)}
        else{victory_gpu::nrmb_ram_register(handle as usize)}
    } else {None};
    if (stream||transient) && managed.is_none(){unsafe{CloseHandle(handle);};return None;}
    victory_gpu::title_memory_section(managed.unwrap_or(handle as usize),size as u64,committed);
    victory_gpu::memory_audit::TITLE_SECTION_RESERVED.add(size as u64);
    // Keep the old Wine accounting behavior; only our new committed
    // candidate segments are charged for every page immediately.
    if charge != 0 || nrmb_ring {
        victory_gpu::memory_audit::TITLE_SECTION_COMMIT.add(size as u64);
        if nrmb_ring {
            victory_gpu::nrmb_register_ring_section(handle as usize, size as u64);
        } else {
            victory_gpu::vum_register_pool(handle as usize,size as u64);
        }
    }
    let bits = (0..n.div_ceil(64)).map(|k| {
        let count = (n - k*64).min(64);
        let mask = if charge == 0 && !nrmb_ring { 0 } else if count == 64 { u64::MAX } else { (1u64 << count)-1 };
        AtomicU64::new(mask)
    }).collect();
    // Also track never-exposed ordinary SEC_RESERVE slots for first-map
    // release selection. DirectStorage lookups use Slice::expose as well.
    let track=nrmb_ring || (!committed && charge==0 && managed.is_none()
        && !on_wine() && victory_gpu::nrmb_ram_tracking());
    let ring_seen = if track { (0..n).map(|_| AtomicBool::new(false)).collect() }
        else { Vec::new().into_boxed_slice() };
    Some(Arc::new(Section { handle, managed, pages:n, window:std::sync::OnceLock::new(), committed:bits, vum_charge:charge, nrmb_ring, transient_bank:false, stream_pool:false, stream_offset:0, ring_seen }))
}


// Provenance of the exact RAGE pool, not the order of the renderer's
// XMem calls. Resolve the Windows unwind entry for the documented function
// and optionally accept the verified parent CALL's return address. Only
// during initialization; no stack walks on the normal streaming hot path.
const NRMB_RING_POOL_RVA: usize = 0x1E8_6440;
const NRMB_RING_MAX_BYTES: usize = 256 << 20;
const NRMB_RING_MIN_BYTES: usize = 16 << 20;

#[repr(C)]
struct NrmbRuntimeFunction {
    begin: u32,
    end: u32,
    unwind: u32,
}

type NrmbCapture = unsafe extern "system" fn(u32, u32, *mut *mut c_void, *mut u32) -> u16;
type NrmbLookup = unsafe extern "system" fn(u64, *mut u64, *mut c_void) -> *const NrmbRuntimeFunction;

#[derive(Clone, Copy)]
struct NrmbOrigin {
    capture: NrmbCapture,
    function: Option<(usize, usize)>,
    parent_return: Option<usize>,
}

impl NrmbOrigin {
    fn new(image: usize, rva:usize, parent_return: Option<usize>) -> Option<Self> {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: ntdll is loaded throughout this process; signatures are
        // the Win64 RtlCaptureStackBackTrace/RtlLookupFunctionEntry ABI.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            if ntdll.is_null() { return None; }
            let capture: NrmbCapture = std::mem::transmute(
                GetProcAddress(ntdll, c"RtlCaptureStackBackTrace".as_ptr().cast())?);
            let function = GetProcAddress(ntdll, c"RtlLookupFunctionEntry".as_ptr().cast())
                .and_then(|lookup| {
                    let lookup: NrmbLookup = std::mem::transmute(lookup);
                    let mut module = 0u64;
                    let pc = image.checked_add(rva)?;
                    let entry = lookup(pc as u64, &mut module, std::ptr::null_mut()).as_ref()?;
                    if module != image as u64 || entry.begin as usize != rva
                        || entry.end <= entry.begin || entry.end - entry.begin > 65536 {
                        return None;
                    }
                    Some((pc, image.checked_add(entry.end as usize)?))
                });
            if function.is_none() && parent_return.is_none() { return None; }
            Some(Self { capture, function, parent_return })
        }
    }

    fn matches(self) -> bool {
        let mut frames = [std::ptr::null_mut::<c_void>(); 48];
        // SAFETY: the capture writes no more than frames.len() entries.
        let count = unsafe {
            (self.capture)(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut())
        } as usize;
        frames[..count.min(frames.len())].iter().any(|&pc| {
            let pc = pc as usize;
            self.function.is_some_and(|(start,end)| start <= pc && pc < end)
                || self.parent_return == Some(pc)
        })
    }
}

// RAGE's deferred-resource planner owns one physical bank. Match the
// exact image, original allocation routine, destination of the PPN
// array, flags and both observed mode sizes. No per-resource whitelist.
const TRANSIENT_ALLOC_RVA:usize=0x5EB2780;
const TRANSIENT_IDS_RVA:usize=0x75EAEE0;
static TRANSIENT_ORIGIN:std::sync::OnceLock<(NrmbOrigin,usize)>=std::sync::OnceLock::new();
pub fn nrmb_transient_begin(image:usize,hash:&str){
    if std::env::var_os("VICTORY_NRMB_TRANSIENT_BANK").is_none_or(|v|v!="1")
        || hash!="b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"
        || on_wine(){return;}
    let Some(ids)=image.checked_add(TRANSIENT_IDS_RVA) else{return;};
    let Some(origin)=NrmbOrigin::new(image,TRANSIENT_ALLOC_RVA,None) else{
        tracing::warn!("NRMB transient bank refused: missing verified allocation unwind range");
        return;
    };
    if TRANSIENT_ORIGIN.set((origin,ids)).is_ok(){
        tracing::info!("NRMB transient bank: source provenance armed");
    }
}
fn transient_request(flags:u64,n:usize,ids:usize,expected:usize)->bool{
    flags==0x280 && matches!(n,0x1290|0x2c60) && ids==expected && expected!=0
}
fn transient_sections(flags:u64,n:usize,ids:usize)->Option<Vec<Arc<Section>>>{
    let (origin,expected)=TRANSIENT_ORIGIN.get()?;
    if !transient_request(flags,n,ids,*expected) || !origin.matches(){return None;}
    static INDEPENDENT:LazyLock<bool>=LazyLock::new(||
        std::env::var_os("VICTORY_NRMB_TRANSIENT_RELEASE").is_some_and(|v|v=="1"));
    let make_independent=||->Option<Vec<Arc<Section>>>{
        let mut sections=Vec::with_capacity(n);
        for _ in 0..n{
            // The token, not the current OS handle, is the physical
            // page identity. The section may disappear after a completed
            // native GPU producer and reappear on CPU/alias access.
            sections.push(physical_section_kind(1,false,0,false,true,false,true)?);
        }
        Some(sections)
    };
    // All-or-nothing at the source. Dropping an unpublished prefix
    // returns all of its handles and charges; no guest PPN escaped.
    let mut sections=if *INDEPENDENT && victory_gpu::nrmb_ram_tracking(){
        make_independent().unwrap_or_else(||{
            tracing::warn!(n,"NRMB transient independent backing refused; using one reserved bank");
            Vec::new()
        })
    }else{Vec::new()};
    if sections.is_empty(){sections.push(physical_section(n,false,0,false)?);}
    let layout:Vec<_>=sections.iter().map(|s|(s.id(),(s.pages*PAGE) as u64)).collect();
    if !victory_gpu::nrmb_register_transient_bank(&layout){return None;}
    let independent=sections.iter().filter(|s|s.managed.is_some()).count();
    for section in &mut sections {
        Arc::get_mut(section).expect("unpublished transient bank member").transient_bank=true;
    }
    tracing::info!(pages=n,bytes=n*PAGE,sections=sections.len(),independent,
        "NRMB source-owned transient physical bank selected");
    Some(sections)
}
#[cfg(test)]
#[test]
fn transient_bank_request_requires_exact_source_contract(){
    assert!(transient_request(0x280,0x1290,0x1234,0x1234));
    assert!(transient_request(0x280,0x2c60,0x1234,0x1234));
    assert!(!transient_request(0x380,0x1290,0x1234,0x1234));
    assert!(!transient_request(0x280,0x1290,0x1235,0x1234));
    assert!(!transient_request(0x280,0x1291,0x1234,0x1234));
}

// Build 218: RAGE-streaming-ownership.md / streaming-interceptions.csv.
// Keep PPNs, mappings, slabs and the title's IO pin/status protocol intact.
// Only the third, complete physical-store mapping may omit eager commit.
fn stream_capacity()->usize { victory_gpu::stream_budget::series_s_capacity() }
const STREAM_FLAGS:u64=0x380;
static STREAM_ORIGINS:std::sync::OnceLock<(NrmbOrigin,NrmbOrigin)>=std::sync::OnceLock::new();
static STREAM_CHOSEN:AtomicBool=AtomicBool::new(false);
static STREAM_SEGMENTS:AtomicUsize=AtomicUsize::new(0);
static STREAM_BASE:AtomicUsize=AtomicUsize::new(0);
static STREAM_HANDLER:std::sync::OnceLock<bool>=std::sync::OnceLock::new();
struct SparseRun{len:usize,index:usize,section:std::sync::Weak<Section>}
struct SparseStore{base:usize,len:usize,runs:BTreeMap<usize,SparseRun>}
static STREAM_STORE:Mutex<Option<SparseStore>>=Mutex::new(None);

fn stream_call_origin(image:usize,rva:usize)->Option<NrmbOrigin>{
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA,GetProcAddress};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    let at=image.checked_add(rva)?;
    let mut b=[0u8;8];let mut got=0usize;
    if unsafe{ReadProcessMemory(GetCurrentProcess(),at as *const c_void,b.as_mut_ptr().cast(),b.len(),&mut got)}==0
        || got!=b.len(){return None;}
    // Only CALL rel32, CALL [RIP+disp32], or a register-direct CALL.
    let len=match b{
        [0xe8,..]=>5,
        [0xff,0x15,..]=>6,
        [0xff,m,..] if (0xd0..=0xd7).contains(&m)=>2,
        [0x41,0xff,m,..] if (0xd0..=0xd7).contains(&m)=>3,
        _=>return None,
    };
    let capture:NrmbCapture=unsafe{
        let dll=GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        if dll.is_null(){return None;}
        std::mem::transmute(GetProcAddress(dll,c"RtlCaptureStackBackTrace".as_ptr().cast())?)
    };
    Some(NrmbOrigin{capture,function:None,parent_return:Some(at+len)})
}

// A real host probe is mandatory: the first mapping may be SEC_RESERVE,
// another view can commit a single page, both views see the same data,
// and the adjacent page stays uncommitted. Do not select on Wine.
fn stream_sparse_probe()->bool{
    use windows_sys::Win32::System::Memory::{MapViewOfFile,UnmapViewOfFile,FILE_MAP_WRITE,MEM_MAPPED};
    use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory,WriteProcessMemory};
    unsafe{
        let process=GetCurrentProcess();
        let size=2*PAGE;
        let handle=CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),PAGE_READWRITE|SEC_RESERVE,0,size as u32,std::ptr::null());
        if handle.is_null(){return false;}
        let base=VirtualAlloc2(process,std::ptr::null(),size,MEM_RESERVE|MEM_RESERVE_PLACEHOLDER,PAGE_NOACCESS,std::ptr::null_mut(),0);
        let mut mapped=false;
        let mut alias=MEMORY_MAPPED_VIEW_ADDRESS{Value:std::ptr::null_mut()};
        let result=(||{
            if base.is_null(){return false;}
            let view=MapViewOfFile3(handle,process,base.cast(),0,size,MEM_REPLACE_PLACEHOLDER,PAGE_READWRITE,std::ptr::null_mut(),0);
            if view.Value!=base{return false;}
            mapped=true;
            let reserved=|at:usize|{
                let mut info:MEMORY_BASIC_INFORMATION=std::mem::zeroed();
                VirtualQueryEx(process,at as *const _,&mut info,size_of_val(&info))!=0
                    && info.State==MEM_RESERVE && info.Type==MEM_MAPPED && info.AllocationBase==base
            };
            if !reserved(base as usize)||!reserved(base as usize+PAGE){return false;}
            alias=MapViewOfFile(handle,FILE_MAP_WRITE,0,0,size);
            if alias.Value.is_null(){return false;}
            if VirtualAlloc(alias.Value.cast(),PAGE,MEM_COMMIT,PAGE_READWRITE).is_null(){return false;}
            // A failed OS probe must not dereference an inaccessible view.
            let mut initial=vec![0xffu8;PAGE];let mut got=0usize;
            if ReadProcessMemory(process,base.cast(),initial.as_mut_ptr().cast(),PAGE,&mut got)==0
                ||got!=PAGE||initial.iter().any(|&v|v!=0){return false;}
            let mut value=0x71u8;
            if WriteProcessMemory(process,alias.Value.cast::<u8>().add(PAGE-1).cast(),(&raw const value).cast(),1,&mut got)==0||got!=1{return false;}
            value=0;
            if ReadProcessMemory(process,base.cast::<u8>().add(PAGE-1).cast(),(&raw mut value).cast(),1,&mut got)==0||got!=1||value!=0x71{return false;}
            value=0x39;
            if WriteProcessMemory(process,base,(&raw const value).cast(),1,&mut got)==0||got!=1{return false;}
            value=0;
            ReadProcessMemory(process,alias.Value.cast(),(&raw mut value).cast(),1,&mut got)!=0
                && got==1 && value==0x39 && reserved(base as usize+PAGE)
        })();
        if !alias.Value.is_null(){UnmapViewOfFile(alias);}
        if mapped{UnmapViewOfFile2(process,MEMORY_MAPPED_VIEW_ADDRESS{Value:base},MEM_PRESERVE_PLACEHOLDER);}
        if !base.is_null(){VirtualFree(base,0,MEM_RELEASE);}
        CloseHandle(handle);
        result
    }
}
pub fn nrmb_stream_begin(image:usize,hash:&str){
    if std::env::var_os("VICTORY_NRMB_STREAM_POOL").is_none_or(|v|v!="1")
        || hash!="b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"
        || on_wine(){return;}
    let Some(alloc)=stream_call_origin(image,0x1e6c22d) else{
        tracing::warn!("NRMB streaming pool refused: allocation callsite");return;
    };
    let Some(map)=stream_call_origin(image,0x1e6c295) else{
        tracing::warn!("NRMB streaming pool refused: store mapping callsite");return;
    };
    if !stream_sparse_probe(){tracing::warn!("NRMB streaming pool refused: SEC_RESERVE alias probe");return;}
    if STREAM_ORIGINS.set((alloc,map)).is_ok(){
        tracing::info!("NRMB streaming physical owner armed: verified RAGE source and sparse alias probe");
    }
}
fn stream_source(flags:u64,n:usize)->bool{
    if flags!=STREAM_FLAGS||n!=stream_capacity()/PAGE{return false;}
    victory_gpu::nrmb_stream_pool::candidate();
    STREAM_ORIGINS.get().is_some_and(|(alloc,_)|alloc.matches())
}
fn stream_store_source()->bool{
    use windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler;
    let qualified=STREAM_BASE.load(Ordering::Acquire)==0
        && STREAM_ORIGINS.get().is_some_and(|(_,map)|map.matches());
    if !qualified{victory_gpu::nrmb_stream_pool::fallback();return false;}
    // Install at actual store creation, after the loader's crash handler.
    let ok=*STREAM_HANDLER.get_or_init(||unsafe{!AddVectoredExceptionHandler(1,Some(stream_fault)).is_null()});
    if !ok{victory_gpu::nrmb_stream_pool::fallback();}
    ok
}
// The contiguous guest store is a collection of native section views.
// Page IDs and virtual addresses remain unchanged. The sparse fault
// handler only commits never-materialized pages; GPU-owned placeholders
// go through the NRMB demand publication handler instead.
fn stream_store_begin(base:usize,len:usize){
    let mut store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
    assert!(store.is_none()&&len==stream_capacity());
    *store=Some(SparseStore{base,len,runs:BTreeMap::new()});
    STREAM_BASE.store(base,Ordering::Release);
    victory_gpu::nrmb_stream_pool::begin_store();
    tracing::info!(base=format_args!("{base:#x}"),len,"NRMB segmented streaming store mapped sparsely");
}
fn stream_store_mapped(base:usize,len:usize,slice:&Slice){
    let mut store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
    let s=store.as_mut().expect("NRMB initial stream store");
    assert!(slice.section.stream_pool&&base>=s.base&&base+len<=s.base+s.len);
    assert!(s.runs.insert(base,SparseRun{len,index:slice.index,section:Arc::downgrade(&slice.section)}).is_none());
    victory_gpu::nrmb_stream_pool::mapped(len as u64);
}
fn stream_store_unmapping(base:usize,end:usize){
    let at=STREAM_BASE.load(Ordering::Acquire);
    if at==0||end<=at||base>=at+stream_capacity(){return;}
    let mut store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=store.as_mut() else{return;};
    let first=s.runs.range(..=base).next_back().filter(|(a,r)|**a+r.len>base).map(|(&a,_)|a);
    let gone:Vec<_>=first.into_iter().chain(s.runs.range(base.saturating_add(1)..end).map(|(&a,_)|a)).collect();
    for a in gone {
        if let Some(r)=s.runs.remove(&a){victory_gpu::nrmb_stream_pool::unmapped(r.len as u64);}
    }
    if s.runs.is_empty(){STREAM_BASE.store(0,Ordering::Release);*store=None;}
}
fn stream_query(at:usize,info:&mut MEMORY_BASIC_INFORMATION){
    let base=STREAM_BASE.load(Ordering::Acquire);
    if base==0||at.wrapping_sub(base)>=stream_capacity()||info.State!=MEM_RESERVE{return;}
    let store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=store.as_ref() else{return;};
    let Some((&a,r))=s.runs.range(..=at).next_back() else{return;};
    if at-a>=r.len{return;}
    // A managed GPU-resident page has a placeholder instead of its old
    // mapped section. Guest queries describe the same logical allocation.
    let live=info.Type==windows_sys::Win32::System::Memory::MEM_MAPPED&&info.AllocationBase as usize==a;
    let released=r.section.upgrade().is_some_and(|section|section.managed.is_some()
        && section.native_handle().is_none());
    if live||released {
        info.State=MEM_COMMIT;info.Protect=PAGE_READWRITE;
        if released{
            info.Type=windows_sys::Win32::System::Memory::MEM_MAPPED;
            info.AllocationBase=a as *mut _;
            info.BaseAddress=a as *mut _;
            info.RegionSize=r.len;
            info.AllocationProtect=PAGE_READWRITE;
        }
    }
}
// Actual commit/protect APIs still require resident physical pages. Take
// physical access leases before touching a managed backing, outside the
// sparse store mutex, so the demand publisher cannot release it again.
fn stream_materialize(at:usize,len:usize)->Option<bool>{
    let base=STREAM_BASE.load(Ordering::Acquire);
    let end=at.checked_add(len)?;
    if base==0||len==0||end<=base||at>=base+stream_capacity(){return None;}
    let _mapping=victory_gpu::title_memory_reading();
    let runs={
        let store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
        let s=store.as_ref()?;
        let first=s.runs.range(..=at).next_back().filter(|(a,r)|**a+r.len>at).map(|(&a,_)|a);
        s.runs.range(first.unwrap_or(at)..end).filter_map(|(&a,r)|{
            let section=r.section.upgrade()?;
            Some((a,r.len,r.index,section))
        }).collect::<Vec<_>>()
    };
    if runs.is_empty(){return None;}
    for (a,bytes,index,section) in runs{
        let first=(at.max(a)-a)/PAGE;
        let last=(end.min(a+bytes)-a).div_ceil(PAGE);
        let _access=victory_gpu::vum_physical_access_origin(section.id(),((index+first)*PAGE) as u64,(last-first)*PAGE,victory_gpu::nrmb_texture::RestoreOrigin::PhysicalCommit);
        for p in first..last {
            let slot=index+p;
            if section.committed[slot/64].load(Ordering::Acquire)&(1u64<<(slot%64))!=0{continue;}
            if unsafe{VirtualAlloc((a+p*PAGE) as *const _,PAGE,MEM_COMMIT,PAGE_READWRITE)}.is_null(){return Some(false);}
            section.note_commit(slot,1);
            victory_gpu::nrmb_stream_pool::explicit();
        }
    }
    Some(true)
}
unsafe extern "system" fn stream_fault(info:*mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS)->i32{
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION,NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_CONTINUE_EXECUTION,EXCEPTION_CONTINUE_SEARCH};
    use windows_sys::Win32::System::Memory::MEM_MAPPED;
    let r=unsafe{&*(*info).ExceptionRecord};
    if r.ExceptionCode!=EXCEPTION_ACCESS_VIOLATION as NTSTATUS||r.NumberParameters<2||!matches!(r.ExceptionInformation[0],0|1){
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let at=r.ExceptionInformation[1];let base=STREAM_BASE.load(Ordering::Acquire);
    if base==0||at.wrapping_sub(base)>=stream_capacity(){return EXCEPTION_CONTINUE_SEARCH;}
    let store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=store.as_ref() else{return EXCEPTION_CONTINUE_SEARCH;};
    let Some((&a,run))=s.runs.range(..=at).next_back() else{return EXCEPTION_CONTINUE_SEARCH;};
    if at-a>=run.len{return EXCEPTION_CONTINUE_SEARCH;}
    let Some(section)=run.section.upgrade() else{return EXCEPTION_CONTINUE_SEARCH;};
    let mut vm:MEMORY_BASIC_INFORMATION=unsafe{std::mem::zeroed()};
    let got=unsafe{VirtualQueryEx(GetCurrentProcess(),at as *const _,&mut vm,size_of_val(&vm))};
    if got==0||vm.AllocationBase as usize!=a||vm.Type!=MEM_MAPPED{
        // A released managed page is a placeholder, not a reserved
        // section view. Do not zero it: only the GPU owner can restore it.
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let p=(at-a)/PAGE;
    let page=a+p*PAGE;
    let index=run.index+p;
    if vm.State==MEM_COMMIT && vm.Protect==PAGE_READWRITE{
        if vm.BaseAddress as usize<=page && (vm.BaseAddress as usize).saturating_add(vm.RegionSize)>=page+PAGE{
            section.note_commit(index,1);
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if vm.State!=MEM_RESERVE{return EXCEPTION_CONTINUE_SEARCH;}
    // A previously committed page cannot be freshly materialized here.
    // The logical owner is responsible for a released physical backing.
    if section.committed[index/64].load(Ordering::Acquire)&(1u64<<(index%64))!=0{
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if unsafe{VirtualAlloc(page as *const _,PAGE,MEM_COMMIT,PAGE_READWRITE)}.is_null(){
        return EXCEPTION_CONTINUE_SEARCH;
    }
    section.note_commit(index,1);
    victory_gpu::nrmb_stream_pool::fault();
    EXCEPTION_CONTINUE_EXECUTION
}

struct NrmbRingInit {
    origin: NrmbOrigin,
    reservation: Option<(usize, usize)>,
    section: Option<Arc<Section>>,
    next: usize,
    refused: bool,
}

static NRMB_RING_ACTIVE: AtomicBool = AtomicBool::new(false);
static NRMB_RING_INIT: Mutex<Option<NrmbRingInit>> = Mutex::new(None);

pub fn nrmb_ring_begin(image: usize, parent_return: Option<usize>) {
    if !std::env::var_os("VICTORY_NRMB_RING").is_some_and(|v| v == "1") {
        return;
    }
    victory_gpu::nrmb_ring_event(0, 1);
    if on_wine() || victory_gpu::vum_physical_experiment() {
        tracing::warn!("NRMB ring requires Windows and VICTORY_VUM_PHYSICAL=0");
        return;
    }
    let Some(origin) = NrmbOrigin::new(image, NRMB_RING_POOL_RVA, parent_return) else {
        victory_gpu::nrmb_ring_event(1, 1);
        tracing::warn!("NRMB ring fallback: no verified RAGE pool unwind entry or callsite");
        return;
    };
    tracing::info!(function = ?origin.function, parent_return = ?origin.parent_return,
        "NRMB ring exact initializer provenance armed");
    let mut state = NRMB_RING_INIT.lock().unwrap_or_else(|e| e.into_inner());
    *state = Some(NrmbRingInit { origin, reservation: None, section: None, next: 0, refused: false });
    NRMB_RING_ACTIVE.store(true, Ordering::Release);
}

fn nrmb_ring_reservation(base: usize, size: usize, flags: u64) {
    if !NRMB_RING_ACTIVE.load(Ordering::Acquire) { return; }
    if !(NRMB_RING_MIN_BYTES..=NRMB_RING_MAX_BYTES).contains(&size)
        || base % PAGE != 0 || size % PAGE != 0 || base.checked_add(size).is_none()
    {
        return;
    }
    let mut state = NRMB_RING_INIT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(init) = state.as_mut() else { return; };
    if !init.origin.matches() {
        victory_gpu::nrmb_ring_event(2, 1);
        tracing::info!(base = format_args!("{base:#x}"), size, flags,
            "NRMB ring reservation outside verified pool call");
        return;
    }
    victory_gpu::nrmb_ring_event(3, 1);
    if init.reservation.is_some_and(|r| r != (base,size)) {
        init.refused = true;
        tracing::warn!("NRMB ring fallback: multiple distinct reservations in pool");
    } else {
        init.reservation = Some((base, size));
        tracing::info!(base = format_args!("{base:#x}"), size, flags,
            "NRMB ring reservation verified");
    }
}

fn nrmb_ring_pages(n: usize) -> Option<(Arc<Section>, usize)> {
    if !NRMB_RING_ACTIVE.load(Ordering::Acquire) { return None; }
    let mut state = NRMB_RING_INIT.lock().unwrap_or_else(|e| e.into_inner());
    let init = state.as_mut()?;
    if init.refused || n == 0 { return None; }
    if !init.origin.matches() {
        victory_gpu::nrmb_ring_event(4, 1);
        return None;
    }
    victory_gpu::nrmb_ring_event(5, 1);
    let end = init.next.checked_add(n)?;
    // Physical pages may be allocated before the virtual reservation.
    // In that case use one bounded section rather than guessing the order.
    let capacity = init.section.as_ref().map(|s| s.pages)
        .unwrap_or_else(|| init.reservation.map_or(NRMB_RING_MAX_BYTES, |r| r.1) / PAGE);
    if end > capacity {
        init.refused = true;
        tracing::warn!(n, capacity, used = init.next,
            "NRMB ring fallback: physical allocation exceeds bounded section");
        return None;
    }
    if init.section.is_none() {
        init.section = physical_section(capacity, true, 0, true);
        if init.section.is_none() {
            init.refused = true;
            return None;
        }
    }
    let section = init.section.as_ref()?.clone();
    let first = init.next;
    init.next = end;
    victory_gpu::nrmb_ring_event(6, n as u64);
    tracing::info!(n, first, capacity, "NRMB ring physical pages selected at source");
    Some((section, first))
}

/// The original initializer keeps the guest virtual addresses and all its
/// physical page IDs. Verify the actual layout and section identity before
/// the GPU backend may bind it.
pub fn nrmb_ring_end(layout: Option<[usize; 7]>) {
    NRMB_RING_ACTIVE.store(false, Ordering::Release);
    let candidate = NRMB_RING_INIT.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(init) = candidate else { return; };
    victory_gpu::nrmb_ring_event(7, 1);
    if init.refused {
        tracing::warn!("NRMB ring fallback: ambiguous or oversized allocation sequence");
        return;
    }
    let (Some(section), Some(layout)) = (init.section, layout) else {
        tracing::warn!("NRMB ring fallback: no physical candidate or no renderer layout");
        return;
    };
    // Provenance identifies the selected physical pages even if the virtual
    // reservation was not observed. The GPU side must independently prove
    // ownership and contiguity of every byte of the actual ring resource.
    // The descriptor prefix is not part of that resource.
    let inferred = init.reservation.is_none();
    let (base, size) = match init.reservation {
        Some(reservation) => reservation,
        None => {
            let Some(size) = init.next.checked_mul(PAGE) else { return; };
            if !(NRMB_RING_MIN_BYTES..=NRMB_RING_MAX_BYTES).contains(&size) {
                tracing::warn!(size, "NRMB ring fallback: invalid admitted extent");
                return;
            }
            tracing::info!(base = format_args!("{:#x}", layout[0]), size,
                "NRMB ring reservation missing: checking complete physical mapping");
            (layout[0], size)
        }
    };
    victory_gpu::nrmb_ring_layout(base, size, section.handle as usize, layout, inferred,
        init.next as u64 * PAGE as u64);
}

// The per-page part is deliberately bounded to avoid 63,632 new Windows
// sections in the first test. The complete logical pool is segmented;
// the independently releasable part has a distinct source budget.
// VICTORY_NRMB_STREAM_MANAGED_MIB=0 restores the monolithic backing.
fn stream_layout(n:usize,managed:usize)->Vec<(usize,bool)>{
    if managed==0{return vec![(n,false)];}
    let mut out=vec![(1,true);managed.min(n)];
    let mut left=n-managed.min(n);
    while left!=0{
        let pages=left.min((32<<20)/PAGE);
        out.push((pages,false));left-=pages;
    }
    out
}
fn make_stream_pool(n:usize)->Option<Vec<Arc<Section>>>{
    let mib=std::env::var("VICTORY_NRMB_STREAM_MANAGED_MIB").ok()
        .and_then(|v|v.parse::<usize>().ok()).unwrap_or(1024).min(stream_capacity()>>20);
    let managed=if victory_gpu::nrmb_ram_tracking(){(mib<<20)/PAGE}else{0};
    let make=|plan:Vec<(usize,bool)>|->Option<Vec<Arc<Section>>>{
        let mut sections=Vec::with_capacity(plan.len());
        for (pages,release) in plan{
            let section=if release{physical_section_kind(pages,false,0,false,true,true,false)}
            else{physical_section(pages,false,0,false)}?;
            sections.push(section);
        }
        Some(sections)
    };
    // No stream census is published until every section was created.
    let mut sections=make(stream_layout(n,managed)).or_else(||{
        victory_gpu::nrmb_stream_pool::fallback();
        make(stream_layout(n,0))
    })?;
    STREAM_SEGMENTS.store(sections.len(),Ordering::Release);
    victory_gpu::nrmb_stream_pool::selected((n*PAGE) as u64);
    let mut first=0;
    let mut independent=0;
    for section in &mut sections {
        let s=Arc::get_mut(section).expect("unpublished stream section");
        s.stream_pool=true;s.stream_offset=first;first+=s.pages;
        if s.managed.is_some(){independent+=s.pages;}
    }
    victory_gpu::nrmb_stream_pool::managed((independent*PAGE) as u64);
    tracing::info!(n,bytes=n*PAGE,sections=sections.len(),managed_bytes=independent*PAGE,
        "NRMB streaming physical owner selected at RAGE source");
    Some(sections)
}
#[cfg(test)]
#[test]
fn stream_layout_keeps_every_physical_page(){
    for managed in [0,1,16384,63632,70000]{
        let plan=stream_layout(63632,managed);
        assert_eq!(plan.iter().map(|p|p.0).sum::<usize>(),63632);
        assert_eq!(plan.iter().filter(|p|p.1).map(|p|p.0).sum::<usize>(),managed.min(63632));
        assert!(plan.iter().all(|&(n,m)|n!=0&&(!m||n==1)));
    }
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(_size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    if let Some((section, offset)) = nrmb_ring_pages(n) {
        let mut table = page_table_mut();
        let first = table.next_page;
        table.next_page += n * FRAMES;
        for i in 0..n {
            table.pages.insert(first + i * FRAMES, Slice { section: section.clone(), index: offset + i });
        }
        drop(table);
        for i in 0..n {
            // SAFETY: the title supplied n writable page-number entries.
            unsafe { pages.add(i).write(first + i * FRAMES) };
        }
        return 1;
    }
    let mut sections: Vec<Arc<Section>> = Vec::new();
    let mut left = n;
    if let Some(bank)=transient_sections(flags,n,pages as usize){
        sections=bank;left=0;
    }
    // The physical owner is selected at the exact RAGE source call,
    // before page IDs are published. Never split or import this pool into
    // unrelated VUM experiments. Ordinary section semantics on refusal.
    if left!=0 && stream_source(flags,n){
        if STREAM_CHOSEN.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
            if let Some(pool)=make_stream_pool(n){
                sections=pool;left=0;
            }else{
                STREAM_CHOSEN.store(false,Ordering::Release);
                victory_gpu::nrmb_stream_pool::fallback();
            }
        }else{victory_gpu::nrmb_stream_pool::fallback();}
    }
    // Candidate prefix only; never commit the entire multi-GiB pool.
    // Page numbers remain contiguous/opaque; runs already split at section
    // boundaries for map and DirectStorage. If a candidate fails, use the
    // old reserved section for the remainder.
    while left != 0 && victory_gpu::vum_physical_experiment() && !on_wine() {
        let candidate = left.min((32 << 20) / PAGE);
        let charge = (candidate * PAGE) as u64;
        if VUM_POOL_RESERVED.fetch_update(Ordering::AcqRel,Ordering::Relaxed,|n|
            n.checked_add(charge).filter(|&v| v <= victory_gpu::vum_physical_budget())).is_err() { break; }
        match physical_section(candidate, true, charge, false) {
            Some(section) => { sections.push(section); left -= candidate; }
            None => { VUM_POOL_RESERVED.fetch_sub(charge,Ordering::Relaxed); break; }
        }
    }
    // No indiscriminate allocation prefix: reserve independent backing
    // only at the first mapping of a page selected by resource intent.
    // Pages already exposed through mapping or DirectStorage are frozen.
    // SEC_RESERVE committed pages cannot be individually decommitted.
    // Prepare smaller independently owned section lifetimes, without
    // changing Xbox page numbers or the mapping/DirectStorage contracts.
    // Actual release-on-send needs a separate stable page identity and
    // replacement of every live view; do not close a live section here.
    static NRMB_RAM_SEGMENTS:LazyLock<usize>=LazyLock::new(||
        std::env::var("VICTORY_NRMB_RAM_SEGMENTS_MB").ok()
            .and_then(|v|v.parse::<usize>().ok())
            .filter(|&v|v!=0).map(|v|v.clamp(8,128)<<20).unwrap_or(0));
    if *NRMB_RAM_SEGMENTS!=0 && !on_wine() {
        let pages_per_section=*NRMB_RAM_SEGMENTS/PAGE;
        while left>pages_per_section {
            let Some(section)=physical_section(pages_per_section,false,0,false) else {break;};
            sections.push(section);
            left-=pages_per_section;
        }
    }
    if left != 0 {
        let Some(section) = physical_section(left, on_wine(), 0, false) else {
            tracing::warn!(n, flags, "XMemAllocatePhysicalPages failed");
            unsafe { count.write(0) };
            return 0;
        };
        sections.push(section);
    }
    let mut table = page_table_mut();
    let first = table.next_page;
    table.next_page += n * FRAMES;
    let mut page = first;
    for section in sections {
        for index in 0..section.pages {
            table.pages.insert(page, Slice { section: section.clone(), index });
            page += FRAMES;
        }
    }
    // Title memory is touched without our locks: a fault there may wait for
    // a mapping call, which takes them.
    drop(table);
    for index in 0..n {
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: the title keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
const FRAMES: usize = PAGE >> 12;

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    // SAFETY: the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let mut table = page_table_mut();
    // Dropped without the lock: the last page of a section unmaps its window.
    let gone: Vec<Slice> = numbers.iter().filter_map(|number| table.pages.remove(number)).collect();
    drop(table);
    drop(gone);
    1
}

/// A view of our own on consecutive slices of one section, committed and
/// writable, unmapped when dropped.
struct View {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl View {
    /// Maps `n` slices from `slice` on.
    fn map(slice: &Slice, n: usize) -> Option<View> {
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
        // SAFETY: slices of a section we own; the view is ours until dropped.
        let handle=slice.section.native_handle()?;
        let at = unsafe {
            MapViewOfFile(
                handle,
                FILE_MAP_WRITE,
                (offset >> 32) as u32,
                offset as u32,
                len,
            )
        };
        if at.Value.is_null() {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not mapped for a write");
            return None;
        }
        let view = View { at, len };
        let committed=if slice.section.managed.is_some() || slice.section.stream_pool {
            slice.section.commit_shown(slice.index,at.Value as usize,len)
        } else {commit(at.Value as usize,len)};
        if !committed {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not committed for a write");
            return None;
        }
        Some(view)
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the view holds `len` committed read-write bytes, ours
        // alone while `self` lives (other views of the slices only alias
        // them, as the console's do).
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: our view.
        unsafe { UnmapViewOfFile(self.at) };
    }
}

/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table. `None`
/// if a page is unknown or `pages` ends early.
fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(page, offset, len, "a physical page the title does not own (any more)");
            return None;
        };
        slice.expose();
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

/// Whether the title owns every page under bytes `[offset, offset + len)`.
pub(crate) fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

/// Where the title sees the pages under bytes `[offset, offset + len)` now,
/// in order (for the streaming trace: whether that changed while a request
/// wrote them).
pub(crate) fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages.get(offset / PAGE..(offset + len).div_ceil(PAGE)).unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers.iter().filter_map(|n| table.pages.get(n)).map(Slice::exposed_clone).collect()
    };
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut at: Vec<(usize, usize)> = slices.iter().flat_map(|slice| shown.at(slice)).collect();
    at.sort_unstable();
    at
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// One view per run of consecutive pages, not one per page: each view
/// costs a map, a commit and an unmap (which flushes every core's TLB).
/// False if a page is unknown or the host fails.
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        return false;
    };
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let k = (n * PAGE - within).min(data.len() - done);
        let _access=victory_gpu::vum_physical_access_origin(slice.section.id(),
            (slice.index*PAGE+within) as u64,k,victory_gpu::nrmb_texture::RestoreOrigin::PhysicalWrite);
        if let Some(at) = slice.section.window(slice.index, *n) {
            // SAFETY: committed bytes of the section's view, which `runs`
            // holds; the title's other uses of them race as on the console.
            unsafe { std::ptr::copy_nonoverlapping(data[done..].as_ptr(), (at + within) as *mut u8, k) };
        } else {
            let Some(mut view) = View::map(slice, *n) else {
                return false;
            };
            view.bytes()[within..within + k].copy_from_slice(&data[done..done + k]);
        }
        (within, done) = (0, done + k);
    }
    true
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub(crate) struct PageWindow {
    view: Window,
    within: usize,
    len: usize,
    // Outlives decompression into the private section view.
    _access: victory_gpu::VumCpuAccess,
}

enum Window {
    /// In the section's own view, which the section holds.
    Kept(usize, #[expect(dead_code, reason = "held for the view")] Arc<Section>),
    Own(View),
}

impl PageWindow {
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        let (within, len) = (self.within, self.len);
        match &mut self.view {
            // SAFETY: committed bytes of the section's view, ours alone as
            // far as the runtime goes (other views alias them, as the
            // console's do).
            Window::Kept(at, _) => unsafe { std::slice::from_raw_parts_mut((*at + within) as *mut u8, len) },
            Window::Own(view) => &mut view.bytes()[within..within + len],
        }
    }
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown, or a host failure), which `write_physical` then handles or
/// reports.
pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    let access=victory_gpu::vum_physical_access_origin(slice.section.id(),
        (slice.index*PAGE+offset%PAGE) as u64,len,victory_gpu::nrmb_texture::RestoreOrigin::PhysicalWindow);
    let view = match slice.section.window(slice.index, *n) {
        Some(at) => Window::Kept(at, slice.section.clone()),
        None => Window::Own(View::map(slice, *n)?),
    };
    Some(PageWindow {
        view,
        within: offset % PAGE,
        len,
        _access: access,
    })
}

/// The title addresses that show bytes `[offset, offset + len)` of `pages`
/// now, byte for byte, as runs (address, bytes) in address order: a write
/// to the pages through a view of our own ([`page_window`],
/// [`write_physical`]) lands there too, and nothing that watches those
/// addresses sees it. Empty if no view shows them. Byte for byte, not by
/// whole pages: the title packs several small textures into one page and
/// fills each with a request of its own.
pub(crate) fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched.iter().map(|page| table.pages.get(page).map(Slice::exposed_clone)).collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for (i, slice) in slices.iter().enumerate() {
            let Some(slice) = slice else { continue };
            // The bytes of this page that the write covers.
            let lo = if i == 0 { offset % PAGE } else { 0 };
            let hi = (end - (first + i) * PAGE).min(PAGE);
            pieces.extend(shown.at(slice).into_iter().map(|(at, _)| (at + lo, hi - lo)));
        }
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

// Only complete pages of an independently releasable streaming section
// get a replay recipe. A partial overwrite may leave an older recipe,
// but final admission compares the complete current page to its digest.
pub(crate) fn stream_source_pages(pages:&[usize],offset:usize,len:usize)->bool{
    let Some(end)=offset.checked_add(len) else{return false;};
    let first=offset.div_ceil(PAGE);
    let last=end/PAGE;
    if first>=last{return false;}
    let Some(numbers)=pages.get(first..last) else{return false;};
    let table=page_table();
    numbers.iter().any(|n|table.pages.get(n).is_some_and(|s|
        s.section.stream_pool && s.section.managed.is_some() && s.index==0))
}
pub(crate) fn record_stream_source(pages:&[usize],offset:usize,data:&[u8],source:&victory_gpu::nrmb_texture::Source){
    let Some(end)=offset.checked_add(data.len()) else{return;};
    let first=offset.div_ceil(PAGE);
    let last=end/PAGE;
    if first>=last{return;}
    let Some(numbers)=pages.get(first..last) else{return;};
    let table=page_table();
    for (i,number) in numbers.iter().enumerate(){
        let Some(slice)=table.pages.get(number) else{continue;};
        if !slice.section.stream_pool || slice.section.managed.is_none() || slice.index!=0{continue;}
        let from=(first+i)*PAGE-offset;
        victory_gpu::nrmb_texture::remember(slice.section.id(),source,from,&data[from..from+PAGE]);
    }
}

/// DirectStorage has put bytes `[offset, offset + len)` of `pages` into
/// memory, through a view of our own: the GPU side is told where the title
/// sees them, so that what it copied there before they arrived (a texture
/// uploaded when its view was written holds whatever the pages held then)
/// is copied again. Call when the bytes are there.
/// `VICTORY_STREAM_NOTICE=0`: not told; what is then done is
/// `VICTORY_PAGE_WRITES`' to say (`victory_gpu::title_memory_written`).
pub(crate) fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        if stream_notice() {
            victory_gpu::kernel_will_write(at, bytes);
        } else {
            victory_gpu::title_memory_written(at, bytes, true);
        }
    }
}

/// What the title's mapping calls cost since the last asking, for the
/// streaming log, counted only while that log is on: calls, pages,
/// milliseconds in all, the longest one's and waiting for the lock; the same
/// of the GPU's page-mapping copies ([`map_alias`]; calls and milliseconds);
/// and by system call (unmap, split, map, commit) how many and their
/// milliseconds.
static MAPPING: [std::sync::atomic::AtomicU64; 15] = [const { std::sync::atomic::AtomicU64::new(0) }; 15];

pub(crate) fn map_costs() -> Option<String> {
    let n: [u64; 15] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6 | 8 | 10 | 12 | 14);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

/// The system calls that change a mapping, as [`MAPPING`] counts them.
#[derive(Clone, Copy)]
enum Call {
    Unmap = 7,
    Split = 9,
    Map = 11,
    Commit = 13,
}

/// Runs `f`, a system call, and counts it while the streaming log is on.
fn counted<T>(call: Call, f: impl FnOnce() -> T) -> T {
    if !super::dstorage::stream_log::on() {
        return f();
    }
    let started = std::time::Instant::now();
    let done = f();
    MAPPING[call as usize].fetch_add(1, Ordering::Relaxed);
    MAPPING[call as usize + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    done
}

/// Counts a mapping call when dropped.
struct Costed {
    started: std::time::Instant,
    /// `None`: a copy of mappings.
    pages: Option<usize>,
    waited: u64,
}

impl Costed {
    fn begin(pages: Option<usize>) -> Option<Costed> {
        super::dstorage::stream_log::on().then(|| Costed { started: std::time::Instant::now(), pages, waited: 0 })
    }
}

impl Drop for Costed {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos() as u64;
        let Some(pages) = self.pages else {
            MAPPING[5].fetch_add(1, Ordering::Relaxed);
            MAPPING[6].fetch_add(ns, Ordering::Relaxed);
            return;
        };
        for (i, n) in [1, pages as u64, ns].into_iter().enumerate() {
            MAPPING[i].fetch_add(n, Ordering::Relaxed);
        }
        MAPPING[3].fetch_max(ns, Ordering::Relaxed);
        MAPPING[4].fetch_add(self.waited, Ordering::Relaxed);
    }
}

/// Whether a mapping change asks the host only for what it needs: no split
/// of a placeholder that is already the view's own, no commit of section
/// pages that are committed (`VICTORY_MAP_LEAN=0`: both every time, as
/// before).
///
/// All of the title's streaming goes through one thread, which maps the
/// pages of a batch and then submits it. Each call waits for the process's
/// one address-space lock, behind the guards' and the driver's: 200 to 400
/// us a page in the world against 10 in a menu, 2 to 4 s of every 5 s of
/// that thread (runs stream-1 and -2; all six stacks taken of it in the
/// opening were in these calls), so that models came as fast as their pages
/// could be mapped. A page took up to four calls (unmap, split, map,
/// commit), twice: the title maps a page into its pool and then has the GPU
/// map it into its tiled heap.
fn lean() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_LEAN").is_none_or(|v| v != "0"));
    *ON
}

/// The title's streaming thread runs below normal priority, as do sixteen
/// workers of ours when pipelines are made; on the console nothing else
/// wants its core. Called where that thread maps and submits: lifts a
/// thread that is below normal to above it (`VICTORY_STREAM_PRIORITY=0`:
/// left as the title set it).
pub(crate) fn lift_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_PRIORITY").is_none_or(|v| v != "0"));
    if !*ON {
        return;
    }
    // SAFETY: plain calls on this thread.
    unsafe {
        let thread = GetCurrentThread();
        if matches!(GetThreadPriority(thread), -2..0) {
            SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    let base = address as usize;
    // Read before any lock is taken: a fault in title memory may wait for
    // the mapping call that holds them.
    // SAFETY: the title passes `n` page numbers, or null.
    let pages = (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    let mut costed = Costed::begin(Some(n));
    let _called = victory_gpu::timeline::span("the title's XMemMapPhysicalPages");
    let _busy = Busy::begin();
    let mut physical = physical();
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    // Until the pages are mapped again: `unmap` takes whole views away and
    // maps what stays of them again, and a mapped view is a reservation
    // until it is committed. A read of title memory in place must not fall
    // into that gap (`victory_gpu::title_memory_remapping`).
    let _changing = victory_gpu::title_memory_remapping();
    unmap(&mut physical, base, n * PAGE);
    let Some(pages) = pages else {
        return address;
    };
    let wanted: Vec<_> = pages.iter().enumerate().map(|(i,&page)| (base+i*PAGE,page)).collect();
    let slices = mapping_slices(&wanted);
    let sparse=n==stream_capacity()/PAGE && slices.iter().enumerate().all(|(i,s)|
        s.as_ref().is_some_and(|s|s.section.stream_pool&&s.section.stream_offset+s.index==i))
        && stream_store_source();
    if sparse{stream_store_begin(base,n*PAGE);}
    let mut i = 0;
    while i < n {
        let Some(first) = slices[i].clone() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        // One view per run of consecutive slices of one section.
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(slice, k)| {
                slice.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        if !map_with_commit(&mut physical, base + i * PAGE, run * PAGE, first, !sparse) {
            // A segmented sparse store is published only on complete
            // mapping. Undo the already mapped prefix on OS failure.
            if sparse {
                if i!=0{unmap(&mut physical,base,i*PAGE);}
                else{
                    let mut store=STREAM_STORE.lock().unwrap_or_else(|e|e.into_inner());
                    if store.as_ref().is_some_and(|s|s.base==base&&s.runs.is_empty()){
                        STREAM_BASE.store(0,Ordering::Release);*store=None;
                    }
                }
            }
            return std::ptr::null_mut();
        }
        i += run;
    }
    address
}

/// Resolve the mapping batch under PAGES. During the verified RAGE
/// initializer, assign each previously unexposed page its reservation-relative
/// slot by swapping the two unused physical offsets. Page numbers never
/// change. Both pages must still be owned and untouched; if a permutation
/// conflicts with an exposed page, keep the old mapping and let the existing
/// exact contiguous-run validation reject the native ring if necessary.
/// PHYSICAL serializes mapping callers, PAGES excludes DirectStorage lookup.
/// A prior private view (including an in-progress request) freezes its offset.
fn mapping_slices(wanted: &[(usize, usize)]) -> Vec<Option<Slice>> {
    let candidate = if NRMB_RING_ACTIVE.load(Ordering::Acquire) {
        let state = NRMB_RING_INIT.lock().unwrap_or_else(|e| e.into_inner());
        state.as_ref().and_then(|init| {
            if init.refused { return None; }
            let (base, size) = init.reservation?;
            Some((base, size, init.section.as_ref()?.clone()))
        })
    } else { None };
    let Some((base, size, section)) = candidate else {
        let targets=if on_wine() {None} else {victory_gpu::nrmb_ram_target_ranges()};
        let Some(targets)=targets.filter(|t|wanted.iter().any(|&(at,number)|
            number!=0 && victory_gpu::nrmb_ram_target_page(t,at))) else {
            let table = page_table();
            return wanted.iter().map(|&(_, page)| table.pages.get(&page).map(Slice::exposed_clone)).collect();
        };
        // Changing a page's backing is permitted only BEFORE any caller
        // has obtained a Slice, including in-progress DirectStorage.
        // PAGES excludes all exposure paths; do not copy, remap or change
        // previously committed storage. Keep old sections alive until
        // after dropping the page-table write lock.
        let mut table=page_table_mut();
        let mut retired=Vec::new();
        let mut unused=Vec::new();
        let mut result=Vec::with_capacity(wanted.len());
        for &(at,number) in wanted {
            if number!=0 && victory_gpu::nrmb_ram_target_page(&targets,at) {
                if let Some(s)=table.pages.get(&number) {
                    if s.section.managed.is_none() {
                        victory_gpu::nrmb_ram_source_event(0);
                        let fresh=!s.section.nrmb_ring && !s.section.stream_pool && !s.section.transient_bank && s.section.vum_charge==0
                            && s.section.ring_seen.get(s.index).is_some_and(|seen|!seen.load(Ordering::Acquire))
                            && s.section.committed[s.index/64].load(Ordering::Acquire)&(1u64<<(s.index%64))==0;
                        if !fresh {
                            victory_gpu::nrmb_ram_source_event(2);
                        } else if victory_gpu::nrmb_ram_available() {
                            match physical_section_with(1,false,0,false,true) {
                                Some(new) if new.managed.is_some()=>{
                                    let old=table.pages.insert(number,Slice{section:new,index:0})
                                        .expect("NRMB selected page");
                                    retired.push(old);
                                    victory_gpu::nrmb_ram_source_event(1);
                                }
                                Some(new)=>{unused.push(new);victory_gpu::nrmb_ram_source_event(3);}
                                None=>victory_gpu::nrmb_ram_source_event(3),
                            }
                        } else {victory_gpu::nrmb_ram_source_event(3);}
                    }
                }
            }
            result.push(table.pages.get(&number).map(Slice::exposed_clone));
        }
        drop(table);
        drop(retired);
        drop(unused);
        return result;
    };
    let mut table = page_table_mut();
    let mut reverse = HashMap::new();
    for (&number, slice) in &table.pages {
        if Arc::ptr_eq(&slice.section, &section) {
            reverse.insert(slice.index, number);
        }
    }
    let mut result = Vec::with_capacity(wanted.len());
    let mut moved = 0u64;
    let mut blocked = 0u64;
    for &(at, number) in wanted {
        if let Some(slice) = table.pages.get(&number) {
            if Arc::ptr_eq(&slice.section, &section) && at >= base && at-base < size
                && (at-base)%PAGE == 0
            {
                let current = slice.index;
                let desired = (at-base)/PAGE;
                if current != desired {
                    let other = reverse.get(&desired).copied();
                    if let Some(other) = other.filter(|_| {
                        section.ring_seen.get(current).is_some_and(|s| !s.load(Ordering::Acquire))
                            && section.ring_seen.get(desired).is_some_and(|s| !s.load(Ordering::Acquire))
                    }) {
                        table.pages.get_mut(&number).expect("selected ring page").index = desired;
                        table.pages.get_mut(&other).expect("selected ring peer").index = current;
                        reverse.insert(desired, number);
                        reverse.insert(current, other);
                        moved += 1;
                    } else { blocked += 1; }
                }
            }
        }
        // Expose immediately, even for a repeated page in this batch.
        result.push(table.pages.get(&number).map(Slice::exposed_clone));
    }
    if moved != 0 { victory_gpu::nrmb_ring_event(8, moved); }
    if blocked != 0 { victory_gpu::nrmb_ring_event(9, blocked); }
    if moved != 0 || blocked != 0 {
        tracing::debug!(moved, blocked, "NRMB ring initial physical permutation");
    }
    result
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (the title passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    lift_thread();
    if side_by_side() > 1 && n > 1 {
        // Read before any lock is taken, as in `XMemMapPhysicalPages`.
        let wanted: Vec<(usize, usize)> = (0..n)
            // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
            .map(|i| unsafe { (*addresses.add(i) as usize, if pages.is_null() { 0 } else { *pages.add(i) }) })
            .collect();
        if wanted.iter().all(|w| w.0 % PAGE == 0) {
            return scatter(&wanted).into();
        }
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

/// Maps the physical pages shown at `[from, from + len)` at `to` as well,
/// in place of what `to` shows; `from` 0 unmaps. The GPU's page-mapping
/// copies (`victory_gpu`, queue `CopyPageMappingsBatchX`):
/// the title maps pages into a pool view, then has the GPU map them into its tiled
/// heap. Page by page; false if a source page is not mapped physical memory.
pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    let _costed = Costed::begin(None);
    let _busy = Busy::begin();
    let mut physical = physical();
    // As in `XMemMapPhysicalPages`: no read in place meets the gap.
    let _changing = victory_gpu::title_memory_remapping();
    unmap(&mut physical, to, len);
    for k in (0..len).step_by(PAGE) {
        if from == 0 {
            break;
        }
        let at = from + k;
        let Some(slice) = physical.slice_at(at) else {
            return false;
        };
        if !map(&mut physical, to + k, PAGE, slice) {
            return false;
        }
    }
    true
}

/// [`map_alias`] of many ranges, in order.
pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    let _costed = Costed::begin(None);
    lift_thread();
    if side_by_side() <= 1 {
        return ranges.iter().all(|&(to, from, len)| map_alias(to, from, len));
    }
    // By the page: the address, and the one whose page it is to show.
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize).step_by(PAGE).map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages.iter().any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0)) {
        return ranges.iter().all(|&(to, from, len)| map_alias(to, from, len));
    }
    let mut ok = true;
    let mut at = 0;
    while at < pages.len() {
        let _busy = Busy::begin();
        let mut physical = physical();
        let mut ops: Vec<Op> = Vec::new();
        let mut touched = std::collections::HashSet::new();
        for &(to, from) in &pages[at..] {
            // A page the group changes already, or one it would be mapped
            // from: after it.
            if ops.len() == GROUP || touched.contains(&to) || from.is_some_and(|from| touched.contains(&from)) {
                break;
            }
            let slice = from.map(|from| physical.slice_at(from));
            ok &= !matches!(slice, Some(None));
            touched.insert(to);
            ops.push(Op::new(to, slice.flatten()));
            at += 1;
        }
        let _changing = victory_gpu::title_memory_remapping();
        ok &= change(&mut physical, ops);
    }
    ok
}

/// Maps (page number not 0) or unmaps each address; false if a page is not
/// the title's or the host refuses one.
fn scatter(wanted: &[(usize, usize)]) -> bool {
    let mut ok = true;
    let mut at = 0;
    while at < wanted.len() {
        let _busy = Busy::begin();
        let mut costed = Costed::begin(None);
        let mut ops: Vec<Op> = Vec::new();
        let mut physical = physical();
        if let Some(costed) = &mut costed {
            costed.waited = costed.started.elapsed().as_nanos() as u64;
        }
        {
            let mut touched = std::collections::HashSet::new();
            let start = at;
            for &(to, _) in &wanted[start..] {
                if at-start == GROUP || !touched.insert(to) { break; }
                at += 1;
            }
            let batch = &wanted[start..at];
            for (&(to,page), slice) in batch.iter().zip(mapping_slices(batch)) {
                if page != 0 && slice.is_none() {
                    tracing::warn!(page, "XMemMapPhysicalPagesScatter: unknown page");
                    ok = false;
                }
                ops.push(Op::new(to, slice));
            }
        }
        if let Some(costed) = &mut costed {
            costed.pages = Some(ops.len());
        }
        let _changing = victory_gpu::title_memory_remapping();
        ok &= change(&mut physical, ops);
    }
    ok
}

/// Pages changed under the locks at once.
const GROUP: usize = 64;

/// How many threads map a group of pages side by side (`VICTORY_MAP_THREADS`;
/// 8 unless set; 1: the caller alone, a page after the other; `auto`: 1 while
/// mapping takes little of the time, [`WIDE`] while the title streams as fast
/// as its pages are mapped, [`Busy`]).
///
/// shortcut: `auto` is not the default. The intro's diner was there in time
/// with it (one run, textures-d3), but in the dorm, where each call takes 0.3
/// ms of something that only one at a time gets (until a step of the mission,
/// after which it takes 0.01), 16 threads map no more pages than one, and the
/// groups hold the mapping lock: 260 ms a frame against 125 (textures-d4, -d2).
///
/// Mapping and unmapping a view wait for a lock that every protection change
/// of a view takes too, and our guards make 100,000 of those a second, from
/// many threads, in the world: 0.2 to 4 ms a page. One thread stands in that
/// queue once at a time. In a bench (60,000 views, five threads changing
/// protections) one thread mapped 1,500 pages a second, eight 30,000.
fn side_by_side() -> usize {
    // Diagnostics: 1 and 8 by turns.
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = victory_gpu::switched("VICTORY_MAP_THREADS") {
        return if on { 8 } else { 1 };
    }
    match asked_threads() {
        Some(n) => n,
        None if BUSY.2.load(Ordering::Relaxed) => WIDE,
        None => 1,
    }
}

/// Threads while the title streams fast: they stand in the host's queue side
/// by side, each for a millisecond or two a page in the world's first seconds.
const WIDE: usize = 16;

/// `VICTORY_MAP_THREADS` as a number; `None`: by how much there is to map.
fn asked_threads() -> Option<usize> {
    static ASKED: LazyLock<Option<usize>> = LazyLock::new(|| {
        match std::env::var("VICTORY_MAP_THREADS") {
            Ok(v) if v.trim() == "auto" => None,
            v => Some(v.ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8).clamp(1, 32)),
        }
    });
    *ASKED
}

/// Of the window under way: when it began, the nanoseconds spent mapping in
/// it; and whether the last one was busy.
static BUSY: (Mutex<Option<std::time::Instant>>, AtomicU64, std::sync::atomic::AtomicBool) =
    (Mutex::new(None), AtomicU64::new(0), std::sync::atomic::AtomicBool::new(false));

/// Counts the time a mapping call of the title's takes, as long as it lives.
/// More than a quarter of a window, and the calls are what loading waits for
/// (one thread of the title's makes them); less than a twentieth, they are
/// not any more.
struct Busy(std::time::Instant);

impl Busy {
    fn begin() -> Busy {
        Busy(std::time::Instant::now())
    }
}

/// Whether mapping is busy after a window of `window` with `spent` in it.
fn busy_after(was: bool, spent: std::time::Duration, window: std::time::Duration) -> bool {
    spent * if was { 20 } else { 4 } > window
}

impl Drop for Busy {
    fn drop(&mut self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        let all = BUSY.1.fetch_add((now - self.0).as_nanos() as u64, Ordering::Relaxed) + (now - self.0).as_nanos() as u64;
        let mut began = BUSY.0.lock().unwrap_or_else(|e| e.into_inner());
        let window = now - *began.get_or_insert(self.0);
        if window < WINDOW {
            return;
        }
        *began = Some(now);
        BUSY.1.store(0, Ordering::Relaxed);
        let was = BUSY.2.load(Ordering::Relaxed);
        let is = busy_after(was, std::time::Duration::from_nanos(all), window);
        if was != is {
            BUSY.2.store(is, Ordering::Relaxed);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if asked_threads().is_none() && SAID.fetch_add(1, Ordering::Relaxed) < 200 {
                tracing::info!(
                    "title pages are mapped by {} (VICTORY_MAP_THREADS): {:.0} ms of the last {:.0} ms went into mapping calls",
                    if is { "several threads" } else { "the caller alone" },
                    all as f64 / 1e6,
                    window.as_secs_f64() * 1e3
                );
            }
        }
    }
}

/// A page of address space to unmap and, with a slice, map anew.
struct Op {
    at: usize,
    slice: Option<Slice>,
    /// A view of this page alone is there, to be unmapped.
    had: bool,
    /// The placeholder is the page's own (or will be, after the unmapping).
    own: bool,
}

impl Op {
    fn new(at: usize, slice: Option<Slice>) -> Op {
        Op { at, slice, had: false, own: false }
    }

    /// The system calls; whether the host did as asked.
    fn run(&self) -> bool {
        if self.had {
            // SAFETY: a view we mapped; it becomes a placeholder again.
            let gone = counted(Call::Unmap, || unsafe {
                UnmapViewOfFile2(
                    GetCurrentProcess(),
                    MEMORY_MAPPED_VIEW_ADDRESS { Value: self.at as *mut c_void },
                    MEM_PRESERVE_PLACEHOLDER,
                )
            });
            if gone == 0 {
                return false;
            }
        }
        let Some(slice) = &self.slice else {
            return true;
        };
        show(self.at, PAGE, slice, self.own)
    }
}

/// Does `ops`, each of another page, side by side: first what is noted of
/// the pages goes, then the system calls, then what is there now is noted.
/// With [`PHYSICAL`] and the change of mapping (`title_memory_remapping`)
/// held.
fn change(physical: &mut Physical, mut ops: Vec<Op>) -> bool {
    for op in &mut ops {
        let there = physical
            .views
            .range(..=op.at)
            .next_back()
            .filter(|(base, view)| op.at < **base + view.0)
            .map(|(base, view)| (*base, view.0));
        match there {
            Some((base, PAGE)) if base == op.at => {
                stream_store_unmapping(op.at,op.at+PAGE);
                if let Some((size, slice)) = physical.views.remove(&op.at) {
                    shown_mut().forget(op.at, size, &slice);
                }
                victory_gpu::title_memory_unmapping(op.at, PAGE);
                physical.holes.remove(&op.at);
                (op.had, op.own) = (true, lean());
            }
            // Part of a larger view.
            Some(_) => {
                unmap(physical, op.at, PAGE);
            }
            None => {}
        }
        if op.had {
            continue;
        }
        op.own = physical.holes.remove(&op.at) == Some(PAGE) && lean();
        if op.slice.is_some() && !op.own {
            // Cut out of a larger placeholder here, not side by side: a
            // thread that maps a piece while others cut the same one can
            // fail.
            split(op.at, PAGE);
            op.own = true;
        }
    }
    let done = pool::all(ops);
    let mut ok = true;
    for (op, done) in done {
        match op.slice {
            Some(slice) if done => {
                // As in `map`.
                shown_mut().note(op.at, PAGE, &slice);
                victory_gpu::title_memory_remapped(op.at, PAGE);
                victory_gpu::title_memory_view(op.at, PAGE, slice.section.id(), (slice.index * PAGE) as u64);
                physical.views.insert(op.at, (PAGE, slice));
            }
            None if op.had && done => {
                physical.holes.insert(op.at, PAGE);
            }
            _ => ok &= done,
        }
    }
    ok
}

/// The threads that do the system calls of [`change`].
mod pool {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    use super::{Op, side_by_side};

    struct Batch {
        ops: Vec<(Op, AtomicBool)>,
        next: AtomicUsize,
        /// Ops not done yet.
        left: AtomicUsize,
        over: (Mutex<bool>, Condvar),
    }

    impl Batch {
        /// Does ops until none is left to begin.
        fn work(&self) {
            loop {
                let i = self.next.fetch_add(1, Ordering::Relaxed);
                let Some((op, done)) = self.ops.get(i) else {
                    return;
                };
                done.store(op.run(), Ordering::Release);
                if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
                    *self.over.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.over.1.notify_all();
                }
            }
        }
    }

    struct Pool {
        batches: Mutex<VecDeque<Arc<Batch>>>,
        more: Condvar,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        static STARTED: std::sync::Once = std::sync::Once::new();
        let pool = POOL.get_or_init(|| Pool { batches: Mutex::default(), more: Condvar::new() });
        STARTED.call_once(|| {
            let started = (1..super::asked_threads().unwrap_or(super::WIDE).max(side_by_side()))
                .filter(|i| std::thread::Builder::new().name(format!("mapping {i}")).spawn(|| serve(pool)).is_ok())
                .count();
            tracing::info!(started, "threads that map pages side by side (VICTORY_MAP_THREADS=1: none)");
        });
        pool
    }

    fn serve(pool: &Pool) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: a plain call on our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        let mut batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(batch) = batches.front().cloned() else {
                batches = pool.more.wait(batches).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if batch.next.load(Ordering::Relaxed) >= batch.ops.len() {
                // All begun: nobody needs to see it any more.
                if batches.front().is_some_and(|b| Arc::ptr_eq(b, &batch)) {
                    batches.pop_front();
                }
                continue;
            }
            drop(batches);
            batch.work();
            batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `ops`; each with whether the host did it.
    pub(super) fn all(ops: Vec<Op>) -> Vec<(Op, bool)> {
        // Waking the others takes longer than a few quick calls.
        if ops.len() < 3 {
            return ops
                .into_iter()
                .map(|op| {
                    let done = op.run();
                    (op, done)
                })
                .collect();
        }
        let n = ops.len();
        let batch = Arc::new(Batch {
            ops: ops.into_iter().map(|op| (op, AtomicBool::new(false))).collect(),
            next: AtomicUsize::new(0),
            left: AtomicUsize::new(n),
            over: Default::default(),
        });
        let pool = pool();
        pool.batches.lock().unwrap_or_else(|e| e.into_inner()).push_back(batch.clone());
        if n > side_by_side() {
            pool.more.notify_all();
        } else {
            (1..n).for_each(|_| pool.more.notify_one());
        }
        batch.work();
        let mut over = batch.over.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*over {
            over = batch.over.1.wait(over).unwrap_or_else(|e| e.into_inner());
        }
        drop(over);
        // No worker changes it any more (one may still hold it for a moment).
        batch
            .ops
            .iter()
            .map(|(op, done)| {
                let op = Op { at: op.at, slice: op.slice.clone(), had: op.had, own: op.own };
                (op, done.load(Ordering::Acquire))
            })
            .collect()
    }
}

/// Maps `slice` and the slices after it over `[base, base + len)`, which
/// must lie in one placeholder.
fn map(physical: &mut Physical, base: usize, len: usize, slice: Slice) -> bool {
    map_with_commit(physical,base,len,slice,true)
}
fn map_with_commit(physical:&mut Physical,base:usize,len:usize,slice:Slice,eager:bool)->bool{
    let own = physical.holes.remove(&base) == Some(len) && lean();
    if !show_with_commit(base, len, &slice, own, eager) {
        return false;
    }
    if !eager {stream_store_mapped(base,len,&slice);}
    // Noted before the GPU side is told: bytes DirectStorage put in earlier,
    // without notice at these addresses ([`pages_written`]), are there by
    // the time the copies of them go.
    shown_mut().note(base, len, &slice);
    // New contents, read-write: the GPU side's copies no longer guard it.
    victory_gpu::title_memory_remapped(base, len);
    // What the range shows now, for the GPU side's in-place census.
    victory_gpu::title_memory_view(base, len, slice.section.id(), (slice.index * PAGE) as u64);
    if slice.section.transient_bank{
        victory_gpu::nrmb_note_transient_mapping(slice.section.id(),(slice.index*PAGE) as u64,len as u64);
    }
    physical.views.insert(base, (len, slice));
    true
}

/// Cuts `[base, base + len)` out of the placeholder it is in (which fails
/// harmlessly when the range is the whole placeholder).
fn split(base: usize, len: usize) {
    // SAFETY: acts only on a placeholder.
    counted(Call::Split, || unsafe {
        VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        )
    });
}

/// The system calls of [`map`]; `own`: the placeholder at `base` is `len`
/// long already.
fn show(base: usize, len: usize, slice: &Slice, own: bool) -> bool {
    show_with_commit(base,len,slice,own,true)
}
fn show_with_commit(base:usize,len:usize,slice:&Slice,own:bool,eager:bool)->bool{
    victory_gpu::vum_before_physical_map(slice.section.id(),(slice.index*PAGE) as u64,len);
    let Some(handle)=slice.section.native_handle() else {return false;};
    let map_view = || {
        // SAFETY: maps the section over a placeholder; acts only on one.
        counted(Call::Map, || unsafe {
            MapViewOfFile3(
                handle,
                GetCurrentProcess(),
                base as *const c_void,
                (slice.index * PAGE) as u64,
                len,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        })
    };
    let mut view = if own { map_view() } else { MEMORY_MAPPED_VIEW_ADDRESS { Value: std::ptr::null_mut() } };
    if view.Value as usize != base {
        split(base, len);
        view = map_view();
    }
    if view.Value as usize != base {
        tracing::warn!(
            address = format_args!("{base:#x}"),
            len,
            error = %std::io::Error::last_os_error(),
            "mapping physical pages failed (not a placeholder?)"
        );
        return false;
    }
    if eager && !slice.section.commit_shown(slice.index, base, len) {
        // SAFETY: the view just mapped, back to a placeholder.
        unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        return false;
    }
    true
}

/// Commits the section pages a view shows (once per page, whichever view).
fn commit(base: usize, len: usize) -> bool {
    if on_wine() {
        return true; // sections are committed whole there
    }
    // SAFETY: `[base, base + len)` is a view of a reserved section.
    if !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return true;
    }
    commit_refused(len, "physical pages", std::io::Error::last_os_error());
    false
}

/// Reports memory the host would not give: at the Windows commit limit to
/// `crashes.log`, since the title usually faults soon after on the null it
/// gets; otherwise as a warning.
fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        let mut info = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        // SAFETY: the buffer and size describe a writable PERFORMANCE_INFORMATION.
        let queried = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
        victory_loader::log_crash(&commit_limit_message(
            len,
            what,
            &error,
            queried.then_some(&info),
        ));
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!(
        "VIctory: Windows commit limit reached while committing {len} bytes of {what}: {error}.\n"
    );
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

/// Returns `[base, base + len)` to placeholders; views reaching past it
/// are mapped again outside it.
fn unmap(physical: &mut Physical, base: usize, len: usize) {
    // No bytes: no view to return. The search below would still find the
    // view holding `base` and cut it in two there, and its range of views
    // starting inside would run backwards (which `BTreeMap` panics on).
    if len == 0 {
        return;
    }
    let end = base + len;
    // Retire the sparse-store fault route before any of its VA is reused.
    // If a partial unmap occurs, surviving pieces use ordinary eager map.
    stream_store_unmapping(base,end);
    // Views do not overlap: the one holding `base`, then those starting
    // inside (the GPU's page mappings make one view per page).
    let first = physical
        .views
        .range(..=base)
        .next_back()
        .filter(|(at, (size, _))| *at + size > base)
        .map(|(at, _)| *at);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(physical.views.range(base + 1..end).map(|(at, _)| *at))
        .collect();
    for at in hit {
        let Some((size, slice)) = physical.views.remove(&at) else {
            continue;
        };
        shown_mut().forget(at, size, &slice);
        if at < base || at + size > end {
            // Parts of it stay, and are mapped again below.
            victory_gpu::title_memory_splitting(at, size);
        }
        victory_gpu::title_memory_unmapping(at, size);
        // SAFETY: a view we mapped; it becomes a placeholder again.
        let gone = counted(Call::Unmap, || unsafe {
            UnmapViewOfFile2(
                GetCurrentProcess(),
                MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                },
                MEM_PRESERVE_PLACEHOLDER,
            )
        });
        if gone != 0 && at >= base && at + size <= end {
            physical.holes.insert(at, size);
        }
        if at < base {
            map(physical, at, base - at, slice.clone());
        }
        if at + size > end {
            let index = slice.index + (end - at) / PAGE;
            map(physical, end, at + size - end, Slice { index, ..slice });
        }
    }
}

/// The oldest layout we know; newer titles pass other flag values (Minecraft
/// 0x20000001) and read the same leading fields.
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// The title's budget and our process's commit as what it uses. No tools
/// memory: a retail console.
// shortcut: all fields are filled whatever the flags ask for, and use is
// not split by bandwidth class (GPU-optimal use reads 0); track
// allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    let stats = WorkingSet {
        title_limit: gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed),
        title_used: counters.PagefileUsage,
        gpu_optimal_limit: gpu_optimal,
        ..Default::default()
    };
    // What the title is told, logged at the first asking and at every
    // 1,024th: "used" is all the process has committed, the layer's own
    // memory and the card's included (27 GB in run 60's gameplay against a
    // limit of 13.5 GB). A title that budgets its streaming from these two
    // figures believes it is far over its limit.
    // shortcut: the figure is not yet the title's own memory alone (its
    // heaps and the pages it mapped); count those if this line shows the
    // title asking.
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        tracing::info!(
            asked = asked + 1,
            which = _which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            "the title asks how much memory it uses"
        );
    }
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    1
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = victory_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}


// NRMB private graphics-pool pilot. The retail Series S title made this
// exact fully committed XMem allocation in builds 194–196. It contains
// the two recurring costly readback buffers, relative to its returned VA.
// Recreate the allocation with independently owned section views, NOT
// a fabricated proof for ordinary MEM_PRIVATE memory. The initial VA
// reservation uses the original console address requirements. No
// title-visible address is published until all views are committed.
const NRMB_PRIVATE_POOL_BYTES:usize=0x4fd00000;
const NRMB_PRIVATE_FIRST:usize=0x17d10000;
const NRMB_PRIVATE_END:usize=0x1af40000;
struct NrmbPrivatePool {
    bytes:usize,
    views:Vec<(usize,usize,Arc<Section>)>,
}
static NRMB_PRIVATE_POOLS:LazyLock<Mutex<BTreeMap<usize,NrmbPrivatePool>>>=
    LazyLock::new(||Mutex::new(BTreeMap::new()));
static NRMB_PRIVATE_LIVE:AtomicUsize=AtomicUsize::new(0);
fn nrmb_private_pool_selected(constrained:bool,size:usize,kind:u32,flags:u64,asked:u32,protect:u32)->bool {
    static ON:std::sync::OnceLock<bool>=std::sync::OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_PRIVATE_POOL").is_some_and(|v|v=="1"))
        && !on_wine() && victory_gpu::nrmb_ram_tracking()
        && constrained && size==NRMB_PRIVATE_POOL_BYTES && flags==0x283 && asked==0x2404
        && kind==(MEM_RESERVE|MEM_COMMIT|MEM_WRITE_WATCH) && protect==PAGE_READWRITE
        && NRMB_PRIVATE_LIVE.load(Ordering::Acquire)==0
}
// No unbounded section-per-page conversion: only the measured interval
// (50.1875 MiB) uses individually releasable sections. The two surrounding
// spans have one contiguous section each. They also obtain real physical
// identities for NRMB, but their RAM is not independently releasable.
fn nrmb_private_chunks(bytes:usize)->Vec<(usize,usize,bool)> {
    assert_eq!(bytes,NRMB_PRIVATE_POOL_BYTES);
    let mut chunks=Vec::with_capacity((NRMB_PRIVATE_END-NRMB_PRIVATE_FIRST)/PAGE+2);
    chunks.push((0,NRMB_PRIVATE_FIRST,false));
    for offset in (NRMB_PRIVATE_FIRST..NRMB_PRIVATE_END).step_by(PAGE) {
        chunks.push((offset,PAGE,true));
    }
    chunks.push((NRMB_PRIVATE_END,bytes-NRMB_PRIVATE_END,false));
    chunks
}
fn nrmb_pool_abort(what:&str,at:usize)->! {
    tracing::error!(operation=what,address=format_args!("{at:#x}"),error=%std::io::Error::last_os_error(),
        "NRMB private pool cannot restore allocation invariants");
    std::process::abort();
}
// Every entry is a complete view, including the last one if its commit
// failed. No handle or guest address escapes before the transaction ends.
fn nrmb_private_unmap(base:usize,bytes:usize,views:&[(usize,usize,Arc<Section>)],splits:usize) {
    for &(at,_,_) in views {
        if unsafe{UnmapViewOfFile2(GetCurrentProcess(),MEMORY_MAPPED_VIEW_ADDRESS{Value:at as *mut _},
            MEM_PRESERVE_PLACEHOLDER)}==0 {
            nrmb_pool_abort("unmap",at);
        }
    }
    const MEM_COALESCE_PLACEHOLDERS:u32=1;
    if splits!=0 && unsafe{VirtualFree(base as *mut _,bytes,MEM_RELEASE|MEM_COALESCE_PLACEHOLDERS)}==0 {
        nrmb_pool_abort("coalesce",base);
    }
    if unsafe{VirtualFree(base as *mut _,0,MEM_RELEASE)}==0 {nrmb_pool_abort("release reservation",base);}
}
fn nrmb_private_pool_allocate(bytes:usize,parameter:&mut MEM_EXTENDED_PARAMETER)->Option<*mut c_void> {
    let base=unsafe{VirtualAlloc2(GetCurrentProcess(),std::ptr::null(),bytes,
        MEM_RESERVE|MEM_RESERVE_PLACEHOLDER,PAGE_NOACCESS,parameter,1)} as usize;
    if base==0 {
        tracing::warn!(error=%std::io::Error::last_os_error(),"NRMB private pool reservation refused; original allocator");
        return None;
    }
    let _mapping=victory_gpu::title_memory_remapping();
    let mut views=Vec::new();
    let mut splits=0;
    let mut managed=0;
    let result=(||->Option<()> {
        for (offset,len,target) in nrmb_private_chunks(bytes) {
            let at=base+offset;
            let section=physical_section_with(len/PAGE,false,0,false,target&&victory_gpu::nrmb_ram_available())?;
            if offset+len<bytes {
                if unsafe{VirtualFree(at as *mut _,len,MEM_RELEASE|MEM_PRESERVE_PLACEHOLDER)}==0 {return None;}
                splits+=1;
            }
            let handle=section.native_handle()?;
            let view=unsafe{MapViewOfFile3(handle,GetCurrentProcess(),at as *const _,0,len,
                MEM_REPLACE_PLACEHOLDER,PAGE_READWRITE,std::ptr::null_mut(),0)};
            if view.Value as usize!=at {
                if !view.Value.is_null() {nrmb_pool_abort("unexpected mapping address",view.Value as usize);}
                return None;
            }
            managed+=usize::from(section.managed.is_some());
            views.push((at,len,section));
            if !views.last()?.2.commit_shown(0,at,len) {return None;}
        }
        Some(())
    })();
    if result.is_none() {
        let error=std::io::Error::last_os_error();
        nrmb_private_unmap(base,bytes,&views,splits);
        tracing::warn!(base=format_args!("{base:#x}"),%error,"NRMB private pool setup rolled back; original allocator");
        return None;
    }
    // Publish only after every view exists. The mapping lease excludes
    // GPU admissions throughout, and the title has not received the VA.
    victory_gpu::title_memory_remapped(base,bytes);
    for (at,len,section) in &views {
        victory_gpu::title_memory_view(*at,*len,section.id(),0);
    }
    let n=views.len();
    let old=NRMB_PRIVATE_POOLS.lock().unwrap_or_else(|e|e.into_inner())
        .insert(base,NrmbPrivatePool{bytes,views});
    assert!(old.is_none());
    NRMB_PRIVATE_LIVE.fetch_add(1,Ordering::Release);
    tracing::info!(base=format_args!("{base:#x}"),bytes,views=n,managed,
        first=format_args!("{:#x}",base+NRMB_PRIVATE_FIRST),end=format_args!("{:#x}",base+NRMB_PRIVATE_END),
        "NRMB private graphics pool active; canonical section identities");
    Some(base as *mut _)
}
// Logical allocation metadata is independent of the internal section and
// its protected/released page views. Keep VirtualQuery's public shape.
fn nrmb_pool_overlap(at:usize,len:usize)->Option<(usize,usize)> {
    if NRMB_PRIVATE_LIVE.load(Ordering::Acquire)==0 {return None;}
    let end=at.saturating_add(len.max(1));
    let pools=NRMB_PRIVATE_POOLS.lock().unwrap_or_else(|e|e.into_inner());
    pools.range(..end).next_back().and_then(|(&base,pool)|
        (base.saturating_add(pool.bytes)>at).then_some((base,pool.bytes)))
}
fn nrmb_pool_unsupported(operation:&str,at:usize,len:usize) {
    tracing::warn!(operation,address=format_args!("{at:#x}"),len,
        "NRMB private pool: unsupported change of fully committed allocation");
    unsafe{SetLastError(50);} // ERROR_NOT_SUPPORTED
}
fn nrmb_pool_recommit(base:*const c_void,size:usize,kind:u32,protect:u32)->Option<*mut c_void> {
    if base.is_null() {return None;}
    let at=base as usize;
    let (start,bytes)=nrmb_pool_overlap(at,size)?;
    // Recommitting already committed ordinary read/write pages is a no-op.
    // Do not unguard or remap a page whose GPU version is authoritative.
    if kind==MEM_COMMIT && protect==PAGE_READWRITE && size!=0
        && start<=at && at.checked_add(size).is_some_and(|end|end<=start+bytes) {
        return Some((at&!4095) as *mut _);
    }
    nrmb_pool_unsupported("commit/reserve",at,size);
    Some(std::ptr::null_mut())
}
fn nrmb_private_pool_free(at:usize,size:usize,kind:u32)->Option<BOOL> {
    let (start,bytes)=nrmb_pool_overlap(at,size)?;
    if at!=start || size!=0 || kind!=MEM_RELEASE {
        nrmb_pool_unsupported("partial free/decommit",at,size);
        return Some(0);
    }
    let _mapping=victory_gpu::title_memory_remapping();
    // Resolves authoritative GPU owners and restores any released page
    // before discarding the logical mappings and their section handles.
    let pool=NRMB_PRIVATE_POOLS.lock().unwrap_or_else(|e|e.into_inner()).remove(&start)?;
    victory_gpu::title_memory_unmapping(start,bytes);
    nrmb_private_unmap(start,bytes,&pool.views,pool.views.len().saturating_sub(1));
    NRMB_PRIVATE_LIVE.fetch_sub(1,Ordering::Release);
    drop(pool);
    Some(1)
}
unsafe fn title_query(process:HANDLE,address:*const c_void,out:*mut MEMORY_BASIC_INFORMATION,len:usize)->usize {
    if process==unsafe{GetCurrentProcess()} && len>=size_of::<MEMORY_BASIC_INFORMATION>()
        && !out.is_null() && let Some((base,bytes))=nrmb_pool_overlap(address as usize,1) {
        let at=(address as usize)&!4095;
        let mut info:MEMORY_BASIC_INFORMATION=unsafe{std::mem::zeroed()};
        info.BaseAddress=at as *mut _;
        info.AllocationBase=base as *mut _;
        info.AllocationProtect=PAGE_READWRITE;
        info.RegionSize=base+bytes-at;
        info.State=MEM_COMMIT;
        info.Protect=PAGE_READWRITE;
        info.Type=MEM_PRIVATE;
        unsafe{out.write(info);}
        return size_of::<MEMORY_BASIC_INFORMATION>();
    }
    let got=unsafe{VirtualQueryEx(process,address,out,len)};
    if got>=size_of::<MEMORY_BASIC_INFORMATION>() && len>=size_of::<MEMORY_BASIC_INFORMATION>()
        && process==unsafe{GetCurrentProcess()} && !out.is_null(){
        // Guest queries describe the logical mapped store. Host queries
        // still see the actual SEC_RESERVE / MEM_COMMIT state.
        stream_query(address as usize,unsafe{&mut *out});
    }
    got
}
extern "system" fn title_virtual_query(address:*const c_void,out:*mut MEMORY_BASIC_INFORMATION,len:usize)->usize {
    unsafe{title_query(GetCurrentProcess(),address,out,len)}
}
extern "system" fn title_virtual_query_ex(process:HANDLE,address:*const c_void,out:*mut MEMORY_BASIC_INFORMATION,len:usize)->usize {
    unsafe{title_query(process,address,out,len)}
}
fn nrmb_pool_protect(address:*const c_void,size:usize,protect:u32,old:*mut u32)->Option<BOOL> {
    let at=address as usize;
    let (base,bytes)=nrmb_pool_overlap(at,size)?;
    // The pilot is only for a logically RW pool. A guest no-op must not
    // expose the stale RAM of an armed page through VirtualProtect.
    if size!=0 && !old.is_null() && protect==PAGE_READWRITE && base<=at
        && at.checked_add(size).is_some_and(|end|end<=base+bytes) {
        unsafe{old.write(PAGE_READWRITE);}
        return Some(1);
    }
    nrmb_pool_unsupported("protection change",at,size);
    Some(0)
}
extern "system" fn title_virtual_protect(address:*const c_void,size:usize,protect:u32,old:*mut u32)->BOOL {
    if let Some(result)=nrmb_pool_protect(address,size,protect,old) {return result;}
    if stream_materialize(address as usize,size)==Some(false){return 0;}
    unsafe{VirtualProtect(address,size,protect,old)}
}
extern "system" fn title_virtual_protect_ex(process:HANDLE,address:*const c_void,size:usize,protect:u32,old:*mut u32)->BOOL {
    if process==unsafe{GetCurrentProcess()} {
        if let Some(result)=nrmb_pool_protect(address,size,protect,old) {return result;}
        if stream_materialize(address as usize,size)==Some(false){return 0;}
    }
    unsafe{VirtualProtectEx(process,address,size,protect,old)}
}
#[cfg(test)]
#[test]
fn nrmb_private_pool_chunks_cover_exactly_and_prioritize_readback_spans() {
    let chunks=nrmb_private_chunks(NRMB_PRIVATE_POOL_BYTES);
    let mut end=0;
    let mut managed=0;
    for (offset,len,target) in chunks {
        assert_eq!(offset,end);
        assert!(len>0 && len%PAGE==0);
        if target {assert_eq!(len,PAGE);managed+=len;}
        end+=len;
    }
    assert_eq!(end,NRMB_PRIVATE_POOL_BYTES);
    assert_eq!(managed,0x3230000);
    assert_eq!(NRMB_PRIVATE_FIRST+0x2d00000,0x1aa10000);
}

/// The title's own `VirtualFree`. What the GPU side noted of the memory goes
/// first: the address may be other memory's the moment it is free.
extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    if let Some(freed)=nrmb_private_pool_free(address as usize,size,kind) {
        if freed!=0 {
            victory_gpu::memory_audit::VIRTUAL_FREE_CALL_BYTES.fetch_add(size as u64,Ordering::Relaxed);
            victory_gpu::memory_audit::VIRTUAL_FREE_CALLS.fetch_add(1,Ordering::Relaxed);
        }
        return freed;
    }
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    // Splitting and joining placeholders changes nothing they show.
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) == 0 {
        victory_gpu::title_memory_freed(address as usize, size);
    }
    // SAFETY: the title's own arguments.
    let freed = unsafe { VirtualFree(address, size, kind) };
    if freed != 0 {
        if kind == MEM_RELEASE {
            note_native_release(address as usize);
        }
        victory_gpu::memory_audit::VIRTUAL_FREE_CALL_BYTES.fetch_add(size as u64, Ordering::Relaxed);
        victory_gpu::memory_audit::VIRTUAL_FREE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    freed
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xmem",
        dlls: &["xmem.dll", "kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: vec![
            crate::HleExport { name: "VirtualAlloc", address: title_virtual_alloc as *const () as usize },
            crate::HleExport { name: "VirtualAlloc2", address: title_virtual_alloc2 as *const () as usize },
            crate::HleExport { name: "VirtualFree", address: title_virtual_free as *const () as usize },
            crate::HleExport { name: "VirtualQuery", address: title_virtual_query as *const () as usize },
            crate::HleExport { name: "VirtualQueryEx", address: title_virtual_query_ex as *const () as usize },
            crate::HleExport { name: "VirtualProtect", address: title_virtual_protect as *const () as usize },
            crate::HleExport { name: "VirtualProtectEx", address: title_virtual_protect_ex as *const () as usize },
            hle_export!(XMemAlloc),
            hle_export!(XMemFree),
            hle_export!(XMemAllocDefault),
            hle_export!(XMemFreeDefault),
            hle_export!(XMemIsToolsMemAvailable),
            hle_export!(XMemAllocatePhysicalPages),
            hle_export!(XMemFreePhysicalPages),
            hle_export!(XMemMapPhysicalPages),
            hle_export!(XMemMapPhysicalPagesScatter),
            hle_export!(XMemVirtualAlloc),
            hle_export!(XMemVirtualQuery),
            hle_export!(XMemGetWorkingSetStatistics),
            hle_export!(XMemTransferMemory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(address: *const c_void) -> BasicInformation {
        // SAFETY: plain data; zero is a valid value.
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: a pseudo handle needs no closing.
        let process = unsafe { GetCurrentProcess() };
        assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
        info
    }

    #[test]
    fn native_watch_ordinary_reservation_and_large_heap() {
        if !native_write_watch() { return; }
        let check = |p: *mut c_void, bytes: usize| {
            assert!(!p.is_null());
            let mut found = vec![0usize; bytes.div_ceil(4096)];
            let (mut count, mut granularity) = (found.len(), 0u32);
            // Reset first; then one CPU write must be reported.
            unsafe {
                use windows_sys::Win32::System::Memory::GetWriteWatch;
                assert_eq!(GetWriteWatch(1, p, bytes, found.as_mut_ptr().cast(), &mut count, &mut granularity), 0);
                p.cast::<u8>().write_volatile(0x5a);
                count = found.len();
                assert_eq!(GetWriteWatch(1, p, bytes, found.as_mut_ptr().cast(), &mut count, &mut granularity), 0);
                assert!(count >= 1);
            }
        };
        let p = title_virtual_alloc(std::ptr::null(), MIB, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        check(p, MIB);
        assert_ne!(title_virtual_free(p, 0, MEM_RELEASE), 0);
        let attributes = 0x10 << ALIGNMENT_SHIFT;
        let p = XMemAllocDefault(MIB, attributes);
        assert_eq!(p as usize % PAGE, 0);
        check(p, MIB);
        XMemFreeDefault(p, attributes);
    }

    #[test]
    fn alloc_honours_alignment_and_frees() {
        for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
            let attributes = field << ALIGNMENT_SHIFT | 1 << 29; // a graphics type
            let p = XMemAlloc(100, attributes);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "field {field:#x}");
            // SAFETY: 100 bytes were allocated.
            unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
            XMemFree(p, attributes);
        }
        let p = XMemAlloc(4096, ALLOC_32BIT);
        assert!(!p.is_null() && (p as usize) < 1 << 32);
        XMemFree(p, ALLOC_32BIT);
    }

    #[test]
    fn virtual_alloc_meets_console_constraints() {
        const GPU_READ_WRITE: u32 = 0x2000;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | 7 << 12, // 40-bit addresses
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0);
        assert!((p as usize) < 1 << 40);
        let info = query(p);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags & GRAPHICS, GRAPHICS);
        // Write-watched, for the GPU side's copies.
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: room for `count` addresses.
        let watched = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                4 * MIB,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        assert_eq!(watched, 0);
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
        assert_eq!(query(p).flags, 0);
        // No address field: above the 32-bit range and below 2^40, where
        // the console keeps it.
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            16 << 30,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
        assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn transfers_shrink_the_title_budget() {
        let mut before = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
        assert!(before.title_used > 0);
        assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
        assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
        let standard = victory_gpu::console::current().title_memory().1;
        assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
        let mut after = WorkingSet::default();
        XMemGetWorkingSetStatistics(0x2000_0001, &mut after);
        assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
    }

    #[test]
    fn statistics_have_the_console_layout() {
        assert_eq!(size_of::<WorkingSet>(), 0x50);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
    }

    #[test]
    fn commit_limit_report_includes_request_and_system_commit() {
        let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
        assert!(report.contains("4194304 bytes of physical pages"));
        assert!(report.contains("2 MiB of 3 MiB in use"));
        let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
        assert!(fallback.contains("4194304 bytes of virtual memory"));
        for report in [&report, &fallback] {
            assert!(report.contains("os error 1455"));
            assert!(report.contains("Windows paging file size"));
        }
        assert!(!fallback.contains("System commit:"));
    }

    #[test]
    fn physical_pages_map_alias_and_unmap() {
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        assert_eq!(n, 3);
        // Packed into 21 bits as `number >> 4`, as the title keeps them.
        for p in pages {
            assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
        }
        // Reservations of 64 KiB pages, as titles make them for mapping.
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);

        // The same page at a second address shows the same bytes.
        assert_eq!(
            XMemMapPhysicalPages(at(b, 1), 1, pages[2..].as_ptr()),
            at(b, 1)
        );
        // SAFETY: both pages are mapped read-write.
        unsafe {
            at(a, 2).cast::<u8>().write(7);
            assert_eq!(at(b, 1).cast::<u8>().read(), 7);
            a.cast::<u8>().write(1);
        }
        // Writes into pages (DirectStorage's) show through their views.
        assert!(write_physical(&pages[2..], 1, &[9]));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { at(b, 1).cast::<u8>().add(1).read() }, 9);

        // Unmapping the middle page keeps its neighbours.
        assert_eq!(
            XMemMapPhysicalPages(at(a, 1), 1, std::ptr::null()),
            at(a, 1)
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(at(a, 2)).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 7);

        // A scattered page lands in the hole.
        let addresses = [at(a, 1)];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, pages.as_ptr()),
            1
        );
        // SAFETY: page 0 is now mapped at both `a` and `a + PAGE`.
        assert_eq!(unsafe { at(a, 1).cast::<u8>().read() }, 1);
        // Page number 0 unmaps.
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, [0usize].as_ptr()),
            1
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        // The GPU's page-mapping copy: what `a + 2 pages` shows, at `b`.
        assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { b.cast::<u8>().read() }, 7);
        assert!(map_alias(b as u64, 0, PAGE as u64));
        assert_eq!(query(b).host.State, MEM_RESERVE);
        assert!(!map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
        assert_eq!(XMemIsToolsMemAvailable(), 0);
    }

    /// A thread that reads a mapped page in place, as the GPU side reads a
    /// texture, never meets the moment in which the runtime has taken the
    /// page's view away to map it again: mapping the same pages at the same
    /// address unmaps the view and maps a new one, and without the lock the
    /// reader faults on a page "reserved, never committed" (the crashes of
    /// runs 71 and 74).
    #[test]
    fn a_read_in_place_never_meets_the_gap_of_a_remapping() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        // SAFETY: mapped read-write.
        unsafe { a.cast::<u8>().write(1) };
        let first = a as usize;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let reader = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut reads = 0u64;
                // (Once at least: the mapping thread may be done before this
                // one's first turn.)
                while reads == 0 || !stop.load(Ordering::Relaxed) {
                    let _reading = victory_gpu::title_memory_reading();
                    // SAFETY: the page is mapped whenever no change of
                    // mapping is under way, and none is while `_reading`
                    // is held.
                    assert_eq!(unsafe { (first as *const u8).read_volatile() }, 1);
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..2000 {
            // The same pages at the same address: the view goes and comes
            // back, with the same bytes.
            assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().expect("the reader never faulted") > 0);
        assert_eq!(XMemMapPhysicalPages(a, 3, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    /// A title thread that reads and writes a page of a view while other
    /// pages of the view are unmapped and mapped again, as the console lets
    /// it: the page was never given up.
    #[test]
    fn a_title_thread_goes_on_using_the_rest_of_a_view() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let pages = allocate(4);
        for _ in 0..200 {
            // A new reservation each time: the pieces of a view cut up stay
            // cut up.
            let a = XMemVirtualAlloc(
                std::ptr::null_mut(),
                4 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            );
            assert!(!a.is_null());
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            let (first, stop) = (a as usize, AtomicBool::new(false));
            // SAFETY: mapped read-write.
            unsafe { (first as *mut u64).write_volatile(0) };
            std::thread::scope(|s| {
                let title = s.spawn(|| {
                    let mut n = 0u64;
                    // SAFETY (the block): the first page is the title's all
                    // the time; a fault would end the process.
                    unsafe {
                        while !stop.load(Ordering::Relaxed) {
                            assert_eq!((first as *const u64).read_volatile(), n);
                            n += 1;
                            (first as *mut u64).write_volatile(n);
                        }
                    }
                    n
                });
                // SAFETY: as above.
                while !title.is_finished() && unsafe { (first as *const u64).read_volatile() } < 100 {}
                for page in [3, 2, 1] {
                    let at = a.wrapping_byte_add(page * PAGE);
                    assert_eq!(XMemMapPhysicalPages(at, 1, std::ptr::null()), at);
                    assert_eq!(XMemMapPhysicalPages(at, 1, pages[page..].as_ptr()), at);
                }
                stop.store(true, Ordering::Relaxed);
                assert!(title.join().expect("the title's thread never faulted") > 0);
            });
            assert_eq!(XMemMapPhysicalPages(a, 4, std::ptr::null()), a);
        }
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    /// Many pages in one call: mapped, moved over each other's addresses,
    /// given twice in one list, copied by the GPU's mappings and unmapped.
    #[test]
    fn a_scatter_of_many_pages_is_what_one_after_the_other_is() {
        const N: usize = 200;
        let pages = allocate(N);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 2 * N * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        let at = |k: usize| (a + k * PAGE) as *mut c_void;
        let first = |k: usize| at(k).cast::<u64>();
        for round in 0..4_usize {
            // Every address shows another page each round.
            let to: Vec<*mut c_void> = (0..N).map(|i| at((i + 7 * round) % N)).collect();
            assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), N, pages.as_ptr()), 1);
            for i in 0..N {
                // SAFETY: mapped read-write.
                unsafe {
                    if round > 0 {
                        assert_eq!(first((i + 7 * round) % N).read(), (1000 * (round - 1) + i) as u64);
                    }
                    first((i + 7 * round) % N).write((1000 * round + i) as u64);
                }
            }
        }
        // The GPU's copies of the mappings, in ranges and one by one; a page
        // mapped from one the same call has mapped shows the same.
        let half = (N / 2 * PAGE) as u64;
        let (from, to) = (a as u64, at(N) as u64);
        assert!(map_aliases(&[(to, from, half), (to + half, to, half)]));
        for k in 0..N / 2 {
            // SAFETY: mapped read-write.
            unsafe {
                assert_eq!(first(N + k).read(), first(k).read());
                assert_eq!(first(N + N / 2 + k).read(), first(k).read());
                first(N + k).write(5);
                assert_eq!(first(k).read(), 5);
            }
        }
        // An address twice: the last one counts; page 0 unmaps.
        let to = [at(0), at(1), at(0), at(2), at(3), at(0)];
        let what = [pages[5], pages[6], 0, 0, pages[7], pages[8]];
        assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), 6, what.as_ptr()), 1);
        assert_eq!(query(at(2)).host.State, MEM_RESERVE);
        // SAFETY: mapped read-write; the same page at both.
        unsafe {
            first(0).write(77);
            assert_eq!(XMemMapPhysicalPagesScatter([at(2), at(4), at(6)].as_ptr(), 3, [pages[8]; 3].as_ptr()), 1);
            assert_eq!((first(2).read(), first(4).read(), first(6).read()), (77, 77, 77));
        }
        // A page the title does not own.
        assert_eq!(XMemMapPhysicalPagesScatter([at(0), at(1)].as_ptr(), 2, [pages[0], 1].as_ptr()), 0);
        // All gone, also parts of a larger view.
        assert_eq!(XMemMapPhysicalPages(at(0), 4, std::ptr::null()), at(0));
        // SAFETY: placeholders of ours, nothing mapped in them.
        unsafe { VirtualFree(at(0), 4 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */) };
        assert_eq!(XMemMapPhysicalPages(at(0), 4, pages.as_ptr()), at(0));
        assert!(map_aliases(&[(a as u64, 0, (2 * N * PAGE) as u64)]));
        assert!((0..2 * N).all(|k| query(at(k)).host.State == MEM_RESERVE));
        assert!(physical().views.range(a..a + 2 * N * PAGE).next().is_none());
        assert_eq!(XMemFreePhysicalPages(N, pages.as_ptr()), 1);
    }

    /// Pages keep what they hold however often they are mapped, moved and
    /// unmapped without a commit or a split of their own.
    #[test]
    fn pages_mapped_again_hold_what_they_held() {
        let pages = allocate(3);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!a.is_null());
        let at = |k: usize| a.wrapping_byte_add(k * PAGE);
        for round in 0..6_usize {
            for (k, page) in pages.iter().enumerate() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, page), to);
                let first = to.cast::<u64>();
                // SAFETY: mapped read-write; the far end of the page too.
                unsafe {
                    if round > 0 {
                        assert_eq!(first.read(), (round * 16 + k - 16) as u64);
                        assert_eq!(first.add(PAGE / 8 - 1).read(), k as u64);
                    }
                    first.write((round * 16 + k) as u64);
                    first.add(PAGE / 8 - 1).write(k as u64);
                }
            }
            for k in 0..pages.len() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, std::ptr::null()), to);
                assert_eq!(query(to).host.State, MEM_RESERVE);
            }
            // The title joins what it unmapped: the next view splits it anew.
            if round == 3 {
                // SAFETY: placeholders of ours, nothing mapped in them.
                unsafe {
                    VirtualFree(a, 8 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */)
                };
            }
        }
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_no_pages_changes_nothing() {
        let pages = allocate(2);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        // SAFETY: both pages are mapped read-write.
        unsafe { a.cast::<u8>().write(5) };
        let second = a.wrapping_byte_add(PAGE);

        // A count of 0 at the start of a view, inside it and past it: with
        // pages, without (an unmap), and as the GPU's page-mapping copy.
        for at in [a, second, a.wrapping_byte_add(2 * PAGE)] {
            assert_eq!(XMemMapPhysicalPages(at, 0, pages.as_ptr()), at);
            assert_eq!(XMemMapPhysicalPages(at, 0, std::ptr::null()), at);
            assert!(map_alias(at as u64, a as u64, 0));
            assert!(map_alias(at as u64, 0, 0));
        }

        // The view is still the one view it was.
        let view = physical().views.get(&(a as usize)).map(|v| v.0);
        assert_eq!(view, Some(2 * PAGE));
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(second).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { a.cast::<u8>().read() }, 5);

        // A count of 1 still unmaps that page alone.
        assert_eq!(XMemMapPhysicalPages(second, 1, std::ptr::null()), second);
        assert_eq!(query(second).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    /// What a title that maps and unmaps pages all the time costs the
    /// workers that write others: 24 threads look pages up, fill one and
    /// tell of it, as a request does, while one maps.
    /// `cargo test --release -p victory-hle --lib map_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn map_bench() {
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};
        let pages = allocate(1024);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 1024 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        for mapping in [false, true] {
            let (done, waited, worst, maps) =
                (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
            let until = Instant::now() + Duration::from_secs(3);
            std::thread::scope(|s| {
                if mapping {
                    s.spawn(|| {
                        let at: Vec<*mut c_void> = (0..256).map(|i| (a + i * PAGE) as *mut c_void).collect();
                        while Instant::now() < until {
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, pages.as_ptr()), 1);
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, std::ptr::null()), 1);
                            maps.fetch_add(512, Ordering::Relaxed);
                        }
                    });
                }
                for t in 0..24 {
                    let (pages, done, waited, worst) = (&pages, &done, &waited, &worst);
                    s.spawn(move || {
                        let mut i = 256 + t * 16;
                        while Instant::now() < until {
                            let page = &pages[i..=i];
                            i = if i == 256 + t * 16 + 15 { 256 + t * 16 } else { i + 1 };
                            let began = Instant::now();
                            assert!(pages_known(page, 0, PAGE));
                            let mut window = page_window(page, 0, PAGE).unwrap();
                            let looked = began.elapsed();
                            window.bytes().fill(t as u8);
                            let began = Instant::now();
                            pages_written(page, 0, PAGE);
                            let took = (looked + began.elapsed()).as_nanos() as u64;
                            waited.fetch_add(took, Ordering::Relaxed);
                            worst.fetch_max(took, Ordering::Relaxed);
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            let n = done.load(Ordering::Relaxed).max(1);
            println!(
                "mapping {mapping}: {:.0} requests/s, {:.1} us of each on lookups and notices (worst {:.1} ms); {:.0} maps/s",
                n as f64 / 3.0,
                waited.load(Ordering::Relaxed) as f64 / n as f64 / 1e3,
                worst.load(Ordering::Relaxed) as f64 / 1e6,
                maps.load(Ordering::Relaxed) as f64 / 3.0
            );
        }
        assert_eq!(XMemFreePhysicalPages(1024, pages.as_ptr()), 1);
    }

    /// `n` pages of one new allocation.
    fn allocate(n: usize) -> Vec<usize> {
        let (mut pages, mut given) = (vec![0; n], n);
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        assert_eq!(given, n);
        pages
    }

    /// The bytes of one page, through a view of our own.
    fn page_bytes(page: usize) -> Vec<u8> {
        let slice = page_table().pages.get(&page).cloned().expect("known page");
        View::map(&slice, 1).expect("mapped").bytes().to_vec()
    }

    #[test]
    fn runs_group_consecutive_pages_of_one_allocation() {
        let (a, b) = (allocate(3), allocate(1));
        let lengths = |pages: &[usize], offset, len| {
            runs(pages, offset, len).map(|r| r.iter().map(|&(_, n)| n).collect::<Vec<_>>())
        };
        assert_eq!(lengths(&a, 0, 3 * PAGE), Some(vec![3]));
        // Only the pages the bytes reach.
        assert_eq!(lengths(&a, PAGE + 5, 10), Some(vec![1]));
        assert_eq!(lengths(&a, PAGE - 1, 2), Some(vec![2]));
        assert_eq!(lengths(&a, 0, 0), Some(vec![]));
        // Out of order, or across allocations: one run each.
        assert_eq!(
            lengths(&[a[0], a[2], a[1]], 0, 3 * PAGE),
            Some(vec![1, 1, 1])
        );
        assert_eq!(lengths(&[a[1], a[2], b[0]], 0, 3 * PAGE), Some(vec![2, 1]));
        // A slice that follows on in another section starts a run.
        assert_eq!(lengths(&[b[0], a[1]], 0, 2 * PAGE), Some(vec![1, 1]));
        // Too few pages for the bytes, or an unknown one.
        assert_eq!(lengths(&a, 0, 3 * PAGE + 1), None);
        assert_eq!(lengths(&[a[0], 0x10], 0, 2 * PAGE), None);
        assert_eq!(lengths(&a, usize::MAX, 2), None);
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn writes_cross_runs_and_allocations() {
        let (a, b) = (allocate(2), allocate(1));
        let pages = [a[0], a[1], b[0]];
        let data: Vec<u8> = (0..2 * PAGE + 64).map(|i| (i * 7 % 251) as u8).collect();
        let offset = PAGE - 32;
        // Past the third page: the second run is too short.
        assert!(!write_physical(&pages, offset, &data));
        assert!(write_physical(&pages, offset, &data[..2 * PAGE]));
        let seen: Vec<u8> = pages.iter().flat_map(|&p| page_bytes(p)).collect();
        assert!(seen[..offset].iter().all(|&b| b == 0), "before the offset");
        assert_eq!(seen[offset..offset + 2 * PAGE], data[..2 * PAGE]);
        assert!(seen[offset + 2 * PAGE..].iter().all(|&b| b == 0), "after");
        assert!(
            !write_physical(&[a[0], 0x10], 0, &data[..PAGE + 1]),
            "unknown page"
        );
        assert_eq!(XMemFreePhysicalPages(2, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    /// Pages say where the title has them mapped, byte for byte (after
    /// fork PR #571's test; its runs are whole pages).
    #[test]
    fn pages_say_where_they_are_mapped() {
        let pages = allocate(3);
        let reserve = |n: usize| {
            let at = XMemVirtualAlloc(std::ptr::null_mut(), n * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!at.is_null());
            at
        };
        // `b` keeps a page unmapped at either end, so that no run at `b`
        // ever touches one at `a`, wherever the host puts the two.
        let (a, b) = (reserve(3), reserve(4));
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty(), "mapped nowhere");
        // All three at `a`; the last two at `b`, from its second page on.
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        let second = b.wrapping_byte_add(PAGE);
        assert_eq!(XMemMapPhysicalPages(second, 2, pages[1..].as_ptr()), second);
        let (a, second) = (a as usize, second as usize);
        let sorted = |mut runs: Vec<(usize, usize)>| {
            runs.sort_unstable();
            runs
        };
        assert_eq!(shown_at(&pages, 0, PAGE), vec![(a, PAGE)]);
        // A request for part of a page names those bytes alone.
        assert_eq!(shown_at(&pages, 0x4000, 0x3000), vec![(a + 0x4000, 0x3000)]);
        // Across two pages, shown at two addresses each: one run at each.
        assert_eq!(
            shown_at(&pages, PAGE + 1, PAGE),
            sorted(vec![(a + PAGE + 1, PAGE), (second + 1, PAGE)])
        );
        // A page unmapped in the middle of a view: the rest still shows.
        let middle = (a + PAGE) as *mut c_void;
        assert_eq!(XMemMapPhysicalPages(middle, 1, std::ptr::null()), middle);
        assert_eq!(
            shown_at(&pages, 0, 3 * PAGE),
            sorted(vec![(a, PAGE), (a + 2 * PAGE, PAGE), (second, 2 * PAGE)])
        );
        // Too few pages for the bytes: nothing (the write fails too).
        assert!(shown_at(&pages, 0, 3 * PAGE + 1).is_empty());
        for (at, n) in [(a, 3), (second, 2)] {
            let at = at as *mut c_void;
            assert_eq!(XMemMapPhysicalPages(at, n, std::ptr::null()), at);
        }
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty());
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_is_busy_from_a_quarter_of_the_time_to_a_twentieth() {
        let ms = std::time::Duration::from_millis;
        assert!(!busy_after(false, ms(60), ms(250)) && busy_after(false, ms(70), ms(250)));
        assert!(busy_after(true, ms(15), ms(250)) && !busy_after(true, ms(12), ms(250)));
        // A window without a call, then one short one.
        assert!(!busy_after(true, ms(5), ms(4000)));
    }

    #[test]
    fn page_windows_cover_one_run_in_place() {
        let (a, b) = (allocate(3), allocate(1));
        let mut window = page_window(&a, PAGE + 3, PAGE).expect("one run");
        assert_eq!(window.bytes().len(), PAGE);
        window.bytes().fill(0x5a);
        drop(window);
        let (second, third) = (page_bytes(a[1]), page_bytes(a[2]));
        assert!(second[..3].iter().all(|&b| b == 0));
        assert!(second[3..].iter().all(|&b| b == 0x5a));
        assert!(third[..3].iter().all(|&b| b == 0x5a));
        assert!(third[3..].iter().all(|&b| b == 0));
        // Several runs, or an unknown page: no window.
        assert!(page_window(&[a[0], b[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[a[1], a[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[0x10], 0, 1).is_none());
        // One page of several is still one run.
        assert!(page_window(&[a[0], b[0]], 0, PAGE).is_some());
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }
}
