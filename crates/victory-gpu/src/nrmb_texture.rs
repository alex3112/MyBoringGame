//! Immutable streamed texture source recipes. A shader samples the
//! native D3D texture; the original file/decode recipe regenerates exact
//! Xbox pages on demand, without retaining decoded CPU payloads or a
//! second GPU allocation. Mutable/GPU-written textures are not admitted.
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering::{Relaxed,Acquire,Release}};
pub(crate) const PAGE:usize=64<<10;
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
