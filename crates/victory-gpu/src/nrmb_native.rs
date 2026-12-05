//! Creation-time native transfer storage. Unlike NativeGpuBacking this
//! object does not contain a Shadow, a VUM home or a guest RAM mirror.
//! Explicit committed UPLOAD/READBACK buffers use their persistent
//! D3D12 mapping as their single CPU-visible allocation.
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::{Acquire,Release,Relaxed}};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum TransferClass {Upload,Readback}
impl TransferClass {
    pub(crate) fn from_heap(heap:u32)->Option<Self> {
        match heap {2=>Some(Self::Upload),3=>Some(Self::Readback),_=>None}
    }
    fn heap(self)->u32 {match self {Self::Upload=>2,Self::Readback=>3}}
}

static NEXT:AtomicU64=AtomicU64::new(1);
static STATS:[AtomicU64;12]=[const{AtomicU64::new(0)};12];
pub(crate) const COLUMNS:[&str;12]=[
    "nrmb_direct_transfer_attempts_cumulative",
    "nrmb_direct_transfer_refused_cumulative",
    "nrmb_direct_upload_created_cumulative",
    "nrmb_direct_readback_created_cumulative",
    "nrmb_direct_transfer_live_count",
    "nrmb_direct_transfer_live_capacity_bytes",
    "nrmb_direct_transfer_legacy_promotions_cumulative",
    "nrmb_direct_upload_texture_copies_cumulative",
    "nrmb_direct_upload_texture_bytes_cumulative",
    "nrmb_direct_readback_texture_copies_cumulative",
    "nrmb_direct_readback_texture_bytes_cumulative",
    "nrmb_direct_transfer_legacy_copy_fallbacks_cumulative",
];
pub(crate) fn audit()->[u64;12] {STATS.each_ref().map(|n|n.load(Relaxed))}
pub(crate) fn enabled()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_DIRECT_TRANSFER").is_some_and(|v|v=="1"))
}

pub(crate) struct Transfer {
    pub(crate) id:u64,
    pub(crate) class:TransferClass,
    pub(crate) buffer:ID3D12Resource,
    // These are intentionally distinct. Keep the existing guest contract
    // (the CPU mapping doubles as the guest's logical VA for these heaps).
    // Only the native resource/address is used in direct host commands.
    pub(crate) cpu:usize,
    pub(crate) gpu:u64,
    pub(crate) width:u64,
    pub(crate) capacity:u64,
    legacy:AtomicBool,
    legacy_gate:Mutex<()>,
}

