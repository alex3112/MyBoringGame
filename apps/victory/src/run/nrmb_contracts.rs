//! Source-scoped RAGE resource contract observations, build 217.
//! ABI/layout: RAGE-resource-creation.md, RAGE-resource-CPU-access.md,
//! rage-resource-layouts.h, rage-resource-cpu-access.h.
//! No placement permission is inferred from absence of an event.
use super::{RETAIL,Stubs,Site,Patch,apply,rage_text,rel32,indirect_jump,RageRuntimeFunction,RtlAddFunctionTable,PAGE};
use anyhow::{Context,Result,ensure};
use std::{cell::Cell,collections::{BTreeMap,BTreeSet},ffi::c_void,io::{BufWriter,Write},sync::{Mutex,OnceLock}};
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};
use windows_sys::Win32::System::{Diagnostics::Debug::{FlushInstructionCache,RtlCaptureStackBackTrace,ReadProcessMemory},Memory::{VirtualProtect,PAGE_EXECUTE_READ},Threading::{GetCurrentProcess,GetCurrentThreadId}};

const N:usize=16;
const LIMIT:u64=1_000_000;
const RVAS:[usize;N]=[0x193DE10,0x6DC20,0x5121690,0x4E8ABE0,0xB96F50,0xB97080,
    0x1FE2E30,0x2E66950,0x4FD2940,0x4FD2980,0x4ECC8F0,0x51AAB0,0x5454CA0,0x1D952B0,0x29186E0,0x29187F0];
// Zero means decode complete instructions up to the first >=5-byte boundary.
// Other lengths are the observed boundaries in the CPU access report.
const BOUNDARY:[usize;N]=[0,0,6,7,5,10,7,0,9,7,7,0,0,0,0,0];
const NAMES:[&str;N]=["create texture","create buffer","CPU acquire","CPU close","pair acquire","pair close",
    "CPU view","reset cached views","resolve CPU 2940","resolve CPU 2980","resolve GPU","read mapped u64","transfer storage","water family constructor","water family destroy","water clear"];
type Create=unsafe extern "system" fn(usize,usize)->u8;
type Acquire=unsafe extern "system" fn(usize)->u8;
type Close=unsafe extern "system" fn(usize);
type PairAcquire=unsafe extern "system" fn(usize,usize,usize)->u8;
type PairClose=unsafe extern "system" fn(usize,usize,usize);
type TwoVoid=unsafe extern "system" fn(usize,usize);
type Resolve=unsafe extern "system" fn(usize,usize)->usize;
type OneValue=unsafe extern "system" fn(usize)->u64;
// ABI validated in rage-buffer-contracts.h (5 Win64 arguments).
type WaterFamily=unsafe extern "system" fn(usize,u32,u32,u32,u8);
static ORIGINAL:OnceLock<[usize;N]>=OnceLock::new();
static IMAGE:OnceLock<(usize,usize)>=OnceLock::new();
static NEXT:AtomicU64=AtomicU64::new(1);
static LOST:AtomicU64=AtomicU64::new(0);
static REPEATED_ADDRESS:AtomicU64=AtomicU64::new(0);
thread_local!{static CREATION:Cell<u64>=const{Cell::new(0)};}
struct Creation(u64);
impl Creation{fn enter(id:u64)->Self{Self(CREATION.with(|c|c.replace(id)))}}
impl Drop for Creation{fn drop(&mut self){CREATION.with(|c|c.set(self.0));}}

