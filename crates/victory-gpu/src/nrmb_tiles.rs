//! VUM stable GPU virtual addressing, local-memory backend.
//!
//! OpenExistingHeapFromFileMapping exposes cross-adapter heaps. D3D12
//! reserved resources cannot be mapped to those heaps. Do not mix the
//! VUM1/experimental VUM2 RAM path with this backend.
//!
//! A reserved buffer has one permanent native GPU address. Its 64 KiB
//! physical tiles are separate D3D12 local heaps. A mapping operation
//! names a logical tile interval and a physical heap interval separately.
//! NRMB allocates independent tile extents from shared heaps. Returned
//! extents are quarantined until the resource's last COM lease and the
//! host completion boundary, then reused with an aliasing barrier.
//! All shader-visible tiles are still mapped before first publication;
//! sparse live remapping requires a proven access footprint and remains
//! separate from recycling dead resources.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::core::{GUID, HRESULT, IUnknown, Interface};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

const TILE: u64 = 64 << 10;
const SEGMENT: u64 = 32 << 20;
const MIN: u64 = 16 << 20;
const MAX: u64 = 256 << 20;
const DEFAULT_BUDGET: u64 = 256 << 20;
static LIVE: AtomicU64 = AtomicU64::new(0);
static LIVE_COUNT: AtomicU64 = AtomicU64::new(0);
// attempted, made, refused, mapped tiles, mapping calls, microseconds
static STATS: [AtomicU64;6] = [const { AtomicU64::new(0) };6];

