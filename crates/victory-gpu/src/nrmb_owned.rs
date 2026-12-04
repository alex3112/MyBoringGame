//! NRMB source-owned RAGE buffer storage. The allocation/free hook owns
//! the guest address; D3D12 consumers use the same canonical native heap.
//! Unknown/external contracts still use the original allocator. Local
//! candidates use independent physical pages and the existing guarded
//! DEFAULT owner until that producer/consumer engine is fully migrated.
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,OnceLock,Weak};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::{Acquire,Release,Relaxed}};
use crate::nrmb_source::AllocationRequest;
use crate::nrmb_home::{SharedBacking,REGISTRY};
use crate::vum::MappingTicket;
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE,CloseHandle};
use windows_sys::Win32::System::{Memory as mem,Threading::GetCurrentProcess};

const PAGE:usize=64<<10;
const MAX_SHARED:usize=64<<20;
const MAX_LOCAL:usize=128<<20;
const SLAB_BYTES:usize=1<<20;
const SLAB_ALIGNMENT:usize=256;
static LIVE_SHARED:AtomicU64=AtomicU64::new(0);
static LIVE:AtomicU64=AtomicU64::new(0);
static LOCAL_CHARGE:AtomicU64=AtomicU64::new(0);
static STATS:[AtomicU64;18]=[const{AtomicU64::new(0)};18];
pub(crate) const COLUMNS:[&str;18]=[
    "nrmb_owned_allocator_attempts_cumulative","nrmb_owned_allocator_refusals_cumulative",
    "nrmb_owned_shared_created_cumulative","nrmb_owned_shared_bytes_cumulative",
    "nrmb_owned_local_source_created_cumulative","nrmb_owned_local_source_bytes_cumulative",
    "nrmb_owned_live_allocations","nrmb_owned_live_logical_bytes",
    "nrmb_owned_frees_cumulative","nrmb_owned_shared_legacy_adapters_cumulative",
    "nrmb_owned_shared_resource_bindings_cumulative","nrmb_owned_shared_direct_resolutions_cumulative",
    "nrmb_owned_allocator_callsite_refusals_cumulative",
    "nrmb_shared_slabs_created_cumulative",
    "nrmb_shared_slabs_live_capacity_bytes",
    "nrmb_shared_slab_allocations_cumulative",
    "nrmb_shared_slab_requested_bytes_cumulative",
    "nrmb_shared_slabs_retired_cumulative",
];
pub(crate) fn audit()->[u64;18]{STATS.each_ref().map(|n|n.load(Relaxed))}
static WATER:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
pub(crate) const WATER_COLUMNS:[&str;8]=[
    "nrmb_water_one_home_created_cumulative",
    "nrmb_water_one_home_live",
    "nrmb_water_one_home_logical_bytes_live",
    "nrmb_water_one_home_device_bindings_cumulative",
    "nrmb_water_one_home_compat_promotions_cumulative",
    "nrmb_water_one_home_uav_descriptors_cumulative",
    "nrmb_water_one_home_uav_accesses_cumulative",
    "nrmb_water_one_home_write_ranges_cumulative",
];
pub(crate) fn water_audit()->[u64;8]{WATER.each_ref().map(|n|n.load(Relaxed))}
pub(crate) fn water_note(index:usize){WATER[index].fetch_add(1,Relaxed);}
// Generic source-owned shared UAVs: the existing water experiment is a
// subset of this route, not a prerequisite for native resource ownership.
static SHARED_UAV:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
pub(crate) const SHARED_UAV_COLUMNS:[&str;8]=[
    "nrmb_shared_uav_created_cumulative","nrmb_shared_uav_live",
    "nrmb_shared_uav_logical_bytes_live","nrmb_shared_uav_device_bindings_cumulative",
    "nrmb_shared_uav_compat_promotions_cumulative","nrmb_shared_uav_descriptors_cumulative",
    "nrmb_shared_uav_accesses_cumulative","nrmb_shared_uav_write_ranges_cumulative",
];
pub(crate) fn shared_uav_audit()->[u64;8]{SHARED_UAV.each_ref().map(|n|n.load(Relaxed))}
pub(crate) fn note_shared_uav(index:usize,address:u64,len:u64){
    SHARED_UAV[index].fetch_add(1,Relaxed);
    if WATER[1].load(Acquire)!=0 && lookup(address,len).is_some_and(|o|o.water_argument){
        water_note(index);
    }
}
fn generic_uav_contract(r:AllocationRequest)->bool{
    // Do not widen placement or admit unknown usage bit 0x10. The
    // storage must already qualify as dedicated CPU-visible shared RAM.
    class(r)==Class::Shared && r.flags==0 && r.usage&0x80!=0
        && r.usage&0x10==0 && r.raw!=0 && r.capacity>=r.width
        && r.width>=r.raw && r.capacity<=MAX_SHARED as u64
}
fn generic_uav_source(r:AllocationRequest)->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    generic_uav_contract(r) && !crate::picked::on()
        && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_SHARED_UAV").is_some_and(|v|v=="1"))
}
fn water_shape(r:AllocationRequest)->bool{
    r.usage==0x90 && r.flags==0 && r.selector==1
        && matches!(r.raw,64|96) && r.width==r.raw && r.capacity==r.raw
}
fn water_source(r:AllocationRequest)->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    water_shape(r) && crate::nrmb_source::water_argument_active()
        && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_WATER_SHARED").is_some_and(|v|v=="1"))
        // Picked UAV tracking is still a legacy, address-wide path.
        && !crate::picked::on()
}
pub fn enabled()->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_SOURCE_ALLOCATOR").is_none_or(|v|v!="0"))
        && crate::shadow::one_home_on()
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Class{Shared,Local}
fn class(r:AllocationRequest)->Class{
    // A transfer-style request or small CPU-readable buffer can use the
    // same physical bytes for CPU and GPU. This is a placement policy, not
    // a proof that a non-UAV buffer is never written through an alias.
    let transfer=(r.usage==0x100 || r.usage&0x200!=0)&&matches!(r.flags,1|2);
    if transfer || r.width<PAGE as u64 || (r.usage&0x80==0 && r.width<=1<<20){
        Class::Shared
    }else{Class::Local}
}
fn candidate(r:AllocationRequest)->bool{
    r.width!=0 && r.capacity>=r.width && (r.usage&0x10==0 || water_source(r)) &&
        match class(r){
            // Small shared buffers are suballocated, not rounded to one
            // imported 64 KiB section each.
            Class::Shared=>r.capacity<=MAX_SHARED as u64,
            Class::Local=>r.width>=PAGE as u64 && r.capacity<=MAX_LOCAL as u64,
        }
}
pub fn callsite_refused(){STATS[12].fetch_add(1,Relaxed);}
pub fn eligible(flags:u8,selector:u8,bytes:u64,alignment:u64)->bool{
    enabled() && crate::nrmb_source::allocation_request(flags,selector,bytes,alignment).is_some_and(candidate)
}
// Monotonic native slabs: every suballocation has an exact logical extent
// in OWNED and an offset into one physical D3D12 resource. Freed bytes are
// NEVER reused while any allocation in the slab remains live. This avoids
// guessing whether a recorded descriptor or a GPU flight still reads them.
// When the final allocation is freed, the existing section retirement
// protocol keeps the native owner alive through recorded lists/fences.
#[derive(Default)]
struct SlabState { next:usize, live:usize, retired:bool }
impl SlabState {
    fn reserve(&mut self,bytes:usize)->Option<usize>{
        if self.retired || bytes==0{return None;}
        let start=self.next.checked_next_multiple_of(SLAB_ALIGNMENT)?;
        let end=start.checked_add(bytes)?.checked_next_multiple_of(SLAB_ALIGNMENT)?;
        if end>SLAB_BYTES{return None;}
        self.next=end;
        self.live+=1;
        Some(start)
    }
    fn free(&mut self)->bool{
        assert!(self.live!=0 && !self.retired,"NRMB slab lifetime");
        self.live-=1;
        if self.live==0{self.retired=true;true}else{false}
    }
}
struct SharedSlab {
    owner:Arc<SharedBacking>,
    section:usize,
    generation:u64,
    state:Mutex<SlabState>,
}
static ACTIVE_SLAB:Mutex<Option<Weak<SharedSlab>>>=Mutex::new(None);
enum Storage {
    Shared { owner:Arc<SharedBacking>,section:usize,generation:u64,slab:Option<Arc<SharedSlab>> },
    Local { pages:Vec<usize>,capacity:usize },
}
struct Owned{
    base:usize,width:u64,selector:u8,storage:Storage,
    water_argument:bool,shared_uav:bool,
    live:Arc<AtomicBool>,promoted:AtomicBool,gate:Mutex<()>,
}
static OWNED:Mutex<BTreeMap<usize,Arc<Owned>>>=Mutex::new(BTreeMap::new());
fn lookup(address:u64,len:u64)->Option<Arc<Owned>>{
    if LIVE.load(Relaxed)==0 || len==0{return None;}
    let at=usize::try_from(address).ok()?;
    let map=OWNED.lock().unwrap_or_else(|e|e.into_inner());
    let (&base,o)=map.range(..=at).next_back()?;
    if !o.live.load(Acquire) || (at-base) as u64>=o.width
        || ((at-base) as u64).checked_add(len)?>o.width{return None;}
    Some(o.clone())
}
fn shared_home(size:usize)->Option<(Arc<SharedBacking>,usize,u64)>{
    let base=crate::vum::allocate_rage_shared(size)?;
    let result={
        let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        registry.dedicated.get(&base).and_then(|v|{
            let (owner,_)=registry.resolve_dedicated(base,size as u64)?;
            Some((owner,v.handle,v.generation))
        })
    };
    if result.is_none() && !crate::vum::release(base){
        crate::host::fail(format_args!("NRMB source shared rollback failed"));
    }
    result
}
fn slab_slot(slab:Arc<SharedSlab>,size:usize)->Option<(usize,Storage)>{
    let offset=slab.state.lock().unwrap_or_else(|e|e.into_inner()).reserve(size)?;
    let address=slab.owner.base+offset;
    STATS[15].fetch_add(1,Relaxed);
    STATS[16].fetch_add(size as u64,Relaxed);
    Some((address,Storage::Shared{owner:slab.owner.clone(),section:slab.section,
        generation:slab.generation,slab:Some(slab)}))
}
fn make_shared(size:usize,slab_allowed:bool)->Option<(usize,Storage)>{
    // Do not share a D3D12 resource between a GPU-writable source
    // allocation and unrelated read-only allocations in a slab.
    if slab_allowed && size<PAGE {
        let active=ACTIVE_SLAB.lock().unwrap_or_else(|e|e.into_inner()).as_ref().and_then(Weak::upgrade);
        if let Some(slab)=active && let Some(slot)=slab_slot(slab,size){return Some(slot);}
        // Never hold ACTIVE_SLAB across mapping/registry operations.
        let (owner,section,generation)=shared_home(SLAB_BYTES)?;
        let slab=Arc::new(SharedSlab{owner,section,generation,state:Mutex::default()});
        STATS[13].fetch_add(1,Relaxed);
        STATS[14].fetch_add(SLAB_BYTES as u64,Relaxed);
        let slot=slab_slot(slab.clone(),size).expect("fresh slab fits a small source allocation");
        *ACTIVE_SLAB.lock().unwrap_or_else(|e|e.into_inner())=Some(Arc::downgrade(&slab));
        return Some(slot);
    }
    let (owner,section,generation)=shared_home(size)?;
    Some((owner.base,Storage::Shared{owner,section,generation,slab:None}))
}

