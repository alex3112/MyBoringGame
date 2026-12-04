//! Image-specific water-family provenance. Never grants GPU-exclusive
//! placement: the shader/descriptor join, CPU aliases, initialization
//! and last-use fences are not closed by the static reports.
//! See docs/NRMB-build-236.md. Candidate identities are separate from
//! allocation authority; they cannot cause an upload, readback or free.
use std::collections::BTreeMap;
use std::sync::{Mutex,OnceLock};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::{Acquire,Release,Relaxed}};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Member {
    pub family:usize,pub member:u32,pub object:usize,
    pub count:u32,pub stride:u16,pub usage:u16,pub attributes:u16,
    pub device:usize,pub storage:usize,pub cookie:u32,pub source_generation:u64,
}
#[derive(Clone,Copy)]
struct Candidate{member:Member,generation:u64}
type Members=BTreeMap<(usize,u32),Candidate>;
static MEMBERS:Mutex<Members>=Mutex::new(BTreeMap::new());
// Monotone negative-only filters. Collisions and retired identities can
// only add a lookup; they cannot qualify a candidate. Keep the per-call
// cost off the normal creation/ExecuteIndirect/Drop paths.
static OBJECT_FILTER:AtomicU64=AtomicU64::new(0);
static DEVICE_FILTER:AtomicU64=AtomicU64::new(0);
fn filter_bit(at:usize)->u64{
    let n=at as u64;
    1u64<<((n>>4 ^ n>>12 ^ n>>20 ^ n>>32)&63)
}
fn possibly_known(filter:&AtomicU64,at:usize)->bool{
    at!=0 && filter.load(Acquire)&filter_bit(at)!=0
}
static ENABLED:AtomicBool=AtomicBool::new(false);
static NEXT:AtomicU64=AtomicU64::new(1);
static STATS:[AtomicU64;10]=[const{AtomicU64::new(0)};10];
pub(crate) const COLUMNS:[&str;10]=[
    "nrmb_water_candidates_cumulative",
    "nrmb_water_candidates_live",
    "nrmb_water_device_bindings_cumulative",
    "nrmb_water_device_retires_cumulative",
    "nrmb_water_dispatch_indirect_matches_cumulative",
    "nrmb_water_dispatch_indirect_mismatches_cumulative",
    "nrmb_water_buffer_barriers_observed_cumulative",
    "nrmb_water_uav_to_uav_barriers_cumulative",
    "nrmb_water_barrier_capture_failures_cumulative",
    "nrmb_water_barrier_capture_records_cumulative",
];
pub(crate) fn audit()->[u64;10]{STATS.each_ref().map(|n|n.load(Relaxed))}
pub fn set_enabled(on:bool){ENABLED.store(on,Release);}
pub fn enabled()->bool{ENABLED.load(Acquire)}
fn live()->bool{enabled() && STATS[1].load(Relaxed)!=0}
fn valid_member(m:Member)->bool{
    if m.family==0 || m.object==0 || m.count==0 || m.usage&0x80==0
        || (m.attributes>>3)&3!=0{return false;}
    match m.member{
        0x08=>m.stride==8,
        0x18=>m.stride==20,
        0x28=>m.count==24 && m.stride==4 && m.usage==0x90 && m.attributes&3==1,
        0x38=>m.count==16 && m.stride==4 && m.usage==0x90 && m.attributes&3==1,
        _=>false,
    }
}
pub fn register(member:Member){
    if !enabled() || !valid_member(member){return;}
    let generation=NEXT.fetch_add(1,Relaxed);
    {
        let mut map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
        // Identity is family+member, not object address: two members
        // sharing an object/device remain ambiguous in the reverse query.
        OBJECT_FILTER.fetch_or(filter_bit(member.object),Release);
        if member.device!=0{DEVICE_FILTER.fetch_or(filter_bit(member.device),Release);}
        if map.insert((member.family,member.member),Candidate{member,generation}).is_none(){
            STATS[1].fetch_add(1,Relaxed);
        }
    }
    STATS[0].fetch_add(1,Relaxed);
    if member.device!=0{STATS[2].fetch_add(1,Relaxed);}
    tracing::info!(generation,?member,"NRMB water candidate identified (not admitted)");
}
fn unique_object(map:&Members,object:usize)->Option<Candidate>{
    if object==0{return None;}
    let mut found=map.values().filter(|c|c.member.object==object);
    let first=*found.next()?;
    found.next().is_none().then_some(first)
}
pub fn member(object:usize)->Option<Member>{
    if !live() || !possibly_known(&OBJECT_FILTER,object){return None;}
    unique_object(&MEMBERS.lock().unwrap_or_else(|e|e.into_inner()),object).map(|c|c.member)
}
pub fn forget_member(object:usize){
    if !live() || !possibly_known(&OBJECT_FILTER,object){return;}
    let mut map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
    let before=map.len();
    map.retain(|_,c|c.member.object!=object);
    STATS[1].fetch_sub((before-map.len()) as u64,Relaxed);
}
pub fn forget_family(family:usize){
    if !live(){return;}
    let mut map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
    let before=map.len();
    map.retain(|_,c|c.member.family!=family);
    STATS[1].fetch_sub((before-map.len()) as u64,Relaxed);
}
pub(crate) fn forget_device(device:usize){
    if !live() || !possibly_known(&DEVICE_FILTER,device){return;}
    let mut map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
    // The candidate may later be realized again by 6DC20. No old
    // device address is left eligible for attribution after Drop.
    for c in map.values_mut().filter(|c|c.member.device==device){
        c.member.device=0;c.member.storage=0;
        STATS[3].fetch_add(1,Relaxed);
    }
}
fn unique_device(map:&Members,device:usize)->Option<Candidate>{
    if device==0{return None;}
    let mut found=map.values().filter(|c|c.member.device==device);
    let first=*found.next()?;
    found.next().is_none().then_some(first)
}
fn indirect_matches(m:Member,kind:u32,stride:u32,max:u32,offset:u64,no_count:bool)->bool{
    // 248CA90/248CBE0 use standard Dispatch type 2 (12 bytes).
    // 248CD20 is type 0x69 and is not one of these water dispatches.
    let logical:u32=match m.member{0x28=>0x20,0x38=>0,_=>return false};
    let base=if m.attributes&0x2040!=0{m.cookie}else{0};
    kind==2 && stride==12 && max==1 && no_count
        && offset==u64::from(base.wrapping_add(logical))
        && u64::from(logical)+12<=u64::from(m.count)*u64::from(m.stride)
}
pub(crate) fn observe_indirect(device:usize,kind:u32,stride:u32,max:u32,offset:u64,no_count:bool){
    if !live() || !possibly_known(&DEVICE_FILTER,device){return;}
    let candidate={let map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());unique_device(&map,device)};
    let Some(c)=candidate else{return;};
    if !matches!(c.member.member,0x28|0x38){return;}
    let matches=indirect_matches(c.member,kind,stride,max,offset,no_count);
    let n=STATS[if matches{4}else{5}].fetch_add(1,Relaxed);
    if n<16{
        tracing::info!(generation=c.generation,device,kind,stride,max,offset,no_count,matches,
            member=c.member.member,"NRMB water indirect contract observation");
    }
}
#[repr(C)]
#[derive(Clone,Copy,Default)]
struct Group16{kind:u32,count:u32,records:u64}
#[repr(C)]
#[derive(Clone,Copy,Default)]
struct BufferBarrier40{
    sync_before:u32,sync_after:u32,access_before:u32,access_after:u32,
    device:u64,offset:u64,size:u64,
}
const _:()=assert!(std::mem::size_of::<Group16>()==16);
const _:()=assert!(std::mem::size_of::<BufferBarrier40>()==40);
const WORDS:usize=6;
fn capture_on()->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    live() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_WATER_BARRIERS").is_some_and(|v|v=="1"))
}
// SAFETY: T must be a plain integer-only C record with all bit patterns
// valid. Only Group16 and BufferBarrier40 are used here.
unsafe fn read_records<T:Copy+Default>(address:usize,count:usize)->Option<Vec<T>>{
    use windows_sys::Win32::System::{Diagnostics::Debug::ReadProcessMemory,Threading::GetCurrentProcess};
    if address==0 || count==0{return None;}
    let bytes=count.checked_mul(std::mem::size_of::<T>())?;
    address.checked_add(bytes)?;
    let mut out=vec![T::default();count];
    let mut got=0usize;
    let ok=unsafe{ReadProcessMemory(GetCurrentProcess(),address as *const std::ffi::c_void,
        out.as_mut_ptr().cast(),bytes,&mut got)};
    (ok!=0 && got==bytes).then_some(out)
}
// Snapshot only the known group-2 buffer records, as numeric data. The
// THIN stream carries them past the lifetime of the title's arrays.
// Never retain a dereferenceable guest pointer or use them as a fence.
pub(crate) fn capture_barriers(count:u32,groups:*const u8)->Vec<u64>{
    if !capture_on() || count==0 || groups.is_null(){return Vec::new();}
    if count>0x100{STATS[8].fetch_add(1,Relaxed);return Vec::new();}
    let Some(groups)=(unsafe{read_records::<Group16>(groups as usize,count as usize)}) else{
        STATS[8].fetch_add(1,Relaxed);return Vec::new();
    };
    let mut words=Vec::new();
    let mut total=0usize;
    for group in groups{
        if group.kind!=2 || group.count==0{continue;}
        total=total.saturating_add(group.count as usize);
        if total>0x400{STATS[8].fetch_add(1,Relaxed);break;}
        let Some(records)=(unsafe{read_records::<BufferBarrier40>(group.records as usize,group.count as usize)}) else{
            STATS[8].fetch_add(1,Relaxed);continue;
        };
        let map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
        for b in records{
            let Some(c)=unique_device(&map,b.device as usize) else{continue;};
            words.extend_from_slice(&[c.generation,b.device,
                u64::from(b.sync_before)|(u64::from(b.sync_after)<<32),
                u64::from(b.access_before)|(u64::from(b.access_after)<<32),b.offset,b.size]);
        }
    }
    STATS[9].fetch_add((words.len()/WORDS) as u64,Relaxed);
    words
}
pub(crate) fn observe_barriers(list:usize,words:&[u64]){
    for r in words.chunks_exact(WORDS){
        let n=STATS[6].fetch_add(1,Relaxed);
        let same_uav=r[2]==0x1000_0000_1000 && r[3]==0x10_0000_0010;
        if same_uav{STATS[7].fetch_add(1,Relaxed);}
        if n<32{
            tracing::info!(list,generation=r[0],device=r[1],sync_before=r[2] as u32,
                sync_after=(r[2]>>32) as u32,access_before=r[3] as u32,
                access_after=(r[3]>>32) as u32,offset=r[4],size=r[5],same_uav,
                "NRMB water buffer barrier (observation, not a completion fence)");
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    fn args(member:u32)->Member{
        Member{family:1,member,object:2,count:if member==0x28{24}else{16},stride:4,
            usage:0x90,attributes:1,device:3,storage:4,cookie:0,source_generation:5}
    }
    #[test]fn standard_dispatch_only(){
        let mut a=args(0x28);
        assert!(valid_member(a));
        assert!(indirect_matches(a,2,12,1,32,true));
        assert!(!indirect_matches(a,0x69,12,1,32,true));
        assert!(!indirect_matches(a,2,12,1,0,true));
        assert!(!indirect_matches(a,2,12,2,32,true));
        assert!(!indirect_matches(a,2,12,1,32,false));
        a.attributes|=0x40;a.cookie=0xfffffff0;
        assert!(indirect_matches(a,2,12,1,16,true));
        assert!(indirect_matches(args(0x38),2,12,1,0,true));
    }
    #[test]fn shared_device_is_not_unique(){
        let mut map=BTreeMap::new();
        let a=args(0x28);let mut b=args(0x38);b.object=6;
        map.insert((a.family,a.member),Candidate{member:a,generation:1});
        assert_eq!(unique_device(&map,a.device).unwrap().generation,1);
        assert_eq!(unique_object(&map,a.object).unwrap().generation,1);
        map.insert((b.family,b.member),Candidate{member:b,generation:2});
        assert!(unique_device(&map,a.device).is_none());
        assert_eq!(unique_object(&map,a.object).unwrap().generation,1);
        b.object=a.object;
        map.insert((b.family,b.member),Candidate{member:b,generation:3});
        assert!(unique_object(&map,a.object).is_none());
    }
}
