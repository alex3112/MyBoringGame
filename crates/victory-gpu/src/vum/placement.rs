//! Placement policy for guest allocations. Heap intent is a preference,
//! not proof of exclusive use on UMA. Actual GPU ownership is established
//! per physical page by demand.rs with guarded CPU access and alias checks.
use std::sync::atomic::{AtomicU64,Ordering};

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
#[repr(usize)]
pub(crate) enum Intent {
    #[default]
    Unknown,
    GpuReadMostly,
    GpuWritable,
    CpuUpload,
    CpuReadback,
}

impl Intent {
    pub(crate) fn from_resource(heap:u32,flags:u32)->Self {
        // Explicit CPU heap intent survives UMA's extra UAV capability.
        // A writable view alone cannot make CPU-visible storage GPU-only.
        if heap == 2 { return Self::CpuUpload; }
        if heap == 3 { return Self::CpuReadback; }
        // D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS is a GPU write
        // capability, not a proof of an actual write or exclusive use.
        if flags&4!=0 { return Self::GpuWritable; }
        match heap {
            1=>Self::GpuReadMostly,
            _=>Self::Unknown,
        }
    }
    pub(crate) fn prefer_system(self)->bool { self==Self::CpuReadback }
    pub(crate) fn prefer_local(self)->bool { self==Self::GpuWritable }
}
pub(crate) fn on()->bool {
    crate::toggled!("VICTORY_USAGE_PLACEMENT")
}

// Count the actual first backing decision, not just resource descriptors.
// Shared system memory can still be accessed by GPU over PCIe.
static ALLOC:[[AtomicU64;3];5]=[const{[const{AtomicU64::new(0)};3]};5];
pub(crate) fn allocated(intent:Intent,size:u64,local:bool) {
    let a=&ALLOC[intent as usize];
    a[0].fetch_add(1,Ordering::Relaxed);
    a[if local {1} else {2}].fetch_add(size,Ordering::Relaxed);
}
pub(crate) fn line() {
    for (name,a) in ["unknown","GPU read-mostly","GPU writable","CPU upload","CPU readback"].into_iter().zip(&ALLOC) {
        let [n,local,system]=a.each_ref().map(|n|n.load(Ordering::Relaxed));
        tracing::info!("usage placement (VICTORY_USAGE_PLACEMENT={}): {}: {} first backings, {:.2} MiB local, {:.2} MiB system/nonlocal (cumulative)",u8::from(on()),name,n,local as f64/1048576.0,system as f64/1048576.0);
    }
}

// CPU consumers are half-open virtual ranges from translated commands.
// This is positive evidence of a shared use, not a guess about CPU reads.
// Merged once per submission to keep page classification inexpensive.
#[derive(Default)]
pub(crate) struct CpuUses(Vec<(usize,usize)>);
impl CpuUses {
    pub(crate) fn new(mut ranges:Vec<(usize,usize)>)->Self {
        ranges.sort_unstable();
        let mut out:Vec<(usize,usize)>=Vec::new();
        for (a,b) in ranges {
            if a>=b { continue; }
            if let Some(last)=out.last_mut() && a<=last.1 { last.1=last.1.max(b); }
            else { out.push((a,b)); }
        }
        Self(out)
    }
    pub(crate) fn overlaps(&self,a:usize,b:usize)->bool {
        a<b && self.0.get(self.0.partition_point(|&(_,end)|end<=a)).is_some_and(|&(start,_)|start<b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn intents_distinguish_heap_preference_and_write_capability() {
        assert_eq!(Intent::from_resource(1,0),Intent::GpuReadMostly);
        assert_eq!(Intent::from_resource(2,0),Intent::CpuUpload);
        assert_eq!(Intent::from_resource(3,0),Intent::CpuReadback);
        assert_eq!(Intent::from_resource(4,4),Intent::GpuWritable);
        assert_eq!(Intent::from_resource(2,4),Intent::CpuUpload);
        assert_eq!(Intent::from_resource(3,4),Intent::CpuReadback);
        assert_eq!(Intent::from_resource(4,0),Intent::Unknown);
    }
    #[test] fn exact_cpu_consumers_are_merged_and_half_open() {
        let p=CpuUses::new(vec![(30,40),(10,20),(15,30),(50,60),(70,70)]);
        assert!(p.overlaps(19,20));
        assert!(p.overlaps(39,41));
        assert!(!p.overlaps(40,50));
        assert!(!p.overlaps(60,70));
        assert!(!p.overlaps(15,15));
    }
}