fn enabled() -> bool {
    crate::nrmb_mapping::enabled() && crate::toggled!("VICTORY_VUM_STABLE_VA")
}
pub(crate) fn nrmb_enabled()->bool {
    crate::nrmb_residency::nrmb_on() && crate::toggled!("VICTORY_NRMB_TILES")
}
static EFFECTIVE_BUDGET:AtomicU64=AtomicU64::new(0);
fn tile_limit(memory:Option<[u64;4]>,live:u64,cap:Option<u64>)->u64 {
    let Some([budget,used,..])=memory.filter(|m|m[0]!=0) else {
        return cap.unwrap_or(256<<20).min(256<<20);
    };
    let cap=cap.unwrap_or_else(||(budget/8).clamp(128<<20,1024<<20));
    // DXGI usage already includes resident slabs. Only charge the next
    // heap against free headroom; do not count existing tiles twice.
    let reserve=(budget/10).max(512<<20);
    let additional=budget.saturating_sub(reserve).saturating_sub(used);
    cap.min(live.saturating_add(additional))
}
fn nrmb_budget(live:u64)->u64 {
    static CAP:OnceLock<Option<u64>>=OnceLock::new();
    let cap=*CAP.get_or_init(||std::env::var("VICTORY_NRMB_TILES_MB").ok()
        .and_then(|v|v.parse::<u64>().ok()).map(|n|n.clamp(32,1024)<<20));
    let memory=crate::host::host().and_then(|host|host.video_memory());
    let limit=tile_limit(memory,live,cap);
    EFFECTIVE_BUDGET.store(limit,Ordering::Relaxed);
    limit
}
const SLAB:u64=8<<20;
const NRMB_MIN:u64=1<<20;
static HEAP_BYTES:AtomicU64=AtomicU64::new(0);
static HEAP_COUNT:AtomicU64=AtomicU64::new(0);
static NRMB_BYTES:AtomicU64=AtomicU64::new(0);
static NRMB_COUNT:AtomicU64=AtomicU64::new(0);
static NRMB_STATS:[AtomicU64;6]=[const{AtomicU64::new(0)};6];
struct HeapCharge(u64);
impl Drop for HeapCharge {
    fn drop(&mut self) {
        HEAP_BYTES.fetch_sub(self.0,Ordering::AcqRel);
        HEAP_COUNT.fetch_sub(1,Ordering::Relaxed);
        NRMB_STATS[4].fetch_add(1,Ordering::Relaxed);
    }
}
// Each live extent is exclusively owned by one resource. Retired extents
// are unavailable until both COM lifetime and the host completion serial
// prove that no old list can access them. Free ranges are half-open.
#[derive(Default)]
struct FreeRanges(BTreeMap<u32,u32>);
impl FreeRanges {
    fn put(&mut self,first:u32,count:u32) {
        assert!(count!=0);
        let mut a=first;
        let mut b=first.checked_add(count).expect("tile range");
        if let Some((&p,&end))=self.0.range(..=a).next_back() {
            assert!(end<=a,"overlapping tile release");
            if end==a {a=p;self.0.remove(&p);}
        }
        if let Some((&p,&end))=self.0.range(a..).next() {
            assert!(b<=p,"overlapping tile release");
            if b==p {b=end;self.0.remove(&p);}
        }
        self.0.insert(a,b);
    }
    fn take(&mut self,wanted:u32)->Option<(u32,u32)> {
        if wanted==0 {return None;}
        // Prefer a fitting interval; otherwise consume the largest
        // fragment and map the rest from another extent.
        let (&first,&end)=self.0.iter().find(|entry|*entry.1-*entry.0>=wanted)
            .or_else(||self.0.iter().max_by_key(|entry|*entry.1-*entry.0))?;
        let count=(end-first).min(wanted);
        self.0.remove(&first);
        if first+count<end {self.0.insert(first+count,end);}
        Some((first,count))
    }
}
struct Slab {
    id:u64,
    heap:ID3D12Heap,
    capacity:u32,
    next:AtomicU32,
    free:Mutex<FreeRanges>,
    _charge:HeapCharge,
}
static NEXT_SLAB:AtomicU64=AtomicU64::new(1);
// returned tiles, reused tiles, reclaimed tiles, new-tail tiles,
// pending tiles, alias barriers, split mappings, budget refusals.
static RECYCLE:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
struct RetiredRange {
    slab:Arc<Slab>,
    first:u32,
    count:u32,
    after:u64,
}
static QUARANTINE:Mutex<Vec<RetiredRange>>=Mutex::new(Vec::new());
struct TileRange {
    slab:Arc<Slab>,
    first:u32,
    count:u32,
    recycled:bool,
    mapped:bool,
}
impl Drop for TileRange {
    fn drop(&mut self) {
        if !self.mapped {
            // No GPU operation ever named the interval.
            self.slab.free.lock().unwrap_or_else(|e|e.into_inner()).put(self.first,self.count);
            return;
        }
        // Never call host::retire from a COM destructor: it can run
        // inside the host retirement lock itself. Use the same serial
        // convention, with a separate non-waiting quarantine.
        let (started,_)=crate::host::submissions();
        let after=started.saturating_add(crate::queue::queued());
        RECYCLE[0].fetch_add(u64::from(self.count),Ordering::Relaxed);
        RECYCLE[4].fetch_add(u64::from(self.count),Ordering::Relaxed);
        QUARANTINE.lock().unwrap_or_else(|e|e.into_inner()).push(RetiredRange{
            slab:self.slab.clone(),first:self.first,count:self.count,after,
        });
    }
}
pub(crate) fn reap() {
    let (_,finished)=crate::host::submissions();
    let ready={
        let mut pending=QUARANTINE.lock().unwrap_or_else(|e|e.into_inner());
        let mut ready=Vec::new();
        let mut i=0;
        while i<pending.len() {
            if pending[i].after<=finished {ready.push(pending.swap_remove(i));}
            else {i+=1;}
        }
        ready
    };
    // Never hold the quarantine mutex while touching a slab or
    // releasing a native heap. Weak-only SLABS returns empty heaps.
    for range in ready {
        range.slab.free.lock().unwrap_or_else(|e|e.into_inner()).put(range.first,range.count);
        RECYCLE[2].fetch_add(u64::from(range.count),Ordering::Relaxed);
        RECYCLE[4].fetch_sub(u64::from(range.count),Ordering::Relaxed);
    }
}
pub(crate) const NRMB_RECYCLE_COLUMNS:&[&str]=&[
    "nrmb_tiles_retired_cumulative","nrmb_tiles_reused_cumulative",
    "nrmb_tiles_reclaimed_cumulative","nrmb_tiles_new_tail_cumulative",
    "nrmb_tiles_quarantined","nrmb_tile_alias_barriers_cumulative",
    "nrmb_tile_split_mappings_cumulative","nrmb_tile_budget_refusals_cumulative",
    "nrmb_physical_homes_on_tiles","nrmb_physical_tile_home_admissions_cumulative",
];
pub(crate) fn nrmb_recycle_audit()->[u64;10] {
    let mut out=[0;10];
    out[..8].copy_from_slice(&RECYCLE.each_ref().map(|n|n.load(Ordering::Relaxed)));
    let (live,admitted)=crate::nrmb_home::tile_home_audit();
    out[8]=live;out[9]=admitted;
    out
}
static SLABS:Mutex<Vec<Weak<Slab>>>=Mutex::new(Vec::new());
fn local_heap(device:&ID3D12Device,bytes:u64)->windows::core::Result<ID3D12Heap> {
    let desc=D3D12_HEAP_DESC {
        SizeInBytes:bytes,
        Properties:D3D12_HEAP_PROPERTIES{Type:D3D12_HEAP_TYPE_DEFAULT,..Default::default()},
        Alignment:0,
        Flags:D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS|crate::host::not_resident(),
    };
    let mut heap:Option<ID3D12Heap>=None;
    unsafe {device.CreateHeap::<ID3D12Heap>(&raw const desc,&raw mut heap)?;}
    let heap=heap.ok_or_else(windows::core::Error::empty)?;
    crate::host::resident(device,&heap)?;
    Ok(heap)
}
fn claim_tail(next:&AtomicU32,capacity:u32,count:u32)->Option<u32> {
    if count==0 {return None;}
    next.fetch_update(Ordering::AcqRel,Ordering::Acquire,|n|
        n.checked_add(count).filter(|&end|end<=capacity)).ok()
}
fn slab_range(device:&ID3D12Device,wanted:u32)->windows::core::Result<TileRange> {
    reap();
    let mut pool=SLABS.lock().unwrap_or_else(|e|e.into_inner());
    pool.retain(|w|w.strong_count()!=0);
    // Reclaimed physical tiles first; use even a partial extent.
    for slab in pool.iter().filter_map(Weak::upgrade) {
        let found=slab.free.lock().unwrap_or_else(|e|e.into_inner()).take(wanted);
        if let Some((first,count))=found {
            NRMB_STATS[3].fetch_add(1,Ordering::Relaxed);
            return Ok(TileRange{slab,first,count,recycled:true,mapped:false});
        }
    }
    for slab in pool.iter().filter_map(Weak::upgrade) {
        let count=wanted.min(slab.capacity.saturating_sub(slab.next.load(Ordering::Acquire)));
        if let Some(first)=claim_tail(&slab.next,slab.capacity,count) {
            NRMB_STATS[3].fetch_add(1,Ordering::Relaxed);
            return Ok(TileRange{slab,first,count,recycled:false,mapped:false});
        }
    }
    let live=HEAP_BYTES.load(Ordering::Acquire);
    let limit=nrmb_budget(live);
    let available=limit.saturating_sub(live);
    let bytes=(u64::from(wanted)*TILE).max(SLAB).min(available/TILE*TILE);
    if bytes<TILE {
        RECYCLE[7].fetch_add(1,Ordering::Relaxed);
        return Err(windows::core::Error::empty());
    }
    let count=wanted.min((bytes/TILE) as u32);
    HEAP_BYTES.fetch_update(Ordering::AcqRel,Ordering::Acquire,|n|
        n.checked_add(bytes).filter(|&end|end<=limit))
        .map_err(|_|{RECYCLE[7].fetch_add(1,Ordering::Relaxed);windows::core::Error::empty()})?;
    HEAP_COUNT.fetch_add(1,Ordering::Relaxed);
    let charge=HeapCharge(bytes);
    let heap=local_heap(device,bytes)?;
    let slab=Arc::new(Slab{id:NEXT_SLAB.fetch_add(1,Ordering::Relaxed),heap,
        capacity:(bytes/TILE) as u32,next:AtomicU32::new(count),
        free:Mutex::new(FreeRanges::default()),_charge:charge});
    pool.push(Arc::downgrade(&slab));
    NRMB_STATS[2].fetch_add(1,Ordering::Relaxed);
    Ok(TileRange{slab,first:0,count,recycled:false,mapped:false})
}
struct NrmbLeaseCharge(u64);
impl NrmbLeaseCharge {
    fn new(bytes:u64)->Self {
        NRMB_BYTES.fetch_add(bytes,Ordering::Relaxed);
        NRMB_COUNT.fetch_add(1,Ordering::Relaxed);
        Self(bytes)
    }
}
impl Drop for NrmbLeaseCharge {
    fn drop(&mut self) {
        NRMB_BYTES.fetch_sub(self.0,Ordering::Relaxed);
        NRMB_COUNT.fetch_sub(1,Ordering::Relaxed);
    }
}
pub(crate) const NRMB_TILE_COLUMNS:&[&str]=&[
    "nrmb_tile_resources","nrmb_tile_mapped_bytes","nrmb_tile_heaps","nrmb_tile_heap_bytes",
    "nrmb_tile_attempts_cumulative","nrmb_tile_success_cumulative","nrmb_tile_heaps_created_cumulative",
    "nrmb_tile_shared_heap_ranges_cumulative","nrmb_tile_heaps_released_cumulative","nrmb_tile_refusals_cumulative",
    "nrmb_tile_effective_budget_bytes",
];
pub(crate) fn nrmb_tile_audit()->[u64;11] {
    let mut out=[0;11];
    out[0]=NRMB_COUNT.load(Ordering::Relaxed);
    out[1]=NRMB_BYTES.load(Ordering::Relaxed);
    out[2]=HEAP_COUNT.load(Ordering::Relaxed);
    out[3]=HEAP_BYTES.load(Ordering::Relaxed);
    for (i,s) in NRMB_STATS.iter().enumerate(){out[i+4]=s.load(Ordering::Relaxed);}
    out[10]=EFFECTIVE_BUDGET.load(Ordering::Relaxed);
    out
}
fn budget() -> u64 {
    static BUDGET: OnceLock<u64> = OnceLock::new();
    *BUDGET.get_or_init(|| std::env::var("VICTORY_VUM_STABLE_MB").ok()
        .and_then(|v| v.parse::<u64>().ok()).map(|n| n.min(1024) << 20)
        .unwrap_or(DEFAULT_BUDGET))
}