impl Transfer {
    pub(crate) fn new(class:TransferClass,width:u64,capacity:u64,alignment:u64)->Option<Arc<Self>> {
        STATS[0].fetch_add(1,Relaxed);
        let create=||->Option<Arc<Self>> {
            if width==0 || width>capacity || capacity>usize::MAX as u64
                || alignment==0 || !alignment.is_power_of_two() {return None;}
            let host=crate::host::existing_host()?;
            let (buffer,cpu)=match class {
                TransferClass::Upload=>host.upload_buffer(capacity)?,
                TransferClass::Readback=>{
                    let buffer=host.read_back_buffer(capacity)?;
                    let mut cpu=std::ptr::null_mut();
                    unsafe {buffer.Map(0,None,Some(&mut cpu)).ok()?;}
                    (buffer,cpu.cast::<u8>())
                }
            };
            let cpu=cpu as usize;
            if cpu==0 || (cpu as u64)%alignment!=0 || (cpu as u64).checked_add(capacity).is_none() {
                tracing::warn!(cpu,capacity,alignment,?class,"NRMB direct transfer mapping refused: guest alignment");
                return None;
            }
            // D3D12 committed allocations here are zero initialized (no
            // CREATE_NOT_ZEROED flag). Map stays valid until the last COM
            // reference; do not Unmap on logical guest Release.
            let gpu=unsafe{buffer.GetGPUVirtualAddress()};
            let id=NEXT.fetch_add(1,Relaxed);
            STATS[match class {TransferClass::Upload=>2,TransferClass::Readback=>3}].fetch_add(1,Relaxed);
            STATS[4].fetch_add(1,Relaxed);
            STATS[5].fetch_add(capacity,Relaxed);
            crate::nrmb_source::note_transfer(class.heap());
            tracing::info!(id,?class,source=?crate::nrmb_source::current(),cpu=format_args!("{cpu:#x}"),gpu=format_args!("{gpu:#x}"),width,capacity,
                "NRMB direct transfer created (one persistent native mapping)");
            Some(Arc::new(Self{id,class,buffer,cpu,gpu,width,capacity,legacy:AtomicBool::new(false),legacy_gate:Mutex::new(())}))
        };
        let result=create();
        if result.is_none(){STATS[1].fetch_add(1,Relaxed);}
        result
    }
    pub(crate) fn direct(&self,class:TransferClass)->bool {
        self.class==class && !self.legacy.load(Acquire)
    }
    pub(crate) fn contains(&self,offset:u64,bytes:u64)->bool {
        bytes!=0 && offset.checked_add(bytes).is_some_and(|end|end<=self.width)
    }
    pub(crate) fn note_texture_copy(&self,bytes:u64) {
        let i=match self.class {TransferClass::Upload=>7,TransferClass::Readback=>9};
        STATS[i].fetch_add(1,Relaxed);
        STATS[i+1].fetch_add(bytes,Relaxed);
    }
    pub(crate) fn note_copy_fallback(&self){STATS[11].fetch_add(1,Relaxed);}
}
impl Drop for Transfer {
    fn drop(&mut self) {
        STATS[4].fetch_sub(1,Relaxed);
        STATS[5].fetch_sub(self.capacity,Relaxed);
        // Release of the last native COM reference releases its mapping.
    }
}

#[derive(Clone)]
pub(crate) struct Entry {object:usize,owner:Arc<Transfer>}

pub(crate) fn attach(object:usize,owner:&Arc<Transfer>)->bool {
    let start=owner.cpu as u64;
    let end=start+owner.capacity;
    let mut registry=crate::nrmb_home::REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    if registry.transfers.range(..end).next_back().is_some_and(|(&a,e)|a+e.owner.capacity>start) {
        return false;
    }
    registry.transfers.insert(start,Entry{object,owner:owner.clone()});
    true
}

pub(crate) fn detach(object:usize,owner:&Arc<Transfer>) {
    let _gate=owner.legacy_gate.lock().unwrap_or_else(|e|e.into_inner());
    let start=owner.cpu as u64;
    let removed={
        let mut registry=crate::nrmb_home::REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        if registry.transfers.get(&start).is_some_and(|e|e.object==object && e.owner.id==owner.id){
            registry.transfers.remove(&start);
            true
        }else{false}
    };
    if removed {
        crate::descriptor::host::native_upload_gone(owner.id);
        if owner.legacy.load(Acquire){crate::shadow::unregister(object,start);}
    }
}

fn lookup(address:u64)->Option<(u64,Entry)>{
    if !enabled() || STATS[4].load(Relaxed)==0{return None;}
    let registry=crate::nrmb_home::REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    let (&start,entry)=registry.transfers.range(..=address).next_back()?;
    Some((start,entry.clone()))
}

// Exact standalone transfer identity for a descriptor lifetime proof.
// No Shadow, physical mapping ticket, or CPU data read is involved.
pub(crate) fn upload_identity_current(base:u64,id:u64)->bool {
    let registry=crate::nrmb_home::REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    registry.transfers.get(&base).is_some_and(|entry|
        entry.owner.id==id && entry.owner.direct(TransferClass::Upload))
}

