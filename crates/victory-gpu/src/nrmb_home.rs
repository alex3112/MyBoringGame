//! NRMB canonical physical homes, independent of guest virtual aliases.
//!
//! First consumer: the native shared-RAM RAGE ring. The XMem/inplace
//! mapping supplies a generation-stable section identity and byte offset.
//! The table owns the native allocation reference; resolving a different
//! guest alias of the same physical interval returns that same reference.
//! No RAM mirror, dirty journal or copy is created by this table.
//!
//! GPU-local ownership transitions and additional RAGE memory classes
//! belong to later phases. The backing type is currently the existing
//! D3D12 wrapper so all mapping tickets and in-flight lifetimes stay intact.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryClass {
    SharedRam,
}

struct Home<B> {
    section: usize,
    end: u64,
    backing_offset: u64,
    class: MemoryClass,
    backing: Arc<B>,
}

pub(crate) struct HomeTable<B> {
    // (section generation, first physical byte) -> authoritative home.
    homes: BTreeMap<(u64, u64), Home<B>>,
}

impl<B> HomeTable<B> {
    pub(crate) const fn new() -> Self {
        Self { homes: BTreeMap::new() }
    }

    /// Reject overlapping homes; no implicit replacement of live storage.
    /// The caller verifies the physical mapping and backing extent first.
    pub(crate) fn install(&mut self, generation: u64, section: usize,
        offset: u64, len: u64, backing_offset: u64, class: MemoryClass,
        backing: Arc<B>) -> bool
    {
        let Some(end) = offset.checked_add(len) else { return false; };
        if len == 0 || backing_offset.checked_add(len).is_none() {
            return false;
        }
        if self.homes.range((generation, 0)..=(generation, u64::MAX))
            .any(|(&(_, start), home)| home.section != section
                || (start < end && offset < home.end))
        {
            return false;
        }
        self.homes.insert((generation, offset), Home {
            section, end, backing_offset, class, backing,
        });
        true
    }

    /// Resolve a complete physical interval, never by guest address alone.
    /// A request spanning two homes, a hole or a retired generation fails.
    pub(crate) fn resolve(&self, generation: u64, section: usize,
        offset: u64, len: u64, class: MemoryClass) -> Option<(Arc<B>, u64)>
    {
        if len == 0 { return None; }
        let end = offset.checked_add(len)?;
        let (&(_, start), home) = self.homes
            .range((generation, 0)..=(generation, offset)).next_back()?;
        if home.section != section || home.class != class || end > home.end {
            return None;
        }
        let bias = home.backing_offset.checked_add(offset - start)?;
        Some((home.backing.clone(), bias))
    }

    /// Return the owners so the caller can retire them behind GPU fences.
    pub(crate) fn remove_generation(&mut self, generation: u64) -> Vec<Arc<B>> {
        let keys: Vec<_> = self.homes.range((generation, 0)..=(generation, u64::MAX))
            .map(|(&key, _)| key).collect();
        keys.into_iter().filter_map(|key| self.homes.remove(&key))
            .map(|home| home.backing).collect()
    }
}

pub(crate) static TABLE: Mutex<HomeTable<crate::vum::Backing>> =
    Mutex::new(HomeTable::new());

#[cfg(test)]
mod tests {
    use super::*;
    const CLASS: MemoryClass = MemoryClass::SharedRam;

    #[test]
    fn aliases_resolve_one_backing_with_exact_offsets() {
        let mut table = HomeTable::new();
        let backing = Arc::new(7);
        assert!(table.install(1, 4, 64, 128, 64, CLASS, backing.clone()));
        let (a, offset_a) = table.resolve(1, 4, 80, 16, CLASS).unwrap();
        let (b, offset_b) = table.resolve(1, 4, 96, 16, CLASS).unwrap();
        assert!(Arc::ptr_eq(&a, &backing) && Arc::ptr_eq(&a, &b));
        assert_eq!((offset_a, offset_b), (80, 96));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.resolve(1, 4, 191, 2, CLASS).is_none());
        assert!(table.resolve(1, 5, 80, 1, CLASS).is_none());
        assert!(table.resolve(2, 4, 80, 1, CLASS).is_none());
        assert!(table.resolve(1, 4, u64::MAX, 2, CLASS).is_none());
    }

    #[test]
    fn overlapping_homes_are_refused_and_generations_retire_independently() {
        let mut table = HomeTable::new();
        let backing = Arc::new(1);
        assert!(table.install(1, 4, 0, 64, 0, CLASS, backing.clone()));
        assert!(!table.install(1, 4, 32, 64, 32, CLASS, Arc::new(2)));
        assert!(!table.install(1, 5, 64, 64, 64, CLASS, Arc::new(2)));
        assert!(table.install(1, 4, 64, 64, 0, CLASS, Arc::new(3)));
        assert!(table.resolve(1, 4, 63, 2, CLASS).is_none());
        assert!(table.install(2, 4, 0, 64, 0, CLASS, Arc::new(4)));
        assert_eq!(table.remove_generation(1).len(), 2);
        assert!(table.resolve(1, 4, 0, 1, CLASS).is_none());
        assert_eq!(*table.resolve(2, 4, 0, 1, CLASS).unwrap().0, 4);
    }
}
