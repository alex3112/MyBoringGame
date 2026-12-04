//! Operational RAGE creation contract, independent of optional CSV tracing.
//! The source establishes transfer intent, not exclusive ownership of an
//! ordinary DEFAULT allocation. A checked owned-buffer extent additionally
//! permits the guarded native storage family, not GPU-only authority.
use std::{cell::Cell,marker::PhantomData,rc::Rc};
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Route { Unknown, Upload, Readback, DefaultCandidate, External, Linear, Buffer }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Contract { pub generation:u64, pub object:usize, pub route:Route }
thread_local! {
    static ACTIVE:Cell<Option<Contract>>=const{Cell::new(None)};
    static BUFFER_WIDTH:Cell<Option<u64>>=const{Cell::new(None)};
    static ALLOC_REQUEST:Cell<Option<AllocationRequest>>=const{Cell::new(None)};
    static WATER_FAMILY:Cell<bool>=const{Cell::new(false)};
    static WATER_ARGUMENT:Cell<bool>=const{Cell::new(false)};
}
static COUNTERS:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) const COLUMNS:[&str;4]=[
    "nrmb_source_creations_cumulative","nrmb_source_transfer_contracts_cumulative",
    "nrmb_source_native_transfer_allocations_cumulative","nrmb_source_native_display_allocations_cumulative",
];
pub(crate) fn audit()->[u64;4]{COUNTERS.each_ref().map(|n|n.load(Relaxed))}

pub fn classify(texture:bool,usage:u16,attributes:u16,policy:u8,provided:u64,external:u32)->Route {
    if texture && external!=0{return Route::External;}
    if texture && (usage==0x100 || usage&0x200!=0){
        match (attributes>>3)&3 {1=>return Route::Upload,2=>return Route::Readback,_=>{}}
    }
    if provided!=0{return Route::External;}
    if !texture{return Route::Buffer;}
    if policy&8!=0{return Route::DefaultCandidate;}
    Route::Linear
}

#[must_use]
pub struct Scope {previous:Option<Contract>,previous_width:Option<u64>,previous_request:Option<AllocationRequest>,_thread:PhantomData<Rc<()>>}

