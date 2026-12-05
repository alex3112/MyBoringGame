//! Persistent device-local homes and versioned CPU publication.
//!
//! The native resource lives with its Shadow and the lists that bind it.
//! This module owns the RAM mirror, dirty CPU intervals, submitted upload
//! versions and exact writeback proofs for that resource. It is not keyed
//! by a guest virtual address that can be reused. GPU ownership is still
//! bounded by the existing CPU-visible fences until raw CPU access can be
//! mediated. No imported page protections are changed here.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

/// Common native-allocation ownership. The lock order is pending then
/// flights; a completion releases a range only after all its producers
/// have published. Legacy CPU snapshots use the same ownership table.
#[derive(Default)]
pub(crate) struct Coherence {
    pub(crate) pending: Mutex<Ownership>,
    pub(crate) flights: Mutex<Flights>,
}

/// The live GPU-write ownership of one native allocation. The exact
/// declarations are retained for Flights' producer counts. The disjoint
/// coverage is derived from those declarations at the same lock boundary,
/// never inferred from a guest address or from a completed GPU fence.
#[derive(Default)]
pub(crate) struct Ownership {
    exact: Vec<(usize, usize)>,
    covered: Vec<(usize, usize)>,
}

impl Ownership {
    pub(crate) fn push(&mut self, range: (usize, usize)) {
        self.exact.push(range);
        let (mut from, mut to) = range;
        if from >= to { return; }
        let first = self.covered.partition_point(|r| r.1 < from);
        let mut last = first;
        while last < self.covered.len() && self.covered[last].0 <= to {
            from = from.min(self.covered[last].0);
            to = to.max(self.covered[last].1);
            last += 1;
        }
        self.covered.splice(first..last, [(from, to)]);
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&(usize, usize)) -> bool) {
        let before = self.exact.len();
        self.exact.retain(|r| keep(r));
        if self.exact.len() != before {
            self.covered = joined(self.exact.iter().copied().filter(|r| r.0 < r.1).collect());
        }
    }

    pub(crate) fn iter(&self) -> std::slice::Iter<'_, (usize, usize)> { self.exact.iter() }
    pub(crate) fn contains(&self, range: &(usize, usize)) -> bool { self.exact.contains(range) }
    pub(crate) fn is_empty(&self) -> bool { self.exact.is_empty() }

    pub(crate) fn overlaps(&self, from: usize, to: usize) -> &[(usize, usize)] {
        let first = self.covered.partition_point(|r| r.1 <= from);
        let last = first + self.covered[first..].partition_point(|r| r.0 < to);
        &self.covered[first..last]
    }

    pub(crate) fn gaps(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        let mut gaps = Vec::new();
        let mut at = from;
        for &(a, b) in self.overlaps(from, to) {
            if at < a { gaps.push((at, a.min(to))); }
            at = at.max(b);
        }
        if at < to { gaps.push((at, to)); }
        gaps
    }
}


/// With [`relay`]: how many submissions that are not copied back yet
/// declared each range shaders may be writing (range, count, the last
/// submission that declared it).
///
/// Without it a range declared by two flights was one entry, and the end
/// of the first flight's copy-back removed it while the second was still
/// writing: the next refresh would have put title bytes over what the
/// second flight's shaders were writing.
#[derive(Default)]
pub(crate) struct Flights(std::collections::HashMap<(usize, usize), (u32, u64)>);

impl Flights {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool { self.0.is_empty() }

    /// Submission `number` declares `range`: counted once for it, however
    /// often it declares it.
    pub(crate) fn declare(&mut self, range: (usize, usize), number: u64) {
        let f = self.0.entry(range).or_insert((0, number));
        if f.0 == 0 || f.1 != number {
            *f = (f.0 + 1, number);
        }
    }

    /// One submission that declared `ranges` (each once) is copied back:
    /// the ranges no other submission still holds, in order.
    pub(crate) fn done(&mut self, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut free = Vec::new();
        for range in ranges {
            match self.0.get_mut(range) {
                Some(f) if f.0 > 1 => f.0 -= 1,
                Some(_) => {
                    self.0.remove(range);
                    free.push(*range);
                }
                // Not counted (declared before anything counted): free.
                None => free.push(*range),
            }
        }
        free.sort_unstable();
        free
    }
}


