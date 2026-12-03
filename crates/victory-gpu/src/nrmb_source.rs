//! Operational RAGE creation contract, independent of optional CSV tracing.
//! The source establishes transfer intent, not exclusive ownership of an
//! ordinary DEFAULT allocation. Unknown and external contracts stay legacy.
use std::{cell::Cell,marker::PhantomData,rc::Rc};
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Route { Unknown, Upload, Readback, DefaultCandidate, External, Linear, Buffer }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Contract { pub generation:u64, pub object:usize, pub route:Route }
thread_local! { static ACTIVE:Cell<Option<Contract>>=const{Cell::new(None)}; }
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
pub struct Scope {previous:Option<Contract>,_thread:PhantomData<Rc<()>>}
pub fn enter(contract:Contract)->Scope {
    COUNTERS[0].fetch_add(1,Relaxed);
    if matches!(contract.route,Route::Upload|Route::Readback){COUNTERS[1].fetch_add(1,Relaxed);}
    Scope{previous:ACTIVE.with(|c|c.replace(Some(contract))),_thread:PhantomData}
}
impl Drop for Scope{fn drop(&mut self){ACTIVE.with(|c|c.set(self.previous));}}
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
    #[test]fn nested_contracts_restore_previous(){
        let outer=Contract{generation:1,object:1,route:Route::Upload};
        let _outer=enter(outer);
        assert!(matches_transfer(2));
        {let _inner=enter(Contract{generation:2,object:2,route:Route::Unknown});assert!(!matches_transfer(2));}
        assert_eq!(current(),Some(outer));
    }
}
