//! Operational RAGE CPU access leases for source-qualified DEFAULT buffers.
//! Device lifetime, not a RAGE wrapper address, owns the registration.
//! No address getter is a readback request. Raw pointers remain stable and
//! the resident guard/fault engine handles accesses outside explicit leases.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::{Acquire,Release,Relaxed}};
use crate::vum::demand::{self,CpuAccess};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Extent{generation:u64,base:usize,len:usize}
impl Extent{
    fn contains(self,at:usize,len:usize)->bool{
        len!=0 && at>=self.base && at.checked_add(len).zip(self.base.checked_add(self.len))
            .is_some_and(|(end,limit)|end<=limit)
    }
}
struct Lease{device:usize,extent:Extent,at:usize,len:usize,mode:u8,_access:CpuAccess}
struct State{objects:BTreeMap<usize,Extent>,leases:BTreeMap<usize,Lease>}
static STATE:Mutex<State>=Mutex::new(State{objects:BTreeMap::new(),leases:BTreeMap::new()});
static ENABLED:AtomicBool=AtomicBool::new(false);
static NEXT:AtomicU64=AtomicU64::new(1);
static STATS:[AtomicU64;10]=[const{AtomicU64::new(0)};10];
pub(crate) const COLUMNS:[&str;10]=[
    "nrmb_cpu_source_buffers_registered_cumulative",
    "nrmb_cpu_source_buffers_live",
    "nrmb_cpu_acquisitions_cumulative",
    "nrmb_cpu_acquisition_bytes_cumulative",
    "nrmb_cpu_active_leases",
    "nrmb_cpu_closed_cumulative",
    "nrmb_cpu_written_range_notifications_cumulative",
    "nrmb_cpu_written_range_bytes_cumulative",
    "nrmb_source_owned_native_buffer_allocations_cumulative",
    "nrmb_source_owned_native_buffer_bytes_cumulative",
];
pub(crate) fn audit()->[u64;10]{STATS.each_ref().map(|n|n.load(Relaxed))}
pub fn set_enabled(on:bool){ENABLED.store(on,Release);}
pub fn enabled()->bool{ENABLED.load(Acquire)}
pub(crate) fn native_storage_created(bytes:u64){STATS[8].fetch_add(1,Relaxed);STATS[9].fetch_add(bytes,Relaxed);}
pub(crate) fn register(device:usize,base:u64,len:u64){
    if !enabled() || device==0 || base==0 || len==0 || base.checked_add(len).is_none(){return;}
    let e=Extent{generation:NEXT.fetch_add(1,Relaxed),base:base as usize,len:len as usize};
    let mut s=STATE.lock().unwrap_or_else(|e|e.into_inner());
    if let std::collections::btree_map::Entry::Vacant(slot)=s.objects.entry(device){
        slot.insert(e);STATS[0].fetch_add(1,Relaxed);STATS[1].fetch_add(1,Relaxed);
    }
}
pub(crate) fn forget(device:usize){
    if !enabled() || STATS[1].load(Relaxed)==0{return;}
    // Drop leases outside the registry lock: CpuAccess can take demand STATE.
    let retired={
        let mut s=STATE.lock().unwrap_or_else(|e|e.into_inner());
        if s.objects.remove(&device).is_none(){return;}
        STATS[1].fetch_sub(1,Relaxed);
        let keys:Vec<_>=s.leases.iter().filter(|(_,l)|l.device==device).map(|(&k,_)|k).collect();
        let retired:Vec<_>=keys.into_iter().filter_map(|k|s.leases.remove(&k)).collect();
        STATS[4].fetch_sub(retired.len() as u64,Relaxed);
        retired
    };
    drop(retired);
}
pub fn has_lease(record:usize)->bool{
    STATS[4].load(Relaxed)!=0 && STATE.lock().unwrap_or_else(|e|e.into_inner()).leases.contains_key(&record)
}
fn take(record:usize)->Option<Lease>{
    if STATS[4].load(Relaxed)==0{return None;}
    let mut s=STATE.lock().unwrap_or_else(|e|e.into_inner());
    let lease=s.leases.remove(&record)?;
    STATS[4].fetch_sub(1,Relaxed);
    Some(lease)
}
pub fn cancel(record:usize){drop(take(record));}
// Check the complete logical interval, never the rounded D3D allocation.
// For a different CPU alias require a single exact physical-run proof;
// scattered or ambiguous aliases keep the existing raw-fault path.
fn matches_extent(e:Extent,at:usize,len:usize)->bool{
    if e.contains(at,len){return true;}
    if len==0 || len>e.len || at.checked_add(len).is_none(){return false;}
    let (Some(a),Some(b))=(crate::inplace::physical_run(e.base,e.len),crate::inplace::physical_run(at,len)) else{return false;};
    a.generation==b.generation && b.offset>=a.offset
        && b.offset.checked_add(len as u64).zip(a.offset.checked_add(e.len as u64))
            .is_some_and(|(end,limit)|end<=limit)
}
pub fn begin(record:usize,device:usize,at:usize,len:usize,mode:u8){
    if !enabled() || device==0 || at==0 || len==0 || !matches!(mode,1|2|3)
        || STATS[1].load(Relaxed)==0{return;}
    let extent={
        let s=STATE.lock().unwrap_or_else(|e|e.into_inner());
        let Some(&e)=s.objects.get(&device) else{return;};e
    };
    if !matches_extent(extent,at,len){return;}
    // Lease before returning data to RAGE. Demand resolves only resident
    // pages overlapping the successful CPU acquisition; waits/copies use
    // their established producer fences. No registry lock spans that work.
    let access=demand::cpu_access_origin(at,len,crate::nrmb_texture::RestoreOrigin::RageMap,u64::from(mode));
    let retired={
        let mut s=STATE.lock().unwrap_or_else(|e|e.into_inner());
        if s.objects.get(&device)!=Some(&extent){return;}
        let old=s.leases.insert(record,Lease{device,extent,at,len,mode,_access:access});
        if old.is_none(){STATS[4].fetch_add(1,Relaxed);}
        STATS[2].fetch_add(1,Relaxed);STATS[3].fetch_add(len as u64,Relaxed);
        old
    };
    drop(retired);
}
fn written(lease:&Lease,range:Option<(u64,u64)>)->Option<(usize,usize)>{
    // D3D Unmap range is relative to the device buffer. Only accept it
    // when the mapped pointer is the exact base and the hint fits the
    // acquired logical interval. Unknown offsets/aliases stay guarded.
    let (a,b)=range?;
    if !matches!(lease.mode,2|3) || lease.at!=lease.extent.base || a>=b || b>lease.len as u64{return None;}
    let at=lease.at.checked_add(a as usize)?;
    let len=(b-a) as usize;
    lease.extent.contains(at,len).then_some((at,len))
}
pub fn finish(record:usize,range:Option<(u64,u64)>){
    let Some(lease)=take(record) else{return;};
    // Do not infer completion of GPU work from Unmap. Notify the existing
    // dirty-range path only for an explicit bounded written hint. RAGE's
    // original pair close still records its actual GPU copy.
    if let Some((at,len))=written(&lease,range){
        // Publish to the current submission journal as well as the
        // externally written-page path. Do not mistake Unmap for a GPU fence.
        crate::watch::wrote(at,len);
        crate::watch::title_memory_written(at,len,false);
        STATS[6].fetch_add(1,Relaxed);STATS[7].fetch_add(len as u64,Relaxed);
    }
    STATS[5].fetch_add(1,Relaxed);
    drop(lease);
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn logical_bounds_are_not_rounded(){
        let e=Extent{generation:1,base:65536,len:65537};
        assert!(e.contains(131072,1));
        assert!(!e.contains(131072,2));
        assert!(!e.contains(65535,1));
        assert!(!e.contains(65536,0));
        assert!(!e.contains(usize::MAX,2));
    }
}
