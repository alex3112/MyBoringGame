//! NRMB canonical physical homes, independent of guest virtual aliases.
//!
//! Consumers: the native shared-RAM RAGE ring and dedicated XMem shared
//! allocations. The XMem/inplace
//! mapping supplies a generation-stable section identity and byte offset.
//! The table owns the native allocation reference; resolving a different
//! guest alias of the same physical interval returns that same reference.
//! No RAM mirror, dirty journal or copy is created by this table.
//!
//! GPU-local homes use the existing guarded resident engine for actual
//! transfers, with canonical ownership and producer fence held here.
//! The CPU physical allocation is retained until a later release-on-send
//! phase; it is not the authoritative version while a GPU write is pending.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryClass {
    RageRing,
    XmemShared,
    PhysicalShared,
    GpuLocal,
}

struct Home<B> {
    section: usize,
    end: u64,
    backing_offset: u64,
    class: MemoryClass,
    backing: Arc<B>,
}

pub(crate) struct HomeTable<B> {
    // (section generation, first physical byte) -> authoritative home.
    homes: BTreeMap<(u64, u64), Home<B>>,
}

impl<B> HomeTable<B> {
    pub(crate) const fn new() -> Self {
        Self { homes: BTreeMap::new() }
    }

    /// Reject overlapping homes; no implicit replacement of live storage.
    /// The caller verifies the physical mapping and backing extent first.
    pub(crate) fn install(&mut self, generation: u64, section: usize,
        offset: u64, len: u64, backing_offset: u64, class: MemoryClass,
        backing: Arc<B>) -> bool
    {
        let Some(end) = offset.checked_add(len) else { return false; };
        if len == 0 || backing_offset.checked_add(len).is_none() {
            return false;
        }
        if self.homes.range((generation, 0)..=(generation, u64::MAX))
            .any(|(&(_, start), home)| home.section != section
                || (start < end && offset < home.end))
        {
            return false;
        }
        self.homes.insert((generation, offset), Home {
            section, end, backing_offset, class, backing,
        });
        true
    }

    /// Resolve a complete physical interval, never by guest address alone.
    /// A request spanning two homes, a hole or a retired generation fails.
    pub(crate) fn resolve(&self, generation: u64, section: usize,
        offset: u64, len: u64, class: MemoryClass) -> Option<(Arc<B>, u64)>
    {
        if len == 0 { return None; }
        let end = offset.checked_add(len)?;
        let (&(_, start), home) = self.homes
            .range((generation, 0)..=(generation, offset)).next_back()?;
        if home.section != section || home.class != class || end > home.end {
            return None;
        }
        let bias = home.backing_offset.checked_add(offset - start)?;
        Some((home.backing.clone(), bias))
    }

    pub(crate) fn overlaps(&self,generation:u64,offset:u64,len:u64)->bool {
        let Some(end)=offset.checked_add(len) else {return true;};
        len!=0 && self.homes.range((generation,0)..=(generation,u64::MAX))
            .any(|(&(_,start),home)|start<end && offset<home.end)
    }

    /// Return the owners so the caller can retire them behind GPU fences.
    pub(crate) fn remove_generation(&mut self, generation: u64) -> Vec<Arc<B>> {
        let keys: Vec<_> = self.homes.range((generation, 0)..=(generation, u64::MAX))
            .map(|(&key, _)| key).collect();
        keys.into_iter().filter_map(|key| self.homes.remove(&key))
            .map(|home| home.backing).collect()
    }
}

/// Native shared heap ownership, independent of the compatibility layer.
pub(crate) struct SharedBacking {
    pub(crate) id:u64,
    pub(crate) base:usize,
    pub(crate) bytes:usize,
    pub(crate) heap:windows::Win32::Graphics::Direct3D12::ID3D12Heap,
    pub(crate) buffer:windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) gpu:u64,
    pub(crate) physical:Option<(usize,u64)>,
    pub(crate) nrmb_ring:bool,
    pub(crate) charge:&'static AtomicU64,
}
impl Drop for SharedBacking {
    fn drop(&mut self){self.charge.fetch_sub(self.bytes as u64,Relaxed);}
}

/// Exact native read binding: the owner, host GPU VA and proven logical
/// extent travel together. No Shadow registration or dirty journal.
pub(crate) enum DirectRead {
    Shared(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket),
    Upload(Arc<crate::nrmb_native::Transfer>,u64,u64),
}
impl DirectRead {
    pub(crate) fn gpu(&self)->u64{match self{Self::Shared(_,gpu,_)|Self::Upload(_,gpu,_)=>*gpu}}
    pub(crate) fn len(&self)->u64{match self{Self::Shared(_,_,ticket)=>ticket.len,Self::Upload(_,_,len)=>*len}}
    pub(crate) fn base(&self)->u64{match self{Self::Shared(owner,..)=>owner.gpu,Self::Upload(owner,..)=>owner.gpu}}
    pub(crate) fn buffer(&self)->&windows::Win32::Graphics::Direct3D12::ID3D12Resource{match self{Self::Shared(owner,..)=>&owner.buffer,Self::Upload(owner,..)=>&owner.buffer}}
    pub(crate) fn keep(&self,list:&crate::host::HostList){
        match self{
            Self::Shared(owner,_,ticket)=>list.keep_native_root(owner.clone(),*ticket),
            Self::Upload(owner,..)=>list.keep_native_transfer(owner.clone()),
        }
    }
}

/// One transaction boundary for ownership of physical pages and tiles.
/// Indices are disjoint views of this registry, not independent owners.
pub(crate) struct Registry {
    shared:HomeTable<SharedBacking>,
    local:BTreeMap<LocalKey,Arc<LocalHome>>,
    tiles:BTreeMap<TileKey,LocalKey>,
    pub(crate) dedicated:BTreeMap<usize,DedicatedView>,
    pub(crate) pools:BTreeMap<u64,PoolAdmission>,
    physical_banks:BTreeMap<u64,PhysicalBank>,
    bank_members:BTreeMap<u64,BankMember>,
    pub(crate) pool_views:BTreeMap<usize,usize>,
    pub(crate) transfers:BTreeMap<u64,crate::nrmb_native::Entry>,
    // Non-authoritative, weak compatibility index. Native owners do not
    // require a Shadow; only legacy clients ask for this adapter.
    bindings:BTreeMap<LocalKey,BindingSet>,
}
impl Registry {
    const fn new()->Self{
        Self{shared:HomeTable::new(),local:BTreeMap::new(),tiles:BTreeMap::new(),
            dedicated:BTreeMap::new(),pools:BTreeMap::new(),physical_banks:BTreeMap::new(),bank_members:BTreeMap::new(),pool_views:BTreeMap::new(),transfers:BTreeMap::new(),bindings:BTreeMap::new()}
    }
    pub(crate) fn install(&mut self,generation:u64,section:usize,offset:u64,len:u64,
        backing_offset:u64,class:MemoryClass,backing:Arc<SharedBacking>)->bool{
        let Some(end)=offset.checked_add(len) else{return false;};
        if len==0 || class==MemoryClass::GpuLocal{return false;}
        if self.local.range((generation,offset/LOCAL_PAGE*LOCAL_PAGE)..(generation,end)).next().is_some(){return false;}
        self.shared.install(generation,section,offset,len,backing_offset,class,backing)
    }
    pub(crate) fn resolve(&self,generation:u64,section:usize,offset:u64,len:u64,class:MemoryClass)->Option<(Arc<SharedBacking>,u64)>{
        self.shared.resolve(generation,section,offset,len,class)
    }
    pub(crate) fn remove_generation(&mut self,generation:u64)->Vec<Arc<SharedBacking>>{
        // Local producer retirement remains driven by the existing
        // publication protocol, never by dropping a live fence.
        self.shared.remove_generation(generation)
    }
}
pub(crate) static REGISTRY:Mutex<Registry>=Mutex::new(Registry::new());