#[derive(Clone,Copy,Default)]
struct Identity{generation:u64,device:usize,storage:usize}
struct Trace{
    writer:Option<BufWriter<std::fs::File>>,seq:u64,
    objects:BTreeMap<usize,Identity>,devices:BTreeMap<usize,BTreeSet<u64>>,
    storage:BTreeMap<usize,BTreeSet<u64>>,
    // First observation of each address per generation and getter only;
    // repeats are not new proof, and must not consume the trace budget.
    address_samples:BTreeMap<(u64,usize),BTreeSet<usize>>,
}
static TRACE:OnceLock<Mutex<Trace>>=OnceLock::new();
fn lock()->Option<std::sync::MutexGuard<'static,Trace>>{
    TRACE.get().map(|t|t.lock().unwrap_or_else(|e|e.into_inner()))
}
fn remove_key(map:&mut BTreeMap<usize,BTreeSet<u64>>,key:usize,id:u64){
    if let Some(ids)=map.get_mut(&key){ids.remove(&id);if ids.is_empty(){map.remove(&key);}}
}
impl Trace{
    fn forget(&mut self,object:usize){
        if let Some(old)=self.objects.remove(&object){
            remove_key(&mut self.devices,old.device,old.generation);
            remove_key(&mut self.storage,old.storage,old.generation);
            self.address_samples.retain(|(id,_),_|*id!=old.generation);
        }
    }
    fn bind(&mut self,object:usize,id:Identity){
        self.forget(object);
        if id.device!=0{self.devices.entry(id.device).or_default().insert(id.generation);}
        if id.storage!=0{self.storage.entry(id.storage).or_default().insert(id.generation);}
        self.objects.insert(object,id);
    }
    fn unique(map:&BTreeMap<usize,BTreeSet<u64>>,at:usize)->u64{
        map.get(&at).filter(|s|s.len()==1).and_then(|s|s.first()).copied().unwrap_or(0)
    }
}
fn identity(at:usize)->Identity{lock().and_then(|t|t.objects.get(&at).copied()).unwrap_or_default()}
fn by_device(at:usize)->u64{lock().map_or(0,|t|Trace::unique(&t.devices,at))}
// The scope alone is insufficient: an unrelated nested allocation of
// the same size must not be substituted. Require the exact direct CALL
// from the verified original buffer creator's unwind extent.
pub(crate) fn buffer_storage_call()->bool{
    let Some(&(base,size))=IMAGE.get() else{return false;};
    static EXTENT:OnceLock<Option<(usize,usize)>>=OnceLock::new();
    let Some((begin,end))=*EXTENT.get_or_init(||{
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA,GetProcAddress};
        let dll=unsafe{GetModuleHandleA(c"ntdll.dll".as_ptr().cast())};
        if dll.is_null(){return None;}
        let lookup:Lookup=unsafe{std::mem::transmute(GetProcAddress(dll,c"RtlLookupFunctionEntry".as_ptr().cast())?)};
        let mut image_base=0u64;
        let entry=unsafe{lookup((base+RVAS[1]) as u64,&mut image_base,std::ptr::null_mut()).as_ref()}?;
        (image_base==base as u64 && entry.begin as usize==RVAS[1] && entry.end as usize<=size)
            .then_some((base+entry.begin as usize,base+entry.end as usize))
    }) else{return false;};
    let mut frames=[std::ptr::null_mut::<c_void>();24];
    let n=unsafe{RtlCaptureStackBackTrace(0,frames.len() as u32,frames.as_mut_ptr(),std::ptr::null_mut())} as usize;
    let Some(caller)=frames[..n.min(frames.len())].iter().map(|&p|p as usize)
        .find(|&at|at>=base && at-base<size) else{return false;};
    if caller<begin+5 || caller>end{return false;}
    let Some(call)=snapshot::<5>(caller-5) else{return false;};
    call[0]==0xe8 && caller.wrapping_add_signed(i32::from_le_bytes(call[1..5].try_into().unwrap()) as isize)==base+0x2474690
}
fn stack()->String{
    let Some(&(base,size))=IMAGE.get() else{return String::new();};
    let mut frames=[std::ptr::null_mut::<c_void>();32];
    let n=unsafe{RtlCaptureStackBackTrace(0,frames.len() as u32,frames.as_mut_ptr(),std::ptr::null_mut())} as usize;
    frames[..n.min(frames.len())].iter().filter_map(|&p|(p as usize).checked_sub(base).filter(|&r|r<size))
        .take(6).map(|r|format!("{r:#x}")).collect::<Vec<_>>().join(":")
}
// All snapshot reads are bounded OS reads, not a dereference of an unknown
// or stale guest address. A failed read is counted and never interpreted as
// a zero-valued valid object. No pixel or application payload is read.
fn snapshot<const K:usize>(at:usize)->Option<[u8;K]>{
    if at==0{return None;}
    let mut b=[0u8;K];let mut got=0usize;
    let ok=unsafe{ReadProcessMemory(GetCurrentProcess(),at as *const c_void,b.as_mut_ptr().cast(),K,&mut got)};
    if ok==0||got!=K{LOST.fetch_add(1,Relaxed);None}else{Some(b)}
}
fn u16at(b:&[u8],i:usize)->u16{u16::from_le_bytes(b[i..i+2].try_into().unwrap())}
fn u32at(b:&[u8],i:usize)->u32{u32::from_le_bytes(b[i..i+4].try_into().unwrap())}
fn u64at(b:&[u8],i:usize)->u64{u64::from_le_bytes(b[i..i+8].try_into().unwrap())}
fn hex(b:&[u8])->String{b.iter().map(|v|format!("{v:02x}")).collect()}
#[allow(clippy::too_many_arguments)]
fn event(event:&str,rva:usize,id:u64,object:usize,device:usize,address:usize,bytes:u64,
    aux:[u64;6],caller:&str,detail:&str){
    let Some(mut t)=lock() else{return;};
    if id!=0&&matches!(event,"cpu_address_only"|"gpu_address_only"|"device_address_only"|"device_map_attempt"|"device_unmap_hint"){
        let values=t.address_samples.entry((id,rva)).or_default();
        if values.contains(&address)||values.len()>=8{REPEATED_ADDRESS.fetch_add(1,Relaxed);return;}
        values.insert(address);
    }
    t.seq+=1;let seq=t.seq;
    if seq>LIMIT{LOST.fetch_add(1,Relaxed);return;}
    let tid=unsafe{GetCurrentThreadId()};
    if let Some(w)=t.writer.as_mut(){
        let result=writeln!(w,"{seq},{tid},{event},{rva:#x},{id},{object:#x},{device:#x},{address:#x},{bytes},{:#x},{:#x},{:#x},{:#x},{:#x},{:#x},{caller},{detail}",
            aux[0],aux[1],aux[2],aux[3],aux[4],aux[5])
            .and_then(|_|if seq%256==0{w.flush()}else{Ok(())});
        if let Err(e)=result{t.writer=None;LOST.fetch_add(1,Relaxed);eprintln!("NRMB contract trace write failure: {e}");}
    }else{LOST.fetch_add(1,Relaxed);}
}
// Classification describes entry predicates, not an admission grant.
// Device route observations distinguish branch precedence afterwards.
fn class(texture:bool,usage:u16,attributes:u16,policy:u8,source:u64,provided:u64,external:u32)->&'static str{
    let p=(attributes>>3)&3;
    if texture&&external!=0{"EXTERNAL_SHARED"}
    else if texture&&(usage==0x100||usage&0x200!=0)&&matches!(p,1|2){
        if p==1{"T_UPLOAD_ROUTE"}else{"T_READBACK_ROUTE"}
    }else if provided!=0{"EXTERNAL_SHARED"}
    else if texture&&policy&0x10!=0{"LINEAR_OR_SHARED_UNQUALIFIED"}
    else if texture&&policy&8!=0{"T_DEFAULT_CANDIDATE_NOT_ADMITTED"}
    else if source!=0{"INITIAL_SOURCE_NOT_ONCE_PROOF"}
    else{"UNKNOWN_NOT_ADMITTED"}
}
// The four exact instances reconstructed by Codex. No generic
// "small UAV" or usage-based membership inference.
fn known_water_family(family:usize,policy:u32,primary:u32,secondary:u32,flag:u8)->bool{
    let Some(&(base,_))=IMAGE.get() else{return false;};
    match family.checked_sub(base){
        Some(0x76AF538)=>policy==0x42003f && matches!(primary,100000|152000) && secondary==0x28a && flag==1,
        Some(0x76AF588)=>policy==0x42003f && matches!(primary,100000|152000) && secondary==0 && flag==1,
        Some(0x76B2270)=>policy==0x430042 && primary==0x10000 && secondary==0x20 && flag==0,
        Some(0x76B22C0)=>policy==0x430042 && primary==0x800 && secondary==0 && flag==0,
        _=>false,
    }
}
fn water_member(family:usize,member:u32,object:usize,count:u32,stride:u16,source_generation:u64)
    ->Option<victory_gpu::nrmb_water::Member>{
    let p=snapshot::<0x38>(object)?;
    let usage=u16at(&p,14);let attrs=u16at(&p,16);
    if u32at(&p,8)!=count || u16at(&p,12)&4095!=stride
        || usage&0x80==0 || (attrs>>3)&3!=0
        || (matches!(member,0x28|0x38) && (usage!=0x90 || attrs&3!=1)){return None;}
    Some(victory_gpu::nrmb_water::Member{
        family,member,object,count,stride,usage,attributes:attrs,
        device:u64at(&p,0x20) as usize,storage:u64at(&p,0x18) as usize,
        cookie:u32at(&p,0x14),source_generation,
    })
}
unsafe extern "system" fn water_family(family:usize,policy:u32,primary:u32,secondary:u32,flag:u8){
    let original:WaterFamily=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[13])};
    let known=victory_gpu::nrmb_water::enabled() && known_water_family(family,policy,primary,secondary,flag);
    if known{victory_gpu::nrmb_water::forget_family(family);}
    {
        let _family=victory_gpu::nrmb_source::enter_water_family(known);
        unsafe{original(family,policy,primary,secondary,flag)};
    }
    if !known{return;}
    let Some(f)=snapshot::<0x49>(family) else{return;};
    if u32at(&f,0)!=primary || u32at(&f,4)!=secondary || f[0x48]!=flag{return;}
    for (member,count,stride) in [(0x08u32,primary,8u16),(0x18,secondary,20),(0x28,24,4),(0x38,16,4)]{
        if count==0{continue;}
        let object=u64at(&f,member as usize) as usize;
        if let Some(record)=water_member(family,member,object,count,stride,0){
            victory_gpu::nrmb_water::register(record);
        }
    }
}
unsafe extern "system" fn water_destroy(family:usize){
    let original:Close=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[14])};
    victory_gpu::nrmb_water::observe_family(family,0x29186E0,0);
    victory_gpu::nrmb_water::forget_family(family);
    unsafe{original(family)};
}
unsafe extern "system" fn water_clear(family:usize){
    let original:Close=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[15])};
    victory_gpu::nrmb_water::observe_family(family,0x29187F0,0);
    unsafe{original(family)};
    victory_gpu::nrmb_water::observe_family(family,0x29187F0,1);
}
fn water_realized(object:usize,generation:u64){
    // Deferred creation or wrapper reconstruction: revalidate the
    // original family member before updating the device identity.
    let Some(old)=victory_gpu::nrmb_water::member(object) else{return;};
    let Some(at)=old.family.checked_add(old.member as usize) else{return;};
    if snapshot::<8>(at).is_none_or(|p|u64at(&p,0) as usize!=object){
        victory_gpu::nrmb_water::forget_member(object);
        return;
    }
    if let Some(record)=water_member(old.family,old.member,object,old.count,old.stride,generation){
        victory_gpu::nrmb_water::register(record);
    }else{victory_gpu::nrmb_water::forget_member(object);}
}
unsafe fn creation(index:usize,object:usize,init:usize)->u8{
    let original:Create=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[index])};
    let generation=NEXT.fetch_add(1,Relaxed);
    let texture=index==0;
    let prefix=snapshot::<0x38>(object);
    let desc=if texture{snapshot::<14>(object.wrapping_add(0x38))}else{None};
    // Buffer creator does not consume init+18/+20; do not read them.
    let first=if init!=0{snapshot::<0x18>(init)}else{Some([0;0x18])};
    let tail=if texture&&init!=0{snapshot::<12>(init.wrapping_add(0x18))}else{Some([0;12])};
    let route=match (prefix,desc,first,tail){
        (Some(p),d,Some(i),Some(t)) if !texture || d.is_some()=>
            victory_gpu::nrmb_source::classify(texture,u16at(&p,14),u16at(&p,16),d.map_or(0,|v|v[12]),u64at(&i,16),u32at(&t,8)),
        _=>victory_gpu::nrmb_source::Route::Unknown,
    };
    let request=if route==victory_gpu::nrmb_source::Route::Buffer {
        prefix.zip(first).and_then(|(p,i)|victory_gpu::nrmb_source::AllocationRequest::from_buffer(
            u32at(&p,8),u16at(&p,12),u16at(&p,14),u16at(&p,16),u64at(&i,0),u64at(&i,8)))
    }else{None};
    // Exact constructor ancestry and payload shape, before allocation.
    // Unknown initial data / provided backing / reconstructed wrapper
    // retain the historical allocation path. No GPU-only claim.
    let water_argument=!texture && victory_gpu::nrmb_source::water_family_active()
        && first.is_some_and(|i|i==[0;0x18])
        && prefix.is_some_and(|p|matches!(u32at(&p,8),16|24)
            && u16at(&p,12)&4095==4 && u16at(&p,14)==0x90
            && u16at(&p,16)&3==1 && (u16at(&p,16)>>3)&3==0);
    let _water=victory_gpu::nrmb_source::enter_water_argument(water_argument);
    let _source=victory_gpu::nrmb_source::enter_owned_buffer(victory_gpu::nrmb_source::Contract{generation,object,route},request);
    // No stack walk, formatting or trace mutex on the operational-only path.
    if TRACE.get().is_none(){
        let result=unsafe{original(object,init)};
        if !texture && result!=0{water_realized(object,generation);}
        return result;
    }
    let caller=stack();
    if let Some(mut t)=lock(){t.forget(object);}
    if let (Some(p),Some(i),Some(t))=(prefix,first,tail){
        let usage=u16at(&p,14);let attributes=u16at(&p,16);
        let source=u64at(&i,0);let provided=u64at(&i,16);let external=u32at(&t,8);
        let label=if texture&&desc.is_none(){"UNKNOWN_SNAPSHOT"}else{class(texture,usage,attributes,desc.map_or(0,|d|d[12]),source,provided,external)};
        let detail=format!("{label}:prefix={}:desc={}:init_tail={}",hex(&p[8..]),desc.map_or(String::new(),|d|hex(&d)),hex(&t));
        event("create_begin",RVAS[index],generation,object,0,provided as usize,u64at(&i,8),
            [u64::from(usage),u64::from(attributes),u64::from(u32at(&p,8)),u64::from(u16at(&p,12)&4095),source,init as u64],&caller,&detail);
    }else{event("create_snapshot_missing",RVAS[index],generation,object,0,0,0,[0;6],&caller,"not_admitted");}
    let _scope=Creation::enter(generation);
    let result=unsafe{original(object,init)};
    if !texture && result!=0{water_realized(object,generation);}
    if result!=0{
        if let Some(p)=snapshot::<0x38>(object){
            let id=Identity{generation,device:u64at(&p,0x20) as usize,storage:u64at(&p,0x18) as usize};
            if let Some(mut t)=lock(){t.bind(object,id);}
            let suffix=snapshot::<8>(object.wrapping_add(0x38)).map_or(0,|s|u64at(&s,0));
            event("create_end",RVAS[index],generation,object,id.device,id.storage,0,
                [u64::from(result),u64::from(u16at(&p,0x10)),suffix,0,0,0],&caller,"success");
        }else{event("create_end_snapshot_missing",RVAS[index],generation,object,0,0,0,[u64::from(result),0,0,0,0,0],&caller,"not_admitted");}
    }else{event("create_end",RVAS[index],generation,object,0,0,0,[0;6],&caller,"failed");}
    result
}
unsafe extern "system" fn create_texture(a:usize,b:usize)->u8{unsafe{creation(0,a,b)}}
unsafe extern "system" fn create_buffer(a:usize,b:usize)->u8{unsafe{creation(1,a,b)}}