// A CPU-only baseline is not a D3D12 resource and is never referenced
// by GPU work. Its stable address preserves the compatibility merge
// contract, including raw page pointers held by the demand engine.
// Windows commits demand-zero memory here; physical pages are touched
// by actual CPU baseline operations. Build 210 may decommit a complete
// protected page after its producer fence and all legacy consumers
// have retired; the VA stays reserved until the owning allocation dies.
const BASELINE_PAGE:usize=64<<10;
static BASELINE_DISCARDED:AtomicU64=AtomicU64::new(0);
static BASELINE_DISCARDED_TOTAL:AtomicU64=AtomicU64::new(0);
static BASELINE_RESTORED_TOTAL:AtomicU64=AtomicU64::new(0);

pub(crate) const SPARSE_BASELINE_COLUMNS:[&str;4]=[
    "nrmb_native_baseline_committed_bytes",
    "nrmb_native_baseline_decommitted_bytes",
    "nrmb_native_baseline_decommitted_bytes_cumulative",
    "nrmb_native_baseline_restored_bytes_cumulative",
];
pub(crate) fn sparse_baseline_audit()->[u64;4] {
    let discarded=BASELINE_DISCARDED.load(Ordering::Relaxed);
    [NATIVE_BASELINE_BYTES.load(Ordering::Relaxed).saturating_sub(discarded),
        discarded,BASELINE_DISCARDED_TOTAL.load(Ordering::Relaxed),
        BASELINE_RESTORED_TOTAL.load(Ordering::Relaxed)]
}
static NATIVE_BASELINE_BYTES:AtomicU64=AtomicU64::new(0);
static NATIVE_BASELINE_COUNT:AtomicU64=AtomicU64::new(0);
static NATIVE_BASELINE_CREATED:AtomicU64=AtomicU64::new(0);

pub(crate) const NATIVE_BASELINE_COLUMNS:[&str;3]=[
    "nrmb_native_storage_live_allocations",
    "nrmb_native_storage_cpu_baseline_bytes",
    "nrmb_native_storage_staging_not_allocated_bytes_cumulative",
];
pub(crate) fn native_baseline_audit()->[u64;3] {
    [NATIVE_BASELINE_COUNT.load(Ordering::Relaxed),NATIVE_BASELINE_BYTES.load(Ordering::Relaxed),
        NATIVE_BASELINE_CREATED.load(Ordering::Relaxed)]
}