// A source bank has one lifetime/identity, even when its RAM is composed
// of independently releasable sections. A member generation and physical
// offset translate to a stable bank page index. GPU authority still uses
// the very same member generation in LocalHome; no second owner is made.
struct PhysicalBank {remaining:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct BankMember {bank:u64,section:usize,first_page:u64,bytes:u64}
impl BankMember {
    fn page(self,section:usize,offset:u64,len:u64)->Option<u64>{
        if section!=self.section || len==0 || offset.checked_add(len)?>self.bytes{return None;}
        self.first_page.checked_add(offset/LOCAL_PAGE)
    }
}
static BANK_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) const BANK_COLUMNS:[&str;7]=[
    "nrmb_physical_bank_created_cumulative","nrmb_physical_bank_live",
    "nrmb_physical_bank_capacity_bytes_live","nrmb_physical_bank_mapped_bytes_cumulative",
    "nrmb_physical_bank_destroyed_cumulative",
    "nrmb_physical_bank_independent_pages_live","nrmb_physical_bank_managed_capacity_bytes_live",
];
pub(crate) fn bank_audit()->[u64;7]{BANK_STATS.each_ref().map(|n|n.load(Relaxed))}
// Publish the complete layout atomically before XMem issues any PPN.
// A failure must leave no member, generation or counters in the registry.
pub fn register_transient_bank(sections:&[(usize,u64)])->bool{
    let Some(&(first,_))=sections.first() else{return false;};
    let Some(bank)=crate::inplace::section_generation(first) else{return false;};
    let mut members=BTreeMap::new();
    let mut pages=0u64;
    let mut managed=0u64;
    for &(section,bytes) in sections{
        if bytes==0 || bytes%LOCAL_PAGE!=0{return false;}
        if crate::nrmb_ram::managed(section){
            if bytes!=LOCAL_PAGE{return false;}
            managed+=1;
        }
        let Some(generation)=crate::inplace::section_generation(section) else{return false;};
        let m=BankMember{bank,section,first_page:pages,bytes};
        if members.insert(generation,m).is_some(){return false;}
        let Some(next)=pages.checked_add(bytes/LOCAL_PAGE) else{return false;};
        pages=next;
    }
    let Some(bytes)=pages.checked_mul(LOCAL_PAGE) else{return false;};
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    if registry.physical_banks.contains_key(&bank) || members.keys().any(|g|registry.bank_members.contains_key(g)){
        return false;
    }
    registry.physical_banks.insert(bank,PhysicalBank{remaining:members.len()});
    registry.bank_members.extend(members);
    BANK_STATS[0].fetch_add(1,Relaxed);
    BANK_STATS[1].fetch_add(1,Relaxed);
    BANK_STATS[2].fetch_add(bytes,Relaxed);
    BANK_STATS[5].fetch_add(managed,Relaxed);
    BANK_STATS[6].fetch_add(managed*LOCAL_PAGE,Relaxed);
    true
}
pub(crate) fn forget_physical_bank(generation:u64){
    if BANK_STATS[1].load(Relaxed)==0{return;}
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(member)=registry.bank_members.remove(&generation){
        BANK_STATS[2].fetch_sub(member.bytes,Relaxed);
        if crate::nrmb_ram::managed(member.section){
            BANK_STATS[5].fetch_sub(1,Relaxed);
            BANK_STATS[6].fetch_sub(member.bytes,Relaxed);
        }
        let bank=registry.physical_banks.get_mut(&member.bank).expect("live NRMB bank member");
        bank.remaining-=1;
        if bank.remaining==0{
            registry.physical_banks.remove(&member.bank);
            BANK_STATS[1].fetch_sub(1,Relaxed);
            BANK_STATS[4].fetch_add(1,Relaxed);
        }
    }
}
pub fn note_transient_mapping(section:usize,offset:u64,len:u64){
    let Some(generation)=crate::inplace::section_generation(section) else{return;};
    let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    if registry.bank_members.get(&generation).is_some_and(|m|m.page(section,offset,len).is_some()){
        BANK_STATS[3].fetch_add(len,Relaxed);
    }
}
#[test]
fn bank_ranges_preserve_physical_bounds(){
    let m=BankMember{bank:1,section:7,first_page:9,bytes:3*65536};
    assert_eq!(m.page(7,65536,65536),Some(10));
    assert_eq!(m.page(8,65536,65536),None);
    assert_eq!(m.page(7,2*65536,2*65536),None);
    assert_eq!(m.page(7,u64::MAX,2),None);
    assert_eq!(m.page(7,0,0),None);
}