// A scoped, exact storage request, not a classification by allocator selector.
// The original creator's memcpy and ownership bit are retained.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AllocationRequest {
    pub raw:u64,pub width:u64,pub capacity:u64,pub flags:u8,pub selector:u8,pub usage:u16,
}
impl AllocationRequest {
    pub fn from_buffer(count:u32,stride:u16,usage:u16,attributes:u16,source:u64,source_bytes:u64)->Option<Self>{
        let raw=u64::from(count.checked_mul(u32::from(stride&4095))?);
        let width=buffer_width(count,stride,usage)?;
        let flags=((attributes>>3)&3) as u8;
        let selector=(attributes&3) as u8;
        let actual=if flags&1!=0 {raw.checked_next_multiple_of(128)?}else{raw};
        let capacity=actual.max(width);
        // Do not admit malformed source copies, borrowed storage, or a zero extent.
        if raw==0 || (source!=0 && source_bytes>capacity){return None;}
        Some(Self{raw,width,capacity,flags,selector,usage})
    }
    pub fn matches(self,flags:u8,selector:u8,bytes:u64,alignment:u64)->bool{
        self.raw==bytes && self.flags==flags && self.selector==selector && alignment==16
    }
}
pub fn enter_owned_buffer(contract:Contract,request:Option<AllocationRequest>)->Scope{
    let scope=enter_buffer(contract,request.map(|r|r.width));
    if contract.route==Route::Buffer {
        ALLOC_REQUEST.with(|c|c.set(request));
    }
    scope
}
// Scoped by the exact RAGE constructor identity, not merely by size.
#[must_use]
pub struct WaterScope{family:bool,previous:bool,_thread:PhantomData<Rc<()>>}
impl Drop for WaterScope{
    fn drop(&mut self){
        if self.family{WATER_FAMILY.set(self.previous);}else{WATER_ARGUMENT.set(self.previous);}
    }
}
pub fn enter_water_family(known:bool)->WaterScope{
    WaterScope{family:true,previous:WATER_FAMILY.replace(known),_thread:PhantomData}
}
pub fn water_family_active()->bool{WATER_FAMILY.get()}
pub fn enter_water_argument(known:bool)->WaterScope{
    WaterScope{family:false,previous:WATER_ARGUMENT.replace(known),_thread:PhantomData}
}
pub(crate) fn water_argument_active()->bool{WATER_ARGUMENT.get()}
pub fn allocation_request(flags:u8,selector:u8,bytes:u64,alignment:u64)->Option<AllocationRequest>{
    ALLOC_REQUEST.with(Cell::get).filter(|r|r.matches(flags,selector,bytes,alignment))
}
pub(crate) fn allocation_consumed(){ALLOC_REQUEST.with(|c|c.set(None));}
pub fn enter(contract:Contract)->Scope {enter_buffer(contract,None)}
pub fn enter_buffer(contract:Contract,width:Option<u64>)->Scope {
    COUNTERS[0].fetch_add(1,Relaxed);
    if matches!(contract.route,Route::Upload|Route::Readback){COUNTERS[1].fetch_add(1,Relaxed);}
    let width=width.filter(|&n|n!=0 && contract.route==Route::Buffer);
    Scope{previous:ACTIVE.with(|c|c.replace(Some(contract))),
        previous_width:BUFFER_WIDTH.with(|c|c.replace(width)),
        previous_request:ALLOC_REQUEST.with(|c|c.replace(None)),_thread:PhantomData}
}
impl Drop for Scope{fn drop(&mut self){
    ACTIVE.with(|c|c.set(self.previous));
    BUFFER_WIDTH.with(|c|c.set(self.previous_width));
    ALLOC_REQUEST.with(|c|c.set(self.previous_request));
}}
pub(crate) fn owned_buffer_width(width:u64)->bool {
    width!=0 && BUFFER_WIDTH.with(|c|c.get()==Some(width))
}
// RAGE computes a 32-bit product and rounds certain views to 16 bytes.
// Do not qualify an overflow or an inconsistent D3D description.
pub fn buffer_width(count:u32,stride:u16,usage:u16)->Option<u64> {
    let n=count.checked_mul(u32::from(stride&4095))?;
    if n==0{return None;}
    if usage&7!=0{n.checked_next_multiple_of(16).map(u64::from)}else{Some(u64::from(n))}
}
pub(crate) fn current()->Option<Contract>{ACTIVE.with(Cell::get)}
pub(crate) fn matches_transfer(heap:u32)->bool{
    current().is_some_and(|c|matches!((c.route,heap),(Route::Upload,2)|(Route::Readback,3)))
}
pub(crate) fn note_transfer(heap:u32){if matches_transfer(heap){COUNTERS[2].fetch_add(1,Relaxed);}}
pub(crate) fn note_display(){if current().is_some_and(|c|c.route==Route::DefaultCandidate){COUNTERS[3].fetch_add(1,Relaxed);}}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn explicit_routes_and_external_precedence(){
        assert_eq!(classify(true,0x100,8,8,0,0),Route::Upload);
        assert_eq!(classify(true,0x200,16,0,0,0),Route::Readback);
        assert_eq!(classify(true,0x100,8,8,0,1),Route::External);
        assert_eq!(classify(true,0,0,8,0,0),Route::DefaultCandidate);
        assert_eq!(classify(false,0x100,8,8,0,0),Route::Buffer);
    }
    #[test]fn checked_buffer_extent_is_scoped_and_exact(){
        assert_eq!(buffer_width(17,1,1),Some(32));
        assert_eq!(buffer_width(17,1,0),Some(17));
        assert_eq!(buffer_width(u32::MAX,2,0),None);
        assert_eq!(buffer_width(u32::MAX,1,1),None);
        let c=Contract{generation:3,object:4,route:Route::Buffer};
        let _outer=enter_buffer(c,Some(65537));
        assert!(owned_buffer_width(65537));
        assert!(!owned_buffer_width(65536));
        {let _inner=enter(Contract{route:Route::External,..c});assert!(!owned_buffer_width(65537));}
        assert!(owned_buffer_width(65537));
    }
    #[test]fn owned_request_is_exact_and_nested(){
        let r=AllocationRequest::from_buffer(65537,1,1,8|2,1,65537).unwrap();
        assert_eq!((r.raw,r.width,r.capacity),(65537,65552,65664));
        assert!(r.matches(1,2,65537,16));
        assert!(!r.matches(1,2,65552,16));
        assert!(!r.matches(1,1,65537,16));
        assert!(AllocationRequest::from_buffer(10,1,0,0,1,11).is_none());
        let c=Contract{generation:7,object:8,route:Route::Buffer};
        let _outer=enter_owned_buffer(c,Some(r));
        assert_eq!(allocation_request(1,2,65537,16),Some(r));
        {let _inner=enter(Contract{route:Route::External,..c});assert!(allocation_request(1,2,65537,16).is_none());}
        allocation_consumed();
        assert!(allocation_request(1,2,65537,16).is_none());
    }
    #[test]fn nested_contracts_restore_previous(){
        let outer=Contract{generation:1,object:1,route:Route::Upload};
        let _outer=enter(outer);
        assert!(matches_transfer(2));
        {let _inner=enter(Contract{generation:2,object:2,route:Route::Unknown});assert!(!matches_transfer(2));}
        assert_eq!(current(),Some(outer));
    }
}