pub(crate) struct CpuBaseline {
    base:usize,
    bytes:usize,
    discarded:Mutex<std::collections::BTreeSet<usize>>,
}
impl CpuBaseline {
    pub(crate) fn new(bytes:u64)->Option<Self> {
        use windows_sys::Win32::System::Memory::{VirtualAlloc,MEM_RESERVE,MEM_COMMIT,PAGE_READWRITE};
        let bytes=usize::try_from(bytes).ok()?;
        if bytes==0 {return None;}
        let base=unsafe {VirtualAlloc(std::ptr::null(),bytes,MEM_RESERVE|MEM_COMMIT,PAGE_READWRITE)} as usize;
        if base==0 {return None;}
        NATIVE_BASELINE_BYTES.fetch_add(bytes as u64,Ordering::Relaxed);
        NATIVE_BASELINE_COUNT.fetch_add(1,Ordering::Relaxed);
        NATIVE_BASELINE_CREATED.fetch_add(bytes as u64,Ordering::Relaxed);
        Some(Self{base,bytes,discarded:Mutex::default()})
    }
    pub(crate) fn data(&self)->*mut u8 {self.base as *mut u8}
    fn exact_page(&self,lo:usize,mirror:usize)->bool {
        lo.is_multiple_of(BASELINE_PAGE) && lo.checked_add(BASELINE_PAGE).is_some_and(|hi|hi<=self.bytes)
            && self.base.checked_add(lo)==Some(mirror)
    }
    // Called with resident STATE, all guest aliases protected, the
    // producer fence completed and exclusive legacy baseline access.
    pub(crate) fn discard_page(&self,lo:usize,mirror:usize)->bool {
        use windows_sys::Win32::System::Memory::{VirtualFree,MEM_DECOMMIT};
        if !self.exact_page(lo,mirror) {return false;}
        let mut pages=self.discarded.lock().unwrap_or_else(|e|e.into_inner());
        if pages.contains(&lo) {return false;}
        if unsafe{VirtualFree(mirror as *mut _,BASELINE_PAGE,MEM_DECOMMIT)}==0 {return false;}
        pages.insert(lo);
        BASELINE_DISCARDED.fetch_add(BASELINE_PAGE as u64,Ordering::Relaxed);
        BASELINE_DISCARDED_TOTAL.fetch_add(BASELINE_PAGE as u64,Ordering::Relaxed);
        true
    }
    // Only the authoritative publication engine can recommit a discarded
    // page. Recommit alone does NOT restore its contents: the caller
    // immediately fills every byte from the queue-ordered GPU readback,
    // before unprotecting any guest alias or dropping STATE.
    pub(crate) fn recommit_page(&self,lo:usize,mirror:usize)->bool {
        use windows_sys::Win32::System::Memory::{VirtualAlloc,MEM_COMMIT,PAGE_READWRITE};
        if !self.exact_page(lo,mirror) {return false;}
        let mut pages=self.discarded.lock().unwrap_or_else(|e|e.into_inner());
        if !pages.contains(&lo) {return false;}
        let ptr=unsafe{VirtualAlloc(mirror as *const _,BASELINE_PAGE,MEM_COMMIT,PAGE_READWRITE)} as usize;
        if ptr!=mirror {return false;}
        pages.remove(&lo);
        BASELINE_DISCARDED.fetch_sub(BASELINE_PAGE as u64,Ordering::Relaxed);
        BASELINE_RESTORED_TOTAL.fetch_add(BASELINE_PAGE as u64,Ordering::Relaxed);
        true
    }
}
#[cfg(test)]
#[test]
fn native_cpu_baseline_is_zero_initialized_and_has_stable_writable_address() {
    assert!(CpuBaseline::new(0).is_none());
    let baseline=CpuBaseline::new(64<<10).expect("CPU fallback allocation");
    let ptr=baseline.data();
    // SAFETY: this test is the sole owner of the full committed range.
    unsafe {
        assert!(std::slice::from_raw_parts(ptr,64<<10).iter().all(|&b|b==0));
        ptr.add((64<<10)-1).write(0x5a);
        assert_eq!(baseline.data(),ptr);
        assert_eq!(ptr.add((64<<10)-1).read(),0x5a);
    }
}
#[cfg(test)]
#[test]
fn native_baseline_decommit_preserves_va_and_other_pages() {
    use windows_sys::Win32::System::Memory::{VirtualQuery,MEMORY_BASIC_INFORMATION,MEM_RESERVE,MEM_COMMIT};
    let baseline=CpuBaseline::new((2*BASELINE_PAGE) as u64).expect("two pages");
    let at=baseline.data() as usize;
    unsafe {
        (at as *mut u8).write(0x55);
        ((at+BASELINE_PAGE) as *mut u8).write(0xaa);
    }
    assert!(!baseline.discard_page(1,at+1));
    assert!(baseline.discard_page(0,at));
    assert!(!baseline.discard_page(0,at));
    let state=|p:usize| {
        let mut info:MEMORY_BASIC_INFORMATION=unsafe{std::mem::zeroed()};
        assert_ne!(unsafe{VirtualQuery(p as *const _,&mut info,std::mem::size_of_val(&info))},0);
        info.State
    };
    assert_eq!(state(at),MEM_RESERVE);
    assert_eq!(state(at+BASELINE_PAGE),MEM_COMMIT);
    assert_eq!(unsafe{((at+BASELINE_PAGE) as *const u8).read()},0xaa);
    assert!(baseline.recommit_page(0,at));
    assert_eq!(state(at),MEM_COMMIT);
    assert_eq!(baseline.data() as usize,at);
    assert_eq!(unsafe{(at as *const u8).read()},0);
    // Simulate the full-page producer publication before CPU access.
    unsafe{std::ptr::write_bytes(at as *mut u8,0x77,BASELINE_PAGE);}
    assert_eq!(unsafe{((at+BASELINE_PAGE-1) as *const u8).read()},0x77);
    assert_eq!(unsafe{((at+BASELINE_PAGE) as *const u8).read()},0xaa);
}
impl Drop for CpuBaseline {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{VirtualFree,MEM_RELEASE};
        // The owner Shadow, including all alias and resident page leases,
        // has ended; no worker can hold this address beyond that lifetime.
        unsafe {VirtualFree(self.base as *mut _,0,MEM_RELEASE)};
        let discarded=self.discarded.get_mut().unwrap_or_else(|e|e.into_inner()).len();
        BASELINE_DISCARDED.fetch_sub((discarded*BASELINE_PAGE) as u64,Ordering::Relaxed);
        NATIVE_BASELINE_BYTES.fetch_sub(self.bytes as u64,Ordering::Relaxed);
        NATIVE_BASELINE_COUNT.fetch_sub(1,Ordering::Relaxed);
    }
}

