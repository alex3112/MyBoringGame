//! NRMB resident ownership, queue-ordered publication and CPU restoration.
//! Legacy snapshot paging is retained as a fallback in this same engine.
//! Guest memory and a private writable alias refer to one section. Only
//! the guest view is protected; the alias lets us publish the complete
//! GPU page before restoring access, never expose a half-copied page.
//! Ordinary private memory and GPU-imported pools are excluded. The
//! physical mode uses the existing section registry and all guest aliases.
//!
//! The relay may capture pages only at a completed native-queue boundary
//! with the submission lock held. An immutable local snapshot outlives
//! the guest-visible fence. A separate copy queue materializes snapshot
//! pages; resident pages are read on the direct queue in producer order.
//! Both engines batch readbacks and wait once per batch.
//! The existing guard handles CPU writes after materialization.
//! This is an opt-in pilot; arbitrary kernel reads/protection changes are
//! not mediated by VEH. Do not select allocations used as OS I/O buffers.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, CloseHandle};
use windows::core::Interface;
use windows_sys::Win32::System::Memory as mem;

use crate::host::Host;
use crate::shadow::Shadow;

const PAGE: usize = 64 << 10;
const MIN: usize = 1 << 20;
const ALLOC_LIMIT: usize = 64 << 20;
const SNAP_LIMIT: u64 = 16 << 20;
const BATCH_PAGES: usize = 64;

fn compatible() -> bool {
    !crate::nrmb_mapping::physical_experiment() && crate::inplace::level() == 0
}

pub(crate) fn nrmb_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NRMB_VRAM").is_some_and(|v|v=="1"))
        && !crate::nrmb_mapping::generic_physical_experiment() && crate::inplace::level()==0
}

pub(crate) fn resident_on() -> bool {
    static NRMB: OnceLock<bool> = OnceLock::new();
    static LEGACY: OnceLock<bool> = OnceLock::new();
    // NRMB's shared homes live in SEC_COMMIT sections. The local
    // resident admission below deliberately accepts only SEC_RESERVE,
    // then verifies a disjoint canonical Home Table interval. Unlike
    // the legacy experiment, the native ring does not disable this pilot.
    if *NRMB.get_or_init(|| std::env::var_os("VICTORY_NRMB_VRAM").is_some_and(|v|v=="1")) {
        return nrmb_on();
    }
    *LEGACY.get_or_init(|| std::env::var_os("VICTORY_VUM_RESIDENT").is_some_and(|v|v=="1"))
        && compatible()
}

// Separate A/B switch for the native producer/queue lane. Never infer
// GPU ownership solely from a creation descriptor.
pub(crate) fn sparse_baseline_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    native_producers_on() && crate::shadow::relay() && crate::land::on()
        && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_SPARSE_BASELINE").is_some_and(|v|v=="1")
            && std::env::var_os("VICTORY_REFRESH_CHECK").is_none_or(|v|v!="1"))
}
static SPARSE_BASELINE_POLICY:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) const SPARSE_BASELINE_POLICY_COLUMNS:[&str;4]=[
    "nrmb_sparse_baseline_candidates_cumulative",
    "nrmb_sparse_baseline_busy_refusals_cumulative",
    "nrmb_sparse_baseline_competing_binding_refusals_cumulative",
    "nrmb_sparse_baseline_handoff_fallbacks_cumulative",
];
pub(crate) fn sparse_baseline_policy_audit()->[u64;4] {
    SPARSE_BASELINE_POLICY.each_ref().map(|v|v.load(Ordering::Relaxed))
}
pub(crate) fn native_producers_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    nrmb_on() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_NATIVE_PRODUCERS").is_some_and(|v|v=="1"))
}

fn dedicated_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    !resident_on() && *ON.get_or_init(|| std::env::var_os("VICTORY_VUM_DEMAND").is_some_and(|v| v == "1")) && compatible()
}

pub(crate) fn legacy_physical_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    !resident_on() && *ON.get_or_init(|| std::env::var_os("VICTORY_VUM_PHYSICAL_DEMAND").is_some_and(|v| v == "1")) && compatible()
}

/// Build 167: only affects the opt-in resident backend. Switch off to
/// recover the build 166 routing and texture preflight for an A/B run.
pub(crate) fn hybrid_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    resident_on() && *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_DRIVEN_VUM").is_none_or(|v| v != "0"))
}

fn bounded(value: Option<usize>, default: usize, min: usize, max: usize) -> usize {
    value.unwrap_or(default).clamp(min, max)
}

// NRMB ownership is metadata over already allocated native buffers,
// not an additional VRAM allocation. Do not inherit the 64 MiB legacy
// VUM cap, and do not charge tile capacity twice. Bound protected pages
// by the actual live local title-buffer bytes and an independent ceiling.
fn nrmb_resident_limit(local_bytes:u64,cap_mib:usize)->usize {
    (local_bytes / PAGE as u64).min((cap_mib as u64)<<4) as usize
}
pub(crate) fn resident_budget_pages() -> usize {
    if nrmb_on() {
        static CAP:OnceLock<usize>=OnceLock::new();
        let cap=*CAP.get_or_init(||bounded(std::env::var("VICTORY_NRMB_RESIDENT_MIB").ok()
            .and_then(|v|v.parse().ok()),1536,4,2048));
        return nrmb_resident_limit(crate::shadow::local_copy_bytes()[0],cap);
    }
    static PAGES: OnceLock<usize> = OnceLock::new();
    *PAGES.get_or_init(|| bounded(std::env::var("VICTORY_VUM_RESIDENT_MIB").ok()
        .and_then(|v|v.parse().ok()), 64, 4, 512) * (1 << 20) / PAGE)
}
static NRMB_FULL_SKIPS:AtomicU64=AtomicU64::new(0);
pub(crate) fn nrmb_resident_full_skips()->u64 {NRMB_FULL_SKIPS.load(Ordering::Relaxed)}
fn nrmb_admission_full()->bool {
    if !nrmb_on() {return false;}
    if PENDING.load(Ordering::Acquire)<resident_budget_pages() as u64 {return false;}
    NRMB_FULL_SKIPS.fetch_add(1,Ordering::Relaxed);
    true
}

fn admission_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| bounded(std::env::var("VICTORY_VUM_ADMIT_PAGES").ok()
        .and_then(|v|v.parse().ok()), 64, 1, 256))
}

// Routed operations and bytes describe avoided CPU preparation, not PCIe
// savings: an actual consumer may still publish the same resident page.
static HYBRID_STATS: [AtomicU64;5] = [const { AtomicU64::new(0) };5];
pub(crate) fn note_native_step(copy: bool, len: usize) {
    HYBRID_STATS[usize::from(copy)].fetch_add(1,Ordering::Relaxed);
    HYBRID_STATS[2].fetch_add(len as u64,Ordering::Relaxed);
}
pub(crate) fn note_texture_range(len: usize) {
    HYBRID_STATS[3].fetch_add(1,Ordering::Relaxed);
    HYBRID_STATS[4].fetch_add(len as u64,Ordering::Relaxed);
}

pub(crate) fn physical_on() -> bool { resident_on() || legacy_physical_on() }

pub(crate) fn enabled() -> bool { dedicated_on() || physical_on() }

// Exact XMem attribute class must be selected by the operator. Absence of
// the selector admits no memory: an unobserved CPU read is not proof.
fn selected(attributes: u64) -> bool {
    static ATTR: OnceLock<Option<u64>> = OnceLock::new();
    ATTR.get_or_init(|| std::env::var("VICTORY_VUM_DEMAND_ATTRIBUTES").ok()
        .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x").trim_start_matches("0X"),16).ok()))
        .is_some_and(|a| a == attributes)
}

static PENDING: AtomicU64 = AtomicU64::new(0);
static SNAP_BYTES: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
// admissions, bytes captured, CPU faults, explicit publications,
// materialized bytes, same-home refreshes, allocation candidates, refused.

pub(crate) fn pending() -> bool { PENDING.load(Ordering::Acquire) != 0 || crate::nrmb_texture::pending() }

static NEXT_ALLOCATION: AtomicU64 = AtomicU64::new(1);
static NEXT_ACCESS: AtomicU64 = AtomicU64::new(1);
struct Allocation { id: u64, bytes: usize, alias: usize }

/// Windows handles are reusable; section generation is the identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct PhysicalKey { generation: u64, offset: u64 }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PageIdentity { Dedicated(u64), Physical(PhysicalKey) }

// Admission inputs are not published owners. Once a page is admitted,
// its source is a tagged native lease or an immutable snapshot. A
// resident page cannot carry an independent offset or producer fence.
enum AdmitSource { Snapshot(Arc<Snapshot>), Resident }
enum Source {
    Snapshot { snapshot:Arc<Snapshot>,offset:u64,fence:u64 },
    Resident(Arc<crate::nrmb_home::LocalHome>),
}

// Native resident pages pin the actual allocation, never the Shadow
// adapter. The logical ID is retained solely for matching old recording
// declarations until those callers are converted. The weak adapter is
// used only by compatibility copy/fill planners and cannot keep a
// released resource or its journal alive.
#[derive(Clone)]
enum PageOwner {
    Native{storage:Arc<crate::nrmb_home::NativeGpuStorage>,adapter:std::sync::Weak<Shadow>,id:u64,base:u64},
    Compatibility(Arc<Shadow>),
}
impl PageOwner {
    fn new(shadow:&Arc<Shadow>,resident:bool)->Self{
        if resident && !shadow.is_physical_alias()
            && let Some(storage)=shadow.native_storage(){
            return Self::Native{storage:storage.clone(),adapter:Arc::downgrade(shadow),
                id:shadow.id(),base:shadow.span().0};
        }
        Self::Compatibility(shadow.clone())
    }
    fn id(&self)->u64{match self{Self::Native{id,..}=>*id,Self::Compatibility(s)=>s.id()}}
    fn base(&self)->u64{match self{Self::Native{base,..}=>*base,Self::Compatibility(s)=>s.span().0}}
    fn adapter(&self)->Option<Arc<Shadow>>{match self{
        Self::Native{adapter,..}=>adapter.upgrade(),Self::Compatibility(s)=>Some(s.clone())}}
    fn adapter_ptr(&self)->*const Shadow{match self{
        Self::Native{adapter,..}=>adapter.as_ptr(),Self::Compatibility(s)=>Arc::as_ptr(s)}}
    fn native_buffer(&self)->&ID3D12Resource{match self{
        Self::Native{storage,..}=>&storage.buffer,Self::Compatibility(s)=>s.native_buffer()}}
    fn invalidate_nrmb_read(&self){match self{
        Self::Native{storage,..}=>storage.coherence.invalidate(),Self::Compatibility(s)=>s.invalidate_nrmb_read()}}
    fn try_invalidate_nrmb_baseline(&self,at:usize,len:usize)->bool{match self{
        Self::Native{storage,..}=>storage.cpu_journal.try_invalidate(at,len),
        Self::Compatibility(s)=>s.try_invalidate_nrmb_baseline(at,len)}}
    fn recommit_cpu_baseline(&self,lo:usize,mirror:usize)->bool{match self{
        Self::Native{storage,..}=>storage.home.recommit_baseline(lo,mirror),
        Self::Compatibility(s)=>s.recommit_cpu_baseline(lo,mirror)}}
    fn temporary_uploads(&self)->bool{match self{
        Self::Native{..}=>true,Self::Compatibility(s)=>s.temporary_uploads()}}
    fn nrmb_native_producer(&self)->bool{match self{
        Self::Native{storage,..}=>storage.coherence.producer.load(Ordering::Acquire),
        Self::Compatibility(s)=>s.nrmb_native_producer()}}
    fn try_discard_cpu_baseline(&self,lo:usize,mirror:usize)->bool{
        // While a compatibility adapter survives, its merge/snapshot
        // locks still participate. Once the final Arc is gone, there
        // can be no old recording or snapshot using the adapter. The
        // native allocation's pending and dirty journals still veto.
        if let Some(s)=self.adapter(){return s.try_discard_cpu_baseline(lo,mirror);}
        let Self::Native{storage,..}=self else{return false;};
        let Ok(pending)=storage.cpu_journal.coherence.pending.try_lock() else{return false;};
        let at=self.base() as usize+lo;
        if !pending.overlaps(at,at+PAGE).is_empty(){return false;}
        storage.home.try_discard_baseline(lo,mirror)
    }
}
pub(crate) const PAGE_OWNER_COLUMNS:[&str;3]=["nrmb_native_resident_owner_pages","nrmb_native_resident_without_shadow_pages","nrmb_compatibility_owner_pages"];
pub(crate) fn page_owner_audit()->[u64;3]{
    let mut result=[0;3];
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(state)=state.as_ref(){
        for page in state.pages.values(){
            match page.owner(){
                PageOwner::Native{adapter,..}=>{result[0]+=1;if adapter.strong_count()==0{result[1]+=1;}},
                PageOwner::Compatibility(_)=>result[2]+=1,
            }
        }
    }
    result
}
struct Page {
    source: Source,
    allocation:PageOwner,
    mirror: usize,
    // The full CPU baseline page has been physically decommitted; its
    // reserved VA is still owned by the exact LocalHome. Publication
    // must recommit and replace all bytes before restoring guest guards.
    baseline_discarded:bool,
    handoff_seen:bool,
    // A read lease starts with equal CPU and GPU bytes. Cold, submitted
    // leases on independently owned sections may later release RAM.
    // Until that release, revocation does not need a GPU readback.
    read_only:bool,
    admitted_frame:u64,
    alias: usize,
    identity: PageIdentity,
    views: Vec<usize>,
    _armed: Option<Armed>,
    // While Some, alias is a dead hidden pointer and all CPU data must
    // be reconstructed from the authoritative GPU page before publication.
    released_section:Option<usize>,
    // Immutable proof at admission; real release requires a fresh proof
    // under the exclusive mapping lease after the producer completes.
    release_candidate:Option<usize>,
}
impl Page {
    fn needs_publication_copy(&self)->bool{
        self.home().is_none() ||
            self.fence()!=0 && (!self.read_only || self.released_section.is_some())
    }
    fn owner(&self) -> &PageOwner {&self.allocation}
    fn home(&self)->Option<&Arc<crate::nrmb_home::LocalHome>>{
        match &self.source {Source::Resident(home)=>Some(home),Source::Snapshot{..}=>None}
    }
    fn fence(&self)->u64{
        match &self.source {Source::Resident(home)=>home.fence(),Source::Snapshot{fence,..}=>*fence}
    }
    fn offset(&self)->u64{
        match &self.source {Source::Resident(home)=>home.offset,Source::Snapshot{offset,..}=>*offset}
    }
}
#[derive(Clone,Copy)]
struct StreamTexture {
    owner:crate::nrmb_texture::Owner,
    epoch:u64,
    comparison:crate::nrmb_texture::Comparison,
}
struct StreamPage {
    token:usize,
    generation:u64,
    views:Vec<usize>,
    serial:u64,
    recipe:crate::nrmb_texture::Recipe,
    _armed:Armed,
}
#[derive(Clone, Copy)]
enum AccessRange { Virtual(usize,usize), Physical(u64,u64,u64) }
#[derive(Default)]
struct State {
    allocations: BTreeMap<usize, Allocation>,
    active: BTreeMap<u64, AccessRange>,
    pages: BTreeMap<usize, Page>,
    // Only read reservations awaiting their first queue submission.
    // This is maintained at admission/publication, never swept per send.
    unsent_reads:BTreeSet<usize>,
    stream_pages:BTreeMap<usize,StreamPage>,
    stream_physical:BTreeMap<u64,usize>,
    stream_aliases:BTreeMap<usize,usize>,
    stream_textures:BTreeMap<u64,StreamTexture>,
    stream_epoch:u64,
    stream_subscribers:BTreeMap<crate::nrmb_texture::StreamIdentity,Vec<std::sync::Weak<Mutex<BTreeSet<crate::nrmb_texture::StreamIdentity>>>>>,
    // One entry per physical page, regardless of how many guest addresses
    // show it. Virtual aliases index the same live publication.
    physical: BTreeMap<PhysicalKey, usize>,
    aliases: BTreeMap<usize, usize>,
    // A real CPU access makes that physical page a poor lazy candidate.
    // Fixed upper bound; entries expire after 120 title frames.
    hot: BTreeMap<PhysicalKey, u64>,
    // Forced compatibility publications also indicate poor residency candidates.
    // Retry after a short cooldown rather than protecting the same page at
    // every submission. This is separate from the real CPU-access history.
    forced_until: BTreeMap<PhysicalKey, u64>,
    engine: Option<Engine>,
    resident_engine: Option<Engine>,
}
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn owner(state:&State, at:usize, len:usize) -> Option<(u64,usize)> {
    let (&base,a) = state.allocations.range(..=at).next_back()?;
    // The first page may contain the allocator header; the last incomplete
    // page is never selected by the caller's exact Shadow bounds.
    (at >= base.checked_add(PAGE)? && at.checked_add(len)? <= base.checked_add(a.bytes)?)
        .then(|| (a.id, a.alias + (at-base)))
}

pub fn allocate(size:usize, attributes:u64) -> Option<usize> {
    if !dedicated_on() || !(MIN..=ALLOC_LIMIT).contains(&size) { return None; }
    let n=STATS[6].fetch_add(1,Ordering::Relaxed)+1;
    if n <= 16 || n.is_power_of_two() {
        tracing::info!(size,attributes=format_args!("{attributes:#x}"),"VUM demand allocation candidate");
    }
    if !selected(attributes) { return None; }
    crate::host::existing_host()?;
    let bytes=size.checked_next_multiple_of(PAGE)?;
    if bytes > ALLOC_LIMIT { return None; }
    ALLOC_BYTES.fetch_update(Ordering::AcqRel,Ordering::Acquire,|v| v.checked_add(bytes as u64).filter(|&v| v<=ALLOC_LIMIT as u64)).ok()?;
    let made=unsafe {
        let handle=mem::CreateFileMappingW(windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT,0,bytes as u32,std::ptr::null());
        if handle.is_null() { None } else {
            let guest=mem::MapViewOfFile(handle,mem::FILE_MAP_WRITE,0,0,bytes);
            let alias=mem::MapViewOfFile(handle,mem::FILE_MAP_WRITE,0,0,bytes);
            let _=windows_sys::Win32::Foundation::CloseHandle(handle);
            if guest.Value.is_null() || alias.Value.is_null() {
                if !guest.Value.is_null() { mem::UnmapViewOfFile(guest); }
                if !alias.Value.is_null() { mem::UnmapViewOfFile(alias); }
                None
            } else { Some((guest.Value as usize,alias.Value as usize)) }
        }
    };
    let Some((base,alias))=made else {
        ALLOC_BYTES.fetch_sub(bytes as u64,Ordering::AcqRel);
        return None;
    };
    // Not registered as an importable physical section. No direct GPU
    // backing or extra guest alias can be created through VUM pool APIs.
    STATE.lock().unwrap_or_else(|e|e.into_inner()).get_or_insert_with(State::default)
        .allocations.insert(base,Allocation{id:NEXT_ALLOCATION.fetch_add(1,Ordering::Relaxed),bytes,alias});
    crate::watch::title_memory_allocated(base,bytes);
    crate::watch::install();
    tracing::info!(base=format_args!("{base:#x}"),bytes,attributes=format_args!("{attributes:#x}"),
        "VUM demand managed allocation (experimental)");
    Some(base)
}

pub fn release(base:usize) -> bool {
    let bytes={
        let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(a)=state.as_ref().and_then(|s|s.allocations.get(&base)) else { return false; };
        a.bytes
    };
    let _mapping=crate::watch::title_memory_remapping();
    let a={
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let s=state.as_mut().expect("managed allocation");
        resolve_locked(s,base,bytes,None);
        s.allocations.remove(&base).expect("managed allocation")
    };
    crate::watch::title_memory_freed(base,bytes);
    crate::watch::title_memory_unmapping(base,bytes);
    let guest=unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:base as *mut _}) };
    let alias=unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:a.alias as *mut _}) };
    if guest==0 || alias==0 { crate::host::fail(format_args!("VUM demand managed allocation could not be unmapped")); }
    ALLOC_BYTES.fetch_sub(bytes as u64,Ordering::AcqRel);
    true
}

struct Event(HANDLE);
impl Drop for Event { fn drop(&mut self) { unsafe { let _=CloseHandle(self.0); } } }

