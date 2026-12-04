//! NRMB release-on-send RAM backing pilot.
//!
//! The section identity exported to XMem and the physical registry is a
//! monotonic logical token, NOT a Windows HANDLE. Only independently owned
//! 64 KiB sections are admitted. The registry holds the current OS handle
//! or None while the GPU home is authoritative. Actual OS handle users
//! hold either the mapping lease or a demand physical CPU access lease.
//! No shared/imported GPU heap may be opened from these sections.
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering};
use windows_sys::Win32::Foundation::{CloseHandle,INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory as mem;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const PAGE:usize=64<<10;
const TAG:usize=1usize<<(usize::BITS-1);
static NEXT:AtomicU64=AtomicU64::new(1);
// Nonzero handle is the current independently owned section.
struct Backing {handle:usize,stream:bool,transient:bool}
static BACKINGS:Mutex<BTreeMap<usize,Backing>>=Mutex::new(BTreeMap::new());
static STREAM_COUNT:AtomicU64=AtomicU64::new(0);
// Separate source capacity: the transient bank must not consume the
// existing streaming/private resource handle quota. The actual release
// quota remains GLOBAL, and admission still requires a real GPU producer.
static TRANSIENT_COUNT:AtomicU64=AtomicU64::new(0);
const TRANSIENT_MAX_PAGES:usize=0x2c60;
static TRANSIENT_RELEASE:[AtomicU64;3]=[const{AtomicU64::new(0)};3];
pub(crate) const TRANSIENT_COLUMNS:[&str;3]=[
    "nrmb_transient_ram_pages_released_cumulative",
    "nrmb_transient_ram_pages_restored_cumulative",
    "nrmb_transient_ram_bytes_released_live",
];
pub(crate) fn transient_audit()->[u64;3]{TRANSIENT_RELEASE.each_ref().map(|n|n.load(Ordering::Relaxed))}
// registered, released, restored, live released, refusals, destroyed.
static STATS:[AtomicU64;6]=[const{AtomicU64::new(0)};6];
fn budget_pages()->usize {
    static N:OnceLock<usize>=OnceLock::new();
    *N.get_or_init(||{
        if !crate::vum::demand::nrmb_on() ||
            std::env::var_os("VICTORY_NRMB_RELEASE_ON_SEND").is_none_or(|v|v!="1") {return 0;}
        std::env::var("VICTORY_NRMB_RELEASE_MIB").ok().and_then(|v|v.parse::<usize>().ok())
            .unwrap_or(512).min(4096)*16
    })
}
// Prove the exact host VM operations on disposable memory before
// admitting any title page. The restored view is mapped READWRITE,
// then downgraded to READONLY; the original maximum access rights
// are retained for subsequent write-watch faults.
static PROBE:OnceLock<bool>=OnceLock::new();
fn support()->bool {
    *PROBE.get_or_init(||{
        let ok=probe_roundtrip();
        tracing::info!(supported=ok,"NRMB release-on-send placeholder/protection probe");
        ok
    })
}
pub(crate) fn enabled()->bool {budget_pages()!=0 && support()}
// Prepared independent sections are a capability, not released memory.
// Limit their count separately to bound Windows handle/view overhead.
// The actual released-memory budget is enforced only at GPU ownership.
fn source_budget_pages()->usize {
    static N:OnceLock<usize>=OnceLock::new();
    *N.get_or_init(||std::env::var("VICTORY_NRMB_RELEASE_SOURCE_MIB").ok()
        .and_then(|v|v.parse::<usize>().ok()).unwrap_or(768).clamp(16,1536)*16)
}
pub fn available()->bool {available_for(1)}
pub(crate) fn available_for(pages:usize)->bool{
    enabled() && pages!=0 && BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).len().saturating_sub(STREAM_COUNT.load(Ordering::Relaxed) as usize)
        .saturating_sub(TRANSIENT_COUNT.load(Ordering::Relaxed) as usize)
        .checked_add(pages).is_some_and(|n|n<=source_budget_pages())
}
pub(crate) fn source_capacity_bytes()->u64{source_budget_pages() as u64*PAGE as u64}
pub(crate) fn release_room()->usize {
    budget_pages().saturating_sub(STATS[3].load(Ordering::Acquire) as usize)
}
static RELEASE_STATS:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
pub(crate) fn release_event(i:usize) {RELEASE_STATS[i].fetch_add(1,Ordering::Relaxed);}
// A resource's declared GPU-write capability selects the *shape* of its
// future physical RAM backing, not ownership. The existing producer,
// alias, CPU-access and fence checks remain the only release authority.
// Keep this independent of the shadow registry: XMem holds PAGES while
// mapping and must not acquire BUFFERS or demand STATE to obtain hints.
#[derive(Default)]
struct Targets {
    resources:BTreeMap<(u64,usize),u64>,
    merged:Arc<Vec<(usize,usize)>>,
}
static TARGETS:OnceLock<Mutex<Targets>>=OnceLock::new();
static SOURCE_STATS:[AtomicU64;4]=[const{AtomicU64::new(0)};4];
pub fn tracking()->bool {enabled()}
pub fn source_event(index:usize) {SOURCE_STATS[index].fetch_add(1,Ordering::Relaxed);}
fn hint_ranges()->&'static Vec<(usize,usize)> {
    static HINTS:OnceLock<Vec<(usize,usize)>>=OnceLock::new();
    HINTS.get_or_init(||{
        let text=std::env::var("VICTORY_NRMB_RELEASE_RANGES").unwrap_or_default();
        text.split(',').take(128).filter_map(|s|{
            let (a,b)=s.trim().split_once('+')?;
            let hex=|v:&str|usize::from_str_radix(v.trim().trim_start_matches("0x").trim_start_matches("0X"),16).ok();
            let start=hex(a)?;
            let len=hex(b)?;
            let end=start.checked_add(len)?;
            (start<end).then_some((start,end))
        }).collect()
    })
}
// Creation placement is limited to complete, operator-selected spans.
fn exact_target(ranges:&[(usize,usize)],start:u64,len:u64)->bool {
    let (Ok(start),Ok(len))=(usize::try_from(start),usize::try_from(len)) else {return false;};
    len!=0 && start.checked_add(len).is_some_and(|end|
        ranges.iter().any(|&(a,b)|a==start && b==end))
}
pub(crate) fn native_creation_target(start:u64,len:u64)->bool {
    exact_target(hint_ranges(),start,len)
}
#[cfg(test)]
#[test]
fn native_creation_requires_the_complete_target() {
    let hints=[(0x10000,0x50000),(0x80000,0xa0000)];
    assert!(exact_target(&hints,0x10000,0x40000));
    assert!(!exact_target(&hints,0x10000,0x30000));
    assert!(!exact_target(&hints,0x20000,0x30000));
    assert!(!exact_target(&hints,u64::MAX,1));
    assert!(!exact_target(&hints,0x10000,0));
}
fn merge_targets(mut spans:Vec<(usize,usize)>)->Vec<(usize,usize)> {
    spans.sort_unstable();
    let mut out:Vec<(usize,usize)>=Vec::new();
    for (a,b) in spans {
        if a>=b {continue;}
        if let Some(last)=out.last_mut() {
            if a<=last.1 {last.1=last.1.max(b);continue;}
        }
        out.push((a,b));
    }
    out
}
fn rebuild(t:&mut Targets) {
    let spans=t.resources.iter().filter_map(|(&(a,_),&b)|
        Some((usize::try_from(a).ok()?,usize::try_from(b).ok()?)))
        .chain(hint_ranges().iter().copied()).collect();
    t.merged=Arc::new(merge_targets(spans));
}
pub(crate) fn register_resource(resource:usize,start:u64,len:u64) {
    if !enabled() {return;}
    let Some(end)=start.checked_add(len) else {return;};
    let mut t=TARGETS.get_or_init(||Mutex::new(Targets::default())).lock().unwrap_or_else(|e|e.into_inner());
    if t.resources.len()>=8192 && !t.resources.contains_key(&(start,resource)) {return;}
    t.resources.insert((start,resource),end);
    rebuild(&mut t);
}
pub(crate) fn forget_resource(resource:usize,start:u64) {
    if let Some(t)=TARGETS.get() {
        let mut t=t.lock().unwrap_or_else(|e|e.into_inner());
        if t.resources.remove(&(start,resource)).is_some() {rebuild(&mut t);}
    }
}
pub fn target_ranges()->Option<Arc<Vec<(usize,usize)>>> {
    if !available() {return None;}
    let t=TARGETS.get_or_init(||{
        let mut t=Targets::default();
        rebuild(&mut t);
        Mutex::new(t)
    }).lock().unwrap_or_else(|e|e.into_inner());
    (!t.merged.is_empty()).then(||t.merged.clone())
}
pub fn target_page(ranges:&[(usize,usize)],at:usize)->bool {
    let Some(end)=at.checked_add(PAGE) else {return false;};
    at.is_multiple_of(PAGE) && ranges.get(ranges.partition_point(|&(_,b)|b<=at))
        .is_some_and(|&(a,b)|a<=at && end<=b)
}