#[derive(Clone,Copy)]
pub(crate) struct DedicatedView {
    pub(crate) handle:usize,
    pub(crate) generation:u64,
    pub(crate) bytes:usize,
    pub(crate) id:u64,
    pub(crate) attributes:u64,
}
#[derive(Clone,Copy)]
pub(crate) struct PoolAdmission {
    pub(crate) section:usize,
    pub(crate) bytes:u64,
    pub(crate) refused:bool,
    pub(crate) nrmb_ring:bool,
}
impl Registry {
    pub(crate) fn install_dedicated(&mut self,base:usize,view:DedicatedView,backing:Arc<SharedBacking>)->bool {
        let Some(end)=base.checked_add(view.bytes) else{return false;};
        if self.dedicated.range(..end).next_back().is_some_and(|(&start,v)|start.saturating_add(v.bytes)>base){return false;}
        if !self.install(view.generation,view.handle,0,view.bytes as u64,0,MemoryClass::XmemShared,backing){return false;}
        self.dedicated.insert(base,view);
        true
    }
    pub(crate) fn resolve_dedicated(&self,start:usize,len:u64)->Option<(Arc<SharedBacking>,u64)> {
        let (&base,view)=self.dedicated.range(..=start).next_back()?;
        let bias=(start-base) as u64;
        if bias.checked_add(len)?>view.bytes as u64{return None;}
        self.resolve(view.generation,view.handle,bias,len,MemoryClass::XmemShared)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BufferPlacement {
    #[default]
    Compatibility,
    CpuVisible,
    LocalWriteCandidate,
}
impl BufferPlacement {
    pub(crate) fn from_intent(intent:crate::nrmb_placement::Intent,start:u64,len:u64)->Self {
        use crate::nrmb_placement::Intent;
        match intent {
            Intent::CpuUpload | Intent::CpuReadback => Self::CpuVisible,
            Intent::GpuWritable if start.checked_next_multiple_of(LOCAL_PAGE)
                .and_then(|a|a.checked_add(LOCAL_PAGE))
                .zip(start.checked_add(len)).is_some_and(|(first_end,end)|first_end<=end)
                => Self::LocalWriteCandidate,
            _ => Self::Compatibility,
        }
    }
}
static POLICY_STATS:[AtomicU64;7]=[const{AtomicU64::new(0)};7];
pub(crate) fn register_buffer(intent:crate::nrmb_placement::Intent,start:u64,len:u64)->BufferPlacement {
    if !crate::nrmb_residency::nrmb_on() || !crate::nrmb_placement::on() {
        return BufferPlacement::Compatibility;
    }
    let placement=BufferPlacement::from_intent(intent,start,len);
    if placement==BufferPlacement::LocalWriteCandidate {
        POLICY_STATS[0].fetch_add(1,Relaxed);
        POLICY_STATS[1].fetch_add(len,Relaxed);
    }
    placement
}
pub(crate) fn note_local_backing(bytes:u64) { POLICY_STATS[2].fetch_add(bytes,Relaxed); }
pub(crate) fn note_initial_candidate(admitted:bool) {
    POLICY_STATS[if admitted{4}else{3}].fetch_add(1,Relaxed);
}
pub(crate) fn note_scoped_fallback(published:usize,retained:usize) {
    POLICY_STATS[5].fetch_add(published as u64,Relaxed);
    POLICY_STATS[6].fetch_add(retained as u64,Relaxed);
}
// Immutable mapping classification, separate from mutable guard and
// producer state. The caller holds MAPPING's read lease. View changes
// invalidate affected virtual buckets including all physical aliases;
// section lifetime changes invalidate all proofs. No dynamic
// CPU-write/guard rejection is cached.
#[derive(Clone,Debug)]
pub(crate) struct PageProof {
    pub(crate) run:crate::inplace::PhysicalRun,
    pub(crate) aliases:Arc<[usize]>,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum PageRefusal { Physical, SharedSection, Aliases }
pub(crate) type PageResult=Result<PageProof,PageRefusal>;
const PROOF_LIMIT:usize=32768;
thread_local! {
    static PAGE_PROOFS:std::cell::RefCell<BTreeMap<usize,((u64,u64),PageResult)>>=
        std::cell::RefCell::new(BTreeMap::new());
}
static PROOF_STATS:[AtomicU64;10]=[const{AtomicU64::new(0)};10];
pub(crate) fn page_proof(at:usize)->PageResult {
    let epoch=crate::inplace::proof_epoch(at);
    PAGE_PROOFS.with(|cell| {
        let mut cache=cell.borrow_mut();
        if let Some((saved,found))=cache.get(&at) {
            if *saved==epoch {
                PROOF_STATS[if found.is_ok(){1}else{2}].fetch_add(1,Relaxed);
                return found.clone();
            }
            PROOF_STATS[0].fetch_add(1,Relaxed);
        }
        let proof=match crate::inplace::physical_page(at) {
            None=>Err(PageRefusal::Physical),
            Some((run,_)) if run.committed=>Err(PageRefusal::SharedSection),
            Some((_,aliases)) if aliases.is_empty() || aliases.len()>crate::watch::MANY_VIEWS
                || !aliases.contains(&at)=>Err(PageRefusal::Aliases),
            Some((run,aliases))=>Ok(PageProof{run,aliases:aliases.into()}),
        };
        let idx=match &proof {
            Ok(_)=>3,Err(PageRefusal::Physical)=>4,
            Err(PageRefusal::SharedSection)=>5,Err(PageRefusal::Aliases)=>6,
        };
        PROOF_STATS[idx].fetch_add(1,Relaxed);
        if cache.len()>=PROOF_LIMIT && !cache.contains_key(&at) { cache.clear(); }
        cache.insert(at,(epoch,proof.clone()));
        proof
    })
}

// A weak directory of native buffer bindings, keyed by physical page,
// rather than by guest VA. It is an index of potential owners, not a
// claim that each GPU allocation is currently authoritative. A live
// LocalHome is always preferred; full mapping proof is mandatory.
#[derive(Clone)]
pub(crate) struct CompatibilityBinding {
    owner:crate::shadow::OwnerRef,
    at:u64,
}
impl CompatibilityBinding {
    pub(crate) fn new(shadow:&Arc<crate::shadow::Shadow>,offset:u64)->Self{
        Self{owner:crate::shadow::OwnerRef::new(shadow),at:shadow.span().0.saturating_add(offset)}
    }
}
#[derive(Default)]
struct BindingSet {
    // Candidate observations may be incomplete/capped. The exact active
    // adapter is separate from the advisory observations, never capped.
    candidates:Vec<CompatibilityBinding>,
    resident:Option<CompatibilityBinding>,
}
const BINDING_LIMIT:usize=32768;
pub(crate) fn alias_pilot()->bool {
    static ON:std::sync::OnceLock<bool>=std::sync::OnceLock::new();
    crate::nrmb_residency::nrmb_on()
        && *ON.get_or_init(||std::env::var_os("VICTORY_NRMB_ALIASES").is_some_and(|v|v=="1"))
}
pub(crate) fn index_local_binding(shadow:&Arc<crate::shadow::Shadow>) {
    if !alias_pilot() || !shadow.card_local() || shadow.is_physical_alias() { return; }
    let (start,len)=shadow.span();
    if !start.is_multiple_of(LOCAL_PAGE) || len<LOCAL_PAGE || len>128<<20 {return;}
    let Some(_mapping)=crate::watch::title_memory_reading_now() else {return;};
    let mut pages=Vec::new();
    for off in (0..len/LOCAL_PAGE*LOCAL_PAGE).step_by(LOCAL_PAGE as usize) {
        let at=start+off;
        if let Ok(p)=page_proof(at as usize) {
            pages.push(((p.run.generation,p.run.offset),at));
        }
    }
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    let index=&mut registry.bindings;
    for (key,at) in pages {
        if index.len()>=BINDING_LIMIT && !index.contains_key(&key) { break; }
        let list=&mut index.entry(key).or_default().candidates;
        list.retain(|b|b.owner.alive());
        if list.len()<4 && !list.iter().any(|b|b.at==at && b.owner.id()==shadow.id()) {
            list.push(CompatibilityBinding{owner:crate::shadow::OwnerRef::new(shadow),at});
        }
    }
}
// Advisory veto for sparse baselines: preserve the old reference for
// pages already known to have another native binding. Never upgrade a
// weak owner under STATE (its last Arc could drop under the lock).
// An incomplete directory is not proof of exclusivity; future foreign
// uses of discarded pages still take the safe publication fallback.
pub(crate) fn competing_local_binding(generation:u64,offset:u64,owner:u64)->bool {
    let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    registry.bindings.get(&(generation,offset)).is_some_and(|set|
        set.candidates.iter().chain(set.resident.iter()).any(|b|
            b.owner.alive() && b.owner.id()!=owner))
}
pub(crate) fn local_bindings(run:crate::inplace::PhysicalRun)->Vec<(Arc<crate::shadow::Shadow>,u64)> {
    let key=(run.generation,run.offset);
    // Clone weak refs under the ownership transaction, upgrade only after
    // unlocking so the final Shadow Arc can never drop under REGISTRY.
    let weak={
        let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        registry.bindings.get(&key).map(|set|
            set.resident.iter().chain(set.candidates.iter()).cloned().collect::<Vec<_>>()).unwrap_or_default()
    };
    let out:Vec<_>=weak.into_iter().filter_map(|b|Some((b.owner.upgrade()?,b.at))).collect();
    PROOF_STATS[if out.is_empty(){8}else{7}].fetch_add(1,Relaxed);
    out
}
pub(crate) fn note_alias_binding() { PROOF_STATS[9].fetch_add(1,Relaxed); }
static REFRESH_STATS:[AtomicU64;2]=[const{AtomicU64::new(0)};2];
pub(crate) fn note_resident_refresh(len:usize) {
    REFRESH_STATS[0].fetch_add(1,Relaxed);
    REFRESH_STATS[1].fetch_add(len as u64,Relaxed);
}
pub(crate) const LAYOUT_COLUMNS:&[&str]=&[
    "nrmb_mapping_epoch","nrmb_page_proof_invalidations_cumulative",
    "nrmb_page_proof_hits_cumulative","nrmb_page_refusal_hits_cumulative",
    "nrmb_page_proof_success_cumulative","nrmb_page_no_physical_proof_cumulative",
    "nrmb_page_shared_section_refusals_cumulative","nrmb_page_alias_refusals_cumulative",
    "nrmb_binding_index_hits_cumulative","nrmb_binding_index_misses_cumulative",
    "nrmb_binding_index_aliases_cumulative","nrmb_resident_writewatch_queries_omitted_cumulative",
    "nrmb_resident_writewatch_bytes_omitted_cumulative",
];
pub(crate) fn layout_audit()->[u64;13] {
    let mut out=[0;13];
    out[0]=crate::inplace::mapping_epoch();
    for (i,n) in PROOF_STATS.iter().enumerate(){out[i+1]=n.load(Relaxed);}
    out[11]=REFRESH_STATS[0].load(Relaxed);out[12]=REFRESH_STATS[1].load(Relaxed);
    out
}

static CANONICAL_TILE_VIEWS:[AtomicU64;2]=[const{AtomicU64::new(0)};2];
pub(crate) fn note_canonical_tile_view(bytes:u64) {
    CANONICAL_TILE_VIEWS[0].fetch_add(1,Relaxed);
    CANONICAL_TILE_VIEWS[1].fetch_add(bytes,Relaxed);
}

pub(crate) const POLICY_COLUMNS:&[&str]=&[
    "nrmb_registered_local_candidates_cumulative",
    "nrmb_registered_local_candidate_bytes_cumulative",
    "nrmb_creation_policy_local_bytes_cumulative",
    "nrmb_initial_producer_candidates_cumulative",
    "nrmb_initial_producer_admissions_cumulative",
    "nrmb_scoped_fallback_pages_published_cumulative",
    "nrmb_scoped_fallback_page_retention_events_cumulative",
    "nrmb_resident_effective_budget_bytes","nrmb_resident_full_admission_skips_cumulative",
    "nrmb_native_handoff_candidates_cumulative","nrmb_native_handoff_batches_cumulative",
    "nrmb_native_handoff_pages_cumulative","nrmb_native_handoff_bytes_cumulative",
    "nrmb_native_handoff_competing_or_cpu_cumulative","nrmb_native_handoff_busy_cumulative",
    "nrmb_native_handoff_batch_refusals_cumulative","nrmb_native_handoff_wait_ns_cumulative",
    "nrmb_internal_refresh_publications_cumulative","nrmb_internal_refresh_readback_bytes_cumulative",
    "nrmb_merge_partition_queries_cumulative","nrmb_merge_excluded_logical_bytes_cumulative",
    "nrmb_merge_mixed_ranges_cumulative","nrmb_canonical_tile_views_cumulative",
    "nrmb_canonical_tile_view_logical_bytes_cumulative",
    "nrmb_native_refresh_proofs_cumulative","nrmb_native_refresh_owned_logical_bytes_cumulative",
    "nrmb_native_refresh_full_cumulative","nrmb_native_refresh_mixed_clean_cumulative",
    "nrmb_native_refresh_jobs_omitted_cumulative","nrmb_native_refresh_job_logical_bytes_cumulative",
    "nrmb_native_producer_index_ranges_cumulative",
    "nrmb_native_reads_recorded_cumulative","nrmb_native_read_recorded_logical_bytes_cumulative",
    "nrmb_native_read_generation_hits_cumulative","nrmb_native_read_reproven_cumulative",
    "nrmb_native_read_execution_skips_cumulative","nrmb_native_read_execution_fallbacks_cumulative",
    "nrmb_native_read_record_busy_cumulative",
    "nrmb_mixed_reads_recorded_cumulative","nrmb_read_ticket_cache_hits_cumulative",
    "nrmb_mixed_reads_executed_cumulative","nrmb_mixed_read_ram_ranges_cumulative",
    "nrmb_mixed_read_ram_logical_bytes_cumulative","nrmb_mixed_read_gpu_logical_bytes_cumulative",
    "nrmb_mixed_read_invalidated_cumulative",
    "nrmb_early_alloc_attempts_cumulative","nrmb_early_alloc_resolved_cumulative",
    "nrmb_early_alloc_local_cumulative","nrmb_early_alloc_local_logical_bytes_cumulative",
];
pub(crate) fn policy_audit()->[u64;49] {
    let mut out=[0;49];
    out[..7].copy_from_slice(&POLICY_STATS.each_ref().map(|n|n.load(Relaxed)));
    if crate::nrmb_residency::nrmb_on() {
        out[7]=crate::nrmb_residency::resident_budget_pages() as u64*LOCAL_PAGE;
        out[8]=crate::nrmb_residency::nrmb_resident_full_skips();
        out[9..17].copy_from_slice(&crate::nrmb_residency::native_transfer_audit());
        out[17..22].copy_from_slice(&crate::nrmb_residency::internal_refresh_audit());
        out[22..24].copy_from_slice(&CANONICAL_TILE_VIEWS.each_ref().map(|n|n.load(Relaxed)));
        out[24..31].copy_from_slice(&crate::nrmb_residency::native_refresh_audit());
        out[31..38].copy_from_slice(&crate::nrmb_residency::native_record_audit());
        out[38..45].copy_from_slice(&crate::nrmb_residency::mixed_read_audit());
        out[45..49].copy_from_slice(&crate::shadow::early_alloc_audit());
    }
    out
}

static DIRECT_ROOT:[AtomicU64;2]=[const{AtomicU64::new(0)};2];
pub(crate) fn direct_root_constant(address:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    if let Some(ticket)=crate::nrmb_mapping::ring_constant_ticket(address)
        && let Some(home)=resolve_constant_ticket(ticket){return Some(home);}
    crate::nrmb_owned::direct_shared(address,64<<10,256)
}
// Root views have no length in the guest ABI. Only use an explicit
// source-owned extent or the existing registered buffer's logical bounds.
// Never infer an unbounded allocation merely from membership in the ring.
pub(crate) fn bounded_root_tail(base:u64,width:u64,address:u64,limit:u64)->Option<u64>{
    let tail=width.checked_sub(address.checked_sub(base)?)?.min(limit);
    (tail!=0).then_some(tail)
}
pub(crate) fn direct_root_shared_tail(address:u64,limit:u64,constant:bool)
    ->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    let alignment=if constant{256}else{16};
    if let Some((base,width))=crate::nrmb_owned::shared_extent(address,1){
        let len=bounded_root_tail(base,width,address,limit)?;
        let result=crate::nrmb_owned::direct_shared(address,len,alignment)?;
        return result.2.current().then_some(result);
    }
    if !crate::nrmb_mapping::direct_ring_on() || !crate::nrmb_mapping::ring_range(usize::try_from(address).ok()?,1){
        return None;
    }
    let (base,width)=crate::shadow::extent(address)?;
    let len=bounded_root_tail(base,width,address,limit)?;
    if constant{
        resolve_constant_ticket(crate::nrmb_mapping::ring_constant_range_ticket(address,len)?)
    }else{
        direct_ring_buffer(address,len,alignment)
    }
}
#[cfg(test)]
#[test]
fn bounded_native_root_tail_never_widens(){
    assert_eq!(bounded_root_tail(0x1000,0x100,0x1080,65536),Some(0x80));
    assert_eq!(bounded_root_tail(0x1000,0x20000,0x1000,65536),Some(65536));
    assert_eq!(bounded_root_tail(0x1000,0x100,0x1100,65536),None);
    assert_eq!(bounded_root_tail(0x1000,0x100,0xfff,65536),None);
    assert_eq!(bounded_root_tail(0x1000,0x100,0x1000,0),None);
}
pub(crate) fn direct_ring_cbv(address:u64,len:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    if address%256!=0 || len%256!=0{return None;}
    if let Some(ticket)=crate::nrmb_mapping::ring_constant_range_ticket(address,len){
        if let Some(home)=resolve_constant_ticket(ticket){return Some(home);}
    }
    crate::nrmb_owned::direct_shared(address,len,256)
}
// All consumers retain the exact same physical owner and mapping ticket.
// Constants must also fit the constant subregion, not just the ring.
pub(crate) fn direct_ring_table_constant(address:u64,len:u64,alignment:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    if crate::nrmb_mapping::direct_ring_on() && let Some(ticket)=crate::nrmb_mapping::ring_constant_range_ticket(address,len)
        && let Some(home)=resolve_ring_ticket(ticket,alignment){return Some(home);}
    crate::nrmb_owned::direct_shared(address,len,alignment)
}
pub(crate) fn direct_ring_buffer(address:u64,len:u64,alignment:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    resolve_ring_ticket(crate::nrmb_mapping::ring_buffer_ticket(address,len)?,alignment)
}
pub(crate) fn direct_shared_buffer(address:u64,len:u64,alignment:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    direct_ring_buffer(address,len,alignment)
        .or_else(||crate::nrmb_owned::direct_shared(address,len,alignment))
}
fn resolve_constant_ticket(ticket:crate::nrmb_mapping::MappingTicket)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    resolve_ring_ticket(ticket,256)
}
struct RingOwnerProof{
    section:usize,generation:u64,start:u64,end:u64,bias:u64,
    owner:std::sync::Weak<SharedBacking>,
}
thread_local!{static RING_OWNER:std::cell::RefCell<Option<RingOwnerProof>>=const{std::cell::RefCell::new(None)};}
fn resolve_ring_ticket(ticket:crate::nrmb_mapping::MappingTicket,alignment:u64)->Option<(Arc<SharedBacking>,u64,crate::nrmb_mapping::MappingTicket)>{
    if ticket.len==0 || alignment==0 || ticket.start%alignment!=0 || !ticket.current(){return None;}
    let end=ticket.offset.checked_add(ticket.len)?;
    let fast=crate::nrmb_mapping::ring_fast();
    let cached=if fast{
        RING_OWNER.with(|cell|{
            let p=cell.borrow();
            let p=p.as_ref()?;
            if p.section!=ticket.section || p.generation!=ticket.generation
                || ticket.offset<p.start || end>p.end{return None;}
            Some((p.owner.upgrade()?,p.bias.checked_add(ticket.offset-p.start)?))
        })
    }else{None};
    let (owner,bias)=if let Some(cached)=cached{cached}else{
        let (owner,bias,proof)={
            let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
            let (&(_,start),h)=registry.shared.homes.range((ticket.generation,0)..=(ticket.generation,ticket.offset)).next_back()?;
            if h.section!=ticket.section || h.class!=MemoryClass::RageRing || end>h.end{return None;}
            let bias=h.backing_offset.checked_add(ticket.offset-start)?;
            let proof=RingOwnerProof{section:h.section,generation:ticket.generation,start,end:h.end,
                bias:h.backing_offset,owner:Arc::downgrade(&h.backing)};
            (h.backing.clone(),bias,proof)
        };
        if fast{RING_OWNER.with(|cell|*cell.borrow_mut()=Some(proof));}
        (owner,bias)
    };
    let gpu=owner.gpu.checked_add(bias)?;
    if gpu%alignment!=0 || !ticket.current(){return None;}
    Some((owner,gpu,ticket))
}
pub(crate) fn direct_root_note(bytes:u64){DIRECT_ROOT[0].fetch_add(1,Relaxed);DIRECT_ROOT[1].fetch_add(bytes,Relaxed);}
pub(crate) const ROOT_COLUMNS:[&str;2]=["nrmb_direct_root_cbv_cumulative","nrmb_direct_root_cbv_logical_bytes_cumulative"];
pub(crate) fn root_audit()->[u64;2]{DIRECT_ROOT.each_ref().map(|n|n.load(Relaxed))}

// Count actual consumer substitutions, separately from root descriptors.
// No logical byte counter is represented as bus traffic saved.
static DIRECT_CONSUMERS:[AtomicU64;19]=[const{AtomicU64::new(0)};19];
pub(crate) const DIRECT_CONSUMER_COLUMNS:[&str;19]=[
    "nrmb_root_cbv_requests_cumulative",
    "nrmb_ring_cbv_descriptors_created_cumulative",
    "nrmb_ring_cbv_heap_sweep_omitted_cumulative",
    "nrmb_ring_cbv_recording_direct_cumulative",
    "nrmb_upload_vertex_direct_cumulative",
    "nrmb_upload_index_direct_cumulative",
    "nrmb_native_table_constants_cumulative",
    "nrmb_ring_srv_descriptors_cumulative",
    "nrmb_ring_srv_recording_direct_cumulative",
    "nrmb_ring_ia_direct_cumulative",
    "nrmb_ring_resource_creation_direct_cumulative",
    "nrmb_root_cbv_bounded_tail_direct_cumulative",
    "nrmb_root_srv_direct_cumulative",
    "nrmb_root_srv_table_direct_cumulative",
    "nrmb_native_upload_srv_descriptors_cumulative",
    "nrmb_native_indirect_arguments_direct_cumulative",
    "nrmb_native_indirect_counts_direct_cumulative",
    "nrmb_native_root_uav_direct_cumulative",
    "nrmb_native_buffer_transfer_copies_cumulative",
];
pub(crate) fn direct_consumer_note(kind:usize){DIRECT_CONSUMERS[kind].fetch_add(1,Relaxed);}
pub(crate) fn direct_consumer_audit()->[u64;19]{DIRECT_CONSUMERS.each_ref().map(|n|n.load(Relaxed))}

pub(crate) const COLUMNS: &[&str] = &[
    "nrmb_home_ring_count", "nrmb_home_ring_bytes",
    "nrmb_home_xmem_count", "nrmb_home_xmem_bytes",
    "nrmb_home_xmem_resolves_cumulative", "nrmb_home_xmem_misses_cumulative",
    "nrmb_home_vram_reserved_pages", "nrmb_home_vram_authoritative_bytes",
    "nrmb_home_vram_admissions_cumulative", "nrmb_home_vram_submissions_cumulative",
    "nrmb_home_vram_restored_pages_cumulative", "nrmb_home_vram_revoked_pages_cumulative",
];
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
pub(crate) static XMEM_RESOLVES: AtomicU64 = AtomicU64::new(0);
pub(crate) static XMEM_MISSES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn audit() -> [u64; 12] {
    let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = [0; 12];
    for (&(_, start), home) in &registry.shared.homes {
        let index = match home.class {
            MemoryClass::RageRing => 0,
            MemoryClass::XmemShared => 2,
            MemoryClass::PhysicalShared => continue, // existing physical-pool audit
            MemoryClass::GpuLocal => unreachable!("local homes use the resident index"),
        };
        result[index] += 1;
        result[index+1] += home.end - start;
    }
    result[4] = XMEM_RESOLVES.load(Relaxed);
    result[5] = XMEM_MISSES.load(Relaxed);
    for home in registry.local.values() {
        if home.fence() == 0 { result[6] += 1; }
        else { result[7] += LOCAL_PAGE; }
    }
    result[8..].copy_from_slice(&LOCAL_STATS.each_ref().map(|n| n.load(Relaxed)));
    result
}

// The physical home registry has two typed indices: shared buffers and
// guarded device-local pages. The latter is not a second GPU allocation.
// A lease pins the existing D3D12 Shadow; the fence is the sole version
// authority for this page. Reservation (0) means RAM is still current.
const LOCAL_PAGE: u64 = 64 << 10;
type LocalKey = (u64, u64);
static LOCAL_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
// Physical Xbox identity -> LocalHome -> exact native tile. The reverse
// index forbids two different physical identities from claiming the
// same writable VRAM tile, even if a future allocator maps aliases.
type TileKey=crate::nrmb_tiles::TileKey;
static TILE_ADMISSIONS:AtomicU64=AtomicU64::new(0);
pub(crate) fn tile_home_audit()->(u64,u64) {
    (REGISTRY.lock().unwrap_or_else(|e|e.into_inner()).tiles.len() as u64,
        TILE_ADMISSIONS.load(Relaxed))
}

// Actual D3D12 allocation identity, independent of CPU baseline,
// Shadow journal, or guest object lifetime. Logical views retain this
// same allocation; the physical-page Home Table records the fence and
// offset separately. Shadow is still a compatibility adapter.
// Compact positive-only projection of the native allocation's
// submitted page ownership. STATE remains the source of truth for
// physical identity, aliases and publication. Clearing a bit precedes
// invalidation of the old owner's epoch; setting it requires a queue-
// ordered version and an exact LocalHome. No negative proof is cached.
struct NativeAuthority {
    bytes:u64,
    words:Box<[AtomicU64]>,
}
impl NativeAuthority {
    fn new(bytes:u64)->Self {
        let pages=bytes.div_ceil(LOCAL_PAGE);
        Self{bytes,words:(0..pages.div_ceil(64)).map(|_|AtomicU64::new(0))
            .collect::<Vec<_>>().into_boxed_slice()}
    }
    fn set(&self,offset:u64,valid:bool) {
        if !offset.is_multiple_of(LOCAL_PAGE)
            || offset.checked_add(LOCAL_PAGE).is_none_or(|end|end>self.bytes) {return;}
        let page=offset/LOCAL_PAGE;
        let bit=1u64<<(page%64);
        if valid {self.words[(page/64) as usize].fetch_or(bit,std::sync::atomic::Ordering::Release);}
        else {self.words[(page/64) as usize].fetch_and(!bit,std::sync::atomic::Ordering::Release);}
    }
    fn gaps(&self,offset:u64,len:u64)->Option<Vec<(u64,u64)>> {
        let end=offset.checked_add(len)?;
        if len==0 || end>self.bytes{return None;}
        let mut at=offset;
        let mut gaps:Vec<(u64,u64)>=Vec::new();
        let mut any=false;
        while at<end{
            let stop=((at/LOCAL_PAGE+1)*LOCAL_PAGE).min(end);
            let page=at/LOCAL_PAGE;
            let owned=self.words[(page/64) as usize].load(std::sync::atomic::Ordering::Acquire)&(1u64<<(page%64))!=0;
            if owned{any=true;}
            else if let Some(last)=gaps.last_mut() && last.1==at{last.1=stop;}
            else{gaps.push((at,stop));}
            at=stop;
        }
        any.then_some(gaps)
    }
    fn covers(&self,offset:u64,len:u64)->bool {
        let Some(end)=offset.checked_add(len) else {return false;};
        if len==0 || end>self.bytes {return false;}
        let mut first=offset/LOCAL_PAGE;
        let last=(end-1)/LOCAL_PAGE;
        while first<=last {
            let from=first%64;
            let to=(last-first).min(63-from)+from;
            let mask=(u64::MAX<<from)&(u64::MAX>>(63-to));
            if self.words[(first/64) as usize].load(std::sync::atomic::Ordering::Acquire)&mask!=mask {
                return false;
            }
            first+=to-from+1;
        }
        true
    }
}
#[cfg(test)]
#[test]
fn native_authority_exact_intervals_and_revocation() {
    let a=NativeAuthority::new(130*LOCAL_PAGE);
    assert!(!a.covers(0,1));
    for page in 62..67 {a.set(page*LOCAL_PAGE,true);}
    assert!(a.covers(62*LOCAL_PAGE+17,4*LOCAL_PAGE));
    assert!(!a.covers(61*LOCAL_PAGE,2*LOCAL_PAGE));
    assert!(!a.covers(62*LOCAL_PAGE,6*LOCAL_PAGE));
    a.set(64*LOCAL_PAGE,false);
    assert!(!a.covers(63*LOCAL_PAGE,2*LOCAL_PAGE));
    assert!(a.covers(65*LOCAL_PAGE,2*LOCAL_PAGE));
    assert!(!a.covers(130*LOCAL_PAGE,1));
    assert!(!a.covers(u64::MAX,2));
    assert!(!a.covers(0,0));
    assert_eq!(a.gaps(63*LOCAL_PAGE+17,2*LOCAL_PAGE),Some(vec![(64*LOCAL_PAGE,65*LOCAL_PAGE)]));
    assert_eq!(a.gaps(0,LOCAL_PAGE),None);
}

static OWNER_ROUTE:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) const OWNER_ROUTE_COLUMNS:[&str;4]=[
    "nrmb_owner_merge_partitions_cumulative",
    "nrmb_owner_merge_excluded_bytes_cumulative",
    "nrmb_owner_producer_partitions_cumulative",
    "nrmb_owner_producer_excluded_bytes_cumulative",
];
pub(crate) fn owner_route_audit()->[u64;4]{OWNER_ROUTE.each_ref().map(|n|n.load(Relaxed))}
pub(crate) fn note_owner_merge(len:usize,gaps:&[(usize,usize)]){
    let ram=gaps.iter().map(|(a,b)|b-a).sum::<usize>();
    OWNER_ROUTE[0].fetch_add(1,Relaxed);
    OWNER_ROUTE[1].fetch_add(len.saturating_sub(ram) as u64,Relaxed);
}
pub(crate) fn note_owner_producer(len:usize){
    OWNER_ROUTE[2].fetch_add(1,Relaxed);
    OWNER_ROUTE[3].fetch_add(len as u64,Relaxed);
}
static NEXT_GPU_STORAGE:AtomicU64=AtomicU64::new(1);
static NATIVE_BUFFER_VIEWS:[AtomicU64;2]=[const{AtomicU64::new(0)};2];
pub(crate) const NATIVE_BUFFER_VIEW_COLUMNS:[&str;2]=[
    "nrmb_default_storage_views_created_cumulative",
    "nrmb_default_storage_views_live",
];
pub(crate) fn native_buffer_view_audit()->[u64;2]{NATIVE_BUFFER_VIEWS.each_ref().map(|n|n.load(Relaxed))}