/// Explicit native UPLOAD, bounded by the logical allocation, never by its
/// rounded capacity. READBACK and promoted allocations cannot enter.
pub(crate) fn direct_upload(address:u64,len:u64,alignment:u64)->Option<(Arc<Transfer>,u64)>{
    let (start,entry)=lookup(address)?;
    let owner=entry.owner;let offset=address-start;
    if alignment==0 || !owner.direct(TransferClass::Upload) || !owner.contains(offset,len){return None;}
    let gpu=owner.gpu.checked_add(offset)?;
    if gpu%alignment!=0{return None;}
    Some((owner,gpu))
}
pub(crate) fn direct_root_constant(address:u64)->Option<(Arc<Transfer>,u64)>{
    direct_upload(address,64<<10,256)
}

// Root SRVs/CBVs may name a point within an explicit native allocation.
// Bound by its logical width, not the rounded D3D12 capacity.
pub(crate) fn direct_upload_tail(address:u64,limit:u64,alignment:u64)->Option<(Arc<Transfer>,u64,u64)>{
    let (start,entry)=lookup(address)?;
    let owner=entry.owner;
    let len=crate::nrmb_home::bounded_root_tail(start,owner.width,address,limit)?;
    if alignment==0 || !owner.direct(TransferClass::Upload){return None;}
    let gpu=owner.gpu.checked_add(address-start)?;
    if gpu%alignment!=0{return None;}
    Some((owner,gpu,len))
}

// Compatibility is explicit and serialized against detach. Never call
// Shadow while holding the canonical NRMB registry mutex.
pub(crate) fn promote(address:u64,len:u64)->bool {
    let Some((start,entry))=lookup(address) else{return false;};
    if !entry.owner.contains(address-start,len.max(1)){return false;}
    let _gate=entry.owner.legacy_gate.lock().unwrap_or_else(|e|e.into_inner());
    {
        let registry=crate::nrmb_home::REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        if !registry.transfers.get(&start).is_some_and(|e|e.object==entry.object&&e.owner.id==entry.owner.id){return false;}
    }
    if !entry.owner.legacy.load(Acquire){
        crate::shadow::register_transfer(entry.object,start,entry.owner.width,
            crate::vum::placement::Intent::from_resource(entry.owner.class.heap(),0),entry.owner.clone());
        entry.owner.legacy.store(true,Release);
        crate::descriptor::host::native_upload_gone(entry.owner.id);
        STATS[6].fetch_add(1,Relaxed);
        tracing::warn!(id=entry.owner.id,address,len,"NRMB direct transfer: unexpected legacy GPU binding, compatibility promotion");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_transfer_heaps_are_supported() {
        assert_eq!(TransferClass::from_heap(2),Some(TransferClass::Upload));
        assert_eq!(TransferClass::from_heap(3),Some(TransferClass::Readback));
        assert_eq!(TransferClass::from_heap(1),None);
        assert_eq!(TransferClass::from_heap(4),None);
    }
}

// Independent GPU-only-at-creation owner for the verified committed
// display branch. A reserved logical address is not a CPU allocation.
// D3D12 textures do not have a usable GPU virtual address; the actual
// host binding is the native COM object.
static DEFAULT_STATS:[AtomicU64;10]=[const{AtomicU64::new(0)};10];
pub(crate) const DEFAULT_COLUMNS:[&str;10]=[
    "nrmb_default_display_attempts_cumulative",
    "nrmb_default_display_refusals_cumulative",
    "nrmb_default_display_created_cumulative",
    "nrmb_default_display_live_count",
    "nrmb_default_display_live_guest_extent_bytes",
    "nrmb_default_display_live_uncommitted_mirror_bytes",
    "nrmb_default_display_cpu_promotions_cumulative",
    "nrmb_default_display_live_compat_cpu_bytes",
    "nrmb_default_display_map_requests_cumulative",
    "nrmb_default_display_address_requests_cumulative",
];
pub(crate) fn default_audit()->[u64;10] {
    DEFAULT_STATS.each_ref().map(|n|n.load(Relaxed))
}
pub(crate) fn default_enabled()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_DIRECT_DEFAULT").is_some_and(|v|v=="1"))
}
pub(crate) fn default_attempt(){DEFAULT_STATS[0].fetch_add(1,Relaxed);}
pub(crate) fn default_refused(){DEFAULT_STATS[1].fetch_add(1,Relaxed);}