pub(crate) struct Home {
    pub(crate) local: bool,
    pub(crate) staging: Option<ID3D12Resource>,
    _cpu_baseline:Option<CpuBaseline>,
    pub(crate) before: Mutex<Option<ID3D12Resource>>,
    pub(crate) dirty: Mutex<Vec<(usize, usize)>>,
    pub(crate) sent: Mutex<SentRuns>,
    pub(crate) touched: AtomicBool,
    pub(crate) owner: OnceLock<crate::shadow::OwnerRef>,
    pub(crate) size: u64,
    // At most one exact proof per 64 KiB piece, lazily allocated, no
    // references to descriptors or other resources. Bound by home size.
    publication: Mutex<Publication>,
}

impl Home {
    pub(crate) fn new(local: bool, staging: ID3D12Resource, size: u64) -> Self {
        Self { local, staging:Some(staging), _cpu_baseline:None, before: Mutex::default(), dirty: Mutex::default(),
            sent: Mutex::default(), touched: AtomicBool::new(false), owner: OnceLock::new(),
            size, publication: Mutex::default() }
    }

    pub(crate) fn native(baseline:CpuBaseline,size:u64)->Self {
        Self {local:true,staging:None,_cpu_baseline:Some(baseline),before:Mutex::default(),dirty:Mutex::default(),
            sent:Mutex::default(),touched:AtomicBool::new(false),owner:OnceLock::new(),
            size,publication:Mutex::default()}
    }

    pub(crate) fn baseline_data(&self)->Option<*mut u8>{self._cpu_baseline.as_ref().map(CpuBaseline::data)}
    pub(crate) fn try_discard_baseline(&self,lo:usize,mirror:usize)->bool {
        let Some(baseline)=&self._cpu_baseline else {return false;};
        let Ok(dirty)=self.dirty.try_lock() else {return false;};
        if dirty.iter().any(|&(a,b)|a<lo+BASELINE_PAGE && lo<b) {return false;}
        baseline.discard_page(lo,mirror)
    }
    pub(crate) fn recommit_baseline(&self,lo:usize,mirror:usize)->bool {
        self._cpu_baseline.as_ref().is_some_and(|b|b.recommit_page(lo,mirror))
    }
    pub(crate) fn cpu_changed(&self, runs: impl Iterator<Item=(usize,usize)>, on_edge: impl FnOnce()) {
        let mut dirty = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        for (from,to) in runs {
            if from >= to { continue; }
            match dirty.last_mut() {
                Some(last) if from <= last.1 && to >= last.0 => *last = (last.0.min(from), last.1.max(to)),
                _ => dirty.push((from,to)),
            }
        }
        // Publish the dirty edge while still holding the range lock.
        if !self.touched.swap(true, Ordering::AcqRel) { on_edge(); }
    }

    pub(crate) fn take_uploads(&self, relay: bool, sent_as: u64, fetched: u64) -> Vec<(usize,usize)> {
        let mut dirty = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        self.touched.store(false, Ordering::Release);
        let ranges = joined(std::mem::take(&mut *dirty));
        if relay {
            let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
            sent.forget(fetched);
            sent.note_joined(sent_as, ranges.clone());
        }
        ranges
    }

    /// A GPU snapshot predates these CPU writes. Preserve them in both
    /// the mirror and the title memory when merging GPU output.
    pub(crate) fn newer_cpu_bytes(&self, after: u64, from: usize, to: usize) -> Vec<(usize,usize)> {
        let dirty = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        let mut skip = dirty.iter().copied().filter(|&(a,b)| a < to && b > from).collect();
        sent.near(after, from, to, &mut skip);
        skip
    }

