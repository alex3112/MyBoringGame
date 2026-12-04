//! Image-specific water-family provenance. Never grants GPU-exclusive
//! placement: the shader/descriptor join, CPU aliases, initialization
//! and last-use fences are not closed by the static reports.
//! See docs/NRMB-build-236.md. Candidate identities are separate from
//! allocation authority; they cannot cause an upload, readback or free.
use std::collections::BTreeMap;
use std::sync::{Mutex,OnceLock};
use std::io::{BufWriter,Write};
use std::time::Instant;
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
static STATS:[AtomicU64;18]=[const{AtomicU64::new(0)};18];
pub(crate) const COLUMNS:[&str;18]=[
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
    "nrmb_water_draw_indirect_shape_matches_cumulative",
    "nrmb_water_trace_records_cumulative",
    "nrmb_water_trace_lost_cumulative",
    "nrmb_water_cpu_acquisitions_observed_cumulative",
    "nrmb_water_bound_views_observed_cumulative",
    "nrmb_water_declared_tables_observed_cumulative",
    "nrmb_water_recordings_signalled_cumulative",
    "nrmb_water_completed_fence_observations_cumulative",
];
pub(crate) fn audit()->[u64;18]{STATS.each_ref().map(|n|n.load(Relaxed))}

// Raw observations, not the normalized admission checker input. Never
// manufacture gpu_access intervals, completed baux or admission decisions.
const TRACE_LIMIT:u64=131072;
#[derive(Clone,Copy)]
struct Evidence{seq:u64,frame:u64,thread:u32,ns:u64,kind:&'static str,recording:u64,data:[u64;12]}
static TRACE_ON:AtomicBool=AtomicBool::new(false);
static TRACE_START:OnceLock<Instant>=OnceLock::new();
static EVENTS:Mutex<Vec<Evidence>>=Mutex::new(Vec::new());
static OUTPUT:Mutex<Option<BufWriter<std::fs::File>>>=Mutex::new(None);
static NEXT_RECORDING:AtomicU64=AtomicU64::new(1);
static LAST_FENCE:AtomicU64=AtomicU64::new(0);
static LAST_COMPLETED:AtomicU64=AtomicU64::new(0);
pub fn tracing_enabled()->bool{TRACE_ON.load(Acquire)}
pub(crate) fn capture_enabled()->bool{tracing_enabled() && live()}
pub(crate) fn start_trace(path:&std::path::Path)->std::io::Result<()>{
    if std::env::var_os("VICTORY_NRMB_WATER_TRACE").is_some_and(|v|v=="0")
        || !std::env::var_os("VICTORY_NRMB_SOURCE_HOOKS").is_some_and(|v|v=="1"){return Ok(());}
    let mut out=BufWriter::new(std::fs::File::create(path)?);
    writeln!(out,"{{\"event\":\"header\",\"schema\":\"nrmb_water_raw_v1\",\"build\":237,\"image_blake3\":\"b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93\",\"admission\":false}}")?;
    out.flush()?;
    *OUTPUT.lock().unwrap_or_else(|e|e.into_inner())=Some(out);
    let _=TRACE_START.set(Instant::now());
    EVENTS.lock().unwrap_or_else(|e|e.into_inner()).reserve(8192);
    TRACE_ON.store(true,Release);
    eprintln!("NRMB water raw evidence: {}",path.display());
    Ok(())
}
pub(crate) fn trace(kind:&'static str,recording:u64,data:[u64;12]){
    if !tracing_enabled(){return;}
    // No VEH call site; no payload access, file writes or fence waits.
    let mut events=EVENTS.lock().unwrap_or_else(|e|e.into_inner());
    if !tracing_enabled(){return;}
    let seq=STATS[11].load(Relaxed);
    if seq>=TRACE_LIMIT{STATS[12].fetch_add(1,Relaxed);return;}
    let ns=TRACE_START.get().map_or(0,|t|t.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
    let thread=unsafe{windows_sys::Win32::System::Threading::GetCurrentThreadId()};
    events.push(Evidence{seq:seq+1,frame:crate::frame::current() as u64,thread,ns,kind,recording,data});
    STATS[11].store(seq+1,Relaxed);
}
fn flush_trace_inner(end:bool)->std::io::Result<()>{
    let mut writer=OUTPUT.lock().unwrap_or_else(|e|e.into_inner());
    let Some(out)=writer.as_mut() else{return Ok(());};
    let batch={
        let mut events=EVENTS.lock().unwrap_or_else(|e|e.into_inner());
        if end{TRACE_ON.store(false,Release);}
        std::mem::take(&mut *events)
    };
    let written=(||->std::io::Result<()>{
        for event in &batch{
            writeln!(out,"{{\"event\":\"{}\",\"seq\":{},\"frame\":{},\"thread\":{},\"elapsed_ns\":{},\"recording\":{},\"data\":{:?}}}",
                event.kind,event.seq,event.frame,event.thread,event.ns,event.recording,event.data)?;
        }
        if end{writeln!(out,"{{\"event\":\"end\",\"records\":{},\"lost\":{},\"coverage_complete\":false}}",
            STATS[11].load(Relaxed),STATS[12].load(Relaxed))?;}
        out.flush()
    })();
    if written.is_err(){
        let mut events=EVENTS.lock().unwrap_or_else(|e|e.into_inner());
        TRACE_ON.store(false,Release);
        STATS[12].fetch_add((batch.len()+events.len()) as u64,Relaxed);
        events.clear();
        *writer=None;
    }
    written
}
pub(crate) fn flush_trace()->std::io::Result<()>{flush_trace_inner(false)}
pub fn finish_trace(){
    if let Err(e)=flush_trace_inner(true){eprintln!("NRMB water trace final flush: {e}");}
}
pub(crate) fn next_recording()->u64{NEXT_RECORDING.fetch_add(1,Relaxed)}
fn fields(c:Candidate)->[u64;12]{
    let m=c.member;
    [c.generation,m.family as u64,u64::from(m.member),m.object as u64,m.device as u64,m.storage as u64,
     u64::from(m.count),u64::from(m.stride),u64::from(m.usage),u64::from(m.attributes),u64::from(m.cookie),m.source_generation]
}
fn candidate_device(device:usize)->Option<Candidate>{
    if !live() || !possibly_known(&DEVICE_FILTER,device){return None;}
    unique_device(&MEMBERS.lock().unwrap_or_else(|e|e.into_inner()),device)
}
fn candidate_object(object:usize)->Option<Candidate>{
    if !live() || !possibly_known(&OBJECT_FILTER,object){return None;}
    unique_object(&MEMBERS.lock().unwrap_or_else(|e|e.into_inner()),object)
}
pub fn observe_cpu(object:usize,record:usize,address:usize,bytes:u64,mode:u32,device:usize,end:bool,range:[u64;2]){
    if !capture_enabled(){return;}
    let Some(c)=candidate_object(object) else{return;};
    if !end{STATS[13].fetch_add(1,Relaxed);}
    trace(if end{"rage_cpu_close_hint"}else{"rage_cpu_acquire"},0,
        [c.generation,object as u64,record as u64,address as u64,bytes,u64::from(mode),device as u64,
         range[0],range[1],0,0,0]);
}
pub fn observe_address(object:usize,device:usize,rva:u64,address:u64,aux:u64){
    if !capture_enabled(){return;}
    let Some(c)=candidate_object(object).or_else(||candidate_device(device)) else{return;};
    trace("rage_address_exposure",0,[c.generation,object as u64,device as u64,rva,address,aux,0,0,0,0,0,0]);
}
pub fn observe_family(family:usize,rva:u64,phase:u64){
    if !capture_enabled(){return;}
    let map=MEMBERS.lock().unwrap_or_else(|e|e.into_inner());
    for c in map.values().filter(|c|c.member.family==family){
        trace("rage_family_intent",0,[c.generation,family as u64,rva,phase,c.member.member as u64,c.member.object as u64,0,0,0,0,0,0]);
    }
}
pub fn observe_move(object:usize,other:usize,phase:u64){
    if !capture_enabled(){return;}
    if let Some(c)=candidate_object(object){
        trace("rage_storage_move",0,[c.generation,object as u64,other as u64,phase,0,0,0,0,0,0,0,0]);
    }
}
pub(crate) fn observe_submission(recording:u64,batch:u64,queue:usize,fence:usize,target:u64,completed:u64,signalled:bool){
    if recording==0 || !tracing_enabled(){return;}
    if signalled{STATS[16].fetch_add(1,Relaxed);}
    // This is the direct host queue's retirement fence. The sync path
    // passes false because individual signal results are not joined.
    LAST_FENCE.fetch_max(target,Relaxed);
    trace(if signalled{"host_signal_recording"}else{"host_batch_boundary"},recording,
        [batch,queue as u64,fence as u64,target,completed,u64::from(signalled),0,0,0,0,0,0]);
    observe_completed(queue,fence,completed);
}
pub(crate) fn observe_completed(queue:usize,fence:usize,value:u64){
    if !tracing_enabled() || value==u64::MAX || LAST_FENCE.load(Relaxed)==0{return;}
    let prior=LAST_COMPLETED.fetch_max(value,Relaxed);
    if value>prior{
        STATS[17].fetch_add(1,Relaxed);
        trace("host_fence_completed",0,[queue as u64,fence as u64,value,0,0,0,0,0,0,0,0,0]);
    }
}
thread_local!{static SHADER:std::cell::Cell<(u64,bool)>=const{std::cell::Cell::new((0,false))};}
pub(crate) struct ShaderScope((u64,bool));
impl ShaderScope{
    pub(crate) fn begin(hash:&str)->Option<Self>{
        if !capture_enabled(){return None;}
        let hash=u64::from_str_radix(hash,16).unwrap_or(0);
        Some(Self(SHADER.with(|s|s.replace((hash,false)))))
    }
    pub(crate) fn hit(&self)->bool{SHADER.with(|s|s.get().1)}
}
impl Drop for ShaderScope{fn drop(&mut self){SHADER.with(|s|s.set(self.0));}}
fn view_device(view:&crate::descriptor::View)->Option<usize>{
    match view{
        crate::descriptor::View::Shader(resource,_)|crate::descriptor::View::Unordered(resource,_,_)=>Some(*resource),
        _=>None,
    }
}
pub(crate) fn bound_view(list:&crate::host::HostList,view:&crate::descriptor::View,
    kind:u64,address:u64,len:u64,gpu:u64,shadow:u64,heap:usize,index:u32){
    if !capture_enabled(){return;}
    let Some(device)=view_device(view) else{return;};
    let Some(c)=candidate_device(device) else{return;};
    let shader=SHADER.with(|s|{let (hash,_)=s.get();s.set((hash,true));hash});
    STATS[14].fetch_add(1,Relaxed);
    list.note_water("host_bound_view",[c.generation,device as u64,shader,kind,address,len,gpu,shadow,heap as u64,u64::from(index),0,0]);
}
pub(crate) fn declared_table(list:&crate::host::HostList,view:&crate::descriptor::View,
    kind:u64,slot:u8,offset:u32,handle:u64,stride:u32,dwords:u32){
    let Some(device)=view_device(view) else{return;};
    let Some(c)=candidate_device(device) else{return;};
    let shader=SHADER.with(|s|s.get().0);
    STATS[15].fetch_add(1,Relaxed);
    list.note_water("guest_table_snapshot",[c.generation,device as u64,shader,kind,u64::from(slot),
        u64::from(offset),handle,u64::from(stride),u64::from(dwords),0,0,0]);
}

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
    trace("candidate",0,fields(Candidate{member,generation}));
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
        trace("device_drop_not_gpu_completion",0,fields(*c));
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
fn draw_shape(m:Member,kind:u32,stride:u32,max:u32,offset:u64,no_count:bool)->bool{
    let base=if m.attributes&0x2040!=0{m.cookie}else{0};
    m.member==0x28 && kind==0 && stride==16 && max==1 && no_count && offset==u64::from(base)
}
pub(crate) fn observe_indirect(device:usize,kind:u32,stride:u32,max:u32,offset:u64,no_count:bool)->Option<[u64;12]>{
    let c=candidate_device(device)?;
    if !matches!(c.member.member,0x28|0x38){return None;}
    let matches=indirect_matches(c.member,kind,stride,max,offset,no_count);
    let draw=draw_shape(c.member,kind,stride,max,offset,no_count);
    let n=STATS[if matches{4}else if draw{10}else{5}].fetch_add(1,Relaxed);
    if n<16{
        tracing::info!(generation=c.generation,device,kind,stride,max,offset,no_count,matches,draw,
            member=c.member.member,"NRMB water indirect contract observation");
    }
    Some([c.generation,device as u64,u64::from(kind),u64::from(stride),u64::from(max),offset,
        u64::from(no_count),u64::from(matches),u64::from(draw),u64::from(c.member.member),0,0])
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
    live() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_WATER_BARRIERS")
        .map_or_else(tracing_enabled,|v|v=="1"))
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
pub(crate) fn observe_barriers(list:usize,host:Option<&crate::host::HostList>,words:&[u64]){
    for r in words.chunks_exact(WORDS){
        let n=STATS[6].fetch_add(1,Relaxed);
        let same_uav=r[2]==0x1000_0000_1000 && r[3]==0x10_0000_0010;
        if same_uav{STATS[7].fetch_add(1,Relaxed);}
        if let Some(host)=host{
            host.note_water("guest_barrier_record",[r[0],r[1],r[2],r[3],r[4],r[5],list as u64,u64::from(same_uav),0,0,0,0]);
        }else{
            trace("barrier_without_host_recording",0,[r[0],r[1],r[2],r[3],r[4],r[5],list as u64,0,0,0,0,0]);
        }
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
        assert!(draw_shape(args(0x28),0,16,1,0,true));
        assert!(!draw_shape(args(0x38),0,16,1,0,true));
        assert!(!draw_shape(args(0x28),0,16,1,32,true));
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