// Allocation-scoped native coherence. The historical adapter may
// consult this state but cannot create a second authority for it.
#[derive(Default)]
pub(crate) struct OwnerCoherence {
    pub(crate) producer:std::sync::atomic::AtomicBool,
    pub(crate) generation:AtomicU64,
    pub(crate) seed:AtomicU64,
    pub(crate) hash_uncertain:Mutex<std::collections::BTreeSet<u32>>,
}
impl OwnerCoherence {
    pub(crate) fn invalidate(&self){
        // All authority writers are serialized by the residency engine.
        // Leave odd generations to the in-progress bitmap mutation.
        self.generation.fetch_add(2,std::sync::atomic::Ordering::AcqRel);
    }
    pub(crate) fn epoch(&self)->u64{self.generation.load(std::sync::atomic::Ordering::Acquire)}
}
// The native allocation, not a logical Shadow view, owns its CPU fallback
// stamps and its remaining compatibility producer journal. These are
// consulted only for CPU-authoritative gaps and legacy consumers.
pub(crate) struct CpuJournal {
    start:u64,
    pub(crate) copied:Mutex<Vec<u64>>,
    pub(crate) ranged:Mutex<[(usize,usize,u64);2]>,
    pub(crate) watched:std::sync::atomic::AtomicU8,
    pub(crate) coherence:crate::nrmb_journal::Coherence,
}
impl CpuJournal {
    pub(crate) fn new(start:u64,len:u64)->Self{
        let page=crate::watch::PAGE as u64;
        let pages=(start+len).div_ceil(page)-start/page;
        Self{start,copied:Mutex::new(vec![0;pages as usize]),ranged:Mutex::default(),
            watched:std::sync::atomic::AtomicU8::new(0),coherence:Default::default()}
    }
    // Preserve the established try-lock order: STATE must never wait for
    // a refresh which could fault and re-enter the residency engine.
    pub(crate) fn try_invalidate(&self,at:usize,len:usize)->bool{
        let page=crate::watch::PAGE;
        let base=self.start as usize/page;
        let end=at.saturating_add(len);
        let Some(first)=(at/page).checked_sub(base) else{return false;};
        let Some(last)=end.div_ceil(page).checked_sub(base) else{return false;};
        let Ok(mut copied)=self.copied.try_lock() else{return false;};
        let Ok(mut ranged)=self.ranged.try_lock() else{return false;};
        let Some(stamps)=copied.get_mut(first..last) else{return false;};
        stamps.fill(0);
        for r in ranged.iter_mut(){if r.0<end && at<r.1{*r=(0,0,0);}}
        true
    }
}
#[cfg(test)]
#[test]
fn allocation_journal_invalidates_only_overlapping_stamps(){
    let page=crate::watch::PAGE;
    let base=page*16;
    let j=CpuJournal::new(base as u64,(page*4) as u64);
    *j.copied.lock().unwrap()=vec![7;4];
    *j.ranged.lock().unwrap()=[(base,base+page,7),(base+page,base+3*page,7)];
    assert!(j.try_invalidate(base+page,page));
    assert_eq!(*j.copied.lock().unwrap(),vec![7,0,7,7]);
    assert_eq!(*j.ranged.lock().unwrap(),[(base,base+page,7),(0,0,0)]);
    assert!(!j.try_invalidate(base-page,page));
}