struct Snapshot { buffer: ID3D12Resource, bytes:u64 }
impl Drop for Snapshot {
    fn drop(&mut self) { SNAP_BYTES.fetch_sub(self.bytes,Ordering::AcqRel); }
}
type Piece=(Arc<Shadow>,usize,usize,u64);

fn capture(host:&Host, queue:&ID3D12CommandQueue, pieces:&[(Arc<Shadow>,usize)], bytes:u64) -> Option<Arc<Snapshot>> {
    SNAP_BYTES.fetch_update(Ordering::AcqRel,Ordering::Acquire,|v| v.checked_add(bytes).filter(|&v|v<=SNAP_LIMIT)).ok()?;
    let Some(buffer)=host.uav_buffer(bytes) else { SNAP_BYTES.fetch_sub(bytes,Ordering::AcqRel); return None; };
    let snapshot=Arc::new(Snapshot{buffer,bytes});
    // SAFETY: dedicated native objects; sources are alive and their
    // producers have completed. A command list is never reused in flight.
    unsafe {
        let alloc:ID3D12CommandAllocator=host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
        let list:ID3D12GraphicsCommandList=host.device.CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,&alloc,None).ok()?;
        let fence:ID3D12Fence=host.device.CreateFence(0,D3D12_FENCE_FLAG_NONE).ok()?;
        let event=Event(CreateEventW(None,false,false,None).ok()?);
        for (i,(shadow,lo)) in pieces.iter().enumerate() {
            list.CopyBufferRegion(&snapshot.buffer,(i*PAGE) as u64,&shadow.buffer,*lo as u64,PAGE as u64);
        }
        list.Close().ok()?;
        let native=list.cast::<ID3D12CommandList>().ok()?;
        queue.ExecuteCommandLists(&[Some(native)]);
        // Once submitted, errors are fatal rather than releasing in-flight
        // storage or publishing an uninitialized snapshot.
        if queue.Signal(&fence,1).and_then(|_|fence.SetEventOnCompletion(1,event.0)).is_err()
            || WaitForSingleObject(event.0,INFINITE)!=WAIT_OBJECT_0
            || host.device.GetDeviceRemovedReason().is_err()
        { crate::host::fail(format_args!("VUM demand snapshot did not complete")); }
    }
    Some(snapshot)
}

// A GPU-to-GPU transfer does not require the CPU to see its bytes.
// Hold its independent allocator, list and both backing identities
// until the private engine fence completes. The direct queue orders
// subsequent native consumers and actual CPU publication behind it.
struct QueuedTransfer {
    fence:u64,
    _allocator:ID3D12CommandAllocator,
    _list:ID3D12GraphicsCommandList,
    _held:Vec<PageOwner>,
}
static ASYNC_HANDOFF:[AtomicU64;4]=[const{AtomicU64::new(0)};4];

struct Engine {
    queued_transfers:Vec<QueuedTransfer>,
    device:ID3D12Device,
    queue:ID3D12CommandQueue,
    allocator:ID3D12CommandAllocator,
    list:ID3D12GraphicsCommandList,
    fence:ID3D12Fence,
    event:Event,
    buffer:ID3D12Resource,
    sent:u64,
}
// All native calls are serialized by STATE; event is a private kernel handle.
unsafe impl Send for Engine {}

impl Engine {
    fn new(host:&Host)->Option<Self> { Self::with_queue(host,None) }

    fn with_queue(host:&Host,direct:Option<&ID3D12CommandQueue>)->Option<Self> {
        let buffer=host.read_back_buffer((PAGE*BATCH_PAGES) as u64)?;
        let ty=if direct.is_some() { D3D12_COMMAND_LIST_TYPE_DIRECT } else { D3D12_COMMAND_LIST_TYPE_COPY };
        unsafe {
            let allocator:ID3D12CommandAllocator=host.device.CreateCommandAllocator(ty).ok()?;
            let list:ID3D12GraphicsCommandList=host.device.CreateCommandList(0,ty,&allocator,None).ok()?;
            list.Close().ok()?;
            let queue:ID3D12CommandQueue=match direct {
                Some(queue)=>queue.clone(),
                None=>host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC{
                    Type:ty,..Default::default()
                }).ok()?,
            };
            let fence:ID3D12Fence=host.device.CreateFence(0,D3D12_FENCE_FLAG_NONE).ok()?;
            let event=Event(CreateEventW(None,false,false,None).ok()?);
            Some(Self{queued_transfers:Vec::new(),device:host.device.clone(),queue,allocator,list,fence,event,buffer,sent:0})
        }
    }
    // GPU-to-GPU transfer of a complete authoritative physical page.
    // The submission lock and STATE exclude producers and CPU publication.
    // Sources and destinations have disjoint native resource identities
    // within this batch, so buffer COMMON-state promotion is sufficient.
    fn transfer_batch(&mut self, transfers:&[NativeTransfer])->windows::core::Result<bool> {
        assert!(!transfers.is_empty() && transfers.len()<=BATCH_PAGES);
        if native_producers_on() {
            return self.enqueue_transfer(transfers);
        }
        self.sent+=1;
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator,None)?;
            for t in transfers {
                self.list.CopyBufferRegion(t.target.native_buffer(),t.target_offset,
                    t.source.native_buffer(),t.source_offset,PAGE as u64);
            }
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>()?)]);
            self.queue.Signal(&self.fence,self.sent)?;
            self.fence.SetEventOnCompletion(self.sent,self.event.0)?;
            let started=std::time::Instant::now();
            if WaitForSingleObject(self.event.0,INFINITE)!=WAIT_OBJECT_0 {
                return Err(windows::core::Error::from_thread());
            }
            NATIVE_TRANSFER_STATS[7].fetch_add(started.elapsed().as_nanos() as u64,Ordering::Relaxed);
            self.device.GetDeviceRemovedReason()?;
        }
        Ok(true)
    }

    fn enqueue_transfer(&mut self,transfers:&[NativeTransfer])->windows::core::Result<bool> {
        const MAX_IN_FLIGHT:usize=16;
        unsafe {
            let completed=self.fence.GetCompletedValue();
            if completed==u64::MAX {self.device.GetDeviceRemovedReason()?;}
            self.queued_transfers.retain(|job|job.fence>completed);
            if self.queued_transfers.len()>=MAX_IN_FLIGHT {
                ASYNC_HANDOFF[2].fetch_add(1,Ordering::Relaxed);
                return Ok(false);
            }
            // All fallible allocation/recording work happens before any
            // queue operation. Refuse rather than wait under STATE.
            let allocator:windows::core::Result<ID3D12CommandAllocator>=self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT);
            let Ok(allocator)=allocator else {
                ASYNC_HANDOFF[2].fetch_add(1,Ordering::Relaxed);
                return Ok(false);
            };
            let list:windows::core::Result<ID3D12GraphicsCommandList>=self.device.CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,&allocator,None);
            let Ok(list)=list else {
                ASYNC_HANDOFF[2].fetch_add(1,Ordering::Relaxed);
                return Ok(false);
            };
            for t in transfers {
                list.CopyBufferRegion(t.target.native_buffer(),t.target_offset,t.source.native_buffer(),t.source_offset,PAGE as u64);
            }
            if list.Close().is_err() {
                ASYNC_HANDOFF[2].fetch_add(1,Ordering::Relaxed);
                return Ok(false);
            }
            let native=list.cast::<ID3D12CommandList>()?;
            let held=transfers.iter().flat_map(|t|[t.source.clone(),PageOwner::new(&t.target,true)]).collect();
            self.sent+=1;
            self.queue.ExecuteCommandLists(&[Some(native)]);
            self.queue.Signal(&self.fence,self.sent)?;
            self.queued_transfers.push(QueuedTransfer{fence:self.sent,_allocator:allocator,_list:list,_held:held});
            ASYNC_HANDOFF[0].fetch_add(1,Ordering::Relaxed);
            ASYNC_HANDOFF[1].fetch_add(transfers.len() as u64,Ordering::Relaxed);
        }
        Ok(true)
    }

    /// One queue submission and one fence per batch, not per 64 KiB page.
    /// STATE serializes producers, access faults and publication. Keep the
    /// existing queue choice and producer ordering; no guard is restored
    /// until the corresponding bytes are present in both CPU views.
    fn publish_batch(&mut self,pages:&[Page])->windows::core::Result<()> {
        assert!(pages.len()<=BATCH_PAGES);
        let needs_copy=|p:&Page| p.needs_publication_copy();
        let copied=pages.iter().filter(|p|needs_copy(p)).count();
        if copied!=0 {
            self.sent+=1;
            unsafe {
                self.allocator.Reset()?;
                self.list.Reset(&self.allocator,None)?;
                for (i,page) in pages.iter().enumerate().filter(|(_,p)|needs_copy(p)) {
                    let (source, offset)=match &page.source {
                        Source::Snapshot{snapshot,offset,..}=>(&snapshot.buffer,*offset),
                        Source::Resident(home)=>(home.buffer(),home.offset),
                    };
                    self.list.CopyBufferRegion(&self.buffer,(i*PAGE) as u64,source,offset,PAGE as u64);
                }
                self.list.Close()?;
                self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>()?)]);
                self.queue.Signal(&self.fence,self.sent)?;
                self.fence.SetEventOnCompletion(self.sent,self.event.0)?;
                let waiting=std::time::Instant::now();
                if WaitForSingleObject(self.event.0,INFINITE)!=WAIT_OBJECT_0 {
                    return Err(windows::core::Error::from_thread());
                }
                BATCH_STATS[2].fetch_add(waiting.elapsed().as_nanos() as u64,Ordering::Relaxed);
                self.device.GetDeviceRemovedReason()?;
                let mut data=std::ptr::null_mut();
                self.buffer.Map(0,None,Some(&mut data))?;
                if data.is_null() { return Err(windows::core::Error::from_thread()); }
                for (i,page) in pages.iter().enumerate().filter(|(_,p)|needs_copy(p)) {
                    let src=data.cast::<u8>().add(i*PAGE);
                    if page.baseline_discarded {
                        if !page.owner().recommit_cpu_baseline(page.offset() as usize,page.mirror) {
                            crate::host::fail(format_args!("NRMB discarded baseline recommit failed at {:#x}",page.mirror));
                        }
                    }
                    if let Some(section)=page.released_section {
                        crate::nrmb_ram::restore(section,&page.views,page.mirror,src);
                    } else {
                        std::ptr::copy_nonoverlapping(src,page.alias as *mut u8,PAGE);
                        std::ptr::copy_nonoverlapping(src,page.mirror as *mut u8,PAGE);
                    }
                }
                self.buffer.Unmap(0,None);
            }
            BATCH_STATS[0].fetch_add(1,Ordering::Relaxed);
            BATCH_STATS[1].fetch_add(copied as u64,Ordering::Relaxed);
        }
        // Unsent reservations need no GPU copy: their previous CPU bytes
        // are still current. Restore those guards along with copied pages.
        for page in pages {
            if page.read_only {
                READ_LEASE_LIVE.fetch_sub(1,Ordering::AcqRel);
                if page.released_section.is_some(){
                    assert!(needs_copy(page),"released read lease must restore from the GPU");
                    READ_LEASE_STATS[6].fetch_add(1,Ordering::Relaxed);
                } else if page.baseline_discarded {
                    if !page.owner().recommit_cpu_baseline(page.offset() as usize,page.mirror) {
                        crate::host::fail(format_args!("NRMB read lease baseline recommit failed at {:#x}",page.mirror));
                    }
                    // A read-only native lease never invalidates guest
                    // bytes. Restore the private baseline directly from
                    // the still mapped hidden guest section, not the GPU.
                    unsafe {std::ptr::copy_nonoverlapping(page.alias as *const u8,page.mirror as *mut u8,PAGE);}
                }
                if !needs_copy(page){READ_LEASE_STATS[2].fetch_add(1,Ordering::Relaxed);}
            }
            if page.released_section.is_none() {Self::restore(page)?;}
        }
        Ok(())
    }

    fn restore(page:&Page)->windows::core::Result<()> {
        // Publish bytes through the hidden view first; every guest
        // alias then sees the same complete physical page.
        for &at in &page.views {
            let mut old=0;
            if unsafe { mem::VirtualProtect(at as *const _,PAGE,mem::PAGE_READONLY,&mut old) }==0 || old!=mem::PAGE_NOACCESS {
                return Err(windows::core::Error::from_thread());
            }
        }
        Ok(())
    }
}

fn virtual_keys(s:&State,at:usize,len:usize,except:Option<u64>)->Vec<usize> {
    if len==0 { return Vec::new(); }
    let mut keys:Vec<_>=s.aliases.range(at/PAGE*PAGE..at.saturating_add(len))
        .filter_map(|(_, &key)| s.pages.get(&key).filter(|p|except!=Some(p.owner().id())).map(|_|key)).collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}
fn physical_keys(s:&State,generation:u64,from:u64,len:u64)->Vec<usize> {
    if len==0 { return Vec::new(); }
    let end=from.saturating_add(len);
    let from=from/PAGE as u64*PAGE as u64;
    s.physical.range(PhysicalKey{generation,offset:from}..PhysicalKey{generation,offset:end})
        .map(|(_, &key)|key).collect()
}
fn mark_hot(s:&mut State,key:PhysicalKey) {
    if s.hot.len()>=4096 && !s.hot.contains_key(&key) { s.hot.clear(); }
    s.hot.insert(key,crate::frame::current() as u64);
}
const FORCED_RETRY_FRAMES:u64=8;
// Repeated foreign GPU consumers do not prove CPU demand. Until distinct
// native homes can share authority, avoid repeatedly arming the same page
// only to pay a synchronous demand copy at the next preflight.
fn foreign_policy_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    resident_on() && *ON.get_or_init(|| std::env::var_os("VICTORY_VUM_FOREIGN_BACKOFF").is_none_or(|v|v!="0"))
}
fn foreign_retry_frames()->u64 {
    static N:OnceLock<u64>=OnceLock::new();
    *N.get_or_init(||bounded(std::env::var("VICTORY_VUM_FOREIGN_RETRY_FRAMES").ok()
        .and_then(|v|v.parse().ok()),120,8,600) as u64)
}
static FOREIGN_BACKOFF:AtomicU64=AtomicU64::new(0);
#[cfg(feature="diagnostics")]
static HOME_FOREIGN:Mutex<BTreeMap<(u64,u64,bool,bool),u64>>=Mutex::new(BTreeMap::new());
static BATCH_STATS:[AtomicU64;3]=[const{AtomicU64::new(0)};3];
static FORCED_COOLDOWN_SKIPS:AtomicU64=AtomicU64::new(0);
// Known CPU consumer, recent CPU access, compatibility conflict,
// GPU-authoritative admission, continued GPU ownership.
static USAGE_STATS:[AtomicU64;5]=[const{AtomicU64::new(0)};5];

#[derive(Clone,Copy)]
#[repr(usize)]
enum Publication { Range, Foreign, Cpu, Mapping, Refresh, Preflight, Opaque, Texture, Fallback, Landing, Other, All, InternalRefresh }
static PUBLICATIONS:[AtomicU64;13]=[const{AtomicU64::new(0)};13];
// Only explicit Shadow refresh/merge callsites use InternalRefresh.
// Unclassified HLE access, title CPU faults and physical I/O retain
// the original CPU-demand policy.
static INTERNAL_STATS:[AtomicU64;5]=[const{AtomicU64::new(0)};5];
pub(crate) fn internal_refresh_audit()->[u64;5] {
    INTERNAL_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}

// Per native allocation, not virtual address (addresses may be reused).
// Only diagnostics builds collect this census, and only the active report
// interval is retained. A counted CPU publication is not proof of all reads.
#[cfg(feature="diagnostics")]
#[derive(Default)]
struct HomeAudit {
    span:(u64,u64),
    counts:[u64;13],
}
#[cfg(feature="diagnostics")]
static HOME_AUDIT:Mutex<BTreeMap<u64,HomeAudit>>=Mutex::new(BTreeMap::new());
#[derive(Clone,Copy)]
#[repr(usize)]
enum Audit { Requested, Candidate, Mirror, Physical, Alias, Earlier, Consumer, Hot, Cooldown, Conflict, Guard, Admitted, Boundary }
fn audit(shadow:&Shadow,kind:Audit,n:u64) {
    #[cfg(feature="diagnostics")]
    {
        let mut all=HOME_AUDIT.lock().unwrap_or_else(|e|e.into_inner());
        if all.len()>=4096 && !all.contains_key(&shadow.id()) { return; }
        let a=all.entry(shadow.id()).or_insert_with(||HomeAudit{span:shadow.span(),..Default::default()});
        a.counts[kind as usize]+=n;
    }
    #[cfg(not(feature="diagnostics"))]
    let _=(shadow,kind,n);
}
#[cfg(feature="diagnostics")]
static HOME_PUB:Mutex<BTreeMap<u64,[u64;13]>>=Mutex::new(BTreeMap::new());
#[cfg(feature="diagnostics")]
static HOME_PREFLIGHT:Mutex<BTreeMap<u64,[u64;2]>>=Mutex::new(BTreeMap::new());
#[cfg(feature="diagnostics")]
static HOME_FAULTS:Mutex<BTreeMap<u64,u64>>=Mutex::new(BTreeMap::new());
fn audit_publication(id:u64,reason:Publication) {
    #[cfg(feature="diagnostics")]
    {
        let mut all=HOME_PUB.lock().unwrap_or_else(|e|e.into_inner());
        if all.len()<4096 || all.contains_key(&id) {
            all.entry(id).or_default()[reason as usize]+=1;
        }
    }
    #[cfg(not(feature="diagnostics"))]
    let _=(id,reason);
}
static BOUNDARY_STATS:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) fn resident_boundary_missed() {
    BOUNDARY_STATS[0].fetch_add(1,Ordering::Relaxed);
}

fn forced_cooldown_for(s:&mut State,key:PhysicalKey,now:u64,frames:u64) {
    if s.forced_until.len()>=8192 && !s.forced_until.contains_key(&key) {
        s.forced_until.retain(|_,until|*until>now);
        if s.forced_until.len()>=8192 { let _=s.forced_until.pop_first(); }
    }
    let until=now.saturating_add(frames);
    s.forced_until.entry(key).and_modify(|v|*v=(*v).max(until)).or_insert(until);
}
fn forced_cooldown(s:&mut State,key:PhysicalKey,now:u64) {
    forced_cooldown_for(s,key,now,FORCED_RETRY_FRAMES);
}
fn forced_hot(s:&State,key:PhysicalKey,now:u64)->bool {
    s.forced_until.get(&key).is_some_and(|&until|now<until)
}

