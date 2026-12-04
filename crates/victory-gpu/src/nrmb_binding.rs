//! Creation-time native descriptor access. An access contains the actual
//! D3D12 owner, exact byte range and the guest allocation lifetime. Its
//! consumers never reconstruct layout or look up a Shadow by guest VA.
//! The logical source lifetime differs from a slab/section lifetime.
use std::sync::{Arc,Weak};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::{Acquire,Release,Relaxed}};
use crate::nrmb_home::{SharedBacking,NativeGpuStorage};
use crate::nrmb_native::{Transfer,TransferClass};
use crate::vum::MappingTicket;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

#[derive(Clone,Copy,Debug,Eq,PartialEq,Ord,PartialOrd,Hash)]
pub(crate) enum Dependency {Mapping(u64),Source(usize),Transfer(u64)}

#[derive(Clone)]
pub(crate) enum Access {
    Shared {owner:Arc<SharedBacking>,ticket:MappingTicket,
        source:Option<(usize,Weak<AtomicBool>)>,writable:bool},
    Upload {owner:Arc<Transfer>,address:u64,len:u64},
    // DEFAULT owns the actual GPU allocation. Its weak compatibility
    // adapter is needed only for the existing resident/readback engine.
    // Unlike directly shared storage, its CPU gaps cannot leave sweep.
    Local {owner:Arc<NativeGpuStorage>,adapter:Weak<crate::shadow::Shadow>,
        address:u64,len:u64,writable:bool},
}
impl Access {
    pub(crate) fn shared(owner:Arc<SharedBacking>,ticket:MappingTicket,writable:bool)->Option<Self>{
        let source=if owner.nrmb_ring{
            if writable || !crate::vum::direct_ring_on(){return None;}
            None
        }else{Some(crate::nrmb_owned::shared_lifetime(&owner,ticket)?)};
        let access=Self::Shared{owner,ticket,source,writable};
        access.current().then_some(access)
    }
    pub(crate) fn upload(owner:Arc<Transfer>,address:u64,len:u64)->Option<Self>{
        let access=Self::Upload{owner,address,len};
        access.current().then_some(access)
    }
    pub(crate) fn local(adapter:&Arc<crate::shadow::Shadow>,address:u64,len:u64,writable:bool)->Option<Self>{
        if len==0 || adapter.in_place() || adapter.is_physical_alias(){return None;}
        let (base,width)=adapter.span();
        if address<base || address.checked_add(len)?>base.checked_add(width)?{return None;}
        let owner=adapter.native_storage()?.clone();
        if adapter.offset(address).checked_add(len)?>owner.bytes{return None;}
        Some(Self::Local{owner,adapter:Arc::downgrade(adapter),address,len,writable})
    }
    // A logical source can retire inside its still-live physical slab.
    // These lifetime checks do not take any mapping or registry lock.
    pub(crate) fn live(&self)->bool{
        match self{
            Self::Shared{owner,source,..}=>match source{
                Some((_,token))=>token.upgrade().is_some_and(|t|t.load(Acquire)),
                None=>owner.nrmb_ring && crate::vum::direct_ring_on(),
            },
            Self::Upload{owner,address,len}=>owner.direct(TransferClass::Upload)
                && address.checked_sub(owner.cpu as u64).is_some_and(|off|owner.contains(off,*len)),
            Self::Local{adapter,..}=>adapter.strong_count()!=0,
        }
    }
    pub(crate) fn current(&self)->bool{
        self.live() && match self{
            Self::Shared{ticket,..}=>ticket.current(),
            _=>true,
        }
    }
    pub(crate) fn sweep_free(&self)->bool{!matches!(self,Self::Local{..})}
    pub(crate) fn local_range(&self)->Option<(Arc<crate::shadow::Shadow>,u64,u64)>{
        let Self::Local{owner,adapter,address,len,..}=self else{return None;};
        let a=adapter.upgrade()?;
        Arc::ptr_eq(owner,a.native_storage()?).then_some((a,*address,*len))
    }
    pub(crate) fn dependencies(&self)->[Option<Dependency>;2]{
        match self{
            Self::Shared{ticket,source,..}=>[Some(Dependency::Mapping(ticket.generation)),
                source.as_ref().map(|(id,_)|Dependency::Source(*id))],
            Self::Upload{owner,..}=>[Some(Dependency::Transfer(owner.id)),None],
            // The object's view generation (in the descriptor reverse
            // index) owns this exact binding, not a guest physical run.
            Self::Local{..}=>[None,None],
        }
    }
    pub(crate) fn buffer(&self)->&ID3D12Resource{
        match self{Self::Shared{owner,..}=>&owner.buffer,Self::Upload{owner,..}=>&owner.buffer,
            Self::Local{owner,..}=>&owner.buffer}
    }
    pub(crate) fn record(&self,list:&crate::host::HostList,writes:bool){
        match self{
            Self::Shared{owner,ticket,writable,..}=>{
                if writes && *writable{list.defer_native_shared_write(owner.clone(),*ticket);}
                else{list.keep_native_root(owner.clone(),*ticket);}
            }
            Self::Upload{owner,..}=>list.keep_native_transfer(owner.clone()),
            Self::Local{writable,..}=>{
                let (adapter,address,len)=self.local_range().expect("live native DEFAULT adapter");
                // The existing native producer/read ticket engine still
                // owns the CPU-gap fallback. Do not invent a second copy.
                if writes && *writable{adapter.access(list,address,len,true);}
                else{adapter.refresh(list,address,len);}
            }
        }
    }
}

// Positive mapping proof cached at binding creation/use. The global epoch
// is published by inplace on every view/section change, including aliases.
// A ring binding has its own stronger, lock-free canonical proof. No
// cached negative result can hide a later remapping.
pub(crate) const BINDING_DECLARATION_COLUMNS:[&str;4]=[
    "nrmb_direct_binding_declarations_recorded_cumulative",
    "nrmb_direct_binding_declarations_reused_cumulative",
    "nrmb_default_binding_declarations_recorded_cumulative",
    "nrmb_default_binding_declarations_reused_cumulative",
];
static DECLARATIONS:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) fn binding_declaration_audit()->[u64;4]{DECLARATIONS.each_ref().map(|n|n.load(Relaxed))}

pub(crate) struct Binding {
    pub(crate) id:u64,
    pub(crate) access:Access,
    verified:AtomicU64,
}
static NEXT_BINDING:AtomicU64=AtomicU64::new(1);
impl Binding {
    pub(crate) fn new(access:Access)->Self{
        Self{id:NEXT_BINDING.fetch_add(1,Relaxed),access,verified:AtomicU64::new(0)}
    }
    pub(crate) fn current(&self)->bool{
        if !self.access.live(){return false;}
        let Access::Shared{owner,ticket,..}=&self.access else{return true;};
        if owner.nrmb_ring{return ticket.current();}
        let before=crate::inplace::mapping_epoch();
        if self.verified.load(Acquire)==before{return true;}
        if !ticket.current(){return false;}
        if crate::inplace::mapping_epoch()==before{
            self.verified.store(before,Release);
        }
        true
    }
    pub(crate) fn record(&self,list:&crate::host::HostList,writes:bool){
        let local=!self.access.sweep_free();
        let first=list.native_binding_once(self.id,local,writes);
        DECLARATIONS[usize::from(local)*2+usize::from(!first)].fetch_add(1,Relaxed);
        if first{self.access.record(list,writes);}
    }
}