// First failed stage and OS error, retained even after cleanup APIs.
// Error 0 is used for a failed address/data/protection invariant.
static PROBE_STAGE:AtomicU64=AtomicU64::new(0);
static PROBE_ERROR:AtomicU64=AtomicU64::new(0);
static RESTORE_DIRTY:AtomicU64=AtomicU64::new(0);
fn probe_failure(stage:u64,operation:&'static str,os:bool)->bool {
    let code=if os {std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32 as u64} else {0};
    PROBE_STAGE.store(stage,Ordering::Relaxed);
    PROBE_ERROR.store(code,Ordering::Relaxed);
    tracing::warn!(stage,operation,win32=code,"NRMB release-on-send probe failed");
    false
}
fn os_fail(operation:&str,guest:usize)->! {
    let error=std::io::Error::last_os_error();
    crate::host::fail(format_args!("NRMB {operation} at {guest:#x}: {error} (Win32 {:?})",error.raw_os_error()))
}
fn probe_roundtrip()->bool {
    // Exercise the same initial map/commit and replacement sequence as
    // XMem, including the hidden alias remaining mapped at release.
    // The full page is verified, not just its first byte.
    unsafe {
        let process=GetCurrentProcess();
        let base=mem::VirtualAlloc2(process,std::ptr::null(),PAGE,
            mem::MEM_RESERVE|mem::MEM_RESERVE_PLACEHOLDER,mem::PAGE_NOACCESS,std::ptr::null_mut(),0);
        if base.is_null(){return probe_failure(1,"VirtualAlloc2 placeholder",true);}
        let mut mapped=false;
        let mut handle=std::ptr::null_mut();
        let mut hidden=mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:std::ptr::null_mut()};
        let mut saved=vec![0u8;PAGE];
        for (i,v) in saved.iter_mut().enumerate(){*v=(i as u8).wrapping_mul(37).wrapping_add((i>>8) as u8);}
        let ok=(||{
            for pass in 0..2u64 {
                let step=10+pass*20;
                handle=mem::CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),
                    mem::PAGE_READWRITE|mem::SEC_RESERVE,0,PAGE as u32,std::ptr::null());
                if handle.is_null(){return probe_failure(step,"CreateFileMappingW SEC_RESERVE",true);}
                if pass==0 {
                    let view=mem::MapViewOfFile3(handle,process,base.cast(),0,PAGE,
                        mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READWRITE,std::ptr::null_mut(),0);
                    if view.Value!=base {return probe_failure(step+1,"initial MapViewOfFile3 READWRITE",view.Value.is_null());}
                    mapped=true;
                    if mem::VirtualAlloc(base.cast(),PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE).is_null() {
                        return probe_failure(step+2,"initial guest commit",true);
                    }
                }
                hidden=mem::MapViewOfFile(handle,mem::FILE_MAP_WRITE,0,0,PAGE);
                if hidden.Value.is_null(){return probe_failure(step+3,"MapViewOfFile hidden",true);}
                if pass==1 && mem::VirtualAlloc(hidden.Value.cast(),PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE).is_null() {
                    return probe_failure(step+4,"restored hidden commit",true);
                }
                std::ptr::copy_nonoverlapping(saved.as_ptr(),hidden.Value.cast::<u8>(),PAGE);
                if pass==1 {
                    // Same ordering as real publication: all bytes are
                    // present before the new guest mapping is visible.
                    if mem::UnmapViewOfFile(hidden)==0 {return probe_failure(step+5,"restored hidden unmap",true);}
                    hidden.Value=std::ptr::null_mut();
                    let view=mem::MapViewOfFile3(handle,process,base.cast(),0,PAGE,
                        mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READWRITE,std::ptr::null_mut(),0);
                    if view.Value!=base {return probe_failure(step+6,"restored MapViewOfFile3 READWRITE",view.Value.is_null());}
                    mapped=true;
                }
                let mut old=0;
                if mem::VirtualProtect(base.cast(),PAGE,mem::PAGE_READONLY,&mut old)==0 {
                    return probe_failure(step+7,"VirtualProtect READONLY",true);
                }
                if old!=mem::PAGE_READWRITE {return probe_failure(step+8,"unexpected previous protection",false);}
                if std::slice::from_raw_parts(base.cast::<u8>(),PAGE)!=saved.as_slice() {
                    return probe_failure(step+9,"full-page integrity",false);
                }
                if mem::VirtualProtect(base.cast(),PAGE,mem::PAGE_READWRITE,&mut old)==0 {
                    return probe_failure(step+10,"VirtualProtect READWRITE",true);
                }
                if old!=mem::PAGE_READONLY {return probe_failure(step+11,"unexpected guard protection",false);}
                // Verify actual CPU writes after reopening; preserve the
                // resulting byte pattern in the simulated GPU payload.
                base.cast::<u8>().write(0x33);
                base.cast::<u8>().add(PAGE-1).write(0xc7);
                saved[0]=0x33;saved[PAGE-1]=0xc7;
                if std::slice::from_raw_parts(base.cast::<u8>(),PAGE)!=saved.as_slice() {
                    return probe_failure(step+12,"CPU write integrity",false);
                }
                if mem::VirtualProtect(base.cast(),PAGE,mem::PAGE_NOACCESS,&mut old)==0 {
                    return probe_failure(step+13,"VirtualProtect NOACCESS",true);
                }
                if mem::UnmapViewOfFile2(process,mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:base},mem::MEM_PRESERVE_PLACEHOLDER)==0 {
                    return probe_failure(step+14,"UnmapViewOfFile2 preserve placeholder",true);
                }
                mapped=false;
                if !hidden.Value.is_null() {
                    if mem::UnmapViewOfFile(hidden)==0 {return probe_failure(step+15,"release hidden unmap",true);}
                    hidden.Value=std::ptr::null_mut();
                }
                if CloseHandle(handle)==0{return probe_failure(step+16,"CloseHandle section",true);}
                handle=std::ptr::null_mut();
            }
            true
        })();
        if mapped {
            let _=mem::UnmapViewOfFile2(process,mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:base},mem::MEM_PRESERVE_PLACEHOLDER);
        }
        if !hidden.Value.is_null(){let _=mem::UnmapViewOfFile(hidden);}
        if !handle.is_null(){let _=CloseHandle(handle);}
        let freed=mem::VirtualFree(base,0,mem::MEM_RELEASE)!=0;
        if ok && !freed {return probe_failure(50,"VirtualFree placeholder",true);}
        ok
    }
}
/// Transfer ownership of a real, independent SEC_RESERVE handle to a
/// logical token. On refusal the caller still owns the original handle.
pub fn register(handle:usize)->Option<usize> {register_kind(handle,false,false)}
pub fn register_stream(handle:usize)->Option<usize> {register_kind(handle,true,false)}
pub fn register_transient(handle:usize)->Option<usize> {register_kind(handle,false,true)}
fn register_kind(handle:usize,stream:bool,transient:bool)->Option<usize> {
    if handle==0 || !enabled() {return None;}
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    let stream_count=STREAM_COUNT.load(Ordering::Relaxed) as usize;
    let transient_count=TRANSIENT_COUNT.load(Ordering::Relaxed) as usize;
    if if stream {stream_count>=63632}
        else if transient {transient_count>=TRANSIENT_MAX_PAGES}
        else {map.len().saturating_sub(stream_count).saturating_sub(transient_count)>=source_budget_pages()}
    {return None;}
    let serial=usize::try_from(NEXT.fetch_add(1,Ordering::Relaxed)).ok()?;
    if serial>=TAG {return None;}
    let token=TAG|serial;
    map.insert(token,Backing{handle,stream,transient});
    if stream{STREAM_COUNT.fetch_add(1,Ordering::Relaxed);}
    if transient{TRANSIENT_COUNT.fetch_add(1,Ordering::Relaxed);}
    STATS[0].fetch_add(1,Ordering::Relaxed);
    Some(token)
}
pub(crate) fn managed(token:usize)->bool {token&TAG!=0 && token!=usize::MAX}
pub(crate) fn stream_managed(token:usize)->bool{
    managed(token) && BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).get(&token).is_some_and(|b|b.stream)
}
/// A normal section still uses its real handle. A managed token may be
/// queried only under the mapping/CPU lease (or the demand STATE lock).
pub fn handle(token:usize)->Option<usize> {
    if !managed(token) {return Some(token);}
    BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).get(&token).map(|b|b.handle).filter(|&h|h!=0)
}
pub fn destroy(token:usize) {
    let b={
        let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
        let Some(b)=map.remove(&token) else {
            crate::host::fail(format_args!("NRMB backing identity destroyed twice"));
        };
        if b.stream{STREAM_COUNT.fetch_sub(1,Ordering::Relaxed);}
        if b.transient{TRANSIENT_COUNT.fetch_sub(1,Ordering::Relaxed);}
        b
    };
    // XMem cannot lose the last Section while a registered view holds it.
    // section_gone resolves resident contents before reaching this point.
    if b.handle==0 || unsafe{CloseHandle(b.handle as _)}==0 {
        crate::host::fail(format_args!("NRMB backing destroyed while released or close failed"));
    }
    STATS[5].fetch_add(1,Ordering::Relaxed);
}
/// Called with the exclusive host mapping lease, demand STATE lock, and
/// an exact one-page view proof. Both mappings refer only to this page.
/// Never change the logical mapping census or its generation.
pub(crate) fn release(token:usize,views:&[usize],hidden:usize)->bool {
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    if release_room()==0 {return false;}
    let Some(backing)=map.get_mut(&token) else {return false;};
    let h=&mut backing.handle;
    let Some(&guest)=views.first() else{return false;};
    if *h==0 || hidden==0 || views.contains(&hidden) {return false;}
    let process=unsafe{GetCurrentProcess()};
    for (i,&at) in views.iter().enumerate(){
        let view=mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:at as *mut _};
        if unsafe{mem::UnmapViewOfFile2(process,view,mem::MEM_PRESERVE_PLACEHOLDER)}==0 {
            let error=std::io::Error::last_os_error();
            // The original section/hidden bytes are still live. Restore
            // all already-unmapped aliases, retaining NOACCESS so STATE
            // still owns publication. Never return with a partial unmap.
            for &prior in &views[..i] {
                let restored=unsafe{mem::MapViewOfFile3(*h as _,process,prior as *const _,0,PAGE,
                    mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READWRITE,std::ptr::null_mut(),0)};
                if restored.Value as usize!=prior{os_fail("alias release rollback map",prior);}
                let mut old=0;
                if unsafe{mem::VirtualProtect(prior as *const _,PAGE,mem::PAGE_NOACCESS,&mut old)}==0{
                    os_fail("alias release rollback guard",prior);
                }
            }
            let n=STATS[4].fetch_add(1,Ordering::Relaxed)+1;
            if n<=8 || n.is_power_of_two() {
                tracing::warn!(n,guest=format_args!("{at:#x}"),%error,
                    "NRMB release refused: UnmapViewOfFile2 preserve placeholder");
            }
            return false;
        }
    }
    // Past this point a failure is fatal, not an ordinary refusal.
    // The guest placeholder is already inaccessible and the demand
    // handler must never access the former hidden pointer again.
    if unsafe{mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:hidden as *mut _})}==0 {
        os_fail("release hidden unmap",guest);
    }
    if unsafe{CloseHandle(*h as _)}==0 {os_fail("release CloseHandle",guest);}
    *h=0;
    crate::memory_audit::TITLE_SECTION_COMMIT.remove(PAGE as u64);
    if backing.stream{crate::nrmb_stream_pool::released(PAGE as u64);}
    if backing.transient{
        TRANSIENT_RELEASE[0].fetch_add(1,Ordering::Relaxed);
        TRANSIENT_RELEASE[2].fetch_add(PAGE as u64,Ordering::Relaxed);
    }
    STATS[1].fetch_add(1,Ordering::Relaxed);
    STATS[3].fetch_add(1,Ordering::Relaxed);
    true
}
/// Recreate the section at the SAME logical token. Fill the new hidden
/// view and the historical staging page before publishing the read-only
/// guest view. Called under demand STATE; concurrent faults and explicit
/// CPU access wait for publication. The guest address is a placeholder.
pub(crate) fn restore(token:usize,views:&[usize],mirror:usize,src:*const u8) {
    let &guest=views.first().expect("NRMB restore has a guest view");
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    let Some(backing)=map.get_mut(&token) else {
        crate::host::fail(format_args!("NRMB restore unknown backing identity"));
    };
    let h=&mut backing.handle;
    if *h!=0 {crate::host::fail(format_args!("NRMB restore of live backing"));}
    unsafe {
        // SEC_RESERVE is important: this is not an importable GPU pool.
        let new=mem::CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),
            mem::PAGE_READWRITE|mem::SEC_RESERVE,0,PAGE as u32,std::ptr::null());
        if new.is_null() {os_fail("restore CreateFileMappingW",guest);}
        let hidden=mem::MapViewOfFile(new,mem::FILE_MAP_WRITE,0,0,PAGE);
        if hidden.Value.is_null() {os_fail("restore MapViewOfFile hidden",guest);}
        if mem::VirtualAlloc(hidden.Value.cast(),PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE).is_null() {
            os_fail("restore hidden commit",guest);
        }
        std::ptr::copy_nonoverlapping(src,hidden.Value.cast::<u8>(),PAGE);
        if mirror!=0 {std::ptr::copy_nonoverlapping(src,mirror as *mut u8,PAGE);}
        if mem::UnmapViewOfFile(hidden)==0 {os_fail("restore hidden unmap",guest);}
        // Map with the original maximum rights, NOT READONLY. A raw
        // title store may occur in the short map/protect interval despite
        // STATE excluding instrumented access. All data are already
        // complete; never overwrite them after the view is published.
        // All aliases map the SAME new physical section. Once the first
        // is exposed, never overwrite the restored bytes again.
        for &at in views {
            let shown=mem::MapViewOfFile3(new,GetCurrentProcess(),at as *const _,
                0,PAGE,mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READWRITE,std::ptr::null_mut(),0);
            if shown.Value as usize!=at {os_fail("restore guest placeholder",at);}
            let mut old=0;
            if mem::VirtualProtect(at as *const _,PAGE,mem::PAGE_READONLY,&mut old)==0 {
                os_fail("restore VirtualProtect READONLY",at);
            }
            if old!=mem::PAGE_READWRITE {
                crate::host::fail(format_args!("NRMB restore unexpected protection {old:#x} at {at:#x}"));
            }
        }
        *h=new as usize;
        // The existing guard registry remains installed. Force a full
        // page dirty observation after re-protection even if no raw store
        // was observed. Do NOT take GUARDS while holding demand STATE:
        // unguard() may itself be waiting for this publication.
        for &at in views{crate::watch::nrmb_restored_page_dirty(at);}
        RESTORE_DIRTY.fetch_add(views.len() as u64,Ordering::Relaxed);
    }
    crate::memory_audit::TITLE_SECTION_COMMIT.add(PAGE as u64);
    if backing.stream{crate::nrmb_stream_pool::restored(PAGE as u64);}
    if backing.transient{
        TRANSIENT_RELEASE[1].fetch_add(1,Ordering::Relaxed);
        TRANSIENT_RELEASE[2].fetch_sub(PAGE as u64,Ordering::Relaxed);
    }
    STATS[2].fetch_add(1,Ordering::Relaxed);
    STATS[3].fetch_sub(1,Ordering::Relaxed);
}
pub(crate) const COLUMNS:&[&str]=&[
    "nrmb_ram_backings_registered_cumulative","nrmb_ram_pages_released_cumulative",
    "nrmb_ram_pages_restored_cumulative","nrmb_ram_pages_released",
    "nrmb_ram_release_os_refusals_cumulative","nrmb_ram_backings_destroyed_cumulative",
    "nrmb_ram_bytes_released","nrmb_ram_release_probe",
    "nrmb_ram_probe_failed_stage","nrmb_ram_probe_win32_error",
    "nrmb_ram_restore_dirty_pages_cumulative",
    "nrmb_ram_source_target_pages_cumulative","nrmb_ram_source_splits_cumulative",
    "nrmb_ram_source_exposed_refusals_cumulative","nrmb_ram_source_allocation_refusals_cumulative",
    "nrmb_ram_source_budget_bytes","nrmb_ram_release_budget_bytes",
    "nrmb_ram_managed_resident_admissions_cumulative","nrmb_ram_release_quota_full_cumulative",
    "nrmb_ram_release_mapping_busy_cumulative","nrmb_ram_release_candidate_checks_cumulative",
    "nrmb_ram_release_fence_pending_cumulative","nrmb_ram_release_cpu_busy_cumulative",
    "nrmb_ram_release_identity_refusals_cumulative","nrmb_ram_release_final_refusals_cumulative",
];
pub(crate) fn audit()->[u64;25] {
    let mut out=[0;25];
    out[..6].copy_from_slice(&STATS.each_ref().map(|n|n.load(Ordering::Relaxed)));
    out[6]=out[3]*PAGE as u64;
    // 0 not tested, 1 supported, 2 refused.
    out[7]=PROBE.get().map_or(0,|&ok|if ok {1}else{2});
    out[8]=PROBE_STAGE.load(Ordering::Relaxed);
    out[9]=PROBE_ERROR.load(Ordering::Relaxed);
    out[10]=RESTORE_DIRTY.load(Ordering::Relaxed);
    out[11..15].copy_from_slice(&SOURCE_STATS.each_ref().map(|n|n.load(Ordering::Relaxed)));
    out[15]=if enabled() {source_budget_pages() as u64*PAGE as u64} else {0};
    out[16]=budget_pages() as u64*PAGE as u64;
    out[17..25].copy_from_slice(&RELEASE_STATS.each_ref().map(|n|n.load(Ordering::Relaxed)));
    out
}
#[cfg(test)]
#[test]
fn logical_backing_tokens_never_overlap_native_handles() {
    assert!(!managed(4));assert!(!managed(usize::MAX));
    assert!(managed(TAG|1));assert_ne!(TAG|1,TAG|2);
}

#[cfg(test)]
#[test]
fn source_hints_require_complete_pages() {
    let ranges=merge_targets(vec![(0x10000,0x18000),(0x18000,0x30000),(0x40004,0x50000)]);
    assert!(target_page(&ranges,0x10000));
    assert!(target_page(&ranges,0x20000));
    assert!(!target_page(&ranges,0x30000));
    assert!(!target_page(&ranges,0x40000));
    assert!(!target_page(&ranges,0x10001));
}
