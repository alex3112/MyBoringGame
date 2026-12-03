//! RAGE allocation-source provenance. The source is not an authority proof:
//! a selector, raw address or absence of Map cannot establish GPU exclusivity.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::Relaxed};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) struct Source {
    pub(crate) id:u64,
    pub(crate) selector:u8,
    bytes:u64,
}
#[derive(Default)]
struct Ledger {
    // None means repeated/ambiguous live address. A free invalidates
    // provenance even for reference-counted ring storage; never destroy
    // physical backing on the strength of this ledger.
    entries:BTreeMap<u64,Option<Source>>,
}
impl Ledger {
    fn insert(&mut self,at:u64,source:Source) {
        use std::collections::btree_map::Entry;
        match self.entries.entry(at) {
            Entry::Vacant(e)=>{e.insert(Some(source));}
            Entry::Occupied(mut e)=>{e.insert(None);}
        }
    }
    fn lookup(&self,at:u64,bytes:u64)->Option<Source> {
        self.entries.get(&at).copied().flatten().filter(|s|s.bytes==bytes)
    }
    fn current(&self,at:u64,source:Source)->bool {
        self.lookup(at,source.bytes)==Some(source)
    }
    fn remove(&mut self,at:u64) {self.entries.remove(&at);}
}
static ACTIVE:AtomicBool=AtomicBool::new(false);
static LEDGER:Mutex<Ledger>=Mutex::new(Ledger{entries:BTreeMap::new()});
static STATS:[AtomicU64;12]=[const{AtomicU64::new(0)};12];
pub(crate) const COLUMNS:[&str;12]=[
    "nrmb_rage_alloc_calls_cumulative",
    "nrmb_rage_alloc_null_cumulative",
    "nrmb_rage_requested_bytes_cumulative",
    "nrmb_rage_free_requests_cumulative",
    "nrmb_rage_live_unambiguous_or_ambiguous_starts",
    "nrmb_rage_exact_buffer_matches_cumulative",
    "nrmb_rage_exact_buffer_bytes_cumulative",
    "nrmb_rage_selector1_buffer_matches_cumulative",
    "nrmb_rage_selector1_buffer_bytes_cumulative",
    "nrmb_rage_matched_native_storage_cumulative",
    "nrmb_rage_matched_native_storage_bytes_cumulative",
    "nrmb_rage_selector1_early_native_attempts_cumulative",
];
pub(crate) fn audit()->[u64;12] {STATS.each_ref().map(|n|n.load(Relaxed))}
pub fn allocated(id:u64,flags:u8,selector:u8,bytes:u64,address:usize) {
    ACTIVE.store(true,Relaxed);
    STATS[0].fetch_add(1,Relaxed);
    STATS[2].fetch_add(bytes,Relaxed);
    if address==0 {STATS[1].fetch_add(1,Relaxed);return;}
    // The verified entry rounds requested size to 128 bytes when bit 0
    // is set. Zero/overflow requests do not create a provenance record.
    let actual=if flags&1!=0 {bytes.checked_next_multiple_of(128)} else {Some(bytes)};
    let Some(actual)=actual.filter(|n|*n!=0 && (address as u64).checked_add(*n).is_some()) else {return;};
    let mut l=LEDGER.lock().unwrap_or_else(|e|e.into_inner());
    l.insert(address as u64,Source{id,selector,bytes:actual});
    STATS[4].store(l.entries.len() as u64,Relaxed);
}
pub fn freeing(address:usize) {
    STATS[3].fetch_add(1,Relaxed);
    if address==0 {return;}
    let mut l=LEDGER.lock().unwrap_or_else(|e|e.into_inner());
    l.remove(address as u64);
    STATS[4].store(l.entries.len() as u64,Relaxed);
}
pub(crate) fn buffer_source(at:u64,bytes:u64)->Option<Source> {
    if !ACTIVE.load(Relaxed) {return None;}
    let source=LEDGER.lock().unwrap_or_else(|e|e.into_inner()).lookup(at,bytes)?;
    STATS[5].fetch_add(1,Relaxed);
    STATS[6].fetch_add(bytes,Relaxed);
    if source.selector==1 {
        STATS[7].fetch_add(1,Relaxed);
        STATS[8].fetch_add(bytes,Relaxed);
    }
    Some(source)
}
pub(crate) fn current(at:u64,source:Source)->bool {
    LEDGER.lock().unwrap_or_else(|e|e.into_inner()).current(at,source)
}
pub(crate) fn native_created(at:u64,source:Source,bytes:u64) {
    if current(at,source) {
        STATS[9].fetch_add(1,Relaxed);
        STATS[10].fetch_add(bytes,Relaxed);
    }
}
pub(crate) fn early_attempt() {STATS[11].fetch_add(1,Relaxed);}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_extent_and_generation_are_required() {
        let mut l=Ledger::default();
        let a=Source{id:1,selector:1,bytes:65536};
        let b=Source{id:2,..a};
        l.insert(0x10000,a);
        assert_eq!(l.lookup(0x10000,65536),Some(a));
        assert_eq!(l.lookup(0x10000,65535),None);
        assert_eq!(l.lookup(0x10001,65536),None);
        l.insert(0x10000,b);
        assert!(!l.current(0x10000,a));
        assert!(!l.current(0x10000,b));
        l.remove(0x10000);
        l.insert(0x10000,b);
        assert!(!l.current(0x10000,a));
        assert!(l.current(0x10000,b));
    }
}