struct Charge(u64);
impl Charge {
    fn take(bytes:u64) -> Option<Self> {
        LIVE.fetch_update(Ordering::AcqRel,Ordering::Acquire,|n|
            n.checked_add(bytes).filter(|&v| v <= budget())).ok()?;
        LIVE_COUNT.fetch_add(1,Ordering::Relaxed);
        Some(Self(bytes))
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        LIVE.fetch_sub(self.0,Ordering::AcqRel);
        LIVE_COUNT.fetch_sub(1,Ordering::Relaxed);
    }
}

/// A buffer interval in 64 KiB tiles, independently of its backing heap.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Region {
    first:u32,
    count:u32,
}
fn regions(bytes:u64) -> Option<Vec<Region>> {
    if bytes == 0 || !bytes.is_multiple_of(TILE) || bytes > MAX { return None; }
    let mut at = 0u32;
    let end = u32::try_from(bytes/TILE).ok()?;
    let mut out = Vec::new();
    while at < end {
        let count = (end-at).min((SEGMENT/TILE) as u32);
        out.push(Region { first:at,count });
        at += count;
    }
    Some(out)
}

struct Segment {
    region:Region,
    heap:ID3D12Heap,
    physical_first:u32,
    // Own the exact tile interval, not the entire slab. Last COM release
    // transfers the range into the fence quarantine.
    tiles:Option<TileRange>,
}