fn materialize(s:&mut State,keys:Vec<usize>,reason:Publication)->usize {
    materialize_classified(s,keys,reason,&BTreeMap::new())
}
fn materialize_classified(s:&mut State,keys:Vec<usize>,reason:Publication,cpu_causes:&BTreeMap<usize,bool>)->usize {
    let n=keys.len();
    let cpu=matches!(reason,Publication::Cpu);
    let mut remaining=keys.as_slice();
    while !remaining.is_empty() {
        let resident=s.pages[&remaining[0]].home().is_some();
        // The two engines have different queue-ordering guarantees. Never
        // combine pages belonging to different engines in one native list.
        let count=remaining.iter().take(BATCH_PAGES).take_while(|&&at|
            s.pages[&at].home().is_some()==resident).count();
        let (batch,rest)=remaining.split_at(count);
        remaining=rest;
        if nrmb_on() && resident {
            // Invalidate before removing the protected page or publishing
            // any bytes to CPU memory. A recording ticket cannot survive
            // a real RAM access, including a mapping/alias change.
            for at in batch {
                let p=&s.pages[at];
                if let Some(home)=p.home() {home.revoke_projection();}
                p.owner().invalidate_nrmb_read();
            }
        }
        let pages:Vec<Page>=batch.iter().map(|at|{
            s.unsent_reads.remove(at);
            s.pages.remove(at).expect("pending page")
        }).collect();
        let engine=if resident { &mut s.resident_engine } else { &mut s.engine };
        if let Err(e)=engine.as_mut().expect("demand engine").publish_batch(&pages) {
            crate::host::fail(format_args!("VUM demand batch publication failed at {:#x}, {} pages: {e}",batch[0],pages.len()));
        }
        if resident { PUBLICATIONS[reason as usize].fetch_add(count as u64,Ordering::Relaxed); }
        for (&primary,page) in batch.iter().zip(pages) {
            for view in &page.views { s.aliases.remove(view); }
            let copied=page.needs_publication_copy();
            if let Some(home)=page.home() { home.restored(); }
            if copied {
                victory_core::gpu_crash_trace::push(2,crate::frame::current(),"demand_published [fence,owner,address,bytes,reason,resident]",
                    [page.fence(),page.owner().id(),primary as u64,PAGE as u64,reason as u64,u64::from(resident)]);
            }
            if resident {
                if copied { audit_publication(page.owner().id(),reason); }
                if matches!(reason,Publication::InternalRefresh) {
                    INTERNAL_STATS[0].fetch_add(1,Ordering::Relaxed);
                    if copied { INTERNAL_STATS[1].fetch_add(PAGE as u64,Ordering::Relaxed); }
                }
                if copied { RESIDENT_STATS[3].fetch_add(PAGE as u64,Ordering::Relaxed); }
                else if !page.read_only { REVOKED.fetch_add(1,Ordering::Relaxed); }
                if cpu { RESIDENT_STATS[4].fetch_add(1,Ordering::Relaxed); }
            }
            if let PageIdentity::Physical(key)=page.identity {
                s.physical.remove(&key);
                PHYSICAL_STATS[3].fetch_add(1,Ordering::Relaxed);
                if cpu { mark_hot(s,key); }
                else if resident && copied {
                    let now=crate::frame::current() as u64;
                    let foreign=matches!(reason,Publication::Foreign|Publication::Refresh)
                        || matches!(reason,Publication::Preflight) && cpu_causes.get(&primary)==Some(&false);
                    // A successful native handoff never materializes or
                    // enters this cooldown. For unresolved foreign paths,
                    // avoid the one-frame RAM/VRAM thrash observed in 197.
                    if foreign && foreign_policy_on() {
                        forced_cooldown_for(s,key,now,foreign_retry_frames());
                        FOREIGN_BACKOFF.fetch_add(1,Ordering::Relaxed);
                    } else { forced_cooldown(s,key,now); }
                }
            }
            PENDING.fetch_sub(1,Ordering::AcqRel);
            if copied { STATS[4].fetch_add(PAGE as u64,Ordering::Relaxed); }
        }
    }
    n
}
// CPU publication of immutable streamed pages: retain no decoded
// payload between requests. A batch can share one source decode.
use crate::nrmb_texture::{RestoreEvidence,RestoreOrigin};
fn restore_stream(s:&mut State,keys:Vec<usize>,reason:Publication)->usize{
    restore_stream_evidenced(s,keys,reason,RestoreEvidence::new(RestoreOrigin::Other,0,0))
}
fn restore_stream_evidenced(s:&mut State,mut keys:Vec<usize>,reason:Publication,evidence:RestoreEvidence)->usize{
    keys.sort_unstable();keys.dedup();
    if keys.is_empty(){return 0;}
    let mut n=0;
    let event=crate::nrmb_texture::trace_event();
    let mut decoded:Option<(crate::nrmb_texture::Replay,Vec<u8>,usize)>=None;
    for key in keys {
        let Some(page)=s.stream_pages.remove(&key) else{continue;};
        let source=&page.recipe.source;
        if decoded.as_ref().is_none_or(|(r,_,_)|!Arc::ptr_eq(r,&source.replay)){
            let mut bytes=vec![0u8;source.bytes];
            let mut got=None;
            for _ in 0..3{
                got=(source.replay)(&mut bytes);
                if got.is_some_and(|n|n<=bytes.len()){break;}
            }
            let Some(got)=got.filter(|&n|n<=bytes.len()) else{
                crate::host::fail(format_args!("NRMB texture source replay failed at {key:#x}"));
            };
            crate::nrmb_texture::event(8);
            decoded=Some((source.replay.clone(),bytes,got));
        }
        let (_,bytes,got)=decoded.as_ref().expect("decoded source");
        let Some(bytes)=bytes.get(page.recipe.offset..page.recipe.offset+PAGE)
            .filter(|_|page.recipe.offset+PAGE<=*got) else{
                crate::host::fail(format_args!("NRMB texture source replay incomplete at {key:#x}"));
            };
        if !page.recipe.matches(bytes){
            crate::host::fail(format_args!("NRMB texture source replay changed at {key:#x}"));
        }
        invalidate_stream_owner(s,page.serial);
        crate::nrmb_ram::restore(page.token,&page.views,0,bytes.as_ptr());
        for v in &page.views{s.stream_aliases.remove(v);}
        s.stream_physical.remove(&page.generation);
        mark_hot(s,PhysicalKey{generation:page.generation,offset:0});
        crate::nrmb_texture::restored();
        crate::nrmb_texture::publication(reason as usize,1);
        crate::nrmb_texture::restore_evidence(evidence,event,reason as usize,key,page.generation,page.serial,page.recipe.offset);
        n+=1;
    }
    n
}
fn restore_stream_range(s:&mut State,at:usize,len:usize,reason:Publication)->usize{
    restore_stream_range_evidenced(s,at,len,reason,RestoreEvidence::new(RestoreOrigin::Other,at as u64,len as u64))
}
fn restore_stream_range_evidenced(s:&mut State,at:usize,len:usize,reason:Publication,evidence:RestoreEvidence)->usize{
    if len==0 || s.stream_aliases.is_empty(){return 0;}
    let keys=s.stream_aliases.range(at/PAGE*PAGE..at.saturating_add(len))
        .map(|(_, &key)|key).collect();
    restore_stream_evidenced(s,keys,reason,evidence)
}
fn restore_stream_physical(s:&mut State,generation:u64,offset:u64,len:usize,reason:Publication){
    let mut evidence=RestoreEvidence::new(RestoreOrigin::Other,offset,len as u64);
    evidence.physical=true;
    restore_stream_physical_evidenced(s,generation,offset,len,reason,evidence)
}
fn restore_stream_physical_evidenced(s:&mut State,generation:u64,offset:u64,len:usize,reason:Publication,evidence:RestoreEvidence){
    if len!=0 && offset<PAGE as u64 {
        if let Some(&key)=s.stream_physical.get(&generation){restore_stream_evidenced(s,vec![key],reason,evidence);}
    }
}
fn invalidate_stream_owner(s:&mut State,serial:u64){
    let Some(texture)=s.stream_textures.remove(&serial) else{return;};
    let identity=(serial,texture.epoch);
    if let Some(subscribers)=s.stream_subscribers.remove(&identity){
        for subscriber in subscribers {
            if let Some(mailbox)=subscriber.upgrade(){
                mailbox.lock().unwrap_or_else(|e|e.into_inner()).insert(identity);
            }
        }
    }
}
pub(crate) fn stream_texture_identity(serial:u64)->Option<(crate::nrmb_texture::Owner,u64)>{
    if !crate::nrmb_texture::pending(){return None;}
    STATE.lock().unwrap_or_else(|e|e.into_inner()).as_ref()?
        .stream_textures.get(&serial).map(|t|(t.owner,t.epoch))
}
pub(crate) fn stream_texture_owner(serial:u64)->Option<crate::nrmb_texture::Owner>{
    stream_texture_identity(serial).map(|(owner,_)|owner)
}
// Register the invalidation receiver under the same lock as the proof.
// The descriptor queue is never locked here or during restoration.
pub(crate) fn subscribe_stream_owner(identity:crate::nrmb_texture::StreamIdentity,
    owner:crate::nrmb_texture::Owner,mailbox:&crate::nrmb_texture::OwnerMailbox)->bool{
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_mut() else{return false;};
    if s.stream_textures.get(&identity.0).map(|t|(t.owner,t.epoch))!=Some((owner,identity.1)){return false;}
    let subscribers=s.stream_subscribers.entry(identity).or_default();
    let weak=Arc::downgrade(mailbox);
    subscribers.retain(|w|w.strong_count()!=0);
    if !subscribers.iter().any(|w|w.ptr_eq(&weak)){subscribers.push(weak);}
    true
}
// Match an exact span, including the offset within its first page and
// every subsequent alias. Partial admissions or a restored/remapped page
// cannot provide a comparison. The owner is revoked on the first restore.
fn exact_stream_span(s:&State,at:usize,len:usize)->Option<StreamTexture>{
    if len==0{return None;}
    let first=at/PAGE*PAGE;
    let last=at.checked_add(len)?.checked_next_multiple_of(PAGE)?;
    let canonical=*s.stream_aliases.get(&first)?;
    let serial=s.stream_pages.get(&canonical)?.serial;
    let texture=*s.stream_textures.get(&serial)?;
    let owner=texture.owner;
    if owner.len!=len || owner.at%PAGE!=at%PAGE || owner.at/PAGE*PAGE!=canonical{return None;}
    for page in (first..last).step_by(PAGE){
        let key=*s.stream_aliases.get(&page)?;
        if canonical.checked_add(page-first)?!=key || s.stream_pages.get(&key)?.serial!=serial{return None;}
    }
    Some(texture)
}
pub(crate) fn stream_comparison(at:usize,len:usize)->Option<crate::nrmb_texture::Comparison>{
    if !crate::nrmb_texture::pending(){return None;}
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    exact_stream_span(state.as_ref()?,at,len).map(|t|t.comparison)
}
// Metadata queries must not publish the source bytes.
pub(crate) fn stream_logical_spans(at:usize,len:usize)->Vec<(usize,usize)>{
    if len==0 || !crate::nrmb_texture::pending() || !possibly_resident(at,len){return Vec::new();}
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_ref() else{return Vec::new();};
    let end=at.saturating_add(len);
    s.stream_aliases.range(at/PAGE*PAGE..end)
        .map(|(&page,_)|(at.max(page),end.min(page.saturating_add(PAGE)))).collect()
}
struct StreamCandidate {
    at:usize,token:usize,generation:u64,views:Vec<usize>,hidden:usize,
    recipe:crate::nrmb_texture::Recipe,
}
// Upload-ahead fence has completed and the complete guest texture digest
// was taken from the very bytes detiled for that upload. Only complete
// pages whose original DirectStorage recipe reproduces ALL bytes can
// be freed. Revalidate physical aliases and active access leases under
// the existing GUARDS -> STATE lock ordering.
pub(crate) fn admit_stream_texture(serial:u64,owner:crate::nrmb_texture::Owner,hash:blake3::Hash,
    comparison:crate::nrmb_texture::Comparison)->bool{
    let (at,len)=(owner.at,owner.len);
    if !crate::nrmb_texture::candidate(at,len){return false;}
    crate::nrmb_texture::event(2);
    let ok=(||->Option<bool>{
        let end=at.checked_add(len)?;
        let first=at/PAGE*PAGE;
        let last=end.checked_next_multiple_of(PAGE)?;
        let count=(last-first)/PAGE;
        if count==0 || count>crate::nrmb_ram::release_room(){return None;}
        let _mapping=crate::watch::nrmb_backing_change_now()?;
        let mut candidates=Vec::with_capacity(count);
        let mut seen=BTreeSet::new();
        for page in (first..last).step_by(PAGE){
            let (run,views)=crate::inplace::physical_page(page)?;
            if run.committed || run.offset!=0 || run.bytes!=PAGE as u64
                || !seen.insert(run.generation) || views.is_empty()
                || views.len()>crate::watch::MANY_VIEWS || !views.contains(&page)
                || !crate::nrmb_ram::stream_managed(run.section) || crate::nrmb_ram::handle(run.section).is_none(){
                return None;
            }
            let recipe=crate::nrmb_texture::recipe(run.section)?;
            let hidden=crate::inplace::beside(page,PAGE)?;
            candidates.push(StreamCandidate{at:page,token:run.section,generation:run.generation,views,hidden,recipe});
        }
        for c in &candidates {crate::watch::writes(c.at,c.at+PAGE,true)?;}
        let guards:Vec<_>=candidates.iter().map(|c|(c.at,c.views.as_slice())).collect();
        Some(crate::watch::demand_guard_pages(&guards,||{
            let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
            let s=state.get_or_insert_with(State::default);
            let armed:Vec<_>=candidates.iter().map(|c|Armed::new(&c.views)).collect();
            let now=crate::frame::current() as u64;
            if candidates.len()>crate::nrmb_ram::release_room(){return false;}
            let mut digest=blake3::Hasher::new();
            for (c,arm) in candidates.iter().zip(&armed){
                let key=PhysicalKey{generation:c.generation,offset:0};
                if arm.busy() || active(s,PageIdentity::Physical(key),&c.views)
                    || s.physical.contains_key(&key) || s.stream_physical.contains_key(&c.generation)
                    || s.hot.get(&key).is_some_and(|&f|now.saturating_sub(f)<120)
                    || c.views.iter().any(|v|s.aliases.contains_key(v)||s.stream_aliases.contains_key(v)){
                    return false;
                }
                for &v in &c.views{
                    let mut info:mem::MEMORY_BASIC_INFORMATION=unsafe{std::mem::zeroed()};
                    if unsafe{mem::VirtualQuery(v as *const _,&mut info,std::mem::size_of_val(&info))}==0
                        || info.State!=mem::MEM_COMMIT || info.Type!=mem::MEM_MAPPED
                        || info.Protect!=mem::PAGE_READONLY || info.AllocationBase as usize!=v
                        || info.BaseAddress as usize!=v || info.RegionSize!=PAGE{return false;}
                }
                let bytes=unsafe{std::slice::from_raw_parts(c.hidden as *const u8,PAGE)};
                if !c.recipe.matches(bytes){return false;}
                let lo=at.max(c.at)-c.at;
                let hi=end.min(c.at+PAGE)-c.at;
                digest.update(&bytes[lo..hi]);
            }
            if digest.finalize()!=hash{return false;}
            // Already released pages retain an exact replay owner even
            // if a subsequent OS unmap fails. A partial admission never
            // establishes the texture-wide fast path.
            for (c,arm) in candidates.iter().zip(armed){
                let mut protected=Vec::new();
                for &v in &c.views {
                    let mut old=0;
                    let changed=unsafe{mem::VirtualProtect(v as *const _,PAGE,mem::PAGE_NOACCESS,&mut old)}!=0;
                    if !changed || old!=mem::PAGE_READONLY{
                        if changed{protected.push((v,old));}
                        for (v,p) in protected{
                            if unsafe{mem::VirtualProtect(v as *const _,PAGE,p,&mut old)}==0{
                                crate::host::fail(format_args!("NRMB texture guard rollback failed"));
                            }
                        }
                        return false;
                    }
                    protected.push((v,mem::PAGE_READONLY));
                }
                if crate::inplace::release_ram_page(c.generation,c.at,&c.views,c.hidden)!=Some(c.token){
                    for (v,p) in protected{
                        let mut old=0;
                        if unsafe{mem::VirtualProtect(v as *const _,PAGE,p,&mut old)}==0{
                            crate::host::fail(format_args!("NRMB texture release rollback failed"));
                        }
                    }
                    return false;
                }
                for &v in &c.views{s.stream_aliases.insert(v,c.at);}
                s.stream_physical.insert(c.generation,c.at);
                s.stream_pages.insert(c.at,StreamPage{token:c.token,generation:c.generation,
                    views:c.views.clone(),serial,recipe:c.recipe.clone(),_armed:arm});
                crate::nrmb_texture::released();
            }
            invalidate_stream_owner(s,serial);
            s.stream_epoch=s.stream_epoch.checked_add(1).expect("stream owner generation exhausted");
            s.stream_textures.insert(serial,StreamTexture{owner,epoch:s.stream_epoch,comparison});
            if owner.first!=0{crate::nrmb_texture::event(14);}
            crate::nrmb_texture::event(9);
            true
        }))
    })().unwrap_or(false);
    if !ok{crate::nrmb_texture::event(3);}
    ok
}

fn resolve_locked(s:&mut State,at:usize,len:usize,except:Option<u64>)->usize {
    restore_stream_range(s,at,len,Publication::Mapping);
    let keys=virtual_keys(s,at,len,except);
    materialize(s,keys,Publication::Mapping)
}

fn resolve_range_as(at:usize,len:usize,reason:Publication) {
    if !might_need(at,len) { return; }
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(s)=state.as_mut() {
        restore_stream_range(s,at,len,reason);
        let keys=virtual_keys(s,at,len,None);
        STATS[3].fetch_add(materialize(s,keys,reason) as u64,Ordering::Relaxed);
    }
}
pub(crate) fn resolve_range(at:usize,len:usize) { resolve_range_as(at,len,Publication::Range); }