pub(crate) struct NativeGpuStorage {
    pub(crate) id:u64,
    pub(crate) buffer:windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) bytes:u64,
    pub(crate) gpu:u64,
    pub(crate) compat:crate::shadow::NativeCompatibility,
    authority:NativeAuthority,
    pub(crate) coherence:OwnerCoherence,
    pub(crate) cpu_journal:Box<CpuJournal>,
    pub(crate) home:crate::nrmb_journal::Home,
}
impl NativeGpuStorage {
    pub(crate) fn new(buffer:windows::Win32::Graphics::Direct3D12::ID3D12Resource,bytes:u64,
        baseline:crate::nrmb_journal::CpuBaseline,cpu_journal:Box<CpuJournal>,compat:crate::shadow::NativeCompatibility)->Self {
        let gpu=unsafe{buffer.GetGPUVirtualAddress()};
        let coherence=OwnerCoherence::default();
        coherence.producer.store(true,std::sync::atomic::Ordering::Release);
        Self{id:NEXT_GPU_STORAGE.fetch_add(1,Relaxed),buffer,bytes,gpu,authority:NativeAuthority::new(bytes),
            coherence,cpu_journal,compat,home:crate::nrmb_journal::Home::native(baseline,bytes)}
    }
    // STATE serializes writers, but rendering readers never acquire it
    // for a positive proof. Every changed bit invalidates old tickets,
    // including the first queue-ordered publication of a read lease.
    fn set_submitted(&self,offset:u64,valid:bool){
        if offset%LOCAL_PAGE!=0 || offset.checked_add(LOCAL_PAGE).is_none_or(|end|end>self.bytes){return;}
        if self.authority.covers(offset,LOCAL_PAGE)==valid{return;}
        use std::sync::atomic::Ordering::AcqRel;
        self.coherence.generation.fetch_add(1,AcqRel);
        self.authority.set(offset,valid);
        self.coherence.generation.fetch_add(1,AcqRel);
    }
    pub(crate) fn submitted_covers(&self,offset:u64,len:u64)->bool{
        self.proof(offset,len).is_some()
    }
    pub(crate) fn proof(&self,offset:u64,len:u64)->Option<u64>{
        let epoch=self.coherence.epoch();
        if epoch==0 || epoch&1!=0 || !self.authority.covers(offset,len){return None;}
        (self.coherence.epoch()==epoch).then_some(epoch)
    }
    // For merge planning only: these are positive same-owner exclusions,
    // not permission to read the remaining (possibly foreign) CPU gaps.
    // The existing CPU access lease still resolves such gaps.
    pub(crate) fn merge_gaps(&self,offset:u64,len:u64)->Option<Vec<(u64,u64)>>{
        let epoch=self.coherence.epoch();
        if epoch==0 || epoch&1!=0{return None;}
        let gaps=self.authority.gaps(offset,len)?;
        (self.coherence.epoch()==epoch).then_some(gaps)
    }
}
impl Drop for NativeGpuStorage {
    fn drop(&mut self){
        // Count actual allocation retirement, not destruction of one
        // guest resource or its compatibility adapter.
        crate::shadow::native_card_gone(&mut self.home);
    }
}

