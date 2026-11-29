//! Bounded, best-effort GPU crash history, shared by loader and GPU.
//! Never wait on a GPU/queue lock in the crash reporter. Separate rings
//! prevent frequent range events from evicting submission/fence history.
use std::collections::VecDeque;
use std::sync::{Mutex,OnceLock};
use std::sync::atomic::{AtomicU64,Ordering::Relaxed};

pub const SUBMIT:usize=0;
pub const FENCE:usize=1;
pub const RANGE:usize=2;
pub const ALIAS:usize=3;
pub const CONFLICT:usize=4;
const CAP:[usize;5]=[1024,1024,2048,512,512];
#[derive(Clone)]
struct Event {
    seq:u64, frame:u64, kind:&'static str, values:[u64;6], note:Option<String>,
}
static RINGS:[Mutex<VecDeque<Event>>;5]=[const{Mutex::new(VecDeque::new())};5];
static SEQ:AtomicU64=AtomicU64::new(0);
static DROPPED:[AtomicU64;5]=[const{AtomicU64::new(0)};5];

pub fn enabled()->bool {
    static ON:OnceLock<bool>=OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_GPU_CRASH_TRACE") {
        Some(v)=>v=="1",
        None=>std::env::var_os("VICTORY_VUM_PHYSICAL_ALIAS").is_some_and(|v|v=="1"),
    })
}
pub fn push(channel:usize,frame:u64,kind:&'static str,values:[u64;6]) {
    push_note(channel,frame,kind,values,None);
}
pub fn push_note(channel:usize,frame:u64,kind:&'static str,values:[u64;6],note:Option<String>) {
    if !enabled() { return; }
    let Some(ring)=RINGS.get(channel) else {return;};
    let Ok(mut ring)=ring.try_lock() else {
        DROPPED[channel].fetch_add(1,Relaxed);
        return;
    };
    if ring.len()>=CAP[channel] { ring.pop_front(); }
    let note=note.map(|s|s.chars().take(240).collect());
    ring.push_back(Event{seq:SEQ.fetch_add(1,Relaxed),frame,kind,values,note});
}

/// Called at the crash, without obtaining any GPU or game locks. If a
/// recorder is interrupted while holding its ring, omit just that ring.
pub fn snapshot()->String {
    use std::fmt::Write;
    let mut out=String::from("GPU crash history: all event values hexadecimal; ranges half-open\n");
    let mut events=Vec::new();
    for (i,ring) in RINGS.iter().enumerate() {
        let dropped=DROPPED[i].load(Relaxed);
        if let Ok(ring)=ring.try_lock() {
            let _=writeln!(out,"ring {i}: {} retained, {dropped} contention drops",ring.len());
            events.extend(ring.iter().cloned());
        } else {
            let _=writeln!(out,"ring {i}: busy at crash, {dropped} contention drops");
        }
    }
    events.sort_unstable_by_key(|e|e.seq);
    for e in events {
        let _=writeln!(out,"{:08} frame {:6} {} {:x?} {}",e.seq,e.frame,e.kind,e.values,e.note.as_deref().unwrap_or(""));
    }
    out
}