fn access_event(name:&str,index:usize,record:usize,output:bool,result:u8,caller:&str){
    let Some(b)=snapshot::<0x40>(record) else{return;};
    let object=u64at(&b,0x30) as usize;let id=identity(object);
    let address=if output{u64at(&b,0) as usize}else{0};
    let bytes=if output{u64::from(u32at(&b,0x18))}else{0};
    event(name,RVAS[index],id.generation,object,id.device,address,bytes,
        [record as u64,u64::from(b[0x3c]),u64::from(u32at(&b,0x38)),
         if output{u64at(&b,8)}else{0},if output{u64at(&b,0x10)}else{0},u64::from(result)],
         caller,"acquire_or_pointer_only");
}
fn close_event(name:&str,index:usize,record:usize,caller:&str){
    let Some(b)=snapshot::<0x40>(record) else{return;};
    let object=u64at(&b,0x30) as usize;let id=identity(object);
    event(name,RVAS[index],id.generation,object,u64at(&b,0x10) as usize,u64at(&b,0) as usize,u64::from(u32at(&b,0x18)),
        [record as u64,u64::from(b[0x3c]),u64::from(u32at(&b,0x38)),u64at(&b,0x20),u64at(&b,0x28),0],caller,"closure_hint_not_fence_or_lease_end");
}
// A successful buffer acquisition is an actual range lease. The
// underlying guest VA stays stable; the existing protected-page engine
// handles raw dereferences and pointers retained beyond Unmap.
fn acquire_lease(record:usize) {
    if !victory_gpu::nrmb_cpu::enabled() && !victory_gpu::nrmb_water::tracing_enabled(){return;}
    let Some(b)=snapshot::<0x40>(record) else{return;};
    let object=u64at(&b,0x30) as usize;
    let Some(prefix)=snapshot::<0x28>(object) else{return;};
    let device=u64at(&prefix,0x20) as usize;
    victory_gpu::nrmb_water::observe_cpu(object,record,u64at(&b,0) as usize,u64::from(u32at(&b,0x18)),
        u32::from(b[0x3c]),u64at(&b,0x10) as usize,false,[u64at(&b,0x20),u64at(&b,0x28)]);
    if !matches!(b[0x3c],1|2|3) || u64at(&b,8)!=0 {return;}
    victory_gpu::nrmb_cpu::begin(record,device,u64at(&b,0) as usize,u32at(&b,0x18) as usize,b[0x3c]);
}
unsafe extern "system" fn acquire(a:usize)->u8{
    let original:Acquire=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[2])};
    if victory_gpu::nrmb_cpu::enabled(){victory_gpu::nrmb_cpu::cancel(a);}
    if TRACE.get().is_none(){
        let result=unsafe{original(a)};
        if result!=0{acquire_lease(a);}
        return result;
    }
    let caller=stack();
    access_event("cpu_begin",2,a,false,0,&caller);
    let result=unsafe{original(a)};
    if result!=0{acquire_lease(a);}
    access_event("cpu_result",2,a,result!=0,result,&caller);result
}
unsafe extern "system" fn close(a:usize){
    let original:Close=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[3])};
    if victory_gpu::nrmb_cpu::enabled() && victory_gpu::nrmb_cpu::has_lease(a){
        let range=snapshot::<0x40>(a).map(|b|(u64at(&b,0x20),u64at(&b,0x28)));
        victory_gpu::nrmb_cpu::finish(a,range);
    }
    if victory_gpu::nrmb_water::tracing_enabled(){
        if let Some(b)=snapshot::<0x40>(a){
            victory_gpu::nrmb_water::observe_cpu(u64at(&b,0x30) as usize,a,u64at(&b,0) as usize,
                u64::from(u32at(&b,0x18)),u32::from(b[0x3c]),u64at(&b,0x10) as usize,true,[u64at(&b,0x20),u64at(&b,0x28)]);
        }
    }
    if TRACE.get().is_some(){close_event("cpu_close",3,a,&stack());}
    unsafe{original(a)}
}
fn pair_event(name:&str,index:usize,pair:usize,ctx:usize,record:usize,result:u8,caller:&str){
    let Some(b)=snapshot::<0x19>(pair) else{return;};
    let primary=u64at(&b,0) as usize;let intermediate=u64at(&b,8) as usize;
    let p=identity(primary);let i=identity(intermediate);
    event(name,RVAS[index],p.generation,primary,p.device,intermediate,0,
        [pair as u64,ctx as u64,record as u64,i.generation,u64::from(b[0x18]),u64::from(result)],caller,"copy_intent_not_completed_fence");
}
unsafe extern "system" fn pair_acquire(p:usize,c:usize,a:usize)->u8{
    let original:PairAcquire=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[4])};
    // The original pair operation queues its copy before the nested Map.
    if TRACE.get().is_none(){return unsafe{original(p,c,a)};}
    let caller=stack();
    pair_event("pair_begin",4,p,c,a,0,&caller);let result=unsafe{original(p,c,a)};
    pair_event("pair_result",4,p,c,a,result,&caller);
    access_event("pair_access_result",4,a,result!=0,result,&caller);result
}
unsafe extern "system" fn pair_close(p:usize,c:usize,a:usize){
    let original:PairClose=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[5])};
    // The nested close publishes the CPU hint before the original copy.
    if TRACE.get().is_none(){unsafe{original(p,c,a)};return;}
    let caller=stack();
    pair_event("pair_close_begin",5,p,c,a,0,&caller);
    close_event("pair_close_range",5,a,&caller);
    unsafe{original(p,c,a)};
    pair_event("pair_close_return",5,p,c,a,0,&caller);
}
unsafe extern "system" fn cpu_view(out:usize,view:usize){
    let original:TwoVoid=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[6])};
    let resource=snapshot::<16>(view).map_or(0,|b|u64at(&b,8) as usize);
    if TRACE.get().is_none() && victory_gpu::nrmb_water::member(resource).is_none(){
        unsafe{original(out,view)};return;
    }
    let id=identity(resource);let before=snapshot::<0x1c>(out);
    unsafe{original(out,view)};
    if let Some(b)=snapshot::<0x1c>(out){
        if view!=0&&u64at(&b,0)==view as u64 {
            let changed=before.is_some_and(|p|p!=b);
            victory_gpu::nrmb_water::observe_address(resource,id.device,RVAS[6] as u64,u64at(&b,8),out as u64);
            event("cpu_view_observed",RVAS[6],id.generation,resource,id.device,u64at(&b,8) as usize,0,
                [out as u64,view as u64,u64::from(u32at(&b,16)),u64::from(u32at(&b,20)),u64::from(u32at(&b,24)),u64::from(changed)],&stack(),"persistent_candidate_no_AddRef");
        }
    }
}
unsafe extern "system" fn reset_view(composite:usize){
    let original:Close=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[7])};
    if let Some(b)=snapshot::<0x30>(composite){
        let handle=u64at(&b,0x10) as usize;
        let object=snapshot::<16>(handle).map_or(0,|h|u64at(&h,8) as usize);let id=identity(object);
        event("cpu_view_reset",RVAS[7],id.generation,object,id.device,u64at(&b,0x18) as usize,0,[composite as u64,handle as u64,0,0,0,0],&stack(),"cache_reset_not_fence");
    }
    unsafe{original(composite)}
}
unsafe fn resolve(index:usize,fallback:usize,device:usize)->usize{
    let original:Resolve=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[index])};
    let result=unsafe{original(fallback,device)};
    victory_gpu::nrmb_water::observe_address(0,device,RVAS[index] as u64,result as u64,fallback as u64);
    let id=by_device(device);
    if id!=0{event("cpu_address_only",RVAS[index],id,0,device,result,0,[fallback as u64,0,0,0,0,0],"","no_data_access_inferred");}
    result
}
unsafe extern "system" fn cpu2940(a:usize,b:usize)->usize{unsafe{resolve(8,a,b)}}
unsafe extern "system" fn cpu2980(a:usize,b:usize)->usize{unsafe{resolve(9,a,b)}}
unsafe extern "system" fn gpu_address(a:usize)->u64{
    let original:OneValue=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[10])};
    let result=unsafe{original(a)};let id=identity(a);
    victory_gpu::nrmb_water::observe_address(a,id.device,RVAS[10] as u64,result,0);
    if id.generation!=0{event("gpu_address_only",RVAS[10],id.generation,a,id.device,result as usize,0,[0;6],"","no_readback_inferred");}
    result
}
unsafe extern "system" fn read_u64(a:usize)->u64{
    let original:OneValue=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[11])};let id=identity(a);
    event("read_u64_enter",RVAS[11],id.generation,a,id.device,id.storage,8,[0;6],&stack(),"known_read_consumer_success_not_inferred");
    unsafe{original(a)}
}
unsafe extern "system" fn transfer(a:usize,b:usize){
    let original:TwoVoid=unsafe{std::mem::transmute(ORIGINAL.get().unwrap()[12])};
    let water_a=victory_gpu::nrmb_water::member(a).is_some();
    let water_b=victory_gpu::nrmb_water::member(b).is_some();
    if water_a{victory_gpu::nrmb_water::observe_move(a,b,0);}
    if water_b{victory_gpu::nrmb_water::observe_move(b,a,0);}
    if TRACE.get().is_none() && !water_a && !water_b{unsafe{original(a,b)};return;}
    let dst=identity(a);let src=identity(b);let caller=stack();
    event("storage_move_begin",RVAS[12],dst.generation,a,dst.device,dst.storage,0,[b as u64,src.generation,src.device as u64,src.storage as u64,0,0],&caller,"ownership_transition");
    unsafe{original(a,b)};
    // New identity generation, explicitly linked to old source/destination.
    // The old storage may survive in deferred release records.
    let generation=NEXT.fetch_add(1,Relaxed);
    if water_a{water_realized(a,generation);}
    if water_b && b!=a{victory_gpu::nrmb_water::forget_member(b);}
    if let Some(mut t)=lock(){t.forget(a);t.forget(b);}
    if let Some(p)=snapshot::<0x38>(a){
        let id=Identity{generation,device:u64at(&p,0x20) as usize,storage:u64at(&p,0x18) as usize};
        if let Some(mut t)=lock(){t.bind(a,id);}
        event("storage_move_end",RVAS[12],generation,a,id.device,id.storage,0,[dst.generation,src.generation,b as u64,0,0,0],&caller,"not_physical_free");
    }
}
pub(super) fn allocation(call:u64,flags:u8,selector:u8,bytes:u64,alignment:u64,address:usize){
    let id=CREATION.with(|c|c.get());
    if id!=0{event("rage_allocation",0x2474690,id,0,0,address,bytes,[call,u64::from(flags),u64::from(selector),alignment,0,0],"","original_allocator");}
}
pub(super) fn freeing(address:usize){
    if let Some(id)=lock().map(|t|Trace::unique(&t.storage,address)).filter(|&id|id!=0){
        event("rage_free_request",0x1086B0,id,0,0,address,0,[0;6],"","not_physical_free");
    }
}
fn device_event(kind:&str,object:usize,address:u64,bytes:u64,heap:u32,dimension:u32,flags:u32){
    let id=CREATION.with(|c|c.get());
    if kind=="device_drop"{
        let generation=by_device(object);
        if generation!=0{
            event(kind,0,generation,0,object,address as usize,bytes,[u64::from(heap),u64::from(dimension),u64::from(flags),0,0,0],"","guest_device_release_not_GPU_retirement");
        }
        // Invalidate all matching wrappers, even if a shared device made
        // unique attribution impossible.
        if let Some(mut t)=lock(){
            if let Some(ids)=t.devices.remove(&object){
                let owners=t.objects.iter().filter(|(_,v)|ids.contains(&v.generation)).map(|(&k,_)|k).collect::<Vec<_>>();
                for k in owners{t.forget(k);}
            }
        }
    }else if matches!(kind,"map_pointer"|"unmap"|"gpu_virtual_address"){
        let generation=by_device(object);
        if generation!=0{
            let (name,key)=match kind{"map_pointer"=>("device_map_attempt",0x40),"unmap"=>("device_unmap_hint",0x48),_=>("device_address_only",0x58)};
            event(name,key,generation,0,object,address as usize,bytes,[u64::from(heap),u64::from(dimension),u64::from(flags),0,0,0],"","API_observation_not_CPU_lease_or_GPU_completion");
        }
    }else if id!=0{event("device_bind",0,id,0,object,address as usize,bytes,[u64::from(heap),u64::from(dimension),u64::from(flags),0,0,0],"",kind);}
}