/// Gather the union of publication requests before preparation performs
/// any CPU memory accesses. The same alias must not trigger multiple
/// submissions. Unknown callbacks still conservatively drain all pages.
#[derive(Default)]
pub(crate) struct Preflight {
    requests:Vec<(Option<u64>,usize,usize)>,
    all:Option<Publication>,
    capture_cpu_uses:bool,
    cpu_uses:Vec<(usize,usize)>,
    native_targets:BTreeMap<u64,Arc<Shadow>>,
    #[cfg(feature="diagnostics")]
    foreign_writes:Vec<(Option<u64>,usize,usize)>,
}
fn native_handoff_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    nrmb_on() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_NATIVE_HANDOFF").is_some_and(|v|v=="1"))
}
static NATIVE_TRANSFER_STATS:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
pub(crate) fn native_transfer_audit()->[u64;8] {
    NATIVE_TRANSFER_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
struct NativeTransfer {
    primary:usize,
    at:usize,
    source:PageOwner,
    source_offset:u64,
    target:Arc<Shadow>,
    target_offset:u64,
    mirror:usize,
}
fn merge_native_target(targets:&mut BTreeMap<usize,Option<(u64,usize)>>,primary:usize,target:Option<(u64,usize)>) {
    targets.entry(primary).and_modify(|prior|if *prior!=target {*prior=None;}).or_insert(target);
}

fn joined_requests(mut requests:Vec<(Option<u64>,usize,usize)>)->Vec<(Option<u64>,usize,usize)> {
    requests.sort_unstable();
    let mut out:Vec<(Option<u64>,usize,usize)>=Vec::new();
    for (id,a,b) in requests {
        if let Some(last)=out.last_mut() && last.0==id && a<=last.2 {
            last.2=last.2.max(b);
        } else { out.push((id,a,b)); }
    }
    out
}
impl Preflight {
    pub(crate) fn for_submission()->Self {
        Self{capture_cpu_uses:crate::nrmb_placement::on(),..Self::default()}
    }
    fn request(&mut self,id:Option<u64>,at:usize,len:usize)->bool {
        if self.all.is_some() || len==0 || !might_need(at,len) { return false; }
        let end=at.saturating_add(len);
        // Merge consecutive touching requests only for the same owner.
        if let Some(last)=self.requests.last_mut() && last.0==id && at<=last.2 && last.1<=end {
            last.1=last.1.min(at);
            last.2=last.2.max(end);
        } else { self.requests.push((id,at,end)); }
        true
    }
    pub(crate) fn range(&mut self,at:usize,len:usize) {
        if self.capture_cpu_uses && len!=0 { self.cpu_uses.push((at,at.saturating_add(len))); }
        self.request(None,at,len);
    }
    pub(crate) fn foreign(&mut self,id:u64,at:usize,len:usize) { self.request(Some(id),at,len); }
    pub(crate) fn foreign_write(&mut self,id:u64,at:usize,len:usize) {
        if self.request(Some(id),at,len) {
            #[cfg(feature="diagnostics")]
            self.foreign_writes.push((Some(id),at,at.saturating_add(len)));
        }
    }
    // Only the first preflight, before refresh and submission recording,
    // supplies concrete native target identities. ID-only callers retain
    // the conservative publication path.
    pub(crate) fn foreign_shadow(&mut self,shadow:&Arc<Shadow>,at:usize,len:usize,write:bool) {
        if write {self.foreign_write(shadow.id(),at,len);}
        else {self.foreign(shadow.id(),at,len);}
        if native_handoff_on() && pending() && might_need(at,len) {
            self.native_targets.entry(shadow.id()).or_insert_with(||shadow.clone());
        }
    }

    pub(crate) fn opaque(&mut self) { if self.all.is_none() { self.all=Some(Publication::Opaque); } }
    pub(crate) fn texture(&mut self) { if self.all.is_none() { self.all=Some(Publication::Texture); } }
    fn finish_as(self,reason:Publication) {
        if self.requests.is_empty() && self.all.is_none() { return; }
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(s)=state.as_mut() else { return; };
        let reason=self.all.unwrap_or(reason);
        if self.all.is_some(){
            restore_stream_range(s,0,usize::MAX,reason);
        }else{
            let mut stream=Vec::new();
            for &(_,a,b) in &self.requests{
                stream.extend(s.stream_aliases.range(a/PAGE*PAGE..b).map(|(_, &key)|key));
            }
            restore_stream(s,stream,reason);
        }
        let mut causes:BTreeMap<usize,bool>=BTreeMap::new();
        #[cfg(feature="diagnostics")]
        let writers=joined_requests(self.foreign_writes);
        #[cfg(feature="diagnostics")]
        let mut routes=BTreeSet::new();
        let keys=if self.all.is_some() {
            if matches!(reason,Publication::Opaque) && !s.pages.is_empty() {
                OPAQUE_DRAIN.fetch_add(1,Ordering::Relaxed);
            }
            s.pages.keys().copied().collect()
        } else {
            let mut keys=Vec::new();
            for (id,a,b) in joined_requests(self.requests) {
                for (&alias,&primary) in s.aliases.range(a/PAGE*PAGE..b) {
                    if id.is_none_or(|id|alias!=primary || s.pages[&primary].owner().id()!=id) {
                        keys.push(primary);
                        if matches!(reason,Publication::Preflight) {
                            // Explicit CPU span takes precedence over a
                            // foreign GPU backing if both require publication.
                            let v=causes.entry(primary).or_default();
                            *v |= id.is_none();
                            #[cfg(feature="diagnostics")]
                            if let Some(target)=id {
                                let i=writers.partition_point(|&(owner,_,end)|
                                    owner<Some(target) || owner==Some(target) && end<=alias);
                                let write=writers.get(i).is_some_and(|&(owner,start,_)|
                                    owner==Some(target) && start<alias.saturating_add(PAGE));
                                routes.insert((s.pages[&primary].owner().id(),target,alias!=primary,write,primary));
                            }
                        }
                    }
                }
            }
            #[cfg(feature="diagnostics")]
            if !causes.is_empty() {
                let mut all=HOME_PREFLIGHT.lock().unwrap_or_else(|e|e.into_inner());
                for (&key,&ram) in &causes {
                    let id=s.pages[&key].owner().id();
                    if all.len()<4096 || all.contains_key(&id) { all.entry(id).or_default()[usize::from(!ram)]+=1; }
                }
            }
            keys.sort_unstable();
            keys.dedup();
            keys
        };
        #[cfg(feature="diagnostics")]
        if !routes.is_empty() {
            let mut census=HOME_FOREIGN.lock().unwrap_or_else(|e|e.into_inner());
            for (src,dst,alias,write,primary) in routes {
                if causes.get(&primary)!=Some(&false) { continue; }
                let key=(src,dst,alias,write);
                if census.len()<4096 || census.contains_key(&key) {
                    *census.entry(key).or_default()+=1;
                }
            }
        }
        STATS[3].fetch_add(materialize_classified(s,keys,reason,&causes) as u64,Ordering::Relaxed);
    }
    pub(crate) fn finish_native(mut self,earlier:impl FnOnce()->Vec<(usize,usize)>)->crate::nrmb_placement::CpuUses {
        if native_handoff_on() && self.all.is_none() && !self.native_targets.is_empty()
            && !self.requests.is_empty() && pending() {
            self.requests=joined_requests(std::mem::take(&mut self.requests));
            // Avoid taking the flight lock while STATE is held.
            // Every previous eager writer, including aliases, is excluded.
            let earlier=earlier();
            self.handoff(&earlier);
        }
        self.finish()
    }

    fn handoff(&self,earlier:&[(usize,usize)]) {
        let Some(_mapping)=crate::watch::title_memory_reading_now() else {
            NATIVE_TRANSFER_STATS[5].fetch_add(1,Ordering::Relaxed);
            return;
        };
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(s)=state.as_mut() else {return;};
        if s.resident_engine.is_none() {return;}
        // One and only one native consumer coordinate for each physical
        // page across the WHOLE submission. Include original-home accesses,
        // not just foreign ones. An explicit RAM access or disagreement
        // between consumers is a hard fallback, never an ordering guess.
        let mut targets:BTreeMap<usize,Option<(u64,usize)>>=BTreeMap::new();
        for &(id,a,b) in &self.requests {
            for (&alias,&primary) in s.aliases.range(a/PAGE*PAGE..b) {
                merge_native_target(&mut targets,primary,id.map(|id|(id,alias)));
            }
        }
        let mut transfers=Vec::new();
        let mut sources=BTreeSet::new();
        let mut destinations=BTreeSet::new();
        let mut tiles=BTreeSet::new();
        for (primary,target) in targets {
            let Some(p)=s.pages.get(&primary) else {continue;};
            let Some((id,at))=target else {
                NATIVE_TRANSFER_STATS[4].fetch_add(1,Ordering::Relaxed);
                continue;
            };
            if p.owner().id()==id && primary==at {continue;}
            // A read lease has current guest bytes; ordinary publication
            // restores guards without a copy or wait. Do not invent a
            // GPU producer handoff for a resource only read by shaders.
            if p.read_only {continue;}
            // The old baseline's stable pointer belongs to the source
            // allocation. Do not orphan a decommitted baseline by moving
            // authority to a different owner. Publish in the rare case a
            // previously unindexed foreign binding now needs this page.
            if p.baseline_discarded {
                SPARSE_BASELINE_POLICY[3].fetch_add(1,Ordering::Relaxed);
                continue;
            }
            NATIVE_TRANSFER_STATS[0].fetch_add(1,Ordering::Relaxed);
            if transfers.len()>=BATCH_PAGES {NATIVE_TRANSFER_STATS[6].fetch_add(1,Ordering::Relaxed);continue;}
            let Some(dst)=self.native_targets.get(&id) else {continue;};
            let Some(home)=p.home() else {continue;};
            let PageIdentity::Physical(key)=p.identity else {continue;};
            // Different native buffers may represent the very same guest
            // VA. Exact physical identity, a unique consumer coordinate
            // and distinct native resources (checked below) suffice.
            // Keep the old cross-VA-only rule when the new lane is off.
            if p.home().is_none() || p.fence()==0
                || (!native_producers_on() && (primary==at || p.views.len()<2))
                || p.released_section.is_some() || p.release_candidate.is_some()
                || p._armed.as_ref().is_none_or(Armed::busy) || active(s,p.identity,&p.views)
                || p.views.iter().any(|&v|earlier.iter().any(|&(a,b)|a<v+PAGE&&v<b))
            {NATIVE_TRANSFER_STATS[5].fetch_add(1,Ordering::Relaxed);continue;}
            let Some(run)=crate::inplace::physical_run(at,PAGE) else {continue;};
            if run.committed || (run.generation,run.offset)!=(key.generation,key.offset)
                || !p.views.contains(&at) {continue;}
            let Some(lo)=at.checked_sub(dst.span().0 as usize) else {continue;};
            if !lo.is_multiple_of(PAGE) {continue;}
            // No outstanding CPU upload and no logical alias Shadow:
            // this is a real distinct local native buffer, and the full
            // page is within its actual logical extent.
            let Some(mirror)=dst.demand_mirror(lo,lo+PAGE,u64::MAX) else {continue;};
            let src_raw=home.buffer().as_raw() as usize;
            let dst_raw=dst.buffer.as_raw() as usize;
            if src_raw==dst_raw || sources.contains(&dst_raw) || destinations.contains(&src_raw) {
                NATIVE_TRANSFER_STATS[6].fetch_add(1,Ordering::Relaxed);continue;
            }
            let offset=lo as u64;
            if !home.can_rebind(&dst.buffer,offset) {continue;}
            let tile=crate::nrmb_tiles::tile_key(&dst.buffer,offset);
            if tile.is_some_and(|t|tiles.contains(&t)) {continue;}
            // A GPU-only handoff does not update either RAM mirror. Invalidate
            // their CPU version stamps without blocking under STATE; the
            // existing journal/refresh path remains correct after publication.
            if !p.owner().try_invalidate_nrmb_baseline(primary,PAGE)
                || !dst.try_invalidate_nrmb_baseline(at,PAGE) {
                NATIVE_TRANSFER_STATS[5].fetch_add(1,Ordering::Relaxed);continue;
            }
            if let Some(tile)=tile {tiles.insert(tile);}
            sources.insert(src_raw);
            destinations.insert(dst_raw);
            transfers.push(NativeTransfer{primary,at,target:dst.clone(),mirror,
                source:p.owner().clone(),source_offset:home.offset,target_offset:offset});
        }
        if transfers.is_empty() {return;}
        // The direct queue already orders all resident producers. With
        // the native lane enabled, queue the transfer without a CPU wait.
        // Its COM lease survives until the engine fence. If admission
        // fails before enqueue, ordinary publication still owns the page.
        // Fail-stop after a native queue error.
        // Invalidate both resource identities before the transfer.
        // Tickets cover the exact backing, not merely the guest address.
        for t in &transfers {
            if let Some(home)=s.pages[&t.primary].home() {home.revoke_projection();}
            t.source.invalidate_nrmb_read();
            t.target.invalidate_nrmb_read();
        }
        match s.resident_engine.as_mut().expect("native resident engine").transfer_batch(&transfers) {
            Ok(true)=>{},
            Ok(false)=>return,
            Err(e)=>crate::host::fail(format_args!("NRMB native handoff failed: {e}")),
        }
        NATIVE_TRANSFER_STATS[1].fetch_add(1,Ordering::Relaxed);
        NATIVE_TRANSFER_STATS[2].fetch_add(transfers.len() as u64,Ordering::Relaxed);
        NATIVE_TRANSFER_STATS[3].fetch_add(transfers.len() as u64*PAGE as u64,Ordering::Relaxed);
        for t in transfers {
            if t.primary==t.at {ASYNC_HANDOFF[3].fetch_add(1,Ordering::Relaxed);}
            let mut page=s.pages.remove(&t.primary).expect("native transfer source page");
            let old=page.home().expect("native transfer home");
            let new=old.rebind(&t.target.buffer,t.target.native_storage().cloned(),t.target_offset,
                Some(crate::nrmb_home::CompatibilityBinding::new(&t.target,t.target_offset)));
            page.source=Source::Resident(new);
            page.allocation=PageOwner::new(&t.target,true);
            page.mirror=t.mirror;
            page.handoff_seen=true;
            let PageIdentity::Physical(key)=page.identity else {unreachable!()};
            assert_eq!(s.physical.insert(key,t.at),Some(t.primary));
            for &v in &page.views {assert_eq!(s.aliases.insert(v,t.at),Some(t.primary));}
            assert!(s.pages.insert(t.at,page).is_none());
        }
        // No PENDING change, no RAM publication, no protection change.
        // Subsequent preflight/refresh checks recognize the new primary.
        // Actual CPU access still materializes via the new native owner.
    }

    pub(crate) fn finish(mut self)->crate::nrmb_placement::CpuUses {
        let cpu=crate::nrmb_placement::CpuUses::new(std::mem::take(&mut self.cpu_uses));
        self.finish_as(Publication::Preflight);
        cpu
    }
}

pub(crate) fn resolve_landing(ranges:impl Iterator<Item=(usize,usize)>) {
    if !pending() { return; }
    let mut plan=Preflight::default();
    for (at,len) in ranges { plan.range(at,len); }
    plan.finish_as(Publication::Landing);
}
pub(crate) fn resolve_submit_fallback() { resolve_range_as(0,usize::MAX,Publication::Fallback); }

// An eager producer is a compatibility boundary only for the bytes it
// may modify, not every allocation in the guest. The caller collects
// the declared write ranges and explicit CPU publications. Opaque
// operations keep the original full drain.
fn scoped_fallback_keys(aliases:&BTreeMap<usize,usize>,ranges:&[(usize,usize)])->Vec<usize> {
    let requests=joined_requests(ranges.iter().filter(|&&(a,b)|a<b)
        .map(|&(a,b)|(None,a,b)).collect());
    let mut keys=Vec::new();
    for (_,a,b) in requests {
        keys.extend(aliases.range(a/PAGE*PAGE..b).map(|(_,&primary)|primary));
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}
pub(crate) fn resolve_submit_ranges(ranges:&[(usize,usize)]) {
    if !pending() || ranges.is_empty() { return; }
    // A precise, cheap presence filter is only an optimization: never
    // use an unproved range to discard a live alias under STATE.
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_mut() else { return; };
    let stream=scoped_fallback_keys(&s.stream_aliases,ranges);
    restore_stream(s,stream,Publication::Fallback);
    let keys=scoped_fallback_keys(&s.aliases,ranges);
    crate::nrmb_home::note_scoped_fallback(keys.len(),s.pages.len().saturating_sub(keys.len()));
    STATS[3].fetch_add(materialize(s,keys,Publication::Fallback) as u64,Ordering::Relaxed);
}

/// Known kernel reads/copies are leased for the whole call, not merely
/// checked before it. Admission tests these ranges under the same mutex,
/// so a page cannot become inaccessible in the middle of a kernel read.
const STRIPES:usize=4096;
const SHIFT:usize=20;
// Second, finer presence filter. Hash collisions cause extra work, never
// suppress a protected page. Keep the existing stripe lease handshake.
const EXACT_STRIPES:usize=65536;
static PAGE_ARMS:[AtomicU64;EXACT_STRIPES]=[const{AtomicU64::new(0)};EXACT_STRIPES];
static EXACT_REJECTED:AtomicU64=AtomicU64::new(0);
fn exact_presence_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VUM_EXACT_PRESENCE").is_none_or(|v|v!="0"))
}
fn page_stripe(page:usize)->usize { (page^(page>>16))%EXACT_STRIPES }
static ACTIVE_STRIPES:[AtomicU64;STRIPES]=[const{AtomicU64::new(0)};STRIPES];
static ARM_STRIPES:[AtomicU64;STRIPES]=[const{AtomicU64::new(0)};STRIPES];
static BIG_ACTIVE:AtomicU64=AtomicU64::new(0);
static ARM_COUNT:AtomicU64=AtomicU64::new(0);
fn stripe(at:usize)->usize { (at>>SHIFT)%STRIPES }
fn stripe_bounds(at:usize,len:usize)->(usize,usize) {
    (at>>SHIFT, at.saturating_add(len.saturating_sub(1))>>SHIFT)
}
struct StripeLease { first:usize,last:usize,big:bool }
impl StripeLease {
    fn new(at:usize,len:usize)->Self {
        let (first,last)=stripe_bounds(at,len);
        let big=last-first>=32;
        if big { BIG_ACTIVE.fetch_add(1,Ordering::SeqCst); }
        else { for n in first..=last { ACTIVE_STRIPES[n%STRIPES].fetch_add(1,Ordering::SeqCst); } }
        Self{first,last,big}
    }
}
impl Drop for StripeLease {
    fn drop(&mut self) {
        if self.big { BIG_ACTIVE.fetch_sub(1,Ordering::SeqCst); }
        else { for n in self.first..=self.last { ACTIVE_STRIPES[n%STRIPES].fetch_sub(1,Ordering::SeqCst); } }
    }
}
struct Armed { stripes:Vec<usize>,pages:Vec<usize> }
impl Armed {
    fn new(views:&[usize])->Self {
        let mut stripes:Vec<_>=views.iter().map(|&v|stripe(v)).collect();
        stripes.sort_unstable();stripes.dedup();
        let mut pages=if exact_presence_on() { views.iter().map(|&v|page_stripe(v/PAGE)).collect::<Vec<_>>() } else { Vec::new() };
        pages.sort_unstable();pages.dedup();
        // Fine presence is advertised BEFORE coarse presence and before
        // admission checks active leases or changes page protection.
        for &n in &pages { PAGE_ARMS[n].fetch_add(1,Ordering::SeqCst); }
        ARM_COUNT.fetch_add(1,Ordering::SeqCst);
        for &n in &stripes { ARM_STRIPES[n].fetch_add(1,Ordering::SeqCst); }
        Self{stripes,pages}
    }
    fn busy(&self)->bool {
        BIG_ACTIVE.load(Ordering::SeqCst)!=0 ||
            self.stripes.iter().any(|&n|ACTIVE_STRIPES[n].load(Ordering::SeqCst)!=0)
    }
}
impl Drop for Armed {
    fn drop(&mut self) {
        for &n in &self.stripes { ARM_STRIPES[n].fetch_sub(1,Ordering::SeqCst); }
        ARM_COUNT.fetch_sub(1,Ordering::SeqCst);
        // Page is already restored before its Armed owner is released.
        for &n in &self.pages { PAGE_ARMS[n].fetch_sub(1,Ordering::SeqCst); }
    }
}
fn possibly_resident(at:usize,len:usize)->bool {
    if len==0 { return false; }
    let (a,b)=stripe_bounds(at,len);
    if b-a>=32 { return ARM_COUNT.load(Ordering::SeqCst)!=0; }
    if !(a..=b).any(|n|ARM_STRIPES[n%STRIPES].load(Ordering::SeqCst)!=0) { return false; }
    if exact_presence_on() {
        let first=at/PAGE;
        let last=at.saturating_add(len.saturating_sub(1))/PAGE;
        if last-first<16 && !(first..=last).any(|p|PAGE_ARMS[page_stripe(p)].load(Ordering::SeqCst)!=0) {
            EXACT_REJECTED.fetch_add(1,Ordering::Relaxed);
            return false;
        }
    }
    true
}
fn might_need(at:usize,len:usize)->bool {
    if resident_on() { possibly_resident(at,len) } else { pending() && len!=0 }
}

pub struct CpuAccess(u64,Option<StripeLease>);
impl Drop for CpuAccess {
    fn drop(&mut self) {
        if self.0 != 0 {
            if let Some(s)=STATE.lock().unwrap_or_else(|e|e.into_inner()).as_mut() {
                s.active.remove(&self.0);
            }
        }
    }
}
pub(crate) fn cpu_access(at:usize,len:usize)->CpuAccess {
    cpu_access_origin(at,len,RestoreOrigin::UnknownCpu,0)
}
pub(crate) fn cpu_access_origin(at:usize,len:usize,origin:RestoreOrigin,mode:u64)->CpuAccess{
    let mut evidence=RestoreEvidence::new(origin,at as u64,len as u64);
    evidence.mode=mode;
    cpu_access_as(at,len,Publication::Cpu,evidence)
}
fn cpu_access_as(at:usize,len:usize,reason:Publication,evidence:RestoreEvidence)->CpuAccess {
    if len==0 { return CpuAccess(0,None); }
    if resident_on() {
        let lease=StripeLease::new(at,len);
        if possibly_resident(at,len) {
            let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
            if let Some(s)=state.as_mut() {
                restore_stream_range_evidenced(s,at,len,reason,evidence);
                let keys=virtual_keys(s,at,len,None);
                STATS[3].fetch_add(materialize(s,keys,reason) as u64,Ordering::Relaxed);
            }
        }
        return CpuAccess(0,Some(lease));
    }
    if !physical_on() && ALLOC_BYTES.load(Ordering::Acquire)==0 { return CpuAccess(0,None); }
    let end=at.saturating_add(len);
    let mapped=physical_on() && crate::inplace::has_title_view(at,len);
    if !mapped && ALLOC_BYTES.load(Ordering::Acquire)==0 { return CpuAccess(0,None); }
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let s=state.get_or_insert_with(State::default);
    if !mapped && !s.allocations.range(..end).next_back().is_some_and(|(&base,a)|base.saturating_add(a.bytes)>at) {
        return CpuAccess(0,None);
    }
    let keys=virtual_keys(s,at,len,None);
    STATS[3].fetch_add(materialize(s,keys,Publication::Cpu) as u64,Ordering::Relaxed);
    let id=NEXT_ACCESS.fetch_add(1,Ordering::Relaxed);
    s.active.insert(id,AccessRange::Virtual(at,end));
    CpuAccess(id,None)
}

pub(crate) fn landing_cpu_access(at:usize,len:usize)->CpuAccess {
    cpu_access_as(at,len,Publication::Landing,RestoreEvidence::new(RestoreOrigin::LandingAccess,at as u64,len as u64))
}
// Acquire every access lease before resolving the complete landing
// batch, preserving the existing one-readback-per-batch behavior.
// The sparse path is resident-only. No STATE lock is held when the
// returned leases are later dropped.
pub(crate) fn landing_cpu_accesses(ranges:&[(usize,usize)])->Vec<CpuAccess> {
    let mut spans:Vec<_>=ranges.iter().filter(|&&(_,len)|len!=0)
        .map(|&(at,len)|(at,at.saturating_add(len))).collect();
    spans.sort_unstable();
    let mut joined:Vec<(usize,usize)>=Vec::new();
    for (a,b) in spans {
        if let Some(last)=joined.last_mut() && a<=last.1 {last.1=last.1.max(b);}
        else {joined.push((a,b));}
    }
    let leases:Vec<_>=joined.iter().map(|&(a,b)|CpuAccess(0,Some(StripeLease::new(a,b-a)))).collect();
    resolve_landing(joined.iter().map(|&(a,b)|(a,b-a)));
    leases
}
pub(crate) fn resident_cpu_access(at:usize,len:usize)->CpuAccess {
    if resident_on() {
        let reason=if nrmb_on() {Publication::InternalRefresh} else {Publication::Cpu};
        cpu_access_as(at,len,reason,RestoreEvidence::new(RestoreOrigin::Other,at as u64,len as u64))
    } else { CpuAccess(0,None) }
}

/// DirectStorage uses its own writable section view, not a guest alias.
/// Lease by physical identity, including pages that have no guest view.
pub fn physical_access(section:usize,offset:u64,len:usize)->CpuAccess {
    physical_access_origin(section,offset,len,RestoreOrigin::UnknownCpu)
}
pub fn physical_access_origin(section:usize,offset:u64,len:usize,origin:RestoreOrigin)->CpuAccess {
    if !physical_on() || len==0 { return CpuAccess(0,None); }
    let Some(generation)=crate::inplace::section_generation(section) else { return CpuAccess(0,None); };
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let s=state.get_or_insert_with(State::default);
    let mut evidence=RestoreEvidence::new(origin,offset,len as u64);
    evidence.physical=true;
    restore_stream_physical_evidenced(s,generation,offset,len,Publication::Cpu,evidence);
    let keys=physical_keys(s,generation,offset,len as u64);
    STATS[3].fetch_add(materialize(s,keys,Publication::Cpu) as u64,Ordering::Relaxed);
    let id=NEXT_ACCESS.fetch_add(1,Ordering::Relaxed);
    s.active.insert(id,AccessRange::Physical(generation,offset,offset.saturating_add(len as u64)));
    CpuAccess(id,None)
}

/// Called before MapViewOfFile3: a new unprotected alias must not expose
/// stale RAM. The mapping writer excludes new demand admissions.
pub fn before_physical_map(section:usize,offset:u64,len:usize) {
    if !pending() || !physical_on() { return; }
    let Some(generation)=crate::inplace::section_generation(section) else { return; };
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(s)=state.as_mut() {
        restore_stream_physical(s,generation,offset,len,Publication::Mapping);
        let keys=physical_keys(s,generation,offset,len as u64);
        PHYSICAL_STATS[4].fetch_add(materialize(s,keys,Publication::Mapping) as u64,Ordering::Relaxed);
    }
}

pub(crate) fn section_gone(section:usize) {
    if pending() && physical_on(){before_physical_map(section,0,usize::MAX);}
    crate::nrmb_texture::forget(section);
}
pub(crate) fn resolve_all() { resolve_range_as(0,usize::MAX,Publication::All); }
pub(crate) fn resolve_mapping(at:usize,len:usize) {
    if len==0 { resolve_range_as(0,usize::MAX,Publication::Mapping); }
    else { resolve_range_as(at,len,Publication::Mapping); }
}
pub(crate) fn resolve_foreign(id:u64,at:usize,len:usize) {
    if !might_need(at,len) { return; }
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(s)=state.as_mut() {
        restore_stream_range(s,at,len,Publication::Foreign);
        let mut keys:Vec<_>=s.aliases.range(at/PAGE*PAGE..at.saturating_add(len)).filter_map(|(&a,&primary)| {
            (a!=primary || s.pages[&primary].owner().id()!=id).then_some(primary)
        }).collect();
        keys.sort_unstable(); keys.dedup();
        STATS[3].fetch_add(materialize(s,keys,Publication::Foreign) as u64,Ordering::Relaxed);
    }
}

pub(crate) fn fault(at:usize,write:bool,ip:u64,exception:u64)->bool {
    if !enabled() { return false; }
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_mut() else { return false; };
    let mut evidence=RestoreEvidence::new(if write{RestoreOrigin::FaultWrite}else{RestoreOrigin::FaultRead},at as u64,1);
    evidence.ip=ip;evidence.exception=exception;evidence.mode=u64::from(write);
    if restore_stream_range_evidenced(s,at,1,Publication::Cpu,evidence)!=0{return true;}
    let keys=virtual_keys(s,at,1,None);
    #[cfg(feature="diagnostics")]
    if !keys.is_empty() {
        let mut all=HOME_FAULTS.lock().unwrap_or_else(|e|e.into_inner());
        for key in &keys {
            let id=s.pages[key].owner().id();
            if all.len()<4096 || all.contains_key(&id) { *all.entry(id).or_default()+=1; }
        }
    }
    if materialize(s,keys,Publication::Cpu)!=0 {
        STATS[2].fetch_add(1,Ordering::Relaxed);
        return true;
    }
    // A second fault can have been delivered before another thread
    // finished publication. For a write to a restored read-only page,
    // let the normal write-guard handler open it instead.
    let dedicated=owner(s,at,1).is_some();
    drop(state);
    if !dedicated && (!physical_on() || !crate::inplace::has_title_view(at,1)) { return false; }
    let mut info:mem::MEMORY_BASIC_INFORMATION=unsafe { std::mem::zeroed() };
    let n=unsafe { mem::VirtualQuery(at as *const _,&mut info,std::mem::size_of_val(&info)) };
    n!=0 && info.State==mem::MEM_COMMIT && (info.Protect==mem::PAGE_READWRITE || !write && info.Protect==mem::PAGE_READONLY)
}

fn gaps(from:usize,to:usize,owned:impl Iterator<Item=usize>)->Vec<(usize,usize)> {
    let mut at=from;
    let mut out=Vec::new();
    for page in owned {
        if page>at { out.push((at,page.min(to))); }
        at=at.max(page.saturating_add(PAGE));
    }
    if at<to { out.push((at,to)); }
    out
}
/// A protected primary page has a live device-local producer. An alias
/// is deliberately returned without a native source: a GPU address in
/// another backing is not proof of the same version. The planner uses
/// all aliases to reject conflicting CPU copies, even when the primary
/// virtual address itself does not overlap those copies.
pub(crate) fn resident_writers()->Vec<(Option<Arc<Shadow>>,usize,usize)> {
    if !resident_on() || !pending() { return Vec::new(); }
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_ref() else { return Vec::new(); };
    s.aliases.iter().filter_map(|(&at,&primary)| {
        let p=s.pages.get(&primary)?;
        if p.fence()==0 || p.home().is_none() { return None; }
        p.home()?;
        Some(((at==primary).then(||p.owner().adapter()).flatten(),at,at+PAGE))
    }).collect()
}

/// True only when the entire requested byte range is held by the exact
/// live primary GPU home, with no gaps or foreign aliases. This is the
/// mapping proof for a GPU copy, not permission to read the guarded RAM.
pub(crate) fn resident_read(id:u64,from:usize,to:usize)->bool {
    if from>=to || !might_need(from,to-from) { return false; }
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_ref() else { return false; };
    let mut at=from;
    for (&a,&primary) in s.aliases.range(from/PAGE*PAGE..to) {
        let Some(p)=s.pages.get(&primary) else { return false; };
        if a>at || a!=primary || p.owner().id()!=id
            || p.fence()==0 || p.home().is_none() { return false; }
        at=at.max(a+PAGE);
    }
    at>=to
}

// Submission-time native ownership projection. No cached ownership
// survives a CPU publication or mapping change: inspect the authoritative
// STATE under its lock, then drop it before consulting the CPU journal.
#[derive(Debug,PartialEq,Eq)]
pub(crate) enum NativeRefresh {
    Absent,
    Blocked,
    Gaps(Vec<(usize,usize)>),
}
static NATIVE_REFRESH_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) fn native_refresh_audit()->[u64;7] {
    NATIVE_REFRESH_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
fn native_refresh_locked(s:&State,id:u64,from:usize,to:usize)->NativeRefresh {
    let mut at=from;
    let mut gaps=Vec::new();
    let mut found=false;
    for (&alias,&primary) in s.aliases.range(from/PAGE*PAGE..to) {
        let p=&s.pages[&primary];
        if alias!=primary || p.owner().id()!=id || p.fence()==0
            || p.home().is_none() {
            return NativeRefresh::Blocked;
        }
        found=true;
        if at<alias {gaps.push((at,alias));}
        at=at.max(alias.saturating_add(PAGE));
    }
    if !found {return NativeRefresh::Absent;}
    if at<to {gaps.push((at,to));}
    NativeRefresh::Gaps(gaps)
}
// A recorded GPU read dependency may omit the historical refresh,
 // but it must retain the exact Shadow and byte interval. Generation
 // equality is only a proof at the instant of this check, just as
 // resident_read is; it is not permission to access guarded RAM.
static NATIVE_RECORD_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) fn native_record_audit()->[u64;7] {
    NATIVE_RECORD_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
pub(crate) fn native_record_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    nrmb_on() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_NATIVE_READ").is_none_or(|v|v!="0"))
}
// The complement of exact submitted native pages at recording time.
// A mixed ticket keeps the *whole* GPU dependency in the recording;
// only its RAM gaps may become refresh work at execution.
#[derive(Clone)]
pub(crate) struct NativeReadTicket {
    epoch:u64,
    gaps:Arc<[(usize,usize)]>,
}
impl NativeReadTicket {
    pub(crate) fn mixed(&self)->bool { !self.gaps.is_empty() }
}
static MIXED_READ_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) fn mixed_read_audit()->[u64;7] {
    MIXED_READ_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
fn mixed_read_on()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_MIXED_READ").is_none_or(|v|v!="0"))
}
// Bounded per-translator cache of positive exact-range proofs. No STATE
// lock on a hit. It does not retain resources or negative classifications.
// IDs are never reused; a generation change invalidates every old proof
// for that resource. The submission still checks the live generation.
const NATIVE_TICKET_CACHE:usize=256;
type CachedNativeTicket=(u64,usize,usize,NativeReadTicket);
thread_local! {
    static NATIVE_TICKETS:std::cell::RefCell<Vec<Option<CachedNativeTicket>>> =
        std::cell::RefCell::new(vec![None;NATIVE_TICKET_CACHE]);
}
fn note_read_ticket(ticket:&NativeReadTicket,len:usize) {
    NATIVE_RECORD_STATS[0].fetch_add(1,Ordering::Relaxed);
    NATIVE_RECORD_STATS[1].fetch_add(len as u64,Ordering::Relaxed);
    if ticket.mixed() { MIXED_READ_STATS[0].fetch_add(1,Ordering::Relaxed); }
}
pub(crate) fn native_read_ticket(shadow:&Shadow,from:usize,len:usize)->Option<NativeReadTicket> {
    if !native_record_on() || len==0 {return None;}
    if let Some(epoch)=shadow.native_storage_proof(from,len) {
        // This is a real allocation-local positive proof, with no
        // global STATE lookup or per-page tree traversal on this path.
        note_storage_fast_read(len);
        static EMPTY:OnceLock<Arc<[(usize,usize)]>>=OnceLock::new();
        let ticket=NativeReadTicket{epoch,gaps:EMPTY.get_or_init(||Arc::from(Vec::<(usize,usize)>::new())).clone()};
        note_read_ticket(&ticket,len);
        return Some(ticket);
    }
    let epoch=shadow.nrmb_read_generation();
    if epoch==0 || !might_need(from,len) {return None;}
    let to=from.checked_add(len)?;
    let id=shadow.id();
    let slot=((id as usize).wrapping_mul(0x9e3779b1)
        ^ from.rotate_left(11) ^ len.rotate_left(21)) % NATIVE_TICKET_CACHE;
    if let Some(ticket)=NATIVE_TICKETS.with(|cache| {
        let cache=cache.borrow();
        cache[slot].as_ref().filter(|(s,a,b,t)|*s==id&&*a==from&&*b==to&&t.epoch==epoch)
            .map(|(_,_,_,t)|t.clone())
    }) {
        MIXED_READ_STATS[1].fetch_add(1,Ordering::Relaxed);
        note_read_ticket(&ticket,len);
        return Some(ticket);
    }
    let Ok(state)=STATE.try_lock() else {
        NATIVE_RECORD_STATS[6].fetch_add(1,Ordering::Relaxed);
        return None;
    };
    let s=state.as_ref()?;
    let NativeRefresh::Gaps(gaps)=native_refresh_locked(s,id,from,to) else {return None;};
    if !gaps.is_empty() && (!mixed_read_on() || gaps.len()>16) {return None;}
    let epoch=shadow.nrmb_read_generation();
    if epoch==0 {return None;}
    let ticket=NativeReadTicket{epoch,gaps:Arc::from(gaps)};
    NATIVE_TICKETS.with(|cache|cache.borrow_mut()[slot]=Some((id,from,to,ticket.clone())));
    note_read_ticket(&ticket,len);
    Some(ticket)
}
// Only a complete native span may be dropped by the front/ahead
// planner. Mixed dependencies retain their original bounds there.
pub(crate) fn native_read_current(shadow:&Shadow,from:usize,len:usize,ticket:&NativeReadTicket)->bool {
    if !native_record_on() || ticket.epoch==0 {return false;}
    if shadow.nrmb_read_generation()==ticket.epoch {
        if ticket.mixed() {return false;}
        NATIVE_RECORD_STATS[2].fetch_add(1,Ordering::Relaxed);
        return true;
    }
    if shadow.native_storage_proof(from,len).is_some() {
        note_storage_fast_read(len);
        NATIVE_RECORD_STATS[3].fetch_add(1,Ordering::Relaxed);
        true
    } else if resident_read(shadow.id(),from,from.saturating_add(len)) {
        NATIVE_RECORD_STATS[3].fetch_add(1,Ordering::Relaxed);
        true
    } else {false}
}
// A mixed read is not a new backing. Its native portion may be omitted
// only while the original positive ownership proof is still current.
// The RAM gaps continue through Batch.add and its live refresh checks.
// Never cache the CPU journal result. On any invalidation the caller
// uses the original full-range conservative fallback.
pub(crate) fn native_mixed_gaps<'a>(shadow:&Shadow,ticket:&'a NativeReadTicket)->Option<&'a [(usize,usize)]> {
    if !native_record_on() || !ticket.mixed() {return None;}
    if shadow.nrmb_read_generation()!=ticket.epoch {
        MIXED_READ_STATS[6].fetch_add(1,Ordering::Relaxed);
        return None;
    }
    Some(&ticket.gaps)
}
pub(crate) fn note_mixed_read(len:usize,gaps:&[(usize,usize)]) {
    let ram=gaps.iter().map(|&(a,b)|b-a).sum::<usize>();
    MIXED_READ_STATS[2].fetch_add(1,Ordering::Relaxed);
    MIXED_READ_STATS[3].fetch_add(gaps.len() as u64,Ordering::Relaxed);
    MIXED_READ_STATS[4].fetch_add(ram as u64,Ordering::Relaxed);
    MIXED_READ_STATS[5].fetch_add(len.saturating_sub(ram) as u64,Ordering::Relaxed);
}