// Native tile coordinates are immutable for this resource generation.
// An address alone is not identity: look up the exact COM resource,
// and keep the layout alive only through its attached native lease.
#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)]
pub(crate) struct TileKey {pub(crate) heap:u64,pub(crate) tile:u32}
struct TileLayout(Vec<(Region,TileKey)>);
static LAYOUTS:Mutex<BTreeMap<usize,Weak<TileLayout>>>=Mutex::new(BTreeMap::new());
pub(crate) fn tile_key(resource:&ID3D12Resource,offset:u64)->Option<TileKey> {
    if !offset.is_multiple_of(TILE) {return None;}
    let layout=LAYOUTS.lock().unwrap_or_else(|e|e.into_inner())
        .get(&(resource.as_raw() as usize))?.upgrade()?;
    let logical=u32::try_from(offset/TILE).ok()?;
    let (region,first)=layout.0.iter().find(|(r,_)|
        logical>=r.first && logical-r.first<r.count)?;
    Some(TileKey{heap:first.heap,tile:first.tile+(logical-region.first)})
}

// Reserved resources do NOT retain the heaps mapped into them. Attach a
// COM lifetime owner (as for tiled textures) to the resource itself, not
// only its Rust Shadow. Persistent descriptors can outlive the Shadow.
// The owner must never contain a reference to the reserved resource.
#[repr(C)]
struct Lease {
    methods: &'static [*const ();3],
    references: AtomicU32,
    segments: Vec<Segment>,
    _charge: Option<Charge>,
    _nrmb_charge:Option<NrmbLeaseCharge>,
    _layout:Option<Arc<TileLayout>>,
}
struct OwnerMethods([*const ();3]);
// SAFETY: immutable function addresses.
unsafe impl Sync for OwnerMethods {}
static OWNER_METHODS: OwnerMethods = OwnerMethods([
    owner_query as *const (), owner_add_ref as *const (), owner_release as *const (),
]);
unsafe extern "system" fn owner_query(this:*mut c_void,iid:*const GUID,out:*mut *mut c_void) -> HRESULT {
    unsafe {
        if out.is_null() { return HRESULT(0x8000_4003_u32 as i32); }
        *out = std::ptr::null_mut();
        if iid.as_ref().is_some_and(|id| *id == IUnknown::IID) {
            owner_add_ref(this);
            *out = this;
            return HRESULT(0);
        }
    }
    HRESULT(0x8000_4002_u32 as i32)
}
unsafe extern "system" fn owner_add_ref(this:*mut c_void) -> u32 {
    unsafe { (*this.cast::<Lease>()).references.fetch_add(1,Ordering::Relaxed)+1 }
}
unsafe extern "system" fn owner_release(this:*mut c_void) -> u32 {
    unsafe {
        let left = (*this.cast::<Lease>()).references.fetch_sub(1,Ordering::AcqRel)-1;
        if left == 0 { drop(Box::from_raw(this.cast::<Lease>())); }
        left
    }
}

