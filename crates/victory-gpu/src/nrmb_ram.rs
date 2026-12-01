//! NRMB release-on-send RAM backing pilot.
//!
//! The section identity exported to XMem and the physical registry is a
//! monotonic logical token, NOT a Windows HANDLE. Only independently owned
//! 64 KiB sections are admitted. The registry holds the current OS handle
//! or None while the GPU home is authoritative. Actual OS handle users
//! hold either the mapping lease or a demand physical CPU access lease.
//! No shared/imported GPU heap may be opened from these sections.
use std::collections::BTreeMap;
use std::sync::{Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering};
use windows_sys::Win32::Foundation::{CloseHandle,INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory as mem;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const PAGE:usize=64<<10;
const TAG:usize=1usize<<(usize::BITS-1);
static NEXT:AtomicU64=AtomicU64::new(1);
// Nonzero handle is the current independently owned section.
static BACKINGS:Mutex<BTreeMap<usize,usize>>=Mutex::new(BTreeMap::new());
// registered, released, restored, live released, refusals, destroyed.
static STATS:[AtomicU64;6]=[const{AtomicU64::new(0)};6];
fn budget_pages()->usize {
    static N:OnceLock<usize>=OnceLock::new();
    *N.get_or_init(||{
        if !crate::vum::demand::nrmb_on() ||
            std::env::var_os("VICTORY_NRMB_RELEASE_ON_SEND").is_none_or(|v|v!="1") {return 0;}
        std::env::var("VICTORY_NRMB_RELEASE_MIB").ok().and_then(|v|v.parse::<usize>().ok())
            .unwrap_or(16).min(64)*16
    })
}
// Prove the exact host VM operations on disposable memory before
// admitting any title page. In particular a read-only mapped view
// MUST be reopenable by the normal VirtualProtect write-watch path.
// Some host configurations do not permit that transition.
static PROBE:OnceLock<bool>=OnceLock::new();
fn support()->bool {
    *PROBE.get_or_init(||{
        let ok=probe_roundtrip();
        tracing::info!(supported=ok,"NRMB release-on-send placeholder/protection probe");
        ok
    })
}
pub(crate) fn enabled()->bool {budget_pages()!=0 && support()}
pub fn available()->bool {
    enabled() && BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).len()<budget_pages()
}
fn probe_roundtrip()->bool {
    // All allocations are private to the probe; never touch guest memory.
    unsafe {
        let process=GetCurrentProcess();
        let base=mem::VirtualAlloc2(process,std::ptr::null(),PAGE,
            mem::MEM_RESERVE|mem::MEM_RESERVE_PLACEHOLDER,mem::PAGE_NOACCESS,std::ptr::null_mut(),0);
        if base.is_null(){return false;}
        let mut mapped=false;
        let mut handle=std::ptr::null_mut();
        let ok=(||{
            for pass in 0..2 {
                handle=mem::CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),
                    mem::PAGE_READWRITE|mem::SEC_RESERVE,0,PAGE as u32,std::ptr::null());
                if handle.is_null(){return false;}
                let hidden=mem::MapViewOfFile(handle,mem::FILE_MAP_WRITE,0,0,PAGE);
                if hidden.Value.is_null(){return false;}
                let committed=!mem::VirtualAlloc(hidden.Value.cast(),PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE).is_null();
                if committed {hidden.Value.cast::<u8>().write_bytes(0x5a+pass,PAGE);}
                let hidden_gone=mem::UnmapViewOfFile(hidden)!=0;
                if !committed || !hidden_gone {return false;}
                let view=mem::MapViewOfFile3(handle,process,base.cast(),0,PAGE,
                    mem::MEM_REPLACE_PLACEHOLDER,if pass==0 {mem::PAGE_READWRITE} else {mem::PAGE_READONLY},
                    std::ptr::null_mut(),0);
                if view.Value!=base {return false;}
                mapped=true;
                if base.cast::<u8>().read()!=0x5a+pass {return false;}
                let mut old=0;
                if pass==0 {
                    if mem::VirtualProtect(base.cast(),PAGE,mem::PAGE_NOACCESS,&mut old)==0 {return false;}
                } else {
                    if mem::VirtualProtect(base.cast(),PAGE,mem::PAGE_READWRITE,&mut old)==0 {return false;}
                    base.cast::<u8>().write(0x33);
                    if base.cast::<u8>().read()!=0x33 {return false;}
                }
                if mem::UnmapViewOfFile2(process,view,mem::MEM_PRESERVE_PLACEHOLDER)==0{return false;}
                mapped=false;
                if CloseHandle(handle)==0{return false;}
                handle=std::ptr::null_mut();
            }
            true
        })();
        if mapped {
            let _=mem::UnmapViewOfFile2(process,mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:base},mem::MEM_PRESERVE_PLACEHOLDER);
        }
        if !handle.is_null(){let _=CloseHandle(handle);}
        let _=mem::VirtualFree(base,0,mem::MEM_RELEASE);
        ok
    }
}
/// Transfer ownership of a real, independent SEC_RESERVE handle to a
/// logical token. On refusal the caller still owns the original handle.
pub fn register(handle:usize)->Option<usize> {
    if handle==0 || !enabled() {return None;}
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    if map.len()>=budget_pages() {return None;}
    let serial=usize::try_from(NEXT.fetch_add(1,Ordering::Relaxed)).ok()?;
    if serial>=TAG {return None;}
    let token=TAG|serial;
    map.insert(token,handle);
    STATS[0].fetch_add(1,Ordering::Relaxed);
    Some(token)
}
pub(crate) fn managed(token:usize)->bool {token&TAG!=0 && token!=usize::MAX}
/// A normal section still uses its real handle. A managed token may be
/// queried only under the mapping/CPU lease (or the demand STATE lock).
pub fn handle(token:usize)->Option<usize> {
    if !managed(token) {return Some(token);}
    BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).get(&token).copied().filter(|&h|h!=0)
}
pub fn destroy(token:usize) {
    let Some(h)=BACKINGS.lock().unwrap_or_else(|e|e.into_inner()).remove(&token) else {
        crate::host::fail(format_args!("NRMB backing identity destroyed twice"));
    };
    // XMem cannot lose the last Section while a registered view holds it.
    // section_gone resolves resident contents before reaching this point.
    if h==0 || unsafe{CloseHandle(h as _)}==0 {
        crate::host::fail(format_args!("NRMB backing destroyed while released or close failed"));
    }
    STATS[5].fetch_add(1,Ordering::Relaxed);
}
/// Called with the exclusive host mapping lease, demand STATE lock, and
/// an exact one-page view proof. Both mappings refer only to this page.
/// Never change the logical mapping census or its generation.
pub(crate) fn release(token:usize,guest:usize,hidden:usize)->bool {
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    let Some(h)=map.get_mut(&token) else {return false;};
    if *h==0 || guest==hidden || hidden==0 {return false;}
    let view=mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:guest as *mut _};
    if unsafe{mem::UnmapViewOfFile2(GetCurrentProcess(),view,mem::MEM_PRESERVE_PLACEHOLDER)}==0 {
        STATS[4].fetch_add(1,Ordering::Relaxed);
        return false;
    }
    // Past this point a failure is fatal, not an ordinary refusal.
    // The guest placeholder is already inaccessible and the demand
    // handler must never access the former hidden pointer again.
    if unsafe{mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS{Value:hidden as *mut _})}==0
        || unsafe{CloseHandle(*h as _)}==0 {
        crate::host::fail(format_args!("NRMB Release on Send could not destroy RAM section"));
    }
    *h=0;
    crate::memory_audit::TITLE_SECTION_COMMIT.remove(PAGE as u64);
    STATS[1].fetch_add(1,Ordering::Relaxed);
    STATS[3].fetch_add(1,Ordering::Relaxed);
    true
}
/// Recreate the section at the SAME logical token. Fill the new hidden
/// view and the historical staging page before publishing the read-only
/// guest view. Called under demand STATE; concurrent faults and explicit
/// CPU access wait for publication. The guest address is a placeholder.
pub(crate) fn restore(token:usize,guest:usize,mirror:usize,src:*const u8) {
    let mut map=BACKINGS.lock().unwrap_or_else(|e|e.into_inner());
    let Some(h)=map.get_mut(&token) else {
        crate::host::fail(format_args!("NRMB restore unknown backing identity"));
    };
    if *h!=0 {crate::host::fail(format_args!("NRMB restore of live backing"));}
    unsafe {
        // SEC_RESERVE is important: this is not an importable GPU pool.
        let new=mem::CreateFileMappingW(INVALID_HANDLE_VALUE,std::ptr::null(),
            mem::PAGE_READWRITE|mem::SEC_RESERVE,0,PAGE as u32,std::ptr::null());
        if new.is_null() {crate::host::fail(format_args!("NRMB restore section allocation failed"));}
        let hidden=mem::MapViewOfFile(new,mem::FILE_MAP_WRITE,0,0,PAGE);
        if hidden.Value.is_null() || mem::VirtualAlloc(hidden.Value.cast(),PAGE,mem::MEM_COMMIT,mem::PAGE_READWRITE).is_null() {
            crate::host::fail(format_args!("NRMB restore hidden commit failed"));
        }
        std::ptr::copy_nonoverlapping(src,hidden.Value.cast::<u8>(),PAGE);
        std::ptr::copy_nonoverlapping(src,mirror as *mut u8,PAGE);
        if mem::UnmapViewOfFile(hidden)==0 {
            crate::host::fail(format_args!("NRMB restore hidden unmap failed"));
        }
        // The data are complete before the first CPU instruction can see
        // the restored view. The ordinary write-watch guard stays armed.
        let shown=mem::MapViewOfFile3(new,GetCurrentProcess(),guest as *const _,
            0,PAGE,mem::MEM_REPLACE_PLACEHOLDER,mem::PAGE_READONLY,std::ptr::null_mut(),0);
        if shown.Value as usize!=guest {
            crate::host::fail(format_args!("NRMB restore guest placeholder failed"));
        }
        *h=new as usize;
    }
    crate::memory_audit::TITLE_SECTION_COMMIT.add(PAGE as u64);
    STATS[2].fetch_add(1,Ordering::Relaxed);
    STATS[3].fetch_sub(1,Ordering::Relaxed);
}
pub(crate) const COLUMNS:&[&str]=&[
    "nrmb_ram_backings_registered_cumulative","nrmb_ram_pages_released_cumulative",
    "nrmb_ram_pages_restored_cumulative","nrmb_ram_pages_released",
    "nrmb_ram_release_os_refusals_cumulative","nrmb_ram_backings_destroyed_cumulative",
    "nrmb_ram_bytes_released","nrmb_ram_release_probe",
];
pub(crate) fn audit()->[u64;8] {
    let mut out=[0;8];
    out[..6].copy_from_slice(&STATS.each_ref().map(|n|n.load(Ordering::Relaxed)));
    out[6]=out[3]*PAGE as u64;
    // 0 not tested, 1 supported, 2 refused.
    out[7]=PROBE.get().map_or(0,|&ok|if ok {1}else{2});
    out
}
#[cfg(test)]
#[test]
fn logical_backing_tokens_never_overlap_native_handles() {
    assert!(!managed(4));assert!(!managed(usize::MAX));
    assert!(managed(TAG|1));assert_ne!(TAG|1,TAG|2);
}