pub(crate) fn note_native_read_execution(len:usize,valid:bool) {
    NATIVE_RECORD_STATS[if valid {4}else{5}].fetch_add(1,Ordering::Relaxed);
    if valid {crate::nrmb_home::note_resident_refresh(len);}
}

pub(crate) fn native_refresh(id:u64,from:usize,to:usize)->NativeRefresh {
    if !nrmb_on() || from>=to || !might_need(from,to-from) {return NativeRefresh::Absent;}
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_ref() else {return NativeRefresh::Absent;};
    native_refresh_locked(s,id,from,to)
}
// A native producer may bypass legacy comparison only for currently
// submitted, protected pages of this exact allocation. Gaps remain on
// the legacy plan; a foreign page blocks the entire requested interval.
pub(crate) fn native_write_partition(id:u64,from:usize,to:usize)->(Vec<(usize,usize)>,Vec<(usize,usize)>) {
    if from>=to {return (Vec::new(),Vec::new());}
    match native_refresh(id,from,to) {
        NativeRefresh::Gaps(gaps)=>partition_native_gaps(from,to,gaps),
        _=>(vec![(from,to)],Vec::new()),
    }
}
fn partition_native_gaps(from:usize,to:usize,gaps:Vec<(usize,usize)>)->(Vec<(usize,usize)>,Vec<(usize,usize)>) {
    let mut native=Vec::new();
    let mut at=from;
    for &(a,b) in &gaps {
        if at<a {native.push((at,a));}
        at=at.max(b);
    }
    if at<to {native.push((at,to));}
    (gaps,native)
}
#[cfg(test)]
#[test]
fn native_producer_partition_preserves_cpu_gaps_and_partial_endpoints() {
    assert_eq!(partition_native_gaps(4,4*PAGE+12,vec![(4,PAGE),(2*PAGE,3*PAGE),(4*PAGE,4*PAGE+12)]),
        (vec![(4,PAGE),(2*PAGE,3*PAGE),(4*PAGE,4*PAGE+12)],vec![(PAGE,2*PAGE),(3*PAGE,4*PAGE)]));
    assert_eq!(partition_native_gaps(4,12,Vec::new()),(Vec::new(),vec![(4,12)]));
    assert_eq!(partition_native_gaps(4,12,vec![(4,12)]),(vec![(4,12)],Vec::new()));
}
pub(crate) fn note_native_refresh(from:usize,to:usize,gaps:&[(usize,usize)],clean:bool) {
    NATIVE_REFRESH_STATS[0].fetch_add(1,Ordering::Relaxed);
    let ram=gaps.iter().map(|&(a,b)|b-a).sum::<usize>();
    NATIVE_REFRESH_STATS[1].fetch_add((to-from-ram) as u64,Ordering::Relaxed);
    if gaps.is_empty() {NATIVE_REFRESH_STATS[2].fetch_add(1,Ordering::Relaxed);}
    else if clean {NATIVE_REFRESH_STATS[3].fetch_add(1,Ordering::Relaxed);}
}
// At a flush boundary, fully native requests do not need a legacy
// worker, write-watch query or staging refresh. Keep foreign/mixed
// requests intact; their exact CPU gaps are checked at execution.
// One STATE acquisition for the batch, not one for every resource.
pub(crate) fn prune_native_refreshes(ranges:&mut Vec<(Arc<Shadow>,usize,usize)>) {
    if !nrmb_on() || !pending() || ranges.is_empty() {return;}
    // Resolve the allocation-local authority projection before the old
    // global page ledger or legacy workers. This includes heap-produced
    // refreshes, which were never recorded as Step::NativeRead.
    let mut count=0u64;
    let mut bytes=0u64;
    ranges.retain(|(shadow,a,b)|{
        if *a<*b && shadow.native_storage_proof(*a,*b-*a).is_some(){
            note_storage_fast_read(*b-*a);
            count+=1;bytes+=(*b-*a) as u64;false
        }else{true}
    });
    if !ranges.is_empty(){
        let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        if let Some(s)=state.as_ref(){
            ranges.retain(|(shadow,a,b)|{
                if a>=b || !might_need(*a,*b-*a) {return true;}
                if matches!(native_refresh_locked(s,shadow.id(),*a,*b),NativeRefresh::Gaps(ref g) if g.is_empty()) {
                    count+=1;bytes+=(*b-*a) as u64;false
                } else {true}
            });
        }
    }
    NATIVE_REFRESH_STATS[4].fetch_add(count,Ordering::Relaxed);
    NATIVE_REFRESH_STATS[5].fetch_add(bytes,Ordering::Relaxed);
}