    pub(crate) fn publish(&self, piece: u32, lo: usize, hi: usize, epoch: PublicationEpoch) {
        if epoch.current() {
            self.publication.lock().unwrap_or_else(|e| e.into_inner()).put(piece, lo, hi, epoch);
        }
    }

    pub(crate) fn published(&self, piece: u32, lo: usize, hi: usize, fence: u64) -> bool {
        // A mapping change, even at an unrelated address, conservatively
        // invalidates all certificates. Never skip for a new producer.
        let token = token();
        self.publication.lock().unwrap_or_else(|e| e.into_inner()).covers(piece, lo, hi, fence, token)
            && token == self::token()
    }
}

/// What went up, by send: its number, and the offsets, in order and joined
/// (a refresh sends thousands of runs of a few words).
#[derive(Default)]
pub(crate) struct SentRuns(Vec<(u64, Vec<(usize, usize)>)>);

impl SentRuns {
    #[cfg(test)]
    pub(crate) fn note(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        self.note_joined(number, joined(ranges));
    }

    /// `ranges` are in order and joined.
    pub(crate) fn note_joined(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        if ranges.is_empty() {
            return;
        }
        match self.0.iter_mut().find(|s| s.0 == number) {
            Some((_, all)) => *all = joined([std::mem::take(all), ranges].concat()),
            None => self.0.push((number, ranges)),
        }
    }

    /// Sends up to `number` are of no use any more.
    pub(crate) fn forget(&mut self, number: u64) {
        self.0.retain(|s| s.0 > number);
    }

    /// Adds to `out` what sends after `number` took of `[from, to)`.
    pub(crate) fn near(&self, number: u64, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
        for (_, ranges) in self.0.iter().filter(|s| s.0 > number) {
            let first = ranges.partition_point(|r| r.1 <= from);
            out.extend(ranges[first..].iter().take_while(|r| r.0 < to).copied());
        }
    }

    #[cfg(test)]
    pub(crate) fn of(all: &[(usize, usize, u64)]) -> SentRuns {
        let mut sent = SentRuns::default();
        for &(a, b, number) in all {
            sent.note(number, vec![(a, b)]);
        }
        sent
    }
}


fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // (The sort that finds what is in order already: they come as a few
    // stretches of tens of thousands in order, put behind one another.)
    ranges.sort();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