// Initial mappings use a private direct queue, which can also execute
// aliasing barriers for recycled tiles. Wait before
// publishing the resource to any recorder or descriptor. That includes
// GPU-indexed descriptors visible to already queued work. Never wait for
// the main submission/relay threads while holding the shadow-map lock.
struct Mapper {
    device:ID3D12Device,
    queue:ID3D12CommandQueue,
    fence:ID3D12Fence,
    event:HANDLE,
    value:u64,
}
// SAFETY: D3D12 interfaces are free-threaded; event/fence serialised by MAPPER.
unsafe impl Send for Mapper {}
impl Drop for Mapper {
    fn drop(&mut self) { let _ = unsafe { CloseHandle(self.event) }; }
}
static MAPPER: Mutex<Option<Mapper>> = Mutex::new(None);
impl Mapper {
    fn new(device:&ID3D12Device) -> windows::core::Result<Self> {
        let queue:ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type:D3D12_COMMAND_LIST_TYPE_DIRECT,..Default::default()
        })? };
        let fence = unsafe { device.CreateFence(0,D3D12_FENCE_FLAG_NONE)? };
        let event = unsafe { CreateEventW(None,false,false,None)? };
        Ok(Self {device:device.clone(),queue,fence,event,value:0})
    }

    /// Queue a mapping of logical tiles to a physical heap range. The VA
    /// belongs to the reserved resource and does not change. At migration
    /// the caller must have settled previous uses on ALL relevant queues,
    /// saved any live contents and kept the old heap until the fence.
    /// Initial creation may reuse a retired physical extent. Its previous
    /// uses have completed and the aliasing barrier precedes publication.
    fn map(&self, resource:&ID3D12Resource, region:Region, heap:&ID3D12Heap, physical_first:u32) {
        let at = D3D12_TILED_RESOURCE_COORDINATE { X:region.first,Y:0,Z:0,Subresource:0 };
        let size = D3D12_TILE_REGION_SIZE {NumTiles:region.count,..Default::default()};
        let flags = D3D12_TILE_RANGE_FLAG_NONE;
        unsafe {
            self.queue.UpdateTileMappings(resource,1,Some(&raw const at),Some(&raw const size),
                heap,1,Some(&raw const flags),Some(&raw const physical_first),
                Some(&raw const region.count),D3D12_TILE_MAPPING_FLAG_NONE);
        }
        STATS[3].fetch_add(u64::from(region.count),Ordering::Relaxed);
        STATS[4].fetch_add(1,Ordering::Relaxed);
    }
    fn finish(&mut self) -> windows::core::Result<()> {
        self.value += 1;
        unsafe {
            self.queue.Signal(&self.fence,self.value)?;
            if self.fence.GetCompletedValue() < self.value {
                self.fence.SetEventOnCompletion(self.value,self.event)?;
                if WaitForSingleObject(self.event,INFINITE) != WAIT_OBJECT_0 {
                    return Err(windows::core::Error::from_thread());
                }
            }
            self.device.GetDeviceRemovedReason()?;
        }
        Ok(())
    }
}