pub(crate) struct DefaultTexture {
    pub(crate) id:u64,
    pub(crate) texture:ID3D12Resource,
    pub(crate) logical:u64,
    bytes:u64,
    lease:Arc<crate::nrmb_display_arena::Lease>,
    free:crate::resource::FreeRoutine,
    attributes:u64,
    guest_released:AtomicBool,
    // Commit at the same address only if the title requests an old-style
    // CPU-shaped pointer. This restores the original compatibility
    // contract (zero-initialized RAM, not a readback of current texels).
    compat:Mutex<bool>,
}

impl DefaultTexture {
    pub(crate) fn new(texture:ID3D12Resource,lease:Arc<crate::nrmb_display_arena::Lease>,bytes:u64,attributes:u64,free:crate::resource::FreeRoutine)->Arc<Self>{
        let logical=lease.address() as u64;
        let id=NEXT.fetch_add(1,Relaxed);
        DEFAULT_STATS[2].fetch_add(1,Relaxed);DEFAULT_STATS[3].fetch_add(1,Relaxed);
        DEFAULT_STATS[4].fetch_add(bytes,Relaxed);DEFAULT_STATS[5].fetch_add(bytes,Relaxed);
        crate::nrmb_source::note_display();
        tracing::info!(id,logical=format_args!("{logical:#x}"),bytes,source=?crate::nrmb_source::current(),"NRMB native DEFAULT display owner bound to original RAGE arena subrange");
        Arc::new(Self{id,texture,logical,bytes,lease,free,attributes,guest_released:AtomicBool::new(false),compat:Mutex::new(false)})
    }
    pub(crate) fn release_guest(&self){
        if !self.guest_released.swap(true,std::sync::atomic::Ordering::AcqRel){
            (self.free)(self.logical as *mut std::ffi::c_void,self.attributes);
        }
    }
    pub(crate) fn cpu(&self)->Option<*mut u8>{
        let committed=*self.compat.lock().unwrap_or_else(|e|e.into_inner());
        committed.then_some(self.logical as *mut u8)
    }
    pub(crate) fn expose_compat(&self,map:bool)->Option<*mut u8>{
        DEFAULT_STATS[if map{8}else{9}].fetch_add(1,Relaxed);
        let mut committed=self.compat.lock().unwrap_or_else(|e|e.into_inner());
        if !*committed {
            if !self.lease.commit(){
                tracing::error!(id=self.id,map,"NRMB DEFAULT CPU compatibility commitment failed");
                return None;
            }
            *committed=true;
            DEFAULT_STATS[5].fetch_sub(self.bytes,Relaxed);
            DEFAULT_STATS[6].fetch_add(1,Relaxed);
            DEFAULT_STATS[7].fetch_add(self.bytes,Relaxed);
            tracing::warn!(id=self.id,map,bytes=self.bytes,
                "NRMB DEFAULT reverted to CPU compatibility backing; not a native texel readback");
        }
        Some(self.logical as *mut u8)
    }
}
impl Drop for DefaultTexture {
    fn drop(&mut self){
        // The resource and its host texture share this owner. An in-flight
        // list holding the HostTexture also holds the logical reservation.
        let committed=*self.compat.get_mut().unwrap_or_else(|e|e.into_inner());
        DEFAULT_STATS[3].fetch_sub(1,Relaxed);
        DEFAULT_STATS[4].fetch_sub(self.bytes,Relaxed);
        DEFAULT_STATS[if committed{7}else{5}].fetch_sub(self.bytes,Relaxed);
        self.release_guest();
        // The arena lease owns the reservation, not the individual texture.
    }
}