// Deliberately restricted x64 instruction decoder for entry prefixes.
// Only complete, supported instructions are relocated; any other opcode,
// short branch, unexpected boundary or unsupported unwind form refuses the
// individual hook. No guessed instruction lengths or unsafe blind copies.
#[derive(Clone,Copy)]
struct Insn{len:usize,relative:Option<usize>,needs_unwind:bool}
fn decode(b:&[u8])->Result<Insn>{
    let mut i=0usize;let mut rex=0u8;let mut word=false;
    if b.first()==Some(&0x66){word=true;i+=1;}
    if b.get(i).is_some_and(|x|(0x40..=0x4f).contains(x)){rex=b[i];i+=1;}
    ensure!(!(word&&rex&8!=0),"unsupported mixed operand-size prefixes");
    let op=*b.get(i).context("missing opcode")?;i+=1;
    let mut relative=None;let mut needs_unwind=false;
    if (0x50..=0x57).contains(&op){
        ensure!(!word,"16-bit push");needs_unwind=true;
    }else if matches!(op,0xe8|0xe9){
        ensure!(i==1,"prefixed branch");relative=Some(i);i+=4;needs_unwind=op==0xe8;
    }else if op==0x90{ensure!(i==1,"prefixed NOP");}
    else{
        let two=op==0x0f;
        let op2=if two{let v=*b.get(i).context("missing second opcode")?;i+=1;v}else{op};
        ensure!(if two{matches!(op2,0xb6|0xb7|0xbe|0xbf)}else{matches!(op,0x88|0x89|0x8a|0x8b|0x8d|0x85|0x84|0x31|0x33|0x39|0x3b|0x81|0x83|0xc7|0xc6|0x63)},"unsupported opcode {op:#x}/{op2:#x}");
        let m=*b.get(i).context("missing ModRM")?;i+=1;
        let mode=m>>6;let rm=m&7;let reg=(m>>3)&7;
        ensure!(two||!matches!(op,0xc6|0xc7)||reg==0,"unsupported immediate opcode extension");
        ensure!(op!=0x8d||mode!=3,"invalid LEA");
        if mode!=3{
            if rm==4{
                let sib=*b.get(i).context("missing SIB")?;i+=1;
                if mode==0&&sib&7==5{i+=4;}
            }else if mode==0&&rm==5{relative=Some(i);i+=4;}
            if mode==1{i+=1;}else if mode==2{i+=4;}
        }
        if !two{
            if matches!(op,0x83|0xc6){i+=1;}
            if matches!(op,0x81|0xc7){i+=if word{2}else{4};}
        }
        let dest=if two||matches!(op,0x8a|0x8b|0x8d|0x33|0x63){Some(reg+if rex&4!=0{8}else{0})}
            else if mode==3&&matches!(op,0x88|0x89|0x31|0x81|0x83|0xc7|0xc6){Some(rm+if rex&1!=0{8}else{0})}else{None};
        needs_unwind=dest.is_some_and(|r|matches!(r,3|4|5|6|7|12..=15));
    }
    ensure!(i<=b.len()&&i<=15,"truncated or invalid instruction");
    Ok(Insn{len:i,relative,needs_unwind})
}
#[repr(C)]struct UnwindEntry{begin:u32,end:u32,unwind:u32}
type Lookup=unsafe extern "system" fn(u64,*mut u64,*mut c_void)->*const UnwindEntry;
fn unwind(image:&victory_loader::LoadedImage,rva:usize,moved:usize,needs:bool)->Result<Vec<u8>>{
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA,GetProcAddress};
    // The loader has registered the original image's unwind table.
    let lookup:Lookup=unsafe{
        let dll=GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        ensure!(!dll.is_null(),"no ntdll");
        std::mem::transmute(GetProcAddress(dll,c"RtlLookupFunctionEntry".as_ptr().cast()).context("no unwind lookup")?)
    };
    let mut base=0u64;let entry=unsafe{lookup((image.base()+rva) as u64,&mut base,std::ptr::null_mut()).as_ref()};
    let Some(e)=entry else{ensure!(!needs,"stack/nonvolatile instruction without original unwind entry");return Ok(vec![1,0,0,0]);};
    ensure!(base==image.base() as u64&&e.begin as usize==rva,"not original function entry");
    ensure!(e.end as usize>=rva+moved,"prefix exceeds original function");
    let at=e.unwind as usize;let size=image.info().size_of_image as usize;
    ensure!(at.checked_add(4).is_some_and(|end|end<=size),"unwind header out of range");
    let h=unsafe{std::slice::from_raw_parts((image.base()+at) as *const u8,4)};
    ensure!(h[0]==1,"unsupported unwind version/handler/chain");
    let count=h[2] as usize;
    ensure!(at.checked_add(4+count*2).is_some_and(|end|end<=size),"unwind codes out of range");
    let codes=unsafe{std::slice::from_raw_parts((image.base()+at+4) as *const u8,count*2)};
    let mut kept=Vec::new();let mut i=0usize;let mut frame=false;
    while i<count{
        let offset=codes[2*i] as usize;let op=codes[2*i+1]&15;let info=codes[2*i+1]>>4;
        let slots=match op{0|2|3=>1,1 if info==0=>2,1 if info==1=>3,4|8=>2,5|9=>3,_=>anyhow::bail!("unsupported unwind op {op}")};
        ensure!(i+slots<=count,"truncated unwind op");
        if offset<=moved{kept.extend_from_slice(&codes[2*i..2*(i+slots)]);frame|=op==3;}
        i+=slots;
    }
    let slots=kept.len()/2;
    ensure!(!needs||slots!=0,"unwind prefix lacks stack/nonvolatile operation");
    let mut out=vec![1,h[1].min(moved as u8),slots as u8,if frame{h[3]}else{0}];
    out.extend_from_slice(&kept);if slots%2!=0{out.extend_from_slice(&[0,0]);}Ok(out)
}
fn prepare_one(image:&victory_loader::LoadedImage,index:usize,stub:usize)->Result<(Vec<u8>,Vec<u8>,usize)>{
    let rva=RVAS[index];let target=image.base()+rva;let bytes=rage_text(image,rva,24)?;
    let mut body=Vec::new();let mut moved=0;let mut needs=false;
    while moved<5{
        let ins=decode(&bytes[moved..])?;let off=body.len();
        body.extend_from_slice(&bytes[moved..moved+ins.len]);
        if let Some(d)=ins.relative{
            let disp=i32::from_le_bytes(bytes[moved+d..moved+d+4].try_into().unwrap());
            let dest=(target+moved+ins.len).wrapping_add_signed(disp as isize);
            ensure!(dest<target||dest>=target+24,"relative target inside entry prefix");
            body[off+d..off+d+4].copy_from_slice(&rel32(stub+off+ins.len,dest)?);
        }
        moved+=ins.len;needs|=ins.needs_unwind;
    }
    ensure!(BOUNDARY[index]==0||BOUNDARY[index]==moved,"observed instruction boundary mismatch");
    ensure!((target&!(PAGE-1))==((target+moved-1)&!(PAGE-1)),"patch crosses page");
    let u=unwind(image,rva,moved,needs)?;
    body.extend_from_slice(&indirect_jump(target+moved));
    Ok((body,u,moved))
}
pub(crate) unsafe fn install(image:&victory_loader::LoadedImage,hash:&str)->Result<()>{
    let path=std::env::var_os("VICTORY_NRMB_RESOURCE_CONTRACTS").filter(|p|p!="0"&&!p.is_empty());
    let source=std::env::var_os("VICTORY_NRMB_SOURCE_HOOKS").is_some_and(|v|v=="1");
    if (!source&&path.is_none())||hash!=RETAIL{return Ok(());}
    ensure!(IMAGE.set((image.base(),image.info().size_of_image as usize)).is_ok(),"contract image already installed");
    if let Some(path)=&path{
        let mut writer=BufWriter::new(std::fs::File::create(path).context("creating resource contract trace")?);
        writeln!(writer,"seq,thread,event,rva,generation,object,device,address,bytes,aux0,aux1,aux2,aux3,aux4,aux5,caller_stack,detail")?;writer.flush()?;
        ensure!(TRACE.set(Mutex::new(Trace{writer:Some(writer),seq:0,objects:BTreeMap::new(),devices:BTreeMap::new(),storage:BTreeMap::new(),address_samples:BTreeMap::new()})).is_ok(),"contract trace already installed");
    }
    let water=source && std::env::var_os("VICTORY_NRMB_WATER").is_none_or(|v|v!="0");
    let water_trace=water && victory_gpu::nrmb_water::tracing_enabled();
    let base_count=if path.is_some() || water_trace{13}else if source{6}else{2};
    let hook_count=base_count+if water_trace{3}else{usize::from(water)};
    let wrappers=[create_texture as *const () as usize,create_buffer as *const () as usize,acquire as *const () as usize,close as *const () as usize,
        pair_acquire as *const () as usize,pair_close as *const () as usize,cpu_view as *const () as usize,reset_view as *const () as usize,
        cpu2940 as *const () as usize,cpu2980 as *const () as usize,gpu_address as *const () as usize,read_u64 as *const () as usize,transfer as *const () as usize,
        water_family as *const () as usize,water_destroy as *const () as usize,water_clear as *const () as usize];
    let stubs=Stubs::near(image.base())?;let base=stubs.0 as usize;
    const STRIDE:usize=256;const RELAY:usize=64;const UNWIND:usize=96;
    let mut originals=[0usize;N];let mut patches=Vec::new();let mut sites=Vec::new();let mut runtime=Vec::new();
    for index in (0..base_count).chain((13..N).filter(|&i|water && (i==13 || water_trace))){
        let off=index*STRIDE;let target=image.base()+RVAS[index];
        match prepare_one(image,index,base+off){
            Ok((body,u,moved))=>{
                ensure!(body.len()<=RELAY&&u.len()<=STRIDE-UNWIND,"contract trampoline exceeds slot");
                let signature=Box::leak(rage_text(image,RVAS[index],moved)?.to_vec().into_boxed_slice());
                let mut jump=[0xe9;5];jump[1..].copy_from_slice(&rel32(target+5,base+off+RELAY)?);
                unsafe{
                    std::ptr::copy_nonoverlapping(body.as_ptr(),(base+off) as *mut u8,body.len());
                    std::ptr::copy_nonoverlapping(indirect_jump(wrappers[index]).as_ptr(),(base+off+RELAY) as *mut u8,14);
                    std::ptr::copy_nonoverlapping(u.as_ptr(),(base+off+UNWIND) as *mut u8,u.len());
                }
                originals[index]=base+off;
                runtime.push(RageRuntimeFunction{begin:off as u32,end:(off+body.len()) as u32,unwind:(off+UNWIND) as u32});
                sites.push(Site{name:NAMES[index],rva:RVAS[index],signature,moved,rip_disp:None,wrapper:wrappers[index]});
                patches.push(Patch{target,moved,jump});
                event("hook_prepared",RVAS[index],0,0,0,0,moved as u64,[0;6],"",NAMES[index]);
            }
            Err(e)=>{
                eprintln!("NRMB contract hook refused {} {:#x}: {e:#}",NAMES[index],RVAS[index]);
                event("hook_refused",RVAS[index],0,0,0,0,0,[0;6],"",NAMES[index]);
            }
        }
    }
    // The creation study identifies these direct call sites (buffer calls
    // may use the verified JMP thunk). A rejected entry can still be
    // observed at an exact E8 site whose destination is checked. No
    // instruction is displaced in this fallback. Unverified sites remain
    // untouched; this is partial coverage, not an exhaustive entry hook.
    for (index,callers) in [(0usize,&[0x325141usize,0x34BFFC,0x131A288][..]),(1usize,&[0xAD0AD0usize,0xB69420,0x4EC5430][..])]{
        if originals[index]!=0{continue;}
        let target=image.base()+RVAS[index];let relay=base+index*STRIDE+RELAY;
        let thunk=if index==1{
            rage_text(image,0x4EC54F0,5).ok().filter(|b|b[0]==0xe9).and_then(|b|{
                let at=image.base()+0x4EC54F0;
                ((at+5).wrapping_add_signed(i32::from_le_bytes(b[1..5].try_into().ok()?) as isize)==target).then_some(at)
            })
        }else{None};
        for &rva in callers{
            let Ok(bytes)=rage_text(image,rva,5) else{continue;};
            if bytes[0]!=0xe8{continue;}
            let at=image.base()+rva;
            if at&!(PAGE-1)!=(at+4)&!(PAGE-1){continue;}
            let dest=(at+5).wrapping_add_signed(i32::from_le_bytes(bytes[1..5].try_into().unwrap()) as isize);
            if dest!=target&&Some(dest)!=thunk{continue;}
            let mut jump=[0xe8;5];jump[1..].copy_from_slice(&rel32(at+5,relay)?);
            let signature=Box::leak(bytes.to_vec().into_boxed_slice());
            unsafe{std::ptr::copy_nonoverlapping(indirect_jump(wrappers[index]).as_ptr(),relay as *mut u8,14);}
            originals[index]=target;
            sites.push(Site{name:if index==0{"create texture callsite fallback"}else{"create buffer callsite fallback"},rva,signature,moved:5,rip_disp:None,wrapper:wrappers[index]});
            patches.push(Patch{target:at,moved:5,jump});
            event("creation_callsite_prepared",rva,0,0,0,target,0,[RVAS[index] as u64,0,0,0,0,0],"","partial_callsite_coverage");
        }
    }
    if patches.is_empty(){eprintln!("NRMB contract trace: no safe entry prefixes or verified callsites; no hooks installed");return Ok(());}
    unsafe{
        let mut old=0;ensure!(VirtualProtect(stubs.0,PAGE,PAGE_EXECUTE_READ,&mut old)!=0,"contract stub seal failed");
        ensure!(FlushInstructionCache(GetCurrentProcess(),stubs.0,PAGE)!=0,"contract stub flush failed");
    }
    let mut functions=runtime.into_boxed_slice();
    if !functions.is_empty(){ensure!(unsafe{RtlAddFunctionTable(functions.as_mut_ptr(),functions.len() as u32,base as u64)}!=0,"contract unwind registration failed");}
    let _=Box::leak(functions);std::mem::forget(stubs);
    ensure!(ORIGINAL.set(originals).is_ok(),"contract originals already installed");
    apply(&patches,&sites)?;
    let cpu_operational=source && originals[2]!=0 && originals[3]!=0;
    victory_gpu::nrmb_cpu::set_enabled(cpu_operational);
    let water_operational=water && originals[1]!=0 && originals[13]!=0;
    victory_gpu::nrmb_water::set_enabled(water_operational);
    eprintln!("NRMB water family identification: {water_operational} (no RAM-release admission)");
    eprintln!("NRMB operational CPU range leases: {cpu_operational}");
    if path.is_some(){victory_gpu::nrmb_contract_trace::install(device_event);}
    for site in &sites{event("hook_installed",site.rva,0,0,0,0,site.moved as u64,[0;6],"",site.name);}
    let entry_count=sites.iter().filter(|s|RVAS.contains(&s.rva)).count();
    eprintln!("NRMB resource contracts active: {entry_count}/{hook_count} entry hooks, {} verified creation callsites, trace {:?}",sites.len()-entry_count,path);
    Ok(())
}