fn support(device:&ID3D12Device) -> bool {
    // Host device is fixed for the process. Cache the feature query.
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
        let ok = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut options).cast(),size_of_val(&options) as u32).is_ok() };
        let supported = ok && options.TiledResourcesTier.0 >= 2;
        tracing::info!(supported,tier=options.TiledResourcesTier.0,
            "VUM stable VA: local reserved buffers; existing shared RAM heaps excluded");
        supported
    })
}

pub(crate) fn allocate(device:&ID3D12Device,size:u64,native_candidate:bool) -> Option<ID3D12Resource> {
    let nrmb=nrmb_enabled() && native_candidate && (NRMB_MIN..=MAX).contains(&size);
    if (!nrmb && (!enabled() || !(MIN..=MAX).contains(&size))) || !support(device) { return None; }
    let bytes = size.checked_next_multiple_of(TILE)?;
    let plan = regions(bytes)?;
    let charge=if nrmb {None} else {Some(Charge::take(bytes)?)};
    if nrmb {NRMB_STATS[0].fetch_add(1,Ordering::Relaxed);}
    STATS[0].fetch_add(1,Ordering::Relaxed);
    match make(device,size,bytes,plan,charge,nrmb) {
        Ok(buffer) => {
            if nrmb {NRMB_STATS[1].fetch_add(1,Ordering::Relaxed);}
            STATS[1].fetch_add(1,Ordering::Relaxed);
            Some(buffer)
        }
        Err(e) => {
            if nrmb {NRMB_STATS[5].fetch_add(1,Ordering::Relaxed);}
            let n = STATS[2].fetch_add(1,Ordering::Relaxed);
            if n == 0 { tracing::warn!(error=%e,size,"VUM stable VA: creation refused; ordinary local buffer"); }
            None
        }
    }
}

