//! Sparse paged atomic publication. Readers need no global lock.
use arc_swap::ArcSwapOption;
use std::sync::{Arc,OnceLock};
const LEAF:usize=256;
const BRANCH:usize=1024;
type Page<T>=Box<[ArcSwapOption<T>]>;
type Branch<T>=Box<[OnceLock<Page<T>>]>;
pub(crate) struct SlotIndex<T>{
    directory:Box<[OnceLock<Branch<T>>]>,
    count:u64,
}
impl<T> SlotIndex<T>{
    pub(crate) fn new(count:u64)->Self{
        assert!(count<=u64::from(u32::MAX)+1);
        let roots=count.div_ceil((LEAF*BRANCH) as u64) as usize;
        Self{directory:(0..roots).map(|_|OnceLock::new()).collect(),count}
    }
    fn page(&self,index:u32,create:bool)->Option<&Page<T>>{
        if u64::from(index)>=self.count{return None;}
        let leaf=index as usize/LEAF;
        let root=&self.directory[leaf/BRANCH];
        let branch=if create{root.get_or_init(||(0..BRANCH).map(|_|OnceLock::new()).collect())}
            else{root.get()?};
        let entry=&branch[leaf%BRANCH];
        Some(if create{entry.get_or_init(||(0..LEAF).map(|_|ArcSwapOption::empty()).collect())}
            else{entry.get()?})
    }
    fn cell(&self,index:u32,create:bool)->Option<&ArcSwapOption<T>>{
        self.page(index,create)?.get(index as usize%LEAF)
    }
    pub(crate) fn get(&self,index:u32)->Option<Arc<T>>{self.cell(index,false)?.load_full()}
    pub(crate) fn with<R>(&self,index:u32,f:impl FnOnce(&T)->R)->Option<R>{
        let guard=self.cell(index,false)?.load();
        guard.as_deref().map(f)
    }
    pub(crate) fn put(&self,index:u32,value:Arc<T>){
        if let Some(cell)=self.cell(index,true){cell.store(Some(value));}
    }
    // Same-slot writers are serialized by the owning record/heap.
    pub(crate) fn clear(&self,index:u32){
        if let Some(cell)=self.cell(index,false){if cell.load().is_some(){cell.store(None);}}
    }
    pub(crate) fn clear_range(&self,first:u32,n:u32){
        let end=(u64::from(first)+u64::from(n)).min(self.count);
        let mut i=u64::from(first);
        while i<end{
            let next=((i/LEAF as u64+1)*LEAF as u64).min(end);
            if let Some(page)=self.page(i as u32,false){
                for at in i..next{
                    let cell=&page[at as usize%LEAF];
                    if cell.load().is_some(){cell.store(None);}
                }
            }
            i=next;
        }
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn sparse_and_exact_bounds(){
        let index=SlotIndex::<u64>::new(u64::from(u32::MAX)+1);
        assert!(index.get(u32::MAX).is_none());
        assert!(index.directory.iter().all(|p|p.get().is_none()));
        index.put(u32::MAX,Arc::new(41));
        index.put(257,Arc::new(19));
        assert_eq!(index.with(257,|v|*v),Some(19));
        let old=index.get(257).unwrap();
        index.put(257,Arc::new(20));
        assert_eq!(*old,19);
        assert_eq!(*index.get(257).unwrap(),20);
        index.clear_range(256,256);
        assert!(index.get(257).is_none());
        assert_eq!(*index.get(u32::MAX).unwrap(),41);
        index.clear_range(u32::MAX,1);
        assert!(index.get(u32::MAX).is_none());
    }
    #[test]
    fn concurrent_replacement_preserves_snapshot(){
        let slots=Arc::new(SlotIndex::new(4096));
        slots.put(3,Arc::new((1u64,!1u64)));
        let reader=slots.clone();
        let thread=std::thread::spawn(move||{
            for _ in 0..20000{
                if let Some(v)=reader.get(3){assert_eq!(v.0,!v.1);}
            }
        });
        for i in 2u64..20000{
            slots.put(3,Arc::new((i,!i)));
            if i%7==0{slots.clear(3);}
        }
        thread.join().unwrap();
    }
}