// Source-owned local buffers get independent 64 KiB section identities.
// This is the same OS placeholder contract already probed by nrmb_ram.
// The creator's real CPU accesses remain valid. Complete pages may be
// released only by the existing queue-ordered resident authority engine.
fn release_views(base:usize,capacity:usize,pages:&[usize],splits:usize){
    let process=unsafe{GetCurrentProcess()};
    for (i,&token) in pages.iter().enumerate(){
        let at=base+i*PAGE;
        let view=mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:at as *mut _};
        if unsafe{mem::UnmapViewOfFile2(process,view,mem::MEM_PRESERVE_PLACEHOLDER)}==0 {
            crate::host::fail(format_args!("NRMB source local unmap failed at {at:#x}"));
        }
        crate::nrmb_ram::destroy(token);
    }
    if splits!=0 && unsafe{mem::VirtualFree(base as *mut _,capacity,mem::MEM_RELEASE|1)}==0 {
        crate::host::fail(format_args!("NRMB source local placeholder coalesce failed"));
    }
    if unsafe{mem::VirtualFree(base as *mut _,0,mem::MEM_RELEASE)}==0 {
        crate::host::fail(format_args!("NRMB source local reservation release failed"));
    }
}
fn make_local(size:usize)->Option<(usize,Storage)>{
    let capacity=size.checked_next_multiple_of(PAGE)?;
    if capacity>MAX_LOCAL || !crate::nrmb_ram::available_for(capacity/PAGE){return None;}
    let limit=crate::nrmb_ram::source_capacity_bytes();
    LOCAL_CHARGE.fetch_update(Acquire,Relaxed,|n|n.checked_add(capacity as u64).filter(|&v|v<=limit)).ok()?;
    let process=unsafe{GetCurrentProcess()};
    let mut requirements=mem::MEM_ADDRESS_REQUIREMENTS{
        LowestStartingAddress:(1usize<<32) as *mut _,
        HighestEndingAddress:((1usize<<40)-1) as *mut _,Alignment:0,
    };
    let mut parameter=mem::MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield=mem::MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer=(&raw mut requirements).cast();
    let base=unsafe{mem::VirtualAlloc2(process,std::ptr::null(),capacity,
        mem::MEM_RESERVE|mem::MEM_RESERVE_PLACEHOLDER,mem::PAGE_NOACCESS,&mut parameter,1)} as usize;
    if base==0{LOCAL_CHARGE.fetch_sub(capacity as u64,Release);return None;}
    let mut pages=Vec::with_capacity(capacity/PAGE);
    let mut splits=0usize;
    let made=(||->Option<()>{
        for offset in (0..capacity).step_by(PAGE){
            let at=base+offset;
            if offset+PAGE<capacity {
                if unsafe{mem::VirtualFree(at as *mut _,PAGE,mem::MEM_RELEASE|mem::MEM_PRESERVE_PLACEHOLDER)}==0{return None;}
                splits+=1;
            }
            let handle=unsafe{mem::CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),
                mem::PAGE_READWRITE|mem::SEC_RESERVE,0,PAGE as u32,std::ptr::null())};
            if handle.is_null(){return None;}
            let Some(token)=crate::nrmb_ram::register(handle as usize) else {
                unsafe{CloseHandle(handle);};return None;
            };
            let view=unsafe{mem::MapViewOfFile3(handle,process,at as *const _,0,PAGE,
                mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READWRITE,std::ptr::null_mut(),0)};
            if view.Value as usize!=at {
                if !view.Value.is_null(){crate::host::fail(format_args!("NRMB source local unexpected view address"));}
                crate::nrmb_ram::destroy(token);return None;
            }
            pages.push(token);
            if unsafe{mem::VirtualAlloc(at as *const _,PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE)} as usize!=at{return None;}
        }
        Some(())
    })();
    if made.is_none(){
        release_views(base,capacity,&pages,splits);
        LOCAL_CHARGE.fetch_sub(capacity as u64,Release);
        return None;
    }
    // Publish only the complete allocation, with one identity per page.
    {
        let _mapping=crate::watch::title_memory_remapping();
        crate::watch::title_memory_remapped(base,capacity);
        for (i,&token) in pages.iter().enumerate(){
            crate::inplace::title_memory_section(token,PAGE as u64,false);
            crate::inplace::title_memory_view(base+i*PAGE,PAGE,token,0);
        }
    }
    Some((base,Storage::Local{pages,capacity}))
}
pub fn allocate(flags:u8,selector:u8,bytes:u64,alignment:u64)->Option<usize>{
    if !enabled(){return None;}
    let r=crate::nrmb_source::allocation_request(flags,selector,bytes,alignment)?;
    if !candidate(r){return None;}
    STATS[0].fetch_add(1,Relaxed);
    let size=usize::try_from(r.capacity).ok()?;
    let c=class(r);
    let made=match c{
        Class::Shared=>make_shared(size,r.usage&0x80==0),
        Class::Local=>make_local(size),
    };
    let Some((base,storage))=made else {STATS[1].fetch_add(1,Relaxed);return None;};
    let water_argument=water_source(r);
    let shared_uav=(water_argument || generic_uav_source(r))
        && matches!(&storage,Storage::Shared{slab:None,..});
    let owner=Arc::new(Owned{base,width:r.width,selector,storage,water_argument,shared_uav,live:Arc::new(AtomicBool::new(true)),
        promoted:AtomicBool::new(false),gate:Mutex::new(())});
    {
        let mut map=OWNED.lock().unwrap_or_else(|e|e.into_inner());
        assert!(map.insert(base,owner).is_none(),"NRMB source address reused while live");
        LIVE.fetch_add(1,Release);
        if c==Class::Shared{LIVE_SHARED.fetch_add(1,Release);}
    }
    crate::nrmb_source::allocation_consumed();
    if shared_uav{
        SHARED_UAV[0].fetch_add(1,Relaxed);
        SHARED_UAV[1].fetch_add(1,Release);
        SHARED_UAV[2].fetch_add(r.width,Relaxed);
    }
    if water_argument{
        WATER[0].fetch_add(1,Relaxed);
        WATER[1].fetch_add(1,Release);
        WATER[2].fetch_add(r.width,Relaxed);
        tracing::info!(base,width=r.width,source=?crate::nrmb_source::current(),
            "NRMB water argument allocated at RAGE source: one native shared home");
    }
    let n=if c==Class::Shared{2}else{4};
    STATS[n].fetch_add(1,Relaxed);STATS[n+1].fetch_add(r.width,Relaxed);
    STATS[6].fetch_add(1,Relaxed);STATS[7].fetch_add(r.width,Relaxed);
    Some(base)
}
// Native free never invokes the title's unrelated allocator. Remove the
// source identity first, then release the mapping, outside the ledger lock.
pub fn free(selector:u8,address:usize)->bool{
    if LIVE.load(Acquire)==0{return false;}
    let allocation=OWNED.lock().unwrap_or_else(|e|e.into_inner()).remove(&address);
    let Some(o)=allocation else{return false;};
    let _gate=o.gate.lock().unwrap_or_else(|e|e.into_inner());
    o.live.store(false,Release);
    if matches!(&o.storage,Storage::Shared{..}){
        crate::descriptor::host::native_source_gone(address);
    }
    if o.shared_uav{
        SHARED_UAV[1].fetch_sub(1,Release);
        SHARED_UAV[2].fetch_sub(o.width,Relaxed);
    }
    if o.water_argument{
        WATER[1].fetch_sub(1,Release);
        WATER[2].fetch_sub(o.width,Relaxed);
    }
    if selector!=o.selector{
        tracing::warn!(selector,original=o.selector,address,"NRMB source free selector changed; ownership is the allocation");
    }
    match &o.storage{
        Storage::Shared{slab,..}=>{
            LIVE_SHARED.fetch_sub(1,Release);
            if o.promoted.load(Acquire){crate::shadow::unregister(address,address as u64);}
            if let Some(slab)=slab {
                // Do not unmap a whole shared slab for one logical free.
                // Retirement runs only in the source-free path, outside
                // the slab mutex; a last Arc drop on a render thread must
                // never invoke the mapping writer.
                let retired=slab.state.lock().unwrap_or_else(|e|e.into_inner()).free();
                if retired {
                    if !crate::vum::release(slab.owner.base){
                        crate::host::fail(format_args!("NRMB shared slab retirement failed"));
                    }
                    STATS[14].fetch_sub(SLAB_BYTES as u64,Relaxed);
                    STATS[17].fetch_add(1,Relaxed);
                }
            } else if !crate::vum::release(address){
                crate::host::fail(format_args!("NRMB source shared free failed"));
            }
        }
        Storage::Local{pages,capacity}=>{
            let _mapping=crate::watch::title_memory_remapping();
            // Restores released pages and settles any live producer before
            // closing its section. The ordinary device Release precedes
            // this free in the verified RAGE destruction contract.
            crate::watch::title_memory_unmapping(address,*capacity);
            for &token in pages{crate::inplace::title_memory_section_gone(token);}
            release_views(address,*capacity,pages,pages.len().saturating_sub(1));
            LOCAL_CHARGE.fetch_sub(*capacity as u64,Release);
        }
    }
    LIVE.fetch_sub(1,Release);
    STATS[6].fetch_sub(1,Relaxed);STATS[7].fetch_sub(o.width,Relaxed);STATS[8].fetch_add(1,Relaxed);
    true
}
// The allocation lifetime is narrower than its physical section (slabs).
// A weak lease never keeps a guest allocation alive past RAGE free.
pub(crate) fn shared_lifetime(owner:&Arc<SharedBacking>,ticket:MappingTicket)->Option<(usize,Weak<AtomicBool>)>{
    let o=lookup(ticket.start,ticket.len)?;
    let Storage::Shared{owner:actual,section,generation,..}=&o.storage else{return None;};
    if !Arc::ptr_eq(actual,owner) || (*section,*generation)!=(ticket.section,ticket.generation)
        || ticket.start.checked_sub(owner.base as u64)?!=ticket.offset{return None;}
    Some((o.base,Arc::downgrade(&o.live)))
}
pub(crate) fn direct_shared(address:u64,len:u64,alignment:u64)->Option<(Arc<SharedBacking>,u64,MappingTicket)>{
    if LIVE_SHARED.load(Acquire)==0 || alignment==0{return None;}
    let o=lookup(address,len)?;
    let Storage::Shared{owner,section,generation,..}=&o.storage else{return None;};
    // The logical bounds were proved by lookup; physical offset belongs
    // to the containing native allocation, not the suballocation start.
    let offset=address.checked_sub(owner.base as u64)?;
    let gpu=owner.gpu.checked_add(offset)?;
    if gpu%alignment!=0{return None;}
    let ticket=MappingTicket{section:*section,generation:*generation,start:address,len,offset};
    STATS[11].fetch_add(1,Relaxed);
    Some((owner.clone(),gpu,ticket))
}
// Direct writable access is an allocation capability. It belongs to
// the exact live source owner, not to the resource's name or dimensions.
// Never widen the logical allocation to its rounded physical section.
pub(crate) fn direct_shared_uav(address:u64,len:u64,alignment:u64)
    ->Option<(Arc<SharedBacking>,u64,MappingTicket)>{
    if SHARED_UAV[1].load(Acquire)==0 || alignment==0{return None;}
    let o=lookup(address,len)?;
    if !o.shared_uav{return None;}
    let Storage::Shared{owner,section,generation,slab:None}=&o.storage else{return None;};
    let offset=address.checked_sub(owner.base as u64)?;
    let gpu=owner.gpu.checked_add(offset)?;
    let ticket=MappingTicket{section:*section,generation:*generation,start:address,len,offset};
    if gpu%alignment!=0 || !ticket.current(){return None;}
    Some((owner.clone(),gpu,ticket))
}
pub(crate) fn shared_uav_extent(address:u64,len:u64)->bool{
    if SHARED_UAV[1].load(Acquire)==0{return false;}
    lookup(address,len).is_some_and(|o|o.shared_uav && o.base as u64==address && o.width==len)
}
pub(crate) fn shared_extent(address:u64,len:u64)->Option<(u64,u64)>{
    if LIVE_SHARED.load(Acquire)==0{return None;}
    let o=lookup(address,len.max(1))?;
    matches!(&o.storage,Storage::Shared{..}).then_some((o.base as u64,o.width))
}
pub(crate) fn note_resource(){STATS[10].fetch_add(1,Relaxed);}
// Compatibility adapter creation is explicit, never a second allocation:
// Shadow::shared resolves this exact dedicated section. Only consumers
// not yet converted (e.g. GPU writes/copies) request the adapter.
pub(crate) fn promote(address:u64,len:u64)->bool{
    if LIVE_SHARED.load(Acquire)==0{return false;}
    let Some(o)=lookup(address,len.max(1)) else{return false;};
    if !matches!(&o.storage,Storage::Shared{..}){return false;}
    let _gate=o.gate.lock().unwrap_or_else(|e|e.into_inner());
    if !o.live.load(Acquire){return false;}
    if !o.promoted.swap(true,Release){
        // Identity is the unique low source VA, not a COM pointer.
        // register is metadata only; placement resolves the same section.
        crate::shadow::register(o.base,o.base as u64,o.width,crate::vum::placement::Intent::GpuReadMostly);
        STATS[9].fetch_add(1,Relaxed);
        if o.shared_uav{SHARED_UAV[4].fetch_add(1,Relaxed);}
        if o.water_argument{
            water_note(4);
            tracing::warn!(address, len, "NRMB water argument: zero-copy legacy adapter requested");
        }
    }
    true
}
#[cfg(test)]
mod tests{
    use super::*;
    fn request(usage:u16,flags:u8,bytes:u64)->AllocationRequest{
        AllocationRequest{raw:bytes,width:bytes,capacity:bytes,flags,selector:0,usage}
    }
    #[test]fn source_policy_is_not_gpu_exclusivity(){
        assert_eq!(class(request(0x100,1,2<<20)),Class::Shared);
        assert_eq!(class(request(1,0,1<<20)),Class::Shared);
        assert_eq!(class(request(0x80,0,1<<20)),Class::Local);
        assert_eq!(class(request(1,0,2<<20)),Class::Local);
        assert!(!candidate(request(0x10,0,1<<20)));
        assert!(candidate(request(0x80,0,32<<20)));
        assert!(!candidate(request(0x80,0,256<<20)));
        assert!(candidate(request(1,0,32)));
        assert!(candidate(request(0x80,0,32)));
        assert_eq!(class(request(0x80,0,32)),Class::Shared);
    }
    #[test]fn water_shape_is_not_general_uav_admission(){
        let mut r=request(0x90,0,96);r.selector=1;
        assert!(water_shape(r));
        assert!(!candidate(r)); // shape alone does not grant allocation
        r.width=64;assert!(!water_shape(r));
        r.width=96;r.usage=0x80;assert!(!water_shape(r));
    }
    #[test]fn generic_uav_contract_depends_on_storage_not_game_family(){
        assert!(generic_uav_contract(request(0x80,0,320)));
        assert!(generic_uav_contract(request(0x81,0,4096)));
        assert!(!generic_uav_contract(request(0x90,0,320)));
        assert!(!generic_uav_contract(request(1,0,320)));
        assert!(!generic_uav_contract(request(0x80,1,320)));
        assert!(!generic_uav_contract(request(0x80,0,2<<20)));
    }
    #[test]fn slabs_do_not_reuse_retired_gpu_ranges(){
        let mut slab=SlabState::default();
        assert_eq!(slab.reserve(17),Some(0));
        assert_eq!(slab.reserve(256),Some(256));
        assert!(!slab.free());
        assert_eq!(slab.reserve(1),Some(512));
        assert_eq!(slab.reserve(SLAB_BYTES),None);
        assert!(!slab.free());
        assert!(slab.free());
        assert_eq!(slab.reserve(16),None);
    }
}