pub(crate) fn refresh_covered(id:u64,from:usize,to:usize)->Option<bool> {
    if from>=to || !might_need(from,to-from) { return None; }
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let s=state.as_ref()?;
    let mut pages=s.aliases.range(from/PAGE*PAGE..to).peekable();
    pages.peek()?;
    let mut at=from;
    for (&a,&primary) in pages {
        if a>at || a!=primary || s.pages[&primary].owner().id()!=id { return Some(false); }
        at=at.max(a+PAGE);
    }
    let all=at>=to;
    if all { STATS[5].fetch_add(1,Ordering::Relaxed); }
    Some(all)
}
// Non-publishing partition for the historical in-flight CPU merge.
// Only a submitted exact same-home page can be excluded. A foreign
// home or a not-yet-submitted reservation remains a RAM gap; the
// ordinary access lease handles it. No permission to read protected RAM.
pub(crate) fn merge_refresh_gaps(id:u64,from:usize,to:usize)->Option<Vec<(usize,usize)>> {
    if !nrmb_on() || from>=to || !might_need(from,to-from) {return None;}
    let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let s=state.as_ref()?;
    let owned=s.aliases.range(from/PAGE*PAGE..to).filter_map(|(&at,&primary)| {
        let p=s.pages.get(&primary)?;
        (at==primary && p.owner().id()==id && p.fence()!=0 &&
            p.home().is_some()).then_some(at)
    }).collect::<Vec<_>>();
    if owned.is_empty() {return None;}
    let out=gaps(from,to,owned.into_iter());
    let bytes=out.iter().map(|&(a,b)|b-a).sum::<usize>();
    INTERNAL_STATS[2].fetch_add(1,Ordering::Relaxed);
    INTERNAL_STATS[3].fetch_add((to-from-bytes) as u64,Ordering::Relaxed);
    if !out.is_empty() {INTERNAL_STATS[4].fetch_add(1,Ordering::Relaxed);}
    Some(out)
}

pub(crate) fn refresh_gaps(id:u64,from:usize,to:usize)->Option<Vec<(usize,usize)>> {
    if from>=to || !might_need(from,to-from) { return None; }
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let s=state.as_mut()?;
    let first=from/PAGE*PAGE;
    if s.aliases.range(first..to).next().is_none() { return None; }
    // Only the original native allocation can skip a RAM refresh. Another
    // GPU Shadow, including one for an alias, must first publish.
    let mut keys:Vec<_>=s.aliases.range(first..to).filter_map(|(&a,&primary)| {
        (a!=primary || s.pages[&primary].owner().id()!=id).then_some(primary)
    }).collect();
    keys.sort_unstable(); keys.dedup();
    STATS[3].fetch_add(materialize(s,keys,Publication::Refresh) as u64,Ordering::Relaxed);
    let out=gaps(from,to,s.aliases.range(first..to).map(|(&a,_)|a));
    STATS[5].fetch_add(1,Ordering::Relaxed);
    Some(out)
}

static PHYSICAL_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
static GUARD_REFUSALS:AtomicU64=AtomicU64::new(0);
// candidate pages, admitted physical pages, hot refusals, materialized,
// published before mapping, missed submission boundary, other refusals.
pub(crate) fn boundary_missed() {
    if physical_on() { PHYSICAL_STATS[5].fetch_add(1,Ordering::Relaxed); }
}
fn active(s:&State,identity:PageIdentity,views:&[usize])->bool {
    s.active.values().any(|access|match *access {
        AccessRange::Virtual(a,b)=>views.iter().any(|&v|a<v+PAGE&&v<b),
        AccessRange::Physical(g,a,b)=>matches!(identity,PageIdentity::Physical(k)
            if k.generation==g && a<k.offset+PAGE as u64 && k.offset<b),
    })
}
struct Candidate {
    i:usize, shadow:Arc<Shadow>, lo:usize, mirror:usize,
    identity:PageIdentity, views:Vec<usize>,
}
fn admit(c:Candidate,source:AdmitSource,offset:u64,fence:u64,after:u64,read_only:bool)->bool {
    let resident=matches!(&source,AdmitSource::Resident);
    let at=c.shadow.span().0 as usize+c.lo;
    let release_candidate=if resident && crate::nrmb_ram::enabled() && c.views.contains(&at) {
        match c.identity {
            PageIdentity::Physical(key)=>crate::inplace::physical_run(at,PAGE)
                .filter(|run|run.generation==key.generation && run.offset==0 &&
                    key.offset==0 && run.bytes==PAGE as u64 && !run.committed &&
                    crate::nrmb_ram::managed(run.section)).map(|run|run.section),
            _=>None,
        }
    } else {None};
    // The caller holds MAPPING's read lock, so the complete alias list and
    // section generation cannot change until admission and journal finish.
    let physical_alias=match c.identity {
        PageIdentity::Physical(_)=>crate::inplace::beside(at,PAGE),
        PageIdentity::Dedicated(_)=>None,
    };
    let admitted=crate::watch::demand_guard_aliases(at,&c.views,|| {
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(s)=state.as_mut() else { return false; };
        let alias=match c.identity {
            PageIdentity::Dedicated(allocation)=>{
                let Some((id,alias))=owner(s,at,PAGE) else { return false; };
                if id!=allocation { return false; }
                alias
            }
            PageIdentity::Physical(key)=>{
                if s.physical.contains_key(&key) || s.stream_physical.contains_key(&key.generation) { return false; }
                let Some(alias)=physical_alias else { return false; };
                alias
            }
        };
        let armed=resident.then(||Armed::new(&c.views));
        if if resident { s.resident_engine.is_none() } else { s.engine.is_none() } { return false; }
        if c.views.iter().any(|v|s.aliases.contains_key(v)) || active(s,c.identity,&c.views)
            || (read_only && !read_lease_room())
            || armed.as_ref().is_some_and(Armed::busy)
            || (resident && s.pages.len()>=resident_budget_pages())
            || c.shadow.demand_mirror(c.lo,c.lo+PAGE,after)!=Some(c.mirror)
        { return false; }
        for &v in &c.views {
            let mut info:mem::MEMORY_BASIC_INFORMATION=unsafe{std::mem::zeroed()};
            let n=unsafe{mem::VirtualQuery(v as *const _,&mut info,std::mem::size_of_val(&info))};
            if n==0 || info.State!=mem::MEM_COMMIT || info.Type!=mem::MEM_MAPPED || info.Protect!=mem::PAGE_READONLY
                || (info.BaseAddress as usize).saturating_add(info.RegionSize)<v+PAGE { return false; }
        }
        // Every guest alias is guarded, and both virtual and hidden
        // physical accesses are leased. The reference must match all bytes.
        let same=unsafe { std::slice::from_raw_parts(alias as *const u8,PAGE)==std::slice::from_raw_parts(c.mirror as *const u8,PAGE) };
        if !same { return false; }
        PENDING.fetch_add(1,Ordering::AcqRel);
        let mut protected=Vec::new();
        for &v in &c.views {
            let mut old=0;
            let changed=unsafe{mem::VirtualProtect(v as *const _,PAGE,mem::PAGE_NOACCESS,&mut old)}!=0;
            if !changed || old!=mem::PAGE_READONLY {
                if changed && unsafe{mem::VirtualProtect(v as *const _,PAGE,old,&mut old)}==0 {
                    crate::host::fail(format_args!("VUM demand alias rollback failed"));
                }
                for v in protected {
                    if unsafe{mem::VirtualProtect(v as *const _,PAGE,mem::PAGE_READONLY,&mut old)}==0 {
                        crate::host::fail(format_args!("VUM demand alias rollback failed"));
                    }
                }
                PENDING.fetch_sub(1,Ordering::AcqRel);
                return false;
            }
            protected.push(v);
        }
        let source=if resident {
            let home=match c.identity {
                PageIdentity::Physical(key)=>crate::nrmb_home::reserve_local(
                    key.generation,key.offset,&c.shadow.buffer,c.shadow.native_storage().cloned(),offset,fence,
                    Some(crate::nrmb_home::CompatibilityBinding::new(&c.shadow,offset))),
                PageIdentity::Dedicated(_)=>None,
            };
            let Some(home)=home else {
                for v in protected {
                    let mut old=0;
                    if unsafe{mem::VirtualProtect(v as *const _,PAGE,mem::PAGE_READONLY,&mut old)}==0 {
                        crate::host::fail(format_args!("NRMB local admission rollback failed"));
                    }
                }
                PENDING.fetch_sub(1,Ordering::AcqRel);
                return false;
            };
            Source::Resident(home)
        } else {
            let AdmitSource::Snapshot(snapshot)=source else{unreachable!()};
            Source::Snapshot{snapshot,offset,fence}
        };
        if resident && nrmb_on() {c.shadow.invalidate_nrmb_read();}
        for &v in &c.views { s.aliases.insert(v,at); }
        if let PageIdentity::Physical(key)=c.identity {
            s.physical.insert(key,at);
            PHYSICAL_STATS[1].fetch_add(1,Ordering::Relaxed);
        }
        s.pages.insert(at,Page{source,allocation:PageOwner::new(&c.shadow,resident),mirror:c.mirror,alias,
            baseline_discarded:false,handoff_seen:false,read_only,
            admitted_frame:crate::frame::current() as u64,
            identity:c.identity,views:c.views.clone(),_armed:armed,released_section:None,release_candidate});
        if release_candidate.is_some() {crate::nrmb_ram::release_event(0);}
        if read_only {
            s.unsent_reads.insert(at);
            READ_LEASE_LIVE.fetch_add(1,Ordering::AcqRel);
        }
        true
    });
    if admitted && !resident {
        let pages:Vec<usize>=(at/4096..(at+PAGE)/4096).collect();
        crate::watch::landed_beside(&pages,&[(at,PAGE)]);
    }
    admitted
}

pub(crate) fn defer(host:&Host, queue:&ID3D12CommandQueue,pieces:&mut Vec<Piece>,fence:u64,after:u64,other:&[(Arc<Shadow>,Vec<(usize,usize)>)],cpu_writes:&[(usize,usize)]) {
    if (!physical_on() && ALLOC_BYTES.load(Ordering::Acquire)==0) || pieces.is_empty() { return; }
    let resident=resident_on();
    if resident { BOUNDARY_STATS[1].fetch_add(1,Ordering::Relaxed); }
    // This function only admits new pages, never settles existing owners.
    if resident && nrmb_admission_full() {return;}
    // Never block the relay behind a mapping writer. Holding this through
    // admission pins the section and every alias, not just one address.
    let Some(_mapping)=crate::watch::title_memory_reading_now() else { boundary_missed(); return; };
    let mut candidates=Vec::new();
    let mut order:Vec<usize>=(0..pieces.len()).collect();
    if resident {
        let recent=RECENT.lock().unwrap_or_else(|e|e.into_inner());
        order.sort_unstable_by_key(|&i|{
            let (s,lo,_,_)=&pieces[i];
            let r=recent.get(&(s.id(),*lo));
            (std::cmp::Reverse(r.map_or(0,|r|r.hits)),std::cmp::Reverse(r.map_or(0,|r|r.frame)),s.id(),*lo)
        });
    }
    {
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let s=state.get_or_insert_with(State::default);
        if resident {
            if s.resident_engine.is_none() { s.resident_engine=Engine::with_queue(host,Some(queue)); }
            if s.resident_engine.is_none() { return; }
        } else {
            if s.engine.is_none() { s.engine=Engine::new(host); }
            if s.engine.is_none() { return; }
        }
        for i in order {
            let (shadow,lo,hi,_)=&pieces[i];
            let at=shadow.span().0 as usize+*lo;
            let Some(mirror)=shadow.demand_mirror(*lo,*hi,after) else { continue; };
            let (identity,views)=if let Some((allocation,_))=owner(s,at,PAGE).filter(|_|!resident) {
                (PageIdentity::Dedicated(allocation),vec![at])
            } else if physical_on() {
                let (run,aliases)=if nrmb_on() {
                    let Ok(p)=crate::nrmb_home::page_proof(at) else {continue;};
                    (p.run,p.aliases.to_vec())
                } else {
                    let Some(run)=crate::inplace::physical_run(at,PAGE) else {continue;};
                    if run.committed || run.offset%PAGE as u64!=0 {continue;}
                    let mut aliases=crate::inplace::pages_of(at);
                    aliases.sort_unstable();aliases.dedup();
                    if aliases.is_empty() || aliases.len()>crate::watch::MANY_VIEWS || !aliases.contains(&at) {continue;}
                    (run,aliases)
                };
                let key=PhysicalKey{generation:run.generation,offset:run.offset};
                PHYSICAL_STATS[0].fetch_add(1,Ordering::Relaxed);
                if s.hot.get(&key).is_some_and(|&f| (crate::frame::current() as u64).saturating_sub(f)<120) {
                    PHYSICAL_STATS[2].fetch_add(1,Ordering::Relaxed); continue;
                }
                if s.physical.contains_key(&key) || (resident && forced_hot(s,key,crate::frame::current() as u64)) { continue; }
                (PageIdentity::Physical(key),aliases)
            } else { continue; };
            if views.iter().any(|v|s.aliases.contains_key(v)) || active(s,identity,&views) { continue; }
            // Detect producers through all guest aliases, not just the
            // virtual address which was used by the winning Shadow.
            if views.iter().any(|&v|cpu_writes.iter().any(|&(a,b)|a<v+PAGE&&v<b)
                || other.iter().any(|(s,ranges)|s.id()!=shadow.id()
                    && ranges.iter().any(|&(a,b)|a<v+PAGE&&v<b))
                || pieces.iter().enumerate().any(|(j,(other,a,b,_))|j!=i
                    && (other.span().0 as usize+*a)<v+PAGE && v<other.span().0 as usize+*b))
            { PHYSICAL_STATS[6].fetch_add(1,Ordering::Relaxed); continue; }
            candidates.push(Candidate{i,shadow:shadow.clone(),lo:*lo,mirror,identity,views});
            if candidates.len()>=if resident { admission_limit() } else { BATCH_PAGES } { break; }
        }
    }
    // Avoid allocating/copying a snapshot for pages already known not to
    // have a complete clean guard. Recheck under the lock at admission.
    let before=candidates.len();
    candidates.retain(|c|crate::watch::demand_guard_aliases(c.shadow.span().0 as usize+c.lo,&c.views,||true));
    GUARD_REFUSALS.fetch_add((before-candidates.len()) as u64,Ordering::Relaxed);
    if candidates.is_empty() { return; }
    if resident {
        // At a completed, last-submitted producer boundary the native
        // buffer already contains the required version. No snapshot, no
        // copy queue, no fence wait. The caller excludes subsequent GPU
        // submissions until all aliases have been protected.
        BOUNDARY_STATS[2].fetch_add(candidates.len() as u64,Ordering::Relaxed);
        let mut taken=Vec::new();
        let mut spans=Vec::new();
        for c in candidates {
            let (i,lo,shadow)=(c.i,c.lo,c.shadow.clone());
            if admit(c,AdmitSource::Resident,lo as u64,fence,after,false) {
                taken.push(i);
                spans.push((shadow.span().0 as usize+lo,PAGE));
                audit(&shadow,Audit::Boundary,1);
                BOUNDARY_STATS[3].fetch_add(1,Ordering::Relaxed);
                USAGE_STATS[3].fetch_add(1,Ordering::Relaxed);
                RESIDENT_STATS[1].fetch_add(1,Ordering::Relaxed);
                RESIDENT_STATS[2].fetch_add(PAGE as u64,Ordering::Relaxed);
            } else { audit(&shadow,Audit::Guard,1); }
        }
        if !spans.is_empty() {
            let pages:Vec<_>=spans.iter().flat_map(|&(at,len)|at/4096..(at+len)/4096).collect();
            crate::watch::landed_beside(&pages,&spans);
        }
        taken.sort_unstable();
        let mut i=0;
        pieces.retain(|_|{let keep=taken.binary_search(&i).is_err();i+=1;keep});
        return;
    }
    let selected:Vec<_>=candidates.iter().map(|c|(c.shadow.clone(),c.lo)).collect();
    let bytes=(selected.len()*PAGE) as u64;
    let Some(snapshot)=capture(host,queue,&selected,bytes) else { STATS[7].fetch_add(candidates.len() as u64,Ordering::Relaxed); return; };
    let mut taken=Vec::new();
    for (n,c) in candidates.into_iter().enumerate() {
        let i=c.i;
        if admit(c,AdmitSource::Snapshot(snapshot.clone()),(n*PAGE) as u64,fence,after,false) {
            taken.push(i);
            STATS[0].fetch_add(1,Ordering::Relaxed);
            STATS[1].fetch_add(PAGE as u64,Ordering::Relaxed);
        } else { STATS[7].fetch_add(1,Ordering::Relaxed); }
    }
    let mut i=0;
    pieces.retain(|_|{let keep=taken.binary_search(&i).is_err();i+=1;keep});
}


type Declared=(Arc<Shadow>,Vec<(usize,usize)>);
const RECENT_MAX:usize=8192;
#[derive(Clone,Copy)]
struct Recent { frame:u64,hits:u32 }
static RECENT:Mutex<BTreeMap<(u64,usize),Recent>>=Mutex::new(BTreeMap::new());
fn observe(recent:&mut BTreeMap<(u64,usize),Recent>,key:(u64,usize),now:u64) {
    if let Some(r)=recent.get_mut(&key) {
        if r.frame!=now {
            r.hits=if now.saturating_sub(r.frame)>120 {1} else {r.hits.saturating_add(1)};
            r.frame=now;
        }
    } else if recent.len()<RECENT_MAX {
        recent.insert(key,Recent{frame:now,hits:1});
    }
}
static RESIDENT_STATS:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
static REVOKED:AtomicU64=AtomicU64::new(0);
static OPAQUE_DRAIN:AtomicU64=AtomicU64::new(0);
pub(crate) fn resolve_opaque() {
    if resident_on() && pending() { OPAQUE_DRAIN.fetch_add(1,Ordering::Relaxed); }
    resolve_all();
}
// eligible, armed, producer bytes skipped, materialized bytes, CPU access,
// same-home producers, earlier-writer refusals, guard/other refusals.

pub(crate) fn learn(pieces:&[Piece]) {
    if !resident_on() || pieces.is_empty() { return; }
    let now=crate::frame::current() as u64;
    let mut recent=RECENT.lock().unwrap_or_else(|e|e.into_inner());
    if recent.len()>=RECENT_MAX { recent.retain(|_,r|now.saturating_sub(r.frame)<120); }
    if recent.len()>=RECENT_MAX {
        // Keep recurring GPU writes instead of erasing the entire working
        // set whenever streaming adds another allocation.
        let mut victims:Vec<_>=recent.iter().map(|(&k,r)|(r.hits,r.frame,k)).collect();
        victims.sort_unstable();
        for &(_,_,k) in victims.iter().take(RECENT_MAX/8) { recent.remove(&k); }
    }
    for (s,lo,hi,_) in pieces {
        if s.card_local() {
            audit(s,Audit::Requested,hi.saturating_sub(*lo) as u64);
            if hi.saturating_sub(*lo)==PAGE { observe(&mut recent,(s.id(),*lo),now); }
        }
    }
}

/// A same-home write is not a CPU access. Foreign allocation/alias
/// writers still materialize the previous version before preparation.
pub(crate) fn resolve_for_write(id:u64,at:usize,len:usize) {
    if resident_on() { resolve_foreign(id,at,len); }
    else { resolve_range(at,len); }
}

