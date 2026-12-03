//! Optional source-contract event sink. No placement decisions here.
use std::sync::OnceLock;
type Sink=fn(&str,usize,u64,u64,u32,u32,u32);
static SINK:OnceLock<Sink>=OnceLock::new();
pub fn install(sink:Sink){let _=SINK.set(sink);}
pub(crate) fn enabled()->bool{SINK.get().is_some()}
pub(crate) fn record(kind:&str,object:usize,address:u64,bytes:u64,heap:u32,dimension:u32,flags:u32){
    if let Some(sink)=SINK.get(){sink(kind,object,address,bytes,heap,dimension,flags);}
}