// Resource-scoped view of a canonical DEFAULT allocation. This is
// independent of Shadow, guest CPU baselines and legacy dirty journals.
// A view is NOT a second authority and does not imply GPU-exclusive use.
pub(crate) struct NativeBufferView {
    storage:Arc<NativeGpuStorage>,
    base:u64,
    width:u64,
    offset:u64,
}
fn native_view_offset(base:u64,width:u64,offset:u64,capacity:u64,address:u64,len:u64)->Option<u64>{
    if base==0 || width==0 || len==0 || base.checked_add(width).is_none()
        || offset.checked_add(width)?>capacity{return None;}
    let relative=address.checked_sub(base)?;
    if relative.checked_add(len)?>width{return None;}
    offset.checked_add(relative)
}
impl NativeBufferView {
    pub(crate) fn new(storage:Arc<NativeGpuStorage>,base:u64,width:u64,offset:u64)->Option<Self>{
        native_view_offset(base,width,offset,storage.bytes,base,width)?;
        storage.gpu.checked_add(offset)?.checked_add(width)?;
        NATIVE_BUFFER_VIEWS[0].fetch_add(1,Relaxed);
        NATIVE_BUFFER_VIEWS[1].fetch_add(1,Relaxed);
        Some(Self{storage,base,width,offset})
    }
    pub(crate) fn matches(&self,storage:&Arc<NativeGpuStorage>)->bool{Arc::ptr_eq(&self.storage,storage)}
    pub(crate) fn storage_id(&self)->u64{self.storage.id}
    pub(crate) fn compatibility(&self)->Arc<crate::shadow::Shadow>{self.storage.compatibility()}
    // Resolve the actual allocation coordinate without upgrading the
    // compatibility adapter. The object view, not a guest VA lookup,
    // determines the resource and the maximum legal byte interval.
    pub(crate) fn storage_range(&self,address:u64,len:u64)->Option<(Arc<NativeGpuStorage>,u64)>{
        let offset=native_view_offset(self.base,self.width,self.offset,self.storage.bytes,address,len)?;
        Some((self.storage.clone(),offset))
    }
    pub(crate) fn gpu_range(&self,address:u64,len:u64)->Option<u64>{
        self.storage.gpu.checked_add(native_view_offset(self.base,self.width,self.offset,self.storage.bytes,address,len)?)
    }
}
impl Drop for NativeBufferView {
    fn drop(&mut self){NATIVE_BUFFER_VIEWS[1].fetch_sub(1,Relaxed);}
}
#[cfg(test)]
#[test]
fn native_default_view_exact_bounds(){
    assert_eq!(native_view_offset(100,96,32,128,132,12),Some(64));
    assert_eq!(native_view_offset(100,96,32,128,184,12),Some(116));
    assert_eq!(native_view_offset(100,96,32,128,185,12),None);
    assert_eq!(native_view_offset(100,96,32,128,99,1),None);
    assert_eq!(native_view_offset(100,96,33,128,100,1),None);
    assert_eq!(native_view_offset(u64::MAX,96,0,128,u64::MAX,1),None);
    assert_eq!(native_view_offset(100,96,0,128,100,0),None);
}