/// Ranges that are definitely not needed by a CPU consumer in the
/// current submission are admitted before ExecuteCommandLists. We never
/// infer absence of CPU access: every admitted physical view is protected.
/// Only new admissions check earlier eager writers. Existing resident
/// pages can remain across multiple pending producers of the same home.
pub(crate) fn prepare_resident(host:&Host,queue:&ID3D12CommandQueue,declared:&[Declared],
    earlier:&[(usize,usize)],other:&[(usize,usize)],after:u64,cpu_uses:&crate::nrmb_placement::CpuUses) {
    if !resident_on() || declared.is_empty() { return; }
    let mut plan=Preflight::default();
    for &(a,b) in other { plan.range(a,b.saturating_sub(a)); }
    if nrmb_on() {
        for (shadow,ranges) in declared {
            for &(a,b) in ranges { plan.foreign_write(shadow.id(),a,b.saturating_sub(a)); }
        }
    }
    plan.finish_as(Publication::Other);
    // Always perform the foreign/opaque dependency preflight above;
    // only skip new admissions when the independent ownership cap is full.
    if nrmb_admission_full() {return;}
    let Some(_mapping)=crate::watch::title_memory_reading_now() else { return; };
    let now=crate::frame::current() as u64;
    let keys={
        let recent=RECENT.lock().unwrap_or_else(|e|e.into_inner());
        let mut keys=Vec::new();
        for (shadow,ranges) in declared {
            let base=shadow.span().0 as usize;
            for (&(_,lo),r) in recent.range((shadow.id(),0)..=(shadow.id(),usize::MAX)) {
                if now.saturating_sub(r.frame)>120 { continue; }
                let at=base+lo;
                if ranges.iter().any(|&(a,b)|a<=at&&at+PAGE<=b) {
                    keys.push((shadow.clone(),lo,r.hits,r.frame));
                }
            }
        }
        // A registered GPU-writable resource can start with a native
        // producer instead of having to complete an eager readback first.
        // Every physical/alias/CPU-consumer/guard check below still runs.
        if nrmb_on() {
            let mut remaining=admission_limit()*2;
            let mut seen:std::collections::BTreeSet<_>=keys.iter().map(|(s,lo,_,_)|(s.id(),*lo)).collect();
            for (shadow,ranges) in declared {
                if remaining==0 { break; }
                if !shadow.nrmb_initial_local() { continue; }
                let (base,width)=shadow.span();
                let base=base as usize;
                let end=base.saturating_add(width as usize);
                for &(a,b) in ranges {
                    if remaining==0 { break; }
                    let from=a.max(base).next_multiple_of(PAGE);
                    let to=b.min(end)/PAGE*PAGE;
                    if from>=to { continue; }
                    let pages=(to-from)/PAGE;
                    let first=shadow.nrmb_seed(remaining)%pages;
                    let count=remaining.min(pages);
                    remaining-=count;
                    for k in 0..count {
                        let lo=from+(first+k)%pages*PAGE-base;
                        if seen.insert((shadow.id(),lo)) { keys.push((shadow.clone(),lo,0,now)); }
                    }
                }
            }
        }
        // Recurrent traffic wins; first-producer seeds fill the remaining
        // scan budget, without requiring an earlier readback.
        keys.sort_unstable_by_key(|(s,lo,hits,frame)|(std::cmp::Reverse(*hits),std::cmp::Reverse(*frame),s.id(),*lo));
        keys
    };
    if keys.is_empty() { return; }
    {
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let s=state.get_or_insert_with(State::default);
        if s.resident_engine.is_none() { s.resident_engine=Engine::with_queue(host,Some(queue)); }
        if s.resident_engine.is_none() { return; }
    }
    let mut admitted=0;
    let mut examined=0;
    for (shadow,lo,hits,_) in keys {
        let at=shadow.span().0 as usize+lo;
        if let Some(true)=refresh_covered(shadow.id(),at,at+PAGE) { continue; }
        audit(&shadow,Audit::Candidate,1);
        // A primary overlap is already sufficient to refuse. Do not spend
        // expensive alias/guard checks or the scan budget on it.
        let prior=earlier.partition_point(|&(_,b)|b<=at);
        if earlier.get(prior).is_some_and(|&(a,_)|a<at+PAGE) {
            audit(&shadow,Audit::Earlier,1);
            RESIDENT_STATS[0].fetch_add(1,Ordering::Relaxed);
            RESIDENT_STATS[6].fetch_add(1,Ordering::Relaxed);continue;
        }
        // Bound expensive physical lookup/guard work independently of
        // the size of the learned working set.
        if examined>=admission_limit()*8 { break; }
        examined+=1;
        if hits==0 { crate::nrmb_home::note_initial_candidate(false); }
        let (run,views)=if nrmb_on() {
            match crate::nrmb_home::page_proof(at) {
                Ok(p)=>(p.run,p.aliases.to_vec()),
                Err(crate::nrmb_home::PageRefusal::Aliases)=>{audit(&shadow,Audit::Alias,1);continue;},
                Err(_)=>{audit(&shadow,Audit::Physical,1);continue;},
            }
        } else {
            let Some(run)=crate::inplace::physical_run(at,PAGE) else {audit(&shadow,Audit::Physical,1);continue;};
            if run.committed || run.offset%PAGE as u64!=0 {audit(&shadow,Audit::Physical,1);continue;}
            let mut views=crate::inplace::pages_of(at);
            views.sort_unstable();views.dedup();
            if views.is_empty() || views.len()>crate::watch::MANY_VIEWS || !views.contains(&at) {audit(&shadow,Audit::Alias,1);continue;}
            (run,views)
        };
        let key=PhysicalKey{generation:run.generation,offset:run.offset};
        // Check persistent classification before mirror/version work.
        // Never cache the mutable result of demand_mirror or admission.
        let Some(mirror)=shadow.demand_mirror(lo,lo+PAGE,after) else { audit(&shadow,Audit::Mirror,1);continue; };
        RESIDENT_STATS[0].fetch_add(1,Ordering::Relaxed);
        // A known RAM consumer makes this a shared page, even if a shader
        // also writes it. Keep the compatibility path instead of repeatedly
        // arming and revoking a local-only version. Check every alias.
        if crate::nrmb_placement::on() && views.iter().any(|&v|cpu_uses.overlaps(v,v+PAGE)) {
            audit(&shadow,Audit::Consumer,1);
            USAGE_STATS[0].fetch_add(1,Ordering::Relaxed);continue;
        }
        // Earlier includes items currently being landed, not only queued
        // flights. Never replace an eager writer's still-pending merge.
        if views.iter().any(|&v|{
            let i=earlier.partition_point(|&(_,b)|b<=v);
            earlier.get(i).is_some_and(|&(a,_)|a<v+PAGE)
        }) {
            audit(&shadow,Audit::Earlier,1);
            RESIDENT_STATS[6].fetch_add(1,Ordering::Relaxed);continue;
        }
        if views.iter().any(|&v|other.iter().any(|&(a,b)|a<v+PAGE&&v<b)
            || declared.iter().any(|(s,r)|s.id()!=shadow.id()&&r.iter().any(|&(a,b)|a<v+PAGE&&v<b))) {
            audit(&shadow,Audit::Conflict,1);
            RESIDENT_STATS[7].fetch_add(1,Ordering::Relaxed);continue;
        }
        {
            let state=STATE.lock().unwrap_or_else(|e|e.into_inner());
            let s=state.as_ref().expect("resident state");
            if s.physical.contains_key(&key) { continue; }
            if s.hot.get(&key).is_some_and(|&f|now.saturating_sub(f)<120) {
                audit(&shadow,Audit::Hot,1);
                USAGE_STATS[1].fetch_add(1,Ordering::Relaxed);continue;
            }
            if forced_hot(s,key,now) {
                audit(&shadow,Audit::Cooldown,1);
                USAGE_STATS[2].fetch_add(1,Ordering::Relaxed);
                FORCED_COOLDOWN_SKIPS.fetch_add(1,Ordering::Relaxed);continue;
            }
        }
        let c=Candidate{i:0,shadow:shadow.clone(),lo,mirror,identity:PageIdentity::Physical(key),views};
        // At this point all uploads for the next submission are queued,
        // and no new shader commands have been sent. A CPU access before
        // send may revoke this reservation and fetch the previous version.
        if admit(c,AdmitSource::Resident,lo as u64,0,after,false) {
            if hits==0 { crate::nrmb_home::note_initial_candidate(true); }
            admitted+=1;
            audit(&shadow,Audit::Admitted,1);
            USAGE_STATS[3].fetch_add(1,Ordering::Relaxed);
            RESIDENT_STATS[1].fetch_add(1,Ordering::Relaxed);
            if admitted>=admission_limit() { break; }
        } else { audit(&shadow,Audit::Guard,1); RESIDENT_STATS[7].fetch_add(1,Ordering::Relaxed); }
    }
}