fn make(device:&ID3D12Device,size:u64,bytes:u64,plan:Vec<Region>,charge:Option<Charge>,nrmb:bool)
    -> windows::core::Result<ID3D12Resource> {
    let began = std::time::Instant::now();
    let desc = D3D12_RESOURCE_DESC {
        Dimension:D3D12_RESOURCE_DIMENSION_BUFFER,Width:size,Height:1,
        DepthOrArraySize:1,MipLevels:1,SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},
        Layout:D3D12_TEXTURE_LAYOUT_ROW_MAJOR,Flags:D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer:Option<ID3D12Resource> = None;
    unsafe { device.CreateReservedResource(&desc,D3D12_RESOURCE_STATE_COMMON,None,&mut buffer)?; }
    let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
    // Verify the driver's tiling geometry before mapping anything.
    let mut total = 0u32;
    let mut count = 1u32;
    let mut tiling = D3D12_SUBRESOURCE_TILING::default();
    let mut packed = D3D12_PACKED_MIP_INFO::default();
    let mut shape = D3D12_TILE_SHAPE::default();
    unsafe { device.GetResourceTiling(&buffer,Some(&raw mut total),Some(&raw mut packed),
        Some(&raw mut shape),Some(&raw mut count),0,&raw mut tiling); }
    if u64::from(total)*TILE != bytes || count != 1
        || tiling.StartTileIndexInOverallResource != 0 || tiling.WidthInTiles != total
        || tiling.HeightInTiles != 1 || tiling.DepthInTiles != 1 {
        return Err(windows::core::Error::empty());
    }
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    if gpu == 0 { return Err(windows::core::Error::empty()); }
    let mut segments = Vec::with_capacity(plan.len());
    for region in plan {
        if nrmb {
            let mut first=region.first;
            let mut left=region.count;
            while left!=0 {
                let tiles=slab_range(device,left)?;
                let count=tiles.count;
                if count<left {RECYCLE[6].fetch_add(1,Ordering::Relaxed);}
                segments.push(Segment{region:Region{first,count},
                    heap:tiles.slab.heap.clone(),physical_first:tiles.first,tiles:Some(tiles)});
                first+=count;
                left-=count;
            }
        } else {
            let heap=local_heap(device,u64::from(region.count)*TILE)?;
            segments.push(Segment{region,heap,physical_first:0,tiles:None});
        }
    }
    let n = segments.len();
    let recycled=segments.iter().any(|s|s.tiles.as_ref().is_some_and(|t|t.recycled));
    let layout=nrmb.then(||Arc::new(TileLayout(segments.iter().filter_map(|s|{
        let t=s.tiles.as_ref()?;
        Some((s.region,TileKey{heap:t.slab.id,tile:t.first}))
    }).collect())));
    // Create every fallible object before the first tile mapping. A
    // null-before alias barrier is required when the previous resource
    // has already been destroyed; the new resource is not yet exposed.
    let alias_list=if recycled {
        unsafe {
            let alloc:ID3D12CommandAllocator=device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list:ID3D12GraphicsCommandList=device.CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,&alloc,None)?;
            list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER{
                Type:D3D12_RESOURCE_BARRIER_TYPE_ALIASING,Flags:D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous:D3D12_RESOURCE_BARRIER_0{Aliasing:std::mem::ManuallyDrop::new(
                    D3D12_RESOURCE_ALIASING_BARRIER{
                        pResourceBefore:std::mem::ManuallyDrop::new(None),
                        pResourceAfter:std::mem::ManuallyDrop::new(None),
                    })},
            }]);
            list.Close()?;
            let command=list.cast::<ID3D12CommandList>()?;
            Some((alloc,list,command))
        }
    } else {None};
    let mut mapper = MAPPER.lock().unwrap_or_else(|e| e.into_inner());
    if mapper.as_ref().is_some_and(|m| m.device.as_raw()!=device.as_raw()) { *mapper = None; }
    if mapper.is_none() { *mapper = Some(Mapper::new(device)?); }
    let m = mapper.as_mut().ok_or_else(windows::core::Error::empty)?;
    // Attach before the first queue operation. No references to the buffer
    // are held by its own lease. Failure here falls back without GPU work.
    let owner = Box::into_raw(Box::new(Lease { methods:&OWNER_METHODS.0,
        references:AtomicU32::new(1),segments,_charge:charge,
        _nrmb_charge:nrmb.then(||NrmbLeaseCharge::new(bytes)),_layout:layout.clone() }));
    const KEY:GUID = GUID::from_u128(0x63833fd7_b011_4af8_a083_499a10970436);
    let object = unsafe { IUnknown::from_raw(owner.cast()) };
    unsafe { buffer.SetPrivateDataInterface(&KEY,&object)?; }
    for segment in unsafe { &mut (*owner).segments } {
        if let Some(t)=segment.tiles.as_mut() {
            t.mapped=true;
            RECYCLE[if t.recycled{1}else{3}].fetch_add(u64::from(t.count),Ordering::Relaxed);
        }
        m.map(&buffer,segment.region,&segment.heap,segment.physical_first);
    }
    if let Some((_,_,command))=&alias_list {
        unsafe {m.queue.ExecuteCommandLists(&[Some(command.clone())]);}
        RECYCLE[5].fetch_add(1,Ordering::Relaxed);
    }
    // UpdateTileMappings returns void. After it has been queued, a failed
    // fence is not a recoverable allocation refusal: freeing the mapped
    // objects would race outstanding GPU work.
    if let Err(e) = m.finish() {
        crate::host::fail(format_args!("VUM stable VA initial mapping failed: {e}"));
    }
    drop(mapper);
    if let Some(layout)=layout {
        let mut layouts=LAYOUTS.lock().unwrap_or_else(|e|e.into_inner());
        layouts.retain(|_,w|w.strong_count()!=0);
        layouts.insert(buffer.as_raw() as usize,Arc::downgrade(&layout));
    }
    if unsafe { buffer.GetGPUVirtualAddress() } != gpu {
        crate::host::fail(format_args!("VUM stable VA changed during initial mapping"));
    }
    STATS[5].fetch_add(began.elapsed().as_micros() as u64,Ordering::Relaxed);
    tracing::info!(gpu=format_args!("{gpu:#x}"),bytes,segments=n,nrmb,"stable VA: local reserved buffer mapped");
    Ok(buffer)
}