// RAGE pager initialization: same-image hook addresses from
// gamingwithhomie/larp's hook table; ABI and original physical allocation
// contract independently established in NRMB-contracts.
const STREAM_INIT: usize = 0x1E6C110;
const STREAM_PREFIX: &[u8] = &[0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54];
const STREAM_BUDGET: usize = 0x9C3E060;
const STREAM_USED: usize = 0x98D26D8;
const STREAM_CATEGORIES: usize = 0x98D26E0;
const STREAM_WINDOW: usize = 0x9E1DAC0;
const STREAM_DATA: [(usize,usize);4] = [(STREAM_BUDGET,8),(STREAM_USED,8),(STREAM_CATEGORIES,80),(STREAM_WINDOW,8)];
struct StreamHook { image: usize, original: usize, request: victory_gpu::stream_budget::Request }
static STREAM_HOOK: OnceLock<StreamHook> = OnceLock::new();
static STREAM_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn stream_data(image: &victory_loader::LoadedImage, rva: usize, bytes: usize) -> bool {
    let Some(end) = rva.checked_add(bytes) else { return false; };
    rva % 8 == 0 && end <= image.info().size_of_image as usize &&
        image.info().sections.iter().any(|s| {
            s.characteristics & 0x80000000 != 0 && s.characteristics & 0x20000000 == 0 &&
            rva >= s.rva as usize && end <= s.rva as usize + s.virtual_size.max(s.file_size) as usize
        })
}
fn stream_writable(at: usize, bytes: usize) -> bool {
    use windows_sys::Win32::System::Memory::{VirtualQueryEx, MEMORY_BASIC_INFORMATION,
        MEM_COMMIT, PAGE_GUARD, PAGE_READWRITE, PAGE_WRITECOPY};
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    (unsafe { VirtualQueryEx(GetCurrentProcess(), at as *const c_void, &mut info,
        std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0 })
        && info.State == MEM_COMMIT && info.Protect & PAGE_GUARD == 0
        && matches!(info.Protect & 0xff, PAGE_READWRITE | PAGE_WRITECOPY)
        && at.checked_add(bytes).is_some_and(|end|
            end <= (info.BaseAddress as usize).saturating_add(info.RegionSize))
}

unsafe extern "system" fn stream_initialize(window: u64, physical: u64) -> u64 {
    use victory_gpu::stream_budget as policy;
    use std::sync::atomic::Ordering::AcqRel;
    let h = STREAM_HOOK.get().expect("stream hook installed before execution");
    let original: unsafe extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(h.original) };
    let at = |rva: usize| h.image + rva;
    let read = |rva| unsafe { (at(rva) as *const u64).read_volatile() };
    let write = |rva, bytes| unsafe { (at(rva) as *mut u64).write_volatile(bytes) };
    // This is a startup boundary, never a live budget rewrite.
    if STREAM_STARTED.swap(true, AcqRel) {
        return unsafe { original(window, physical) };
    }
    if !matches!(physical, policy::SERIES_S_BYTES | policy::SERIES_X_BYTES)
        || !STREAM_DATA.into_iter().all(|(rva, n)| stream_writable(at(rva), n))
        || read(STREAM_WINDOW) != 0 || read(STREAM_USED) != 0 || read(STREAM_BUDGET) != physical {
        policy::refused();
        eprintln!("RAGE streaming budget: init contract refused; stock pager unchanged");
        return unsafe { original(window, physical) };
    }
    // The title has populated the budgets but has not issued hand-outs.
    let memory = policy::sample();
    let target = policy::choose(physical, h.request, memory);
    let categories = std::array::from_fn(|i| read(STREAM_CATEGORIES + i * 8));
    let Some(scaled) = policy::categories(physical, target, categories) else {
        policy::refused();
        eprintln!("RAGE streaming budget: category table refused; stock pager unchanged");
        return unsafe { original(window, physical) };
    };
    if h.request == policy::Request::Auto && memory.is_none() {
        eprintln!("RAGE streaming budget: host snapshot unavailable, keeping stock");
    }
    policy::begin(physical, target, memory);
    if target != physical {
        for (i, bytes) in scaled.into_iter().enumerate() { write(STREAM_CATEGORIES + i * 8, bytes); }
        write(STREAM_BUDGET, target);
    }
    eprintln!("RAGE streaming budget: {:?}, {} -> {} MiB, initial host {:?}, category bytes {:?} -> {:?}",
        h.request, physical / policy::MIB, target / policy::MIB, memory, categories, scaled);
    // Keep the title budget and RDX coherent, and leave the virtual extent
    // unchanged. The real pager builds its own tables at the selected size.
    let result = unsafe { original(window, target) };
    let success = result as u8 != 0;
    policy::finish(success);
    if !success && target != physical && read(STREAM_WINDOW) == 0 &&
        read(STREAM_USED) == 0 && read(STREAM_BUDGET) == target &&
        (0..10).all(|i| read(STREAM_CATEGORIES + i * 8) == scaled[i]) {
        // Restore only if the failed initializer did not publish or change
        // these globals. Never retry a partially executed initializer.
        for (i, bytes) in categories.into_iter().enumerate() { write(STREAM_CATEGORIES + i * 8, bytes); }
        write(STREAM_BUDGET, physical);
    }
    eprintln!("RAGE streaming budget: original pager returned AL={} for {} MiB", result as u8, target / policy::MIB);
    result
}