static INVALIDATION: AtomicU64 = AtomicU64::new(0);
pub(crate) fn invalidate() { INVALIDATION.fetch_add(1, Ordering::SeqCst); }
type MappingToken = (u64,u64);
fn token() -> MappingToken {
    (crate::watch::changes(), INVALIDATION.load(Ordering::SeqCst))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublicationEpoch {
    fence: u64,
    mapping: MappingToken,
}
impl PublicationEpoch {
    pub(crate) fn new(fence: u64) -> Option<Self> {
        let mapping = token();
        (fence != 0 && mapping.0 % 2 == 0).then_some(Self { fence, mapping })
    }
    fn current(self) -> bool { self.mapping.0 % 2 == 0 && self.mapping == token() }
}

#[derive(Default)]
struct Publication {
    pieces: HashMap<u32, (usize,usize,PublicationEpoch)>,
}
impl Publication {
    fn put(&mut self, piece:u32, lo:usize, hi:usize, epoch:PublicationEpoch) {
        if lo >= hi { return; }
        // Do not combine disjoint subranges into a fictitious full
        // coverage. Prefer the newer proof; discard the old one.
        self.pieces.insert(piece,(lo,hi,epoch));
    }
    fn covers(&self,piece:u32,lo:usize,hi:usize,fence:u64,mapping:MappingToken)->bool {
        lo < hi && fence != 0 && mapping.0 % 2 == 0 &&
            self.pieces.get(&piece).is_some_and(|&(a,b,e)| a <= lo && hi <= b && e.fence >= fence && e.mapping == mapping)
    }
}

/// One local writeback snapshot for the relay. The direct queue copies
/// from the homes into this resource, signals ready; the copy queue waits
/// and reads only this snapshot. The relay waits its existing fetch fence
/// before the snapshot or its allocator can be reused. No direct-queue
/// wait for the copy queue and no simultaneous reads of changing homes.
pub(crate) struct Snapshot {
    buffer: ID3D12Resource,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ready: ID3D12Fence,
    capacity: u64,
}
impl Snapshot {
    pub(crate) fn new(device:&ID3D12Device,capacity:u64,make:impl FnOnce()->Option<ID3D12Resource>)->Option<Self> {
        let buffer = make()?;
        // SAFETY: create private native objects, no outstanding commands.
        let made = unsafe {
            (|| -> windows::core::Result<Self> {
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,&allocator,None)?;
                list.Close()?;
                let ready: ID3D12Fence = device.CreateFence(0,D3D12_FENCE_FLAG_NONE)?;
                Ok(Self{buffer,allocator,list,ready,capacity})
            })()
        };
        match made {
            Ok(s) => { tracing::info!(capacity, "VUM homes: ordered local writeback snapshot created"); Some(s) }
            Err(e) => { tracing::warn!(error=%e,"VUM homes: snapshot unavailable; ordinary relay retained"); None }
        }
    }
    pub(crate) fn capacity(&self)->u64 { self.capacity }
    pub(crate) fn buffer(&self)->&ID3D12Resource { &self.buffer }
    pub(crate) fn list(&self)->&ID3D12GraphicsCommandList { &self.list }
    /// SAFETY: caller has waited for the preceding fetch fence.
    pub(crate) unsafe fn begin(&self)->windows::core::Result<()> {
        unsafe { self.allocator.Reset()?; self.list.Reset(&self.allocator,None) }
    }
    pub(crate) unsafe fn close(&self)->windows::core::Result<()> { unsafe { self.list.Close() } }
    /// The caller holds QUEUE_ORDER. All buffers are in implicit COMMON
    /// between ExecuteCommandLists calls, as for the existing relay fetch.
    pub(crate) unsafe fn enqueue(&self,direct:&ID3D12CommandQueue,copy:&ID3D12CommandQueue,sequence:u64)->windows::core::Result<()> {
        unsafe {
            direct.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>()?)]);
            direct.Signal(&self.ready,sequence)?;
            copy.Wait(&self.ready,sequence)
        }
    }
}

pub(crate) fn writeback_on()->bool { crate::toggled!("VICTORY_VUM_HOME_WRITEBACK") }
static STATS:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub(crate) fn snapshot_sent(bytes:u64) {
    STATS[0].fetch_add(1,Ordering::Relaxed);
    STATS[1].fetch_add(bytes,Ordering::Relaxed);
}
pub(crate) fn reused(bytes:u64) {
    STATS[2].fetch_add(1,Ordering::Relaxed);
    STATS[3].fetch_add(bytes,Ordering::Relaxed);
}
pub(crate) fn line(frames:f64) {
    let [snapshots,bytes,hits,saved]=STATS.each_ref().map(|n| n.swap(0,Ordering::Relaxed) as f64/frames.max(1.0));
    tracing::info!("VUM home publication (VICTORY_VUM_HOME_WRITEBACK={}): {:.1} ordered snapshots, {:.2} MiB snapshot data, {:.1} redundant readbacks omitted, {:.2} MiB omitted/frame; CPU-visible fences remain eager",
        u8::from(writeback_on()),snapshots,bytes/1048576.0,hits,saved/1048576.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_publication_requires_generation_and_producer() {
        let mut p=Publication::default();
        let e=PublicationEpoch{fence:7,mapping:(2,1)};
        p.put(3,10,20,e);
        assert!(p.covers(3,11,19,7,(2,1)));
        assert!(!p.covers(3,9,19,7,(2,1)));
        assert!(!p.covers(3,11,19,8,(2,1)));
        assert!(!p.covers(3,11,19,7,(4,1)));
        assert!(!p.covers(3,11,19,7,(2,2)));
        assert!(!p.covers(4,11,19,7,(2,1)));
        p.put(3,30,40,PublicationEpoch{fence:8,mapping:(2,1)});
        assert!(!p.covers(3,10,40,7,(2,1)));
        assert!(p.covers(3,30,40,8,(2,1)));
    }
}