pub(crate) struct LocalHome {
    key: LocalKey,
    storage:Option<Arc<NativeGpuStorage>>,
    buffer:windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) offset: u64,
    fence: AtomicU64,
    class: MemoryClass,
    tile:Option<TileKey>,
}
impl LocalHome {
    pub(crate) fn buffer(&self)->&windows::Win32::Graphics::Direct3D12::ID3D12Resource {
        self.storage.as_ref().map_or(&self.buffer,|s|&s.buffer)
    }
    pub(crate) fn fence(&self) -> u64 { self.fence.load(std::sync::atomic::Ordering::Acquire) }
    // Called under the resident engine STATE lock at a producer boundary.
    pub(crate) fn submitted(&self, fence: u64) {
        debug_assert!(fence != 0 && self.class == MemoryClass::GpuLocal);
        self.fence.store(fence, std::sync::atomic::Ordering::Release);
        if let Some(storage)=&self.storage {storage.set_submitted(self.offset,true);}
        LOCAL_STATS[1].fetch_add(1, Relaxed);
    }
    // Must run under demand STATE before publication or handoff, and
    // before invalidating the old Shadow's recording generation.
    pub(crate) fn revoke_projection(&self) {
        if let Some(storage)=&self.storage {storage.set_submitted(self.offset,false);}
    }
    // STATE and the mapping lease serialize native ownership changes.
    // Reserve no second authority; verify the destination tile before
    // recording the GPU copy, and change the reverse index only on success.
    pub(crate) fn can_rebind(&self,buffer:&windows::Win32::Graphics::Direct3D12::ID3D12Resource,offset:u64)->bool {
        if !offset.is_multiple_of(LOCAL_PAGE) || offset.checked_add(LOCAL_PAGE).is_none() {
            return false;
        }
        let tile=crate::nrmb_tiles::tile_key(buffer,offset);
        if let Some(tile)=tile {
            let registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
            if registry.tiles.contains_key(&tile) {return false;}
        }
        true
    }
    pub(crate) fn rebind(&self,buffer:&windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        storage:Option<Arc<NativeGpuStorage>>,offset:u64,adapter:Option<CompatibilityBinding>)->Arc<LocalHome> {
        assert!(self.fence()!=0 && self.can_rebind(buffer,offset));
        let tile=crate::nrmb_tiles::tile_key(buffer,offset);
        let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        assert!(registry.local.get(&self.key).is_some_and(|h|std::ptr::eq(h.as_ref(),self)));
        if let Some(new)=tile {assert!(!registry.tiles.contains_key(&new));}
        if let Some(old)=self.tile {assert_eq!(registry.tiles.remove(&old),Some(self.key));}
        if let Some(new)=tile {registry.tiles.insert(new,self.key);}
        let home=Arc::new(LocalHome{key:self.key,storage,buffer:buffer.clone(),offset,
            fence:AtomicU64::new(self.fence()),class:MemoryClass::GpuLocal,tile});
        if let Some(storage)=&home.storage {storage.set_submitted(home.offset,true);}
        registry.local.insert(self.key,home.clone());
        registry.bindings.entry(self.key).or_default().resident=adapter;
        home
    }

