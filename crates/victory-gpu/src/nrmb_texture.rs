//! Immutable streamed texture source recipes. A shader samples the
//! native D3D texture; the original file/decode recipe regenerates exact
//! Xbox pages on demand, without retaining decoded CPU payloads or a
//! second GPU allocation. Mutable/GPU-written textures are not admitted.
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering::{Relaxed,Acquire,Release}};
pub(crate) const PAGE:usize=64<<10;
// Exact comparison metadata of the same bytes verified at source release.
// This is not a second CPU copy of the texture.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) struct Comparison {
    pub digest:crate::texture::Digest,
    pub fingerprint:u64,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) struct Owner{
    pub at:usize,
    pub len:usize,
    pub first:u32,
    // Zero for a committed copy; otherwise exact native mip suffix.
    pub levels:u32,
}
impl Owner{
    pub(crate) fn covers(self,at:usize,len:usize,first:u32)->bool{
        first>=self.first && at==self.at && len<=self.len
    }
}
pub(crate) fn suffix_first(levels:u32,mips:u32)->Option<u32>{
    if mips==0||mips>32||levels==0{return None;}
    let all=if mips==32{u32::MAX}else{(1u32<<mips)-1};
    let first=levels.trailing_zeros();
    (first<mips && levels==all&(!0u32<<first)).then_some(first)
}
pub type Replay=Arc<dyn Fn(&mut [u8])->Option<usize>+Send+Sync>;
#[derive(Clone)]
pub struct Source { pub bytes:usize, pub replay:Replay }
#[derive(Clone)]
pub(crate) struct Recipe {
    pub source:Source,
    pub offset:usize,
    pub hash:blake3::Hash,
}
impl Recipe {
    pub(crate) fn matches(&self,page:&[u8])->bool {
        page.len()==PAGE && blake3::hash(page)==self.hash
    }
}
static RECIPES:Mutex<BTreeMap<usize,Recipe>>=Mutex::new(BTreeMap::new());
static STATS:[AtomicU64;17]=[const{AtomicU64::new(0)};17];
static PUBLICATION:[AtomicU64;13]=[const{AtomicU64::new(0)};13];
pub(crate) const COLUMNS:[&str;30]=[
    "nrmb_texture_source_pages_recorded_cumulative",
    "nrmb_texture_source_recipes_live",
    "nrmb_texture_ownership_candidates_cumulative",
    "nrmb_texture_ownership_refusals_cumulative",
    "nrmb_texture_source_pages_released_cumulative",
    "nrmb_texture_source_live_released_bytes",
    "nrmb_texture_source_pages_restored_cumulative",
    "nrmb_texture_native_refreshes_bypassed_cumulative",
    "nrmb_texture_source_replay_requests_cumulative",
    "nrmb_texture_native_owners_cumulative",
    "nrmb_texture_logical_residency_probes_cumulative",
    "nrmb_texture_scoped_copy_steps_cumulative",
    "nrmb_texture_direct_upload_tickets_cumulative",
    "nrmb_texture_direct_upload_completions_cumulative",
    "nrmb_texture_partial_mip_owners_cumulative",
    "nrmb_texture_rage_contract_owners_cumulative",
    "nrmb_texture_direct_upload_stale_tickets_cumulative",
    "nrmb_texture_restore_range_pages_cumulative",
    "nrmb_texture_restore_foreign_pages_cumulative",
    "nrmb_texture_restore_cpu_pages_cumulative",
    "nrmb_texture_restore_mapping_pages_cumulative",
    "nrmb_texture_restore_refresh_pages_cumulative",
    "nrmb_texture_restore_preflight_pages_cumulative",
    "nrmb_texture_restore_opaque_pages_cumulative",
    "nrmb_texture_restore_texture_pages_cumulative",
    "nrmb_texture_restore_fallback_pages_cumulative",
    "nrmb_texture_restore_landing_pages_cumulative",
    "nrmb_texture_restore_other_pages_cumulative",
    "nrmb_texture_restore_all_pages_cumulative",
    "nrmb_texture_restore_internal_refresh_pages_cumulative",
];
pub(crate) fn audit()->[u64;30]{
    std::array::from_fn(|i|if i<17{STATS[i].load(Relaxed)}else{PUBLICATION[i-17].load(Relaxed)})
}
pub(crate) fn publication(reason:usize,pages:usize){
    PUBLICATION[reason].fetch_add(pages as u64,Relaxed);
}
// Restore evidence is independent of the legacy publication reason. The
// old counters keep their meaning; this census attributes successful
// page restorations to the actual initiating operation.
#[repr(usize)]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RestoreOrigin {
    Other, UnknownCpu, FaultRead, FaultWrite, RageMap,
    HostCopySource, HostCopyDestination, TextureRefresh, TextureDigest,
    ResidencyProbe, PhysicalCommit, PhysicalWrite, PhysicalWindow,
    WatchProbe, LandingAccess, TextureFingerprint,
}
const ORIGINS:usize=16;
const ORIGIN_NAMES:[&str;ORIGINS]=[
    "other","unknown_cpu","fault_read","fault_write","rage_map",
    "host_copy_source","host_copy_destination","texture_refresh","texture_digest",
    "residency_probe","physical_commit","physical_write","physical_window",
    "watch_probe","landing_access","texture_fingerprint",
];
static ORIGIN_PAGES:[AtomicU64;ORIGINS]=[const{AtomicU64::new(0)};ORIGINS];
static TRACE_ON:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
static TRACE_NEXT:AtomicU64=AtomicU64::new(0);
static TRACE_LOST:AtomicU64=AtomicU64::new(0);
static NEXT_EVENT:AtomicU64=AtomicU64::new(1);
// Append only, bounded, and preallocated. No file I/O, allocation,
// stackwalker or waiting for the sampler while the demand lock is held.
// Each record is published only after all of its fields are initialized.
const TRACE_LIMIT:usize=16384;
struct TraceSlot {
    ready:std::sync::atomic::AtomicBool,
    fields:[AtomicU64;15],
}
impl TraceSlot {
    const fn new()->Self{Self{ready:std::sync::atomic::AtomicBool::new(false),fields:[const{AtomicU64::new(0)};15]}}
}
static TRACE:[TraceSlot;TRACE_LIMIT]=[const{TraceSlot::new()};TRACE_LIMIT];
#[derive(Clone,Copy)]
pub(crate) struct RestoreEvidence {
    pub(crate) origin:RestoreOrigin,
    pub(crate) address:u64,
    pub(crate) len:u64,
    pub(crate) ip:u64,
    pub(crate) exception:u64,
    pub(crate) mode:u64,
    pub(crate) physical:bool,
}
impl RestoreEvidence {
    pub(crate) fn new(origin:RestoreOrigin,address:u64,len:u64)->Self{
        Self{origin,address,len,ip:0,exception:0,mode:0,physical:false}
    }
}
pub(crate) fn trace_event()->u64{
    if TRACE_ON.load(Acquire){NEXT_EVENT.fetch_add(1,Relaxed)}else{0}
}
pub(crate) fn restore_evidence(e:RestoreEvidence,event:u64,reason:usize,key:usize,
    generation:u64,serial:u64,recipe_offset:usize){
    ORIGIN_PAGES[e.origin as usize].fetch_add(1,Relaxed);
    if event==0{return;}
    let i=TRACE_NEXT.fetch_add(1,Relaxed);
    let Some(slot)=TRACE.get(i as usize) else{TRACE_LOST.fetch_add(1,Relaxed);return;};
    let fields=[event,crate::frame::current(),unsafe{windows_sys::Win32::System::Threading::GetCurrentThreadId()} as u64,
        e.origin as u64,reason as u64,e.address,e.len,e.ip,e.exception,e.mode,u64::from(e.physical),
        key as u64,generation,serial,recipe_offset as u64];
    for (field,value) in slot.fields.iter().zip(fields){field.store(value,Relaxed);}
    slot.ready.store(true,Release);
}
pub(crate) const RESTORE_COLUMNS:[&str;18]=[
    "nrmb_restore_origin_other_pages_cumulative",
    "nrmb_restore_origin_unknown_cpu_pages_cumulative",
    "nrmb_restore_origin_fault_read_pages_cumulative",
    "nrmb_restore_origin_fault_write_pages_cumulative",
    "nrmb_restore_origin_rage_map_pages_cumulative",
    "nrmb_restore_origin_host_copy_source_pages_cumulative",
    "nrmb_restore_origin_host_copy_destination_pages_cumulative",
    "nrmb_restore_origin_texture_refresh_pages_cumulative",
    "nrmb_restore_origin_texture_digest_pages_cumulative",
    "nrmb_restore_origin_residency_probe_pages_cumulative",
    "nrmb_restore_origin_physical_commit_pages_cumulative",
    "nrmb_restore_origin_physical_write_pages_cumulative",
    "nrmb_restore_origin_physical_window_pages_cumulative",
    "nrmb_restore_origin_watch_probe_pages_cumulative",
    "nrmb_restore_origin_landing_access_pages_cumulative",
    "nrmb_restore_origin_texture_fingerprint_pages_cumulative",
    "nrmb_restore_trace_records_cumulative",
    "nrmb_restore_trace_dropped_cumulative",
];
pub(crate) fn restore_audit()->[u64;18]{
    std::array::from_fn(|i|if i<ORIGINS{ORIGIN_PAGES[i].load(Relaxed)}
        else if i==ORIGINS{TRACE_NEXT.load(Relaxed).min(TRACE_LIMIT as u64)}else{TRACE_LOST.load(Relaxed)})
}
pub(crate) fn start_restore_trace(path:&std::path::Path)->std::io::Result<std::io::BufWriter<std::fs::File>>{
    use std::io::Write;
    let mut out=std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(out,"event_id,frame,thread_id,origin,publication_reason,requested_address_or_offset,requested_bytes,ip,exception_address,mode,physical_request,canonical_page_va,physical_generation,texture_serial,recipe_offset")?;
    out.flush()?;
    TRACE_ON.store(true,Release);
    Ok(out)
}
pub(crate) fn drain_restore_trace(out:&mut impl std::io::Write,cursor:&mut usize)->std::io::Result<()>{
    while let Some(slot)=TRACE.get(*cursor){
        if !slot.ready.load(Acquire){break;}
        let v=slot.fields.each_ref().map(|n|n.load(Relaxed));
        writeln!(out,"{},{},{},{},{},{:#x},{},{:#x},{:#x},{},{},{:#x},{},{},{}",
            v[0],v[1],v[2],ORIGIN_NAMES[v[3] as usize],v[4],v[5],v[6],v[7],v[8],v[9],v[10],v[11],v[12],v[13],v[14])?;
        *cursor+=1;
    }
    out.flush()
}
// A proof names both the D3D texture copy and a specific admission.
// Recycling the same virtual address or readmitting the same copy cannot
// silently keep a parked descriptor attached to an obsolete admission.
pub(crate) type StreamIdentity=(u64,u64);
pub(crate) type OwnerMailbox=Arc<Mutex<std::collections::BTreeSet<StreamIdentity>>>;
static RECHECK_STATS:[AtomicU64;3]=[const{AtomicU64::new(0)};3];
pub(crate) const RECHECK_COLUMNS:[&str;3]=[
    "nrmb_texture_fingerprints_bypassed_cumulative",
    "nrmb_texture_native_rechecks_reactivated_cumulative",
    "nrmb_texture_native_digests_bypassed_cumulative",
];
pub(crate) fn recheck_event(i:usize){RECHECK_STATS[i].fetch_add(1,Relaxed);}
pub(crate) fn recheck_audit()->[u64;3]{RECHECK_STATS.each_ref().map(|n|n.load(Relaxed))}
pub(crate) fn native_rechecks_on()->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    enabled() && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_NATIVE_TEXTURE_RECHECKS").is_none_or(|v|v!="0"))
}
pub fn enabled()->bool{
    static ON:OnceLock<bool>=OnceLock::new();
    crate::nrmb_ram::enabled() && *ON.get_or_init(||
        std::env::var_os("VICTORY_NRMB_STREAM_TEXTURES").is_none_or(|v|v!="0"))
}
pub(crate) fn event(i:usize){STATS[i].fetch_add(1,Relaxed);}
pub fn remember(section:usize,source:&Source,offset:usize,page:&[u8]){
    if !enabled() || page.len()!=PAGE || offset.checked_add(PAGE).is_none_or(|e|e>source.bytes)
        || !crate::nrmb_ram::stream_managed(section){return;}
    let recipe=Recipe{source:source.clone(),offset,hash:blake3::hash(page)};
    let mut map=RECIPES.lock().unwrap_or_else(|e|e.into_inner());
    if map.insert(section,recipe).is_none(){STATS[1].fetch_add(1,Relaxed);}
    event(0);
}
pub(crate) fn recipe(section:usize)->Option<Recipe>{
    RECIPES.lock().unwrap_or_else(|e|e.into_inner()).get(&section).cloned()
}
pub(crate) fn forget(section:usize){
    if RECIPES.lock().unwrap_or_else(|e|e.into_inner()).remove(&section).is_some(){
        STATS[1].fetch_sub(1,Relaxed);
    }
}
pub(crate) fn released(){event(4);STATS[5].fetch_add(PAGE as u64,Release);}
pub(crate) fn restored(){event(6);STATS[5].fetch_sub(PAGE as u64,Release);}
pub(crate) fn pending()->bool{STATS[5].load(Acquire)!=0}
pub(crate) fn candidate(at:usize,len:usize)->bool{
    if !enabled() || len<PAGE || len>16<<20 || at.checked_add(len).is_none(){return false;}
    crate::inplace::physical_run(at/PAGE*PAGE,PAGE)
        .is_some_and(|r|crate::nrmb_ram::stream_managed(r.section))
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn only_complete_mip_suffix_is_admissible(){
        assert_eq!(suffix_first(0b11100,5),Some(2));
        assert_eq!(suffix_first(0b11111,5),Some(0));
        assert_eq!(suffix_first(0b10100,5),None);
        assert_eq!(suffix_first(0b100000,5),None);
        assert_eq!(suffix_first(u32::MAX,32),Some(0));
        assert_eq!(suffix_first(0,5),None);
        let owner=Owner{at:0x10000,len:PAGE,first:2,levels:0b11100};
        assert!(owner.covers(0x10000,PAGE,2));
        assert!(!owner.covers(0x10000,PAGE,1));
        assert!(!owner.covers(0x10000,PAGE+1,2));
    }
    #[test]fn recipe_requires_every_original_byte(){
        let bytes=vec![7u8;PAGE];
        let r=Recipe{source:Source{bytes:PAGE,replay:Arc::new(|o|{o.fill(7);Some(o.len())})},
            offset:0,hash:blake3::hash(&bytes)};
        assert!(r.matches(&bytes));
        let mut changed=bytes;changed[PAGE-1]=9;
        assert!(!r.matches(&changed));
        assert!(!r.matches(&changed[..PAGE-1]));
    }
}
