//! Preserve the original RAGE display callback and its logical arena.
//! Only the qualified retail creation stack may reserve an uncommitted block.
use std::{cell::Cell,collections::BTreeMap,ffi::c_void,sync::{Arc,Mutex,Weak}};
use std::sync::atomic::{AtomicU64,AtomicUsize,Ordering::{Acquire,Release,Relaxed}};
use windows_sys::Win32::System::{Memory as mem,Threading::GetCurrentProcess,Diagnostics::Debug::RtlCaptureStackBackTrace};
const GRAN:usize=65536;
const ATTR:u64=0x30808000;
const CAP_64:usize=64<<20;
const CAP_82:usize=82<<20;
static IMAGE:AtomicUsize=AtomicUsize::new(0);
static NEXT:AtomicU64=AtomicU64::new(1);
static STATS:[AtomicU64;12]=[const{AtomicU64::new(0)};12];
pub(crate) const COLUMNS:[&str;12]=[
    "nrmb_display_arena_reserved_cumulative","nrmb_display_arena_live_count",
    "nrmb_display_arena_live_reserved_bytes","nrmb_display_arena_claims_cumulative",
    "nrmb_display_arena_claim_bytes_cumulative","nrmb_display_arena_logical_free_cumulative",
    "nrmb_display_arena_physical_release_cumulative","nrmb_display_arena_interior_free_suppressed_cumulative",
    "nrmb_display_arena_terminal_refused_cumulative","nrmb_display_arena_mixed_cpu_claims_cumulative",
    "nrmb_display_arena_live_cpu_commit_bytes","nrmb_display_arena_native_source_refused_cumulative",
];
pub(crate) fn audit()->[u64;12]{STATS.each_ref().map(|n|n.load(Relaxed))}
pub fn arm(image:usize,hash:&str){
    if hash=="b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93" && crate::nrmb_native::default_enabled(){
        IMAGE.store(image,Release);
        tracing::info!("NRMB display arena reserve-only source qualification armed");
    }
}
fn stack_matches(terminal:bool)->bool{
    let image=IMAGE.load(Acquire);
    if image==0{return false;}
    let mut frames=[std::ptr::null_mut::<c_void>();64];
    let count=unsafe{RtlCaptureStackBackTrace(0,frames.len() as u32,frames.as_mut_ptr(),std::ptr::null_mut())} as usize;
    let(mut display,mut source)=(false,false);
    for rva in frames[..count.min(frames.len())].iter().filter_map(|&p|(p as usize).checked_sub(image)){
        display|=(0x247AD10..0x247AF58).contains(&rva);
        source|=if terminal{(0x56A2A60..0x56A2B00).contains(&rva)}else{(0x193E1B4..0x193E1C8).contains(&rva)};
    }
    display&&source
}
thread_local!{static SCOPE:Cell<bool>=const{Cell::new(false)};}
struct Scope;
impl Drop for Scope{fn drop(&mut self){SCOPE.with(|s|s.set(false));}}
pub(crate) fn allocate(bytes:usize,attributes:u64,alloc:crate::resource::AllocRoutine)->Option<*mut c_void>{
    if attributes!=ATTR || bytes==0 || bytes%GRAN!=0 || !stack_matches(false){
        STATS[11].fetch_add(1,Relaxed);return None;
    }
    if SCOPE.with(|s|s.replace(true)){return None;}
    let _scope=Scope;
    Some(alloc(bytes,attributes))
}
struct Arena{id:u64,base:usize,capacity:usize,attributes:u64,spans:Mutex<BTreeMap<usize,usize>>,committed:AtomicU64}
impl Drop for Arena{
    fn drop(&mut self){
        if unsafe{mem::VirtualFree(self.base as *mut _,0,mem::MEM_RELEASE)}!=0{
            STATS[1].fetch_sub(1,Relaxed);STATS[2].fetch_sub(self.capacity as u64,Relaxed);
            STATS[10].fetch_sub(self.committed.load(Relaxed),Relaxed);STATS[6].fetch_add(1,Relaxed);
            tracing::info!(generation=self.id,"NRMB display arena physically retired");
        }else{tracing::error!(generation=self.id,"NRMB display arena reservation release failed");}
    }
}
struct Entry{weak:Weak<Arena>,active:Option<Arc<Arena>>}
static TABLE:Mutex<BTreeMap<usize,Entry>>=Mutex::new(BTreeMap::new());
pub fn reserve_terminal(bytes:usize,attributes:u64)->Option<*mut c_void>{
    if !SCOPE.with(|s|s.get()){return None;}
    if !matches!(bytes,CAP_64|CAP_82)||attributes!=ATTR||!stack_matches(true){
        STATS[8].fetch_add(1,Relaxed);return None;
    }
    let mut req=mem::MEM_ADDRESS_REQUIREMENTS{
        LowestStartingAddress:0x10000usize as *mut c_void,
        HighestEndingAddress:((1usize<<40)-1) as *mut c_void,Alignment:GRAN,
    };
    let mut p=mem::MEM_EXTENDED_PARAMETER::default();
    p.Anonymous1._bitfield=mem::MemExtendedParameterAddressRequirements as u64;
    p.Anonymous2.Pointer=(&raw mut req).cast();
    let at=unsafe{mem::VirtualAlloc2(GetCurrentProcess(),std::ptr::null(),bytes,mem::MEM_RESERVE,mem::PAGE_NOACCESS,&mut p,1)};
    if at.is_null(){STATS[8].fetch_add(1,Relaxed);return None;}
    let base=at as usize;
    if base%GRAN!=0||base.checked_add(bytes).is_none_or(|end|end>1usize<<40){
        unsafe{mem::VirtualFree(at,0,mem::MEM_RELEASE);}
        STATS[8].fetch_add(1,Relaxed);return None;
    }
    let arena=Arc::new(Arena{id:NEXT.fetch_add(1,Relaxed),base,capacity:bytes,attributes,spans:Mutex::new(BTreeMap::new()),committed:AtomicU64::new(0)});
    {
        let mut table=TABLE.lock().unwrap_or_else(|e|e.into_inner());
        table.retain(|_,e|e.weak.strong_count()!=0);
        table.insert(base,Entry{weak:Arc::downgrade(&arena),active:Some(arena.clone())});
    }
    STATS[0].fetch_add(1,Relaxed);STATS[1].fetch_add(1,Relaxed);STATS[2].fetch_add(bytes as u64,Relaxed);
    tracing::info!(generation=arena.id,base=format_args!("{base:#x}"),capacity=bytes,"NRMB display terminal XMem reservation (zero committed bytes)");
    Some(at)
}
pub fn free_terminal(address:usize,attributes:u64)->bool{
    let retired={
        let mut table=TABLE.lock().unwrap_or_else(|e|e.into_inner());
        let Some((&base,entry))=table.range_mut(..=address).next_back() else{return false;};
        let Some(arena)=entry.weak.upgrade() else{return false;};
        if address>=base+arena.capacity{return false;}
        if address!=base{
            STATS[7].fetch_add(1,Relaxed);
            tracing::warn!(address,generation=arena.id,"NRMB display interior terminal free suppressed");
            return true;
        }
        if attributes!=arena.attributes{
            tracing::error!(address,attributes,expected=arena.attributes,"NRMB display free attributes mismatch; retaining reservation");return true;
        }
        let retired=entry.active.take();
        if retired.is_some(){STATS[5].fetch_add(1,Relaxed);tracing::info!(generation=arena.id,"NRMB display logical XMem free");}
        retired
    };
    drop(retired);true
}
pub(crate) struct Lease{arena:Arc<Arena>,address:usize,bytes:usize,committed:Mutex<bool>}
impl Lease{
    pub(crate) fn address(&self)->usize{self.address}
    pub(crate) fn commit(&self)->bool{
        let mut state=self.committed.lock().unwrap_or_else(|e|e.into_inner());
        if *state{return true;}
        let at=self.address as *mut c_void;
        if unsafe{mem::VirtualAlloc(at.cast_const(),self.bytes,mem::MEM_COMMIT,mem::PAGE_READWRITE)}!=at{return false;}
        *state=true;self.arena.committed.fetch_add(self.bytes as u64,Relaxed);STATS[10].fetch_add(self.bytes as u64,Relaxed);true
    }
    pub(crate) fn note_mixed(&self){STATS[9].fetch_add(1,Relaxed);}
}
pub(crate) fn claim(address:usize,bytes:usize,attributes:u64)->Result<Option<Arc<Lease>>,()>{
    if IMAGE.load(Acquire)==0{return Ok(None);}
    let arena={
        let table=TABLE.lock().unwrap_or_else(|e|e.into_inner());
        let Some((&base,entry))=table.range(..=address).next_back() else{return Ok(None);};
        let Some(arena)=entry.weak.upgrade() else{return Ok(None);};
        if address>=base+arena.capacity{return Ok(None);}
        if entry.active.is_none(){return Err(());}
        arena
    };
    let extent=bytes.checked_next_multiple_of(GRAN).ok_or(())?;
    let end=address.checked_add(extent).ok_or(())?;
    if bytes==0||address%GRAN!=0||attributes!=arena.attributes||end>arena.base+arena.capacity{return Err(());}
    let consumed={
        let mut spans=arena.spans.lock().unwrap_or_else(|e|e.into_inner());
        if spans.range(..end).next_back().is_some_and(|(_, &limit)|limit>address){return Err(());}
        spans.insert(address,end);
        spans.iter().map(|(&start,&limit)|limit-start).sum::<usize>()
    };
    STATS[3].fetch_add(1,Relaxed);STATS[4].fetch_add(extent as u64,Relaxed);
    tracing::info!(generation=arena.id,address=format_args!("{address:#x}"),bytes,extent,consumed,remaining=arena.capacity-consumed,"NRMB display logical subrange claimed");
    Ok(Some(Arc::new(Lease{arena,address,bytes:extent,committed:Mutex::new(false)})))
}
#[cfg(test)]
mod tests{
    #[test]fn exact_guest_footprint(){
        let used=2*33_423_360usize+2*8_847_360;
        assert_eq!(used,0x50a0000);assert_eq!(super::CAP_82-used,0x160000);
    }
}