    // Only after the GPU copy completed and all CPU aliases were restored.
    pub(crate) fn restored(&self) {
        let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
        assert!(registry.local.get(&self.key).is_some_and(|h|std::ptr::eq(h.as_ref(),self)));
        self.revoke_projection();
        registry.local.remove(&self.key);
        if let Some(set)=registry.bindings.get_mut(&self.key){
            set.resident=None;
            set.candidates.retain(|b|b.owner.alive());
            if set.candidates.is_empty(){registry.bindings.remove(&self.key);}
        }
        if let Some(tile)=self.tile {assert_eq!(registry.tiles.remove(&tile),Some(self.key));}
        LOCAL_STATS[if self.fence() == 0 { 3 } else { 2 }].fetch_add(1, Relaxed);
    }
}

pub(crate) fn reserve_local(generation: u64, physical: u64,
    buffer:&windows::Win32::Graphics::Direct3D12::ID3D12Resource,storage:Option<Arc<NativeGpuStorage>>,
    offset:u64,fence:u64,adapter:Option<CompatibilityBinding>) -> Option<Arc<LocalHome>>
{
    if physical%LOCAL_PAGE != 0 || offset.checked_add(LOCAL_PAGE).is_none() { return None; }
    let key = (generation,physical);
    // Admission and reverse tile claims are one transaction.
    let tile=crate::nrmb_tiles::tile_key(buffer,offset);
    let mut registry=REGISTRY.lock().unwrap_or_else(|e|e.into_inner());
    if registry.shared.overlaps(generation,physical,LOCAL_PAGE) || registry.local.contains_key(&key){return None;}
    if let Some(tile)=tile {
        if registry.tiles.contains_key(&tile){return None;}
        registry.tiles.insert(tile,key);
        TILE_ADMISSIONS.fetch_add(1,Relaxed);
    }
    let home = Arc::new(LocalHome { key, storage, buffer:buffer.clone(), offset, fence: AtomicU64::new(fence),
        class: MemoryClass::GpuLocal,tile });
    if fence!=0 {
        if let Some(storage)=&home.storage {storage.set_submitted(offset,true);}
    }
    registry.local.insert(key, home.clone());
    registry.bindings.entry(key).or_default().resident=adapter;
    LOCAL_STATS[0].fetch_add(1, Relaxed);
    Some(home)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLASS: MemoryClass = MemoryClass::RageRing;

    #[test]
    fn creation_intent_is_a_hint_and_requires_complete_aligned_pages() {
        use crate::nrmb_placement::Intent;
        use BufferPlacement::*;
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10000,0x10000),LocalWriteCandidate);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10004,0x10000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10004,0x1fffc),LocalWriteCandidate);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuWritable,0x10000,0x8000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::GpuReadMostly,0x10000,0x10000),Compatibility);
        assert_eq!(BufferPlacement::from_intent(Intent::CpuUpload,0x10000,0x10000),CpuVisible);
        assert_eq!(BufferPlacement::from_intent(Intent::CpuReadback,0x10000,0x10000),CpuVisible);
    }

    #[test]
    fn aliases_resolve_one_backing_with_exact_offsets() {
        let mut table = HomeTable::new();
        let backing = Arc::new(7);
        assert!(table.install(1, 4, 64, 128, 64, CLASS, backing.clone()));
        let (a, offset_a) = table.resolve(1, 4, 80, 16, CLASS).unwrap();
        let (b, offset_b) = table.resolve(1, 4, 96, 16, CLASS).unwrap();
        assert!(Arc::ptr_eq(&a, &backing) && Arc::ptr_eq(&a, &b));
        assert_eq!((offset_a, offset_b), (80, 96));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.resolve(1, 4, 191, 2, CLASS).is_none());
        assert!(table.resolve(1, 5, 80, 1, CLASS).is_none());
        assert!(table.resolve(2, 4, 80, 1, CLASS).is_none());
        assert!(table.resolve(1, 4, u64::MAX, 2, CLASS).is_none());
        assert!(table.resolve(1, 4, 80, 1, MemoryClass::XmemShared).is_none());
    }

    #[test]
    fn overlapping_homes_are_refused_and_generations_retire_independently() {
        let mut table = HomeTable::new();
        let backing = Arc::new(1);
        assert!(table.install(1, 4, 0, 64, 0, CLASS, backing.clone()));
        assert!(!table.install(1, 4, 32, 64, 32, CLASS, Arc::new(2)));
        assert!(!table.install(1, 5, 64, 64, 64, CLASS, Arc::new(2)));
        assert!(table.install(1, 4, 64, 64, 0, CLASS, Arc::new(3)));
        assert!(table.overlaps(1,63,2));
        assert!(!table.overlaps(1,128,64));
        assert!(!table.overlaps(2,63,2));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.install(2, 4, 0, 64, 0, CLASS, Arc::new(4)));
        assert_eq!(table.remove_generation(1).len(), 2);
        assert!(table.resolve(1, 4, 0, 1, CLASS).is_none());
        assert_eq!(*table.resolve(2, 4, 0, 1, CLASS).unwrap().0, 4);
    }
}