/// Independent from the resource contract and compatibility memory switches.
pub(crate) unsafe fn install_streaming(image: &victory_loader::LoadedImage, hash: &str) -> Result<()> {
    use victory_gpu::stream_budget::Request;
    let setting = std::env::var("VICTORY_RAGE_STREAM_BUDGET").unwrap_or_else(|_| "auto".into());
    let Some(request) = Request::parse(&setting) else {
        eprintln!("RAGE streaming budget: expected auto, stock or 1536..=6236 MiB; disabled");
        return Ok(());
    };
    if request == Request::Stock { return Ok(()); }
    if hash != RETAIL { eprintln!("RAGE streaming budget: unsupported title identity"); return Ok(()); }
    if !rage_text(image, STREAM_INIT, STREAM_PREFIX.len()).is_ok_and(|b| b == STREAM_PREFIX)
        || !STREAM_DATA.into_iter().all(|(rva,n)| stream_data(image,rva,n)) {
        eprintln!("RAGE streaming budget: code/data signature refused");
        return Ok(());
    }
    let moved = STREAM_PREFIX.len();
    let target = image.base() + STREAM_INIT;
    if (target & !(PAGE - 1)) != ((target + moved - 1) & !(PAGE - 1)) {
        eprintln!("RAGE streaming budget: prefix crosses code page"); return Ok(());
    }
    let u = match unwind(image, STREAM_INIT, moved, true) {
        Ok(u) => u,
        Err(e) => { eprintln!("RAGE streaming budget: unwind refused: {e:#}"); return Ok(()); }
    };
    let stubs = Stubs::near(image.base())?;
    let base = stubs.0 as usize;
    const RELAY: usize = 64;
    const UNWIND: usize = 96;
    let mut body = STREAM_PREFIX.to_vec();
    body.extend_from_slice(&indirect_jump(target + moved));
    ensure!(body.len() <= RELAY && UNWIND + u.len() <= PAGE, "stream pager trampoline extent");
    let wrapper = stream_initialize as *const () as usize;
    let mut jump = [0xe9; 5];
    jump[1..].copy_from_slice(&rel32(target + 5, base + RELAY)?);
    unsafe {
        std::ptr::copy_nonoverlapping(body.as_ptr(), base as *mut u8, body.len());
        std::ptr::copy_nonoverlapping(indirect_jump(wrapper).as_ptr(), (base + RELAY) as *mut u8, 14);
        std::ptr::copy_nonoverlapping(u.as_ptr(), (base + UNWIND) as *mut u8, u.len());
        let mut old = 0;
        ensure!(VirtualProtect(stubs.0, PAGE, PAGE_EXECUTE_READ, &mut old) != 0, "stream pager trampoline seal");
        ensure!(FlushInstructionCache(GetCurrentProcess(), stubs.0, PAGE) != 0, "stream pager trampoline flush");
    }
    let mut functions = Box::new([RageRuntimeFunction{begin:0,end:body.len() as u32,unwind:UNWIND as u32}]);
    ensure!(unsafe { RtlAddFunctionTable(functions.as_mut_ptr(),1,base as u64) } != 0,
        "stream pager trampoline unwind registration");
    let _ = Box::leak(functions);
    std::mem::forget(stubs);
    ensure!(STREAM_HOOK.set(StreamHook{image:image.base(),original:base,request}).is_ok(),
        "stream pager hook already installed");
    apply(&[Patch{target,moved,jump}], &[Site{name:"RAGE streaming budget init",
        rva:STREAM_INIT,signature:STREAM_PREFIX,moved,rip_disp:None,wrapper}])?;
    eprintln!("RAGE streaming budget hook installed: {:?}", request);
    Ok(())
}


