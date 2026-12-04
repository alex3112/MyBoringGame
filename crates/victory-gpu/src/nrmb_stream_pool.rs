//! Physical commitment accounting for the source-qualified RAGE streaming
//! pool. A logical page ID is not a committed RAM page. No VRAM ownership
//! or texture transfer is inferred from this census.
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};
static COUNTERS:[AtomicU64;12]=[const{AtomicU64::new(0)};12];
static RELEASE:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub const COLUMNS:[&str;17]=[
    "nrmb_stream_pool_source_candidates_cumulative",
    "nrmb_stream_pool_selected_cumulative",
    "nrmb_stream_pool_live_capacity_bytes",
    "nrmb_stream_pool_live_store_bytes",
    "nrmb_stream_pool_live_materialized_bytes",
    "nrmb_stream_pool_materialized_bytes_cumulative",
    "nrmb_stream_pool_sparse_store_maps_cumulative",
    "nrmb_stream_pool_fault_materializations_cumulative",
    "nrmb_stream_pool_explicit_materializations_cumulative",
    "nrmb_stream_pool_fallbacks_cumulative",
    "nrmb_stream_pool_store_unmaps_cumulative",
    "nrmb_stream_pool_destroyed_cumulative",
    "nrmb_stream_pool_uncommitted_store_bytes",
    "nrmb_stream_pool_managed_capacity_bytes",
    "nrmb_stream_pool_released_bytes",
    "nrmb_stream_pool_released_bytes_cumulative",
    "nrmb_stream_pool_restored_bytes_cumulative",
];
pub fn candidate(){COUNTERS[0].fetch_add(1,Relaxed);}
pub fn selected(bytes:u64){COUNTERS[1].fetch_add(1,Relaxed);COUNTERS[2].fetch_add(bytes,Relaxed);}
pub fn materialized(bytes:u64){COUNTERS[4].fetch_add(bytes,Relaxed);COUNTERS[5].fetch_add(bytes,Relaxed);}
pub fn begin_store(){COUNTERS[6].fetch_add(1,Relaxed);}
pub fn mapped(bytes:u64){COUNTERS[3].fetch_add(bytes,Relaxed);}
pub fn unmapped(bytes:u64){COUNTERS[3].fetch_sub(bytes,Relaxed);COUNTERS[10].fetch_add(1,Relaxed);}
pub fn managed(bytes:u64){RELEASE[0].fetch_add(bytes,Relaxed);}
pub fn released(bytes:u64){
    COUNTERS[4].fetch_sub(bytes,Relaxed);RELEASE[1].fetch_add(bytes,Relaxed);RELEASE[2].fetch_add(bytes,Relaxed);
}
pub fn restored(bytes:u64){
    COUNTERS[4].fetch_add(bytes,Relaxed);RELEASE[1].fetch_sub(bytes,Relaxed);RELEASE[3].fetch_add(bytes,Relaxed);
}
pub fn fault(){COUNTERS[7].fetch_add(1,Relaxed);}
pub fn explicit(){COUNTERS[8].fetch_add(1,Relaxed);}
pub fn fallback(){COUNTERS[9].fetch_add(1,Relaxed);}
pub fn destroyed(bytes:u64,committed:u64,managed:bool,last:bool){
    COUNTERS[2].fetch_sub(bytes,Relaxed);COUNTERS[4].fetch_sub(committed,Relaxed);
    if managed{RELEASE[0].fetch_sub(bytes,Relaxed);}
    if last{COUNTERS[11].fetch_add(1,Relaxed);}
}
pub(crate) fn audit()->[u64;17]{
    let mut out=[0;17];
    for (v,c) in out.iter_mut().zip(COUNTERS.iter()){*v=c.load(Relaxed);}
    out[12]=out[3].saturating_sub(out[4]);
    for (v,c) in out[13..].iter_mut().zip(RELEASE.iter()){*v=c.load(Relaxed);}
    out
}
