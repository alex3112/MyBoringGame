//! Immutable streamed texture source recipes. A shader samples the
//! native D3D texture; the original file/decode recipe regenerates exact
//! Xbox pages on demand, without retaining decoded CPU payloads or a
//! second GPU allocation. Mutable/GPU-written textures are not admitted.
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering::{Relaxed,Acquire,Release}};
pub(crate) const PAGE:usize=64<<10;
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
static STATS:[AtomicU64;10]=[const{AtomicU64::new(0)};10];
pub(crate) const COLUMNS:[&str;10]=[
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
];
pub(crate) fn audit()->[u64;10]{STATS.each_ref().map(|n|n.load(Relaxed))}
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