// Whole-page read leases are the second native authority class. They
// are seeded after uploads, not inferred from a descriptor heap type.
// A CPU access can revoke them without a GPU readback. A later exact
// GPU write transitions the lease to normal resident producer authority.
static STORAGE_FAST_READS:[AtomicU64;2]=[const{AtomicU64::new(0)};2];
pub(crate) const STORAGE_FAST_READ_COLUMNS:[&str;2]=[
    "nrmb_storage_positive_proofs_cumulative",
    "nrmb_storage_positive_proof_bytes_cumulative",
];
pub(crate) fn storage_fast_read_audit()->[u64;2] {
    STORAGE_FAST_READS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
pub(crate) fn note_storage_fast_read(bytes:usize) {
    STORAGE_FAST_READS[0].fetch_add(1,Ordering::Relaxed);
    STORAGE_FAST_READS[1].fetch_add(bytes as u64,Ordering::Relaxed);
}
static READ_LEASE_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
static READ_LEASE_LIVE:AtomicU64=AtomicU64::new(0);
fn read_lease_room()->bool {
    // At most a quarter of the resident budget may be occupied by read
    // leases. GPU producers remain the priority; no extra GPU buffer.
    READ_LEASE_LIVE.load(Ordering::Acquire)<(resident_budget_pages()/4) as u64
}
pub(crate) const READ_LEASE_COLUMNS:[&str;7]=[
    "nrmb_read_lease_candidates_cumulative",
    "nrmb_read_lease_submitted_pages_cumulative",
    "nrmb_read_lease_revoked_without_readback_cumulative",
    "nrmb_read_lease_promoted_to_writer_cumulative",
    "nrmb_read_lease_admitted_pages_cumulative",
    "nrmb_read_lease_ram_pages_released_cumulative",
    "nrmb_read_lease_gpu_restorations_cumulative",
];
pub(crate) fn read_lease_audit()->[u64;7] {
    READ_LEASE_STATS.each_ref().map(|n|n.load(Ordering::Relaxed))
}
pub(crate) fn prepare_native_reads(host:&Host,queue:&ID3D12CommandQueue,reads:&[Declared],
    writes:&[Declared],earlier:&[(usize,usize)],other:&[(usize,usize)],after:u64,
    cpu_uses:&crate::nrmb_placement::CpuUses)
{
    if !crate::shadow::one_home_on() || reads.is_empty() || nrmb_admission_full() || !read_lease_room() {return;}
    let Some(_mapping)=crate::watch::title_memory_reading_now() else {return;};
    let now=crate::frame::current() as u64;
    let all_writes=crate::nrmb_placement::CpuUses::new(writes.iter().flat_map(|(_,r)|r.iter().copied())
        .chain(earlier.iter().copied()).chain(other.iter().copied()).collect());
    // Give writers priority in the existing resident budget. Bound
    // admission cost independently of the size of descriptor ranges.
    let mut examined=0usize;
    let mut admitted=0usize;
    let limit=admission_limit().min(64);
    // Bound attempts across all submissions of one frame, not merely
    // each call. Writer admissions retain their existing priority.
    static FRAME_ATTEMPTS:Mutex<(u64,usize)>=Mutex::new((0,0));
    let frame_room={
        let mut budget=FRAME_ATTEMPTS.lock().unwrap_or_else(|e|e.into_inner());
        if budget.0!=now {*budget=(now,0);}
        (limit*8).saturating_sub(budget.1)
    };
    if frame_room==0 {return;}
    let scan_limit=(limit*4).min(frame_room);
    for (shadow,ranges) in reads {
        if examined>=scan_limit || admitted>=limit || nrmb_admission_full() || !read_lease_room() {break;}
        if !shadow.temporary_uploads() || !shadow.nrmb_native_producer()
            || shadow.is_physical_alias() || !shadow.card_local() {continue;}
        let (base,width)=shadow.span();
        let base=base as usize;
        let end=base.saturating_add(width as usize);
        let foreign=crate::nrmb_placement::CpuUses::new(reads.iter()
            .filter(|(other,_)|other.id()!=shadow.id()).flat_map(|(_,r)|r.iter().copied()).collect());
        for &(a,b) in ranges {
            let from=a.max(base).next_multiple_of(PAGE);
            let to=b.min(end)/PAGE*PAGE;
            if from>=to {continue;}
            let n=(to-from)/PAGE;
            let count=n.min(limit*2);
            let first=shadow.nrmb_seed(count)%n;
            for k in 0..count {
                if examined>=scan_limit || admitted>=limit || nrmb_admission_full() || !read_lease_room() {break;}
                let at=from+(first+k)%n*PAGE;
                if refresh_covered(shadow.id(),at,at+PAGE)==Some(true) {continue;}
                examined+=1;
                FRAME_ATTEMPTS.lock().unwrap_or_else(|e|e.into_inner()).1+=1;
                READ_LEASE_STATS[0].fetch_add(1,Ordering::Relaxed);
                let Ok(proof)=crate::nrmb_home::page_proof(at) else {continue;};
                if proof.aliases.iter().any(|&v|all_writes.overlaps(v,v+PAGE)
                    || cpu_uses.overlaps(v,v+PAGE) || foreign.overlaps(v,v+PAGE)) {continue;}
                let key=PhysicalKey{generation:proof.run.generation,offset:proof.run.offset};
                {
                    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
                    let s=state.get_or_insert_with(State::default);
                    if s.physical.contains_key(&key)
                        || s.hot.get(&key).is_some_and(|&f|now.saturating_sub(f)<120)
                        || forced_hot(s,key,now) {continue;}
                    if s.resident_engine.is_none() {s.resident_engine=Engine::with_queue(host,Some(queue));}
                    if s.resident_engine.is_none() {return;}
                }
                let lo=at-base;
                let Some(mirror)=shadow.demand_mirror(lo,lo+PAGE,after) else {continue;};
                let c=Candidate{i:0,shadow:shadow.clone(),lo,mirror,identity:PageIdentity::Physical(key),
                    views:proof.aliases.to_vec()};
                if admit(c,AdmitSource::Resident,lo as u64,0,after,true) {
                    admitted+=1;
                    READ_LEASE_STATS[4].fetch_add(1,Ordering::Relaxed);
                }
            }
        }
    }
}

/// An exact producer-local proof, retained by CardPlan even if the CPU
/// requests the page before the relay processes its flags. This proof
/// cannot be reused by an unrelated producer or a remapped allocation.
#[derive(Default)]
pub(crate) struct Coverage(Vec<(u64,usize,usize)>);
impl Coverage {
    pub(crate) fn covers(&self,id:u64,lo:usize,hi:usize)->bool {
        if lo>=hi { return false; }
        let i=self.0.partition_point(|&(s,_,b)|s<id || (s==id&&b<=lo));
        self.0.get(i).is_some_and(|&(s,a,b)|s==id&&a<=lo&&hi<=b)
    }
    pub(crate) fn skipped(&self,id:u64,lo:usize,hi:usize)->bool {
        if !self.covers(id,lo,hi) { return false; }
        RESIDENT_STATS[2].fetch_add((hi-lo) as u64,Ordering::Relaxed);
        true
    }
}
fn native_producer_overlap(index:&[(Option<u64>,usize,usize)],id:u64,from:usize,to:usize)->bool {
    let i=index.partition_point(|&(owner,_,end)|owner<Some(id)||owner==Some(id)&&end<=from);
    index.get(i).is_some_and(|&(owner,start,_)|owner==Some(id)&&start<to)
}
#[cfg(test)]
#[test]
fn native_producer_index_respects_holes_and_owner() {
    let index=joined_requests(vec![(Some(3),0,PAGE),(Some(3),2*PAGE,3*PAGE),
        (Some(4),PAGE,2*PAGE),(Some(3),3*PAGE,4*PAGE)]);
    assert!(native_producer_overlap(&index,3,0,PAGE));
    assert!(!native_producer_overlap(&index,3,PAGE,2*PAGE));
    assert!(native_producer_overlap(&index,3,2*PAGE,4*PAGE));
    assert!(native_producer_overlap(&index,4,PAGE,2*PAGE));
    assert!(!native_producer_overlap(&index,5,0,4*PAGE));
}
/// Atomic wrt materialization: a CPU fault may only enqueue a read on
/// the direct queue before this producer, or behind the actual submitted
/// producer. It never waits on a future/unsubmitted fence. No CPU-side
/// completion wait here. All writes still use the normal native queue.
pub(crate) fn send_resident<T>(declared:&[Declared],fence:u64,send:impl FnOnce()->T)->(T,Coverage) {
    if !resident_on() { return (send(),Coverage::default()); }
    let (result,coverage,spans)={
        let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(s)=state.as_mut() else { return (send(),Coverage::default()); };
        let mut coverage=Vec::new();
        let mut spans=Vec::new();
        // Normalize the producer declarations once. Each live page
        // finds its owning allocation and exact intersecting interval by
        // binary search, not a nested scan of every declared resource.
        let indexed=nrmb_on().then(||joined_requests(declared.iter()
            .flat_map(|(shadow,r)|r.iter().filter(|&&(a,b)|a<b)
                .map(move |&(a,b)|(Some(shadow.id()),a,b))).collect()));
        if let Some(ref index)=indexed {
            NATIVE_REFRESH_STATS[6].fetch_add(index.len() as u64,Ordering::Relaxed);
        }
        // Walk only the pages that an actual producer declaration
        // intersects. The old loop visited every resident page on every
        // submission, even when it could not change that owner's fence.
        let mut written_pages=BTreeSet::new();
        if let Some(ref index)=indexed{
            for &(id,from,to) in index{
                let Some(id)=id else{continue;};
                if from>=to{continue;}
                for (&at,page) in s.pages.range(from/PAGE*PAGE..to){
                    if page.home().is_some() && page.owner().id()==id{
                        written_pages.insert(at);
                    }
                }
            }
        }else{
            for (&at,page) in &s.pages{
                if page.home().is_some() && declared.iter().any(|(shadow,r)|
                    shadow.id()==page.owner().id() && r.iter().any(|&(a,b)|a<at+PAGE&&at<b)){
                    written_pages.insert(at);
                }
            }
        }
        for at in written_pages{
            let p=s.pages.get_mut(&at).expect("indexed native producer");
            {
                if p.read_only {
                    p.read_only=false;
                    READ_LEASE_LIVE.fetch_sub(1,Ordering::AcqRel);
                    READ_LEASE_STATS[3].fetch_add(1,Ordering::Relaxed);
                }
                if p.fence()!=0 {
                    USAGE_STATS[4].fetch_add(1,Ordering::Relaxed);
                    RESIDENT_STATS[5].fetch_add(1,Ordering::Relaxed);
                }
                p.home().expect("NRMB local home").submitted(fence);
                let lo=at-p.owner().base() as usize;
                coverage.push((p.owner().id(),lo,lo+PAGE));
                spans.push((at,PAGE));
            }
        }
        // Only newly admitted reads need a first fence. A promoted writer
        // above is no longer read-only; already published leases are absent.
        for at in std::mem::take(&mut s.unsent_reads){
            if let Some(p)=s.pages.get_mut(&at) && p.read_only && p.fence()==0{
                p.home().expect("NRMB read home").submitted(fence);
                READ_LEASE_STATS[1].fetch_add(1,Ordering::Relaxed);
            }
        }
        coverage.sort_unstable();
        let mut joined:Vec<(u64,usize,usize)>=Vec::new();
        for (id,a,b) in coverage {
            if let Some(last)=joined.last_mut() && last.0==id && a<=last.2 { last.2=last.2.max(b); }
            else { joined.push((id,a,b)); }
        }
        (send(),Coverage(joined),spans)
    };
    // Mark logical writes after the signal has actually been queued,
    // before Flight is exposed to the relay. The normal guard/alias
    // journal invalidates other Shadows. An actual reader materializes
    // first; the original home skips its own protected refresh ranges.
    if !spans.is_empty() {
        let pages:Vec<_>=spans.iter().flat_map(|&(at,len)|at/4096..(at+len)/4096).collect();
        crate::watch::landed_beside(&pages,&spans);
    }
    (result,coverage)
}

// The ordinary sweep runs under the submit lock, after earlier flights
// have been settled. This scheduler is independent of the guest XMem
// release quota: it releases the compatibility baseline itself, not the
// title's physical section. All aliases remain guarded by Armed/STATE.
pub(crate) fn discard_completed_baselines(completed:u64) {
    if !sparse_baseline_on() || completed==0 || completed==u64::MAX || !pending() {return;}
    let Some(_mapping)=crate::watch::title_memory_reading_now() else {return;};
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_mut() else {return;};
    let mut candidates=Vec::new();
    for (&at,p) in &s.pages {
        if p.baseline_discarded || p.handoff_seen || !p.owner().temporary_uploads()
            || !p.owner().nrmb_native_producer() || p.home().is_none()
            || p.fence()==0 || p.fence()>completed {continue;}
        SPARSE_BASELINE_POLICY[0].fetch_add(1,Ordering::Relaxed);
        if p._armed.as_ref().is_none_or(Armed::busy) || active(s,p.identity,&p.views) {
            SPARSE_BASELINE_POLICY[1].fetch_add(1,Ordering::Relaxed);continue;
        }
        let PageIdentity::Physical(key)=p.identity else {continue;};
        if crate::nrmb_home::competing_local_binding(key.generation,key.offset,p.owner().adapter_ptr()) {
            SPARSE_BASELINE_POLICY[2].fetch_add(1,Ordering::Relaxed);continue;
        }
        candidates.push((p.fence(),at));
    }
    candidates.sort_unstable();
    // Bound the Windows VM operations per sweep. No new GPU waits or
    // readback submission here; a later real CPU access pays restoration.
    for (_,at) in candidates.into_iter().take(128) {
        let p=s.pages.get_mut(&at).expect("resident sparse baseline");
        let lo=at-p.owner().base() as usize;
        if p.offset()!=lo as u64 {continue;}
        if p.owner().try_discard_cpu_baseline(lo,p.mirror) {
            p.baseline_discarded=true;
        } else {
            SPARSE_BASELINE_POLICY[1].fetch_add(1,Ordering::Relaxed);
        }
    }
}

/// Release only completed, exclusively owned physical pages. A future
/// producer may retain GPU ownership of this same home; a real CPU or
/// compatibility access materializes it through publish_batch. The
/// mapping writer is try-only, since sweep runs under the host submit lock.
pub(crate) fn release_completed(completed:u64) {
    if !crate::nrmb_ram::enabled() || completed==0 || completed==u64::MAX || !pending() {return;}
    let room=crate::nrmb_ram::release_room();
    if room==0 {crate::nrmb_ram::release_event(1);return;}
    let Some(_mapping)=crate::watch::nrmb_backing_change_now() else {
        crate::nrmb_ram::release_event(2);return;
    };
    let mut state=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let Some(s)=state.as_mut() else {return;};
    // Only actual resident admissions with independent backing enter the
    // release scheduler. Source reservations never spend the release quota.
    let mut candidates=Vec::new();
    for (&at,p) in &s.pages {
        let Some(token)=p.release_candidate else {continue;};
        if p.released_section.is_some(){continue;}
        // The high-churn read-lease population is not a GPU-only proof.
        // Release only long-lived submitted reads whose private baseline
        // has already been safely discarded. Later CPU access restores
        // the actual native bytes before exposing the same address.
        if p.read_only && (!p.baseline_discarded ||
            (crate::frame::current() as u64).saturating_sub(p.admitted_frame)<120){continue;}
        crate::nrmb_ram::release_event(3);
        if p.fence()==0 || p.fence()>completed {
            crate::nrmb_ram::release_event(4);continue;
        }
        if p._armed.as_ref().is_none_or(Armed::busy) || active(s,p.identity,&p.views) {
            crate::nrmb_ram::release_event(5);continue;
        }
        let PageIdentity::Physical(key)=p.identity else {continue;};
        let Some(run)=crate::inplace::physical_run(at,PAGE) else {
            crate::nrmb_ram::release_event(6);continue;
        };
        if !p.views.contains(&at) || run.generation!=key.generation || run.offset!=0
            || run.bytes!=PAGE as u64 || run.section!=token {
            crate::nrmb_ram::release_event(6);continue;
        }
        candidates.push((p.fence(),at,key.generation));
    }
    // Oldest completed producer first, rather than lowest guest address.
    candidates.sort_unstable();
    for (_,at,generation) in candidates.into_iter().take(room.min(64)) {
        let p=s.pages.get_mut(&at).expect("resident page");
        if let Some(section)=crate::inplace::release_ram_page(generation,at,&p.views,p.alias) {
            p.released_section=Some(section);
            if p.read_only{READ_LEASE_STATS[5].fetch_add(1,Ordering::Relaxed);}
        } else {crate::nrmb_ram::release_event(7);}
    }
}

pub(crate) fn line(frames:f64) {
    let [batches,pages,wait]=BATCH_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64);
    let f=frames.max(1.0);
    let [fills,copies,bytes,textures,texture_bytes]=HYBRID_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/f);
    tracing::info!("GPU-driven VUM (VICTORY_GPU_DRIVEN_VUM={}): {:.1} native fills, {:.1} native copies, {:.3} MiB routed, {:.1} targeted texture ranges, {:.3} MiB texture scope/frame; resident budget {} MiB, admission limit {} pages",
        u8::from(hybrid_on()),fills,copies,bytes/1048576.0,textures,texture_bytes/1048576.0,resident_budget_pages()*PAGE/(1<<20),admission_limit());
    if native_producers_on() {
        let a=ASYNC_HANDOFF.each_ref().map(|n|n.load(Ordering::Relaxed));
        tracing::info!("NRMB native queue handoff cumulative: {} queued batches, {} pages, {} capacity/allocation fallbacks, {} same-VA page handoffs",
            a[0],a[1],a[2],a[3]);
    }
    if native_handoff_on() {
        let a=native_transfer_audit();
        tracing::info!("NRMB native handoff cumulative: {} candidates, {} batches, {} pages, {} bytes, {} competing/CPU requests, {} busy/earlier/baseline refusals, {} batch/conflict refusals, {:.3} ms fence waits",
            a[0],a[1],a[2],a[3],a[4],a[5],a[6],a[7] as f64/1e6);
    }
    tracing::info!("VUM foreign policy (VICTORY_VUM_FOREIGN_BACKOFF={}): {:.1} foreign pages cooled/frame, retry {} frames; VICTORY_VUM_EXACT_PRESENCE={}: {:.0} coarse false-positive checks omitted/frame",
        u8::from(foreign_policy_on()),FOREIGN_BACKOFF.swap(0,Ordering::Relaxed) as f64/f,foreign_retry_frames(),
        u8::from(exact_presence_on()),EXACT_REJECTED.swap(0,Ordering::Relaxed) as f64/f);
    #[cfg(feature="diagnostics")]
    {
        let mut routes:Vec<_>=std::mem::take(&mut *HOME_FOREIGN.lock().unwrap_or_else(|e|e.into_inner())).into_iter().collect();
        routes.sort_unstable_by_key(|(_,n)|std::cmp::Reverse(*n));
        for ((src,dst,alias,write),n) in routes.into_iter().take(12) {
            tracing::info!("VUM foreign route: source id={src}, target id={dst}, {}, {}: {:.2} page relations/frame",
                if alias {"physical alias"} else {"same virtual address"},
                if write {"writer overlap"} else {"refresh only"},n as f64/f);
        }
    }
    let [missed,boundaries,eligible,taken]=BOUNDARY_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/f);
    tracing::info!("VUM completed producer admission per frame: {:.1} missed boundaries, {:.1} exact boundaries, {:.1} eligible pages, {:.1} admitted, {:.3} MiB eager readback avoided",missed,boundaries,eligible,taken,taken*PAGE as f64/1048576.0);
    #[cfg(feature="diagnostics")]
    {
        let mut all:Vec<_>=std::mem::take(&mut *HOME_AUDIT.lock().unwrap_or_else(|e|e.into_inner())).into_iter().collect();
        let pubs=std::mem::take(&mut *HOME_PUB.lock().unwrap_or_else(|e|e.into_inner()));
        let preflight=std::mem::take(&mut *HOME_PREFLIGHT.lock().unwrap_or_else(|e|e.into_inner()));
        let faults=std::mem::take(&mut *HOME_FAULTS.lock().unwrap_or_else(|e|e.into_inner()));
        all.sort_unstable_by_key(|(_,a)|std::cmp::Reverse(a.counts[Audit::Requested as usize]));
        for (id,a) in all.into_iter().take(15) {
            let [requested,candidate,mirror,physical,alias,earlier,consumer,hot,cooldown,conflict,guard,admit,boundary]=a.counts.map(|n|n as f64/f);
            let p=pubs.get(&id).copied().unwrap_or_default().map(|n|n as f64/f);
            let [ram_preflight,foreign_preflight]=preflight.get(&id).copied().unwrap_or_default().map(|n|n as f64/f);
            let faults=faults.get(&id).copied().unwrap_or_default() as f64/f;
            tracing::info!("VUM allocation id={id} {:#x}+{:#x}: {:.3} MiB/frame eager requested; pages/frame candidate {:.1}, mirror {:.1}, physical {:.1}, alias {:.1}, earlier {:.1}, RAM consumer {:.1}, hot {:.1}, cooldown {:.1}, conflict {:.1}, guard {:.1}, admitted {:.1}, boundary {:.1}; publications CPU {:.1} (VEH faults {:.1}), preflight {:.1} (explicit RAM {:.1}, foreign home {:.1}), foreign {:.1}, other {:.1}, internal refresh {:.1}",a.span.0,a.span.1,requested/1048576.0,candidate,mirror,physical,alias,earlier,consumer,hot,cooldown,conflict,guard,admit,boundary,p[Publication::Cpu as usize],faults,p[Publication::Preflight as usize],ram_preflight,foreign_preflight,p[Publication::Foreign as usize],p.iter().sum::<f64>()-p[Publication::Cpu as usize]-p[Publication::Preflight as usize]-p[Publication::Foreign as usize]-p[Publication::InternalRefresh as usize],p[Publication::InternalRefresh as usize]);
        }
    }
    let [known,cpu_hot,compat,admitted,continued]=USAGE_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/f);
    tracing::info!("usage placement pages/frame: known RAM consumers {:.1}, recent CPU access {:.1}, compatibility conflicts {:.1}, GPU authority admitted {:.1}, GPU authority continued {:.1}",known,cpu_hot,compat,admitted,continued);
    let [range,foreign,cpu,mapping,refresh,preflight,opaque,texture,fallback,landing,other,all,internal]=PUBLICATIONS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/f);
    if nrmb_on() {
        let a=internal_refresh_audit();
        tracing::info!("NRMB internal refresh: {internal:.2} publications/frame; cumulative {} revoked/published pages, {} actual bytes read back, {} partitioned queries, {} logical bytes excluded, {} mixed ranges",
            a[0],a[1],a[2],a[3],a[4]);
    }
    tracing::info!("VUM publication batches: {:.2} submissions/frame, {:.1} pages/frame, {:.1} pages/submission, {:.2} ms fence wait/frame, {:.1} forced cooldown skips/frame",batches/f,pages/f,pages/batches.max(1.0),wait/1e6/f,FORCED_COOLDOWN_SKIPS.swap(0,Ordering::Relaxed) as f64/f);
    tracing::info!("VUM resident publication origins (pages/frame): range {:.1}, foreign {:.1}, CPU {:.1}, mapping {:.1}, refresh {:.1}, preflight {:.1}, opaque {:.1}, texture {:.1}, submit fallback {:.1}, landing {:.1}, other {:.1}, all {:.1}, internal refresh {:.1}",range,foreign,cpu,mapping,refresh,preflight,opaque,texture,fallback,landing,other,all,internal);
    let [c,a,s,m,f,w,o,g]=RESIDENT_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    tracing::info!("VUM resident (VICTORY_VUM_RESIDENT={}): {:.1} candidates, {:.1} new pages, {:.3} MiB eager readback requests omitted, {:.3} MiB actual demand readback, {:.1} CPU publications, {:.1} same-home producer continuations, {:.1} earlier writer refusals, {:.1} other refusals/frame; {} pending pages; {:.1} pre-send revocations, {:.1} opaque drains/frame",
        u8::from(resident_on()),c,a,s/1048576.0,m/1048576.0,f,w,o,g,PENDING.load(Ordering::Acquire),
        REVOKED.swap(0,Ordering::Relaxed) as f64/frames.max(1.0),
        OPAQUE_DRAIN.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    let [candidates,admitted,hot,materialized,mapped,boundary,other]=PHYSICAL_STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    tracing::info!("VUM physical demand (VICTORY_VUM_PHYSICAL_DEMAND={}): {:.1} candidates, {:.1} admitted, {:.1} hot refusals, {:.1} materialized, {:.1} before new mapping, {:.1} missed boundaries, {:.1} conflicting producers, {:.1} guard refusals/frame",
        u8::from(legacy_physical_on()),candidates,admitted,hot,materialized,mapped,boundary,other,
        GUARD_REFUSALS.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    let [a,b,f,e,m,r,c,x]=STATS.each_ref().map(|n|n.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    tracing::info!("VUM demand (VICTORY_VUM_DEMAND={}): {:.1} pages deferred/frame, {:.3} MiB deferred, {:.1} CPU faults, {:.1} forced publications, {:.3} MiB materialized, {:.1} same-home refresh decisions, {:.1} allocation candidates, {:.1} refused; {} pending pages, {:.2} MiB snapshots, {:.2} MiB managed RAM",
        u8::from(dedicated_on()),a,b/1048576.0,f,e,m/1048576.0,r,c,x,PENDING.load(Ordering::Acquire),
        SNAP_BYTES.load(Ordering::Acquire) as f64/1048576.0,ALLOC_BYTES.load(Ordering::Acquire) as f64/1048576.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn resident_configuration_bounds() {
        assert_eq!(bounded(None,64,4,512),64);
        assert_eq!(bounded(Some(0),64,4,512),4);
        assert_eq!(bounded(Some(256),64,4,512),256);
        assert_eq!(bounded(Some(usize::MAX),64,4,512),512);
        assert_eq!(bounded(Some(0),64,1,256),1);
    }
    #[test] fn repeated_observations_count_distinct_frames_and_expire() {
        let mut r=BTreeMap::new();
        observe(&mut r,(1,0),10);observe(&mut r,(1,0),10);
        assert_eq!(r[&(1,0)].hits,1);
        observe(&mut r,(1,0),11);assert_eq!(r[&(1,0)].hits,2);
        observe(&mut r,(1,0),132);assert_eq!(r[&(1,0)].hits,1);
    }
    #[test] fn resident_proof_is_exact_and_allocation_scoped() {
        let c=Coverage(vec![(3,0,PAGE),(3,2*PAGE,3*PAGE),(4,0,PAGE)]);
        assert!(c.covers(3,10,PAGE));
        assert!(!c.covers(3,0,2*PAGE));
        assert!(!c.covers(5,0,PAGE));
        assert!(c.covers(4,0,PAGE));
    }
    #[test] fn gaps_do_not_refresh_gpu_owned_pages() {
        assert_eq!(gaps(PAGE/2,4*PAGE,[PAGE,2*PAGE].into_iter()),[(PAGE/2,PAGE),(3*PAGE,4*PAGE)]);
        assert!(gaps(PAGE+1,2*PAGE,[PAGE].into_iter()).is_empty());
        assert_eq!(gaps(0,4*PAGE,[PAGE,3*PAGE].into_iter()),[(0,PAGE),(2*PAGE,3*PAGE)]);
    }
    #[test] fn physical_identity_and_exact_ranges() {
        let mut s=State::default();
        s.physical.insert(PhysicalKey{generation:7,offset:0},10*PAGE);
        s.physical.insert(PhysicalKey{generation:7,offset:PAGE as u64},20*PAGE);
        s.physical.insert(PhysicalKey{generation:8,offset:0},30*PAGE);
        assert_eq!(physical_keys(&s,7,PAGE as u64-1,2),vec![10*PAGE,20*PAGE]);
        assert_eq!(physical_keys(&s,7,0,PAGE as u64),vec![10*PAGE]);
        assert_eq!(physical_keys(&s,8,0,1),vec![30*PAGE]);
        s.active.insert(1,AccessRange::Physical(7,1,2));
        assert!(active(&s,PageIdentity::Physical(PhysicalKey{generation:7,offset:0}),&[10*PAGE,20*PAGE]));
        assert!(!active(&s,PageIdentity::Physical(PhysicalKey{generation:8,offset:0}),&[30*PAGE]));
        s.active.insert(2,AccessRange::Virtual(20*PAGE+3,20*PAGE+4));
        assert!(active(&s,PageIdentity::Physical(PhysicalKey{generation:8,offset:0}),&[10*PAGE,20*PAGE]));
    }
    #[test] fn forced_cooldown_is_scoped_to_physical_identity_and_expires() {
        let mut s=State::default();
        let a=PhysicalKey{generation:7,offset:0};
        let b=PhysicalKey{generation:8,offset:0};
        forced_cooldown(&mut s,a,100);
        assert!(forced_hot(&s,a,100));
        assert!(forced_hot(&s,a,107));
        assert!(!forced_hot(&s,a,108));
        assert!(!forced_hot(&s,b,101));
    }
    #[test] fn extended_foreign_cooldown_does_not_shorten_existing_lease() {
        let mut s=State::default();
        let key=PhysicalKey{generation:7,offset:PAGE as u64};
        forced_cooldown_for(&mut s,key,100,120);
        forced_cooldown(&mut s,key,110);
        assert!(forced_hot(&s,key,219));
        assert!(!forced_hot(&s,key,220));
    }
    #[test] fn exact_presence_hash_keeps_same_page_stable() {
        assert_eq!(page_stripe((8*PAGE+3)/PAGE),page_stripe(8));
        assert_ne!(page_stripe(8),page_stripe(9));
    }
    #[test] fn scoped_fallback_keeps_unrelated_homes_and_deduplicates_aliases() {
        let aliases=BTreeMap::from([(PAGE,PAGE),(3*PAGE,PAGE),(5*PAGE,5*PAGE)]);
        assert_eq!(scoped_fallback_keys(&aliases,&[(0,PAGE),(2*PAGE,3*PAGE)]),Vec::<usize>::new());
        assert_eq!(scoped_fallback_keys(&aliases,&[(PAGE+4,PAGE+8),(3*PAGE,3*PAGE+1)]),vec![PAGE]);
        assert_eq!(scoped_fallback_keys(&aliases,&[(5*PAGE,6*PAGE),(PAGE,2*PAGE)]),vec![PAGE,5*PAGE]);
        assert!(scoped_fallback_keys(&aliases,&[(PAGE,PAGE)]).is_empty());
    }
    #[test] fn preflight_merges_only_requests_with_same_owner() {
        assert_eq!(joined_requests(vec![(Some(3),PAGE,2*PAGE),(None,0,PAGE),
            (Some(3),0,PAGE),(Some(4),PAGE,2*PAGE),(None,PAGE,3*PAGE)]),
            vec![(None,0,3*PAGE),(Some(3),0,2*PAGE),(Some(4),PAGE,2*PAGE)]);
    }
    #[test] fn owner_excludes_header_crossings_and_outside() {
        let mut s=State::default();
        s.allocations.insert(PAGE,Allocation{id:17,bytes:4*PAGE,alias:10*PAGE});
        assert!(owner(&s,PAGE,PAGE).is_none());
        assert_eq!(owner(&s,2*PAGE,PAGE),Some((17,11*PAGE)));
        assert!(owner(&s,4*PAGE,2*PAGE).is_none());
    }
}

#[cfg(test)]
#[test]
fn nrmb_ownership_capacity_tracks_native_buffers() {
    assert_eq!(nrmb_resident_limit(0,512),0);
    assert_eq!(nrmb_resident_limit(428<<20,512),428*16);
    assert_eq!(nrmb_resident_limit(689<<20,512),512*16);
    assert_eq!(nrmb_resident_limit(63<<20,512),63*16);
}

#[cfg(test)]
#[test]
fn nrmb_handoff_requires_one_consumer_coordinate() {
    let mut m=BTreeMap::new();
    merge_native_target(&mut m,1,Some((7,0x10000)));
    merge_native_target(&mut m,1,Some((7,0x10000)));
    assert_eq!(m[&1],Some((7,0x10000)));
    merge_native_target(&mut m,1,Some((7,0x20000)));
    merge_native_target(&mut m,1,Some((7,0x10000)));
    assert_eq!(m[&1],None);
    merge_native_target(&mut m,2,None);
    merge_native_target(&mut m,2,Some((7,0x10000)));
    assert_eq!(m[&2],None);
    merge_native_target(&mut m,3,Some((7,0x10000)));
    merge_native_target(&mut m,3,Some((8,0x10000)));
    assert_eq!(m[&3],None);
}