pub(crate) fn finish(){
    victory_gpu::nrmb_water::finish_trace();
    if let Some(mut t)=lock(){
        if let Some(w)=t.writer.as_mut(){if let Err(e)=w.flush(){eprintln!("NRMB contract final flush failed: {e}");}}
        eprintln!("NRMB contract trace events={} lost_or_snapshot_failure={} repeated_or_capped_address_observations={} tracked_objects={}",t.seq,LOST.load(Relaxed),REPEATED_ADDRESS.load(Relaxed),t.objects.len());
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn prefix_boundaries_and_relative_operand(){
        assert_eq!(decode(&[0x48,0x89,0x5c,0x24,0x08]).unwrap().len,5);
        assert_eq!(decode(&[0x48,0x83,0xec,0x28]).unwrap().len,4);
        assert_eq!(decode(&[0xe8,1,2,3,4]).unwrap().relative,Some(1));
        assert!(decode(&[0x74,5]).is_err());
        assert!(decode(&[0x48,0x89,0x5c]).is_err());
    }
    #[test]fn classification_does_not_grant_exclusive_default(){
        assert_eq!(class(true,0x100,8,8,0,0,0),"T_UPLOAD_ROUTE");
        assert_eq!(class(true,0x100,8,8,0,0,1),"EXTERNAL_SHARED");
        assert_eq!(class(true,0,0,8,0,0,0),"T_DEFAULT_CANDIDATE_NOT_ADMITTED");
        assert_eq!(class(false,0,0,0,1,0,0),"INITIAL_SOURCE_NOT_ONCE_PROOF");
    }
}