pub(crate) fn log(frames:f64) {
    let n = STATS.each_ref().map(|s| s.swap(0,Ordering::Relaxed) as f64/frames);
    tracing::info!("VUM stable VA (VICTORY_VUM_STABLE_VA={}): {} live reservations, {:.2} MiB backed; per frame {:.2} attempts, {:.2} made, {:.2} refused, {:.2} tiles mapped, {:.2} mapping calls, {:.3} ms allocation/mapping",
        u8::from(enabled()),LIVE_COUNT.load(Ordering::Relaxed),LIVE.load(Ordering::Relaxed) as f64/1048576.0,
        n[0],n[1],n[2],n[3],n[4],n[5]/1000.0);
}

#[cfg(test)]
#[test]
fn returned_tiles_merge_split_and_never_overlap() {
    let mut free=FreeRanges::default();
    free.put(4,4);
    free.put(0,4);
    free.put(12,4);
    free.put(8,4);
    assert_eq!(free.take(3),Some((0,3)));
    assert_eq!(free.take(32),Some((3,13)));
    assert_eq!(free.take(1),None);
    free.put(4,2);
    free.put(12,4);
    assert_eq!(free.take(8),Some((12,4)));
    assert_eq!(free.take(2),Some((4,2)));
}
#[cfg(test)]
#[test]
#[should_panic(expected="overlapping tile release")]
fn duplicate_tile_return_is_rejected() {
    let mut free=FreeRanges::default();
    free.put(4,4);
    free.put(6,1);
}
#[cfg(test)]
#[test]
fn slab_tail_ranges_never_overlap_or_reuse() {
    let next=AtomicU32::new(0);
    assert_eq!(claim_tail(&next,128,16),Some(0));
    assert_eq!(claim_tail(&next,128,48),Some(16));
    assert_eq!(claim_tail(&next,128,65),None);
    assert_eq!(claim_tail(&next,128,64),Some(64));
    assert_eq!(claim_tail(&next,128,1),None);
    assert_eq!(claim_tail(&next,128,0),None);
}
#[cfg(test)]
#[test]
fn logical_regions_cover_the_reservation_without_holes() {
    let plan = regions(174 << 20).unwrap();
    assert_eq!(plan.len(),6);
    assert_eq!(plan[0],Region{first:0,count:512});
    assert_eq!(plan[5],Region{first:2560,count:224});
    assert_eq!(plan.iter().map(|r|u64::from(r.count)*TILE).sum::<u64>(),174 << 20);
    assert!(regions(0).is_none());
    assert!(regions(TILE+1).is_none());
    assert!(regions(MAX+TILE).is_none());
}

#[cfg(test)]
#[test]
fn nrmb_tile_budget_preserves_dxgi_headroom() {
    let mib=1u64<<20;
    assert_eq!(tile_limit(Some([12*1024*mib,8*1024*mib,0,0]),256*mib,None),1024*mib);
    assert_eq!(tile_limit(Some([4096*mib,3500*mib,0,0]),256*mib,None),340*mib);
    assert_eq!(tile_limit(Some([4096*mib,4000*mib,0,0]),256*mib,None),256*mib);
    assert_eq!(tile_limit(None,0,None),256*mib);
    assert_eq!(tile_limit(Some([12*1024*mib,8*1024*mib,0,0]),256*mib,Some(256*mib)),256*mib);
}
