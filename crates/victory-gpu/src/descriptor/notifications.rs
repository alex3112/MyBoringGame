//! Compares explicit RHI publications with the records seen by write-watch.
//! The existing heap synchronization remains the writer of host descriptors.

use std::sync::atomic::{AtomicU64, Ordering};

/// A sparse set of slots. Writers finish the record before publishing its bit.
/// The summary lets a reader skip untouched words of a large bindless heap.
pub(super) struct Slots {
    words: Box<[AtomicU64]>,
    summary: Box<[AtomicU64]>,
}

impl Slots {
    fn new(count: u32) -> Self {
        let words = (count as usize).div_ceil(64);
        Self {
            words: (0..words).map(|_| AtomicU64::new(0)).collect(),
            summary: (0..words.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    pub(super) fn publish(&self, slots: std::ops::Range<u32>) {
        let first = slots.start as usize;
        let end = slots.end as usize;
        if first >= end {
            return;
        }
        for word in first / 64..=(end - 1) / 64 {
            let base = word * 64;
            let mask = (u64::MAX << first.saturating_sub(base))
                & (u64::MAX >> (64 - (end - base).min(64)));
            self.words[word].fetch_or(mask, Ordering::Release);
            self.summary[word / 64].fetch_or(1 << (word % 64), Ordering::Release);
        }
    }

    fn take(&self) -> Vec<u32> {
        let mut slots = Vec::new();
        for (i, summary) in self.summary.iter().enumerate() {
            let mut words = summary.swap(0, Ordering::AcqRel);
            while words != 0 {
                let word = i * 64 + words.trailing_zeros() as usize;
                let mut bits = self.words[word].swap(0, Ordering::AcqRel);
                while bits != 0 {
                    slots.push((word * 64 + bits.trailing_zeros() as usize) as u32);
                    bits &= bits - 1;
                }
                words &= words - 1;
            }
        }
        slots
    }
}

#[derive(Clone, Copy)]
enum Writer {
    Rhi,
    Device,
}

#[derive(Default)]
pub(super) struct Round {
    publications: Vec<(u32, Option<Writer>)>,
    unseen: Vec<u32>,
}

#[derive(Default)]
pub(super) struct Comparison {
    pub(super) rhi: u64,
    pub(super) device: u64,
    pub(super) missed: Vec<u32>,
    pub(super) pending: usize,
    pub(super) previous_pending: usize,
    pub(super) rhi_slots: usize,
    pub(super) device_slots: usize,
}

fn take_writer(publications: &mut [(u32, Option<Writer>)], slot: u32) -> Option<Writer> {
    let i = publications
        .binary_search_by_key(&slot, |&(index, _)| index)
        .ok()?;
    publications[i].1.take()
}

pub(super) struct Check {
    pub(super) rhi: Slots,
    pub(super) device: Slots,
    #[cfg(windows)]
    pub(super) ring_start: std::sync::OnceLock<u32>,
    // One round per heap at a time. Publishers only touch the bitmaps.
    pub(super) round: std::sync::Mutex<Round>,
}

impl Check {
    pub(super) fn new(count: u32) -> Self {
        Self {
            rhi: Slots::new(count),
            device: Slots::new(count),
            #[cfg(windows)]
            ring_start: Default::default(),
            round: Default::default(),
        }
    }

    pub(super) fn compare(
        &self,
        round: &mut Round,
        mut changed: Vec<u32>,
        limit: u32,
    ) -> Comparison {
        changed.sort_unstable();
        changed.dedup();
        let rhi = self.rhi.take();
        let device = self.device.take();
        let mut result = Comparison {
            rhi_slots: rhi.len(),
            device_slots: device.len(),
            ..Comparison::default()
        };
        let mut current: Vec<_> = device
            .iter()
            .filter(|&&slot| slot < limit && rhi.binary_search(&slot).is_err())
            .map(|&slot| (slot, Some(Writer::Device)))
            .chain(
                rhi.iter()
                    .copied()
                    .filter(|&slot| slot < limit)
                    .map(|slot| (slot, Some(Writer::Rhi))),
            )
            .collect();
        current.sort_unstable_by_key(|&(slot, _)| slot);

        let previous = std::mem::take(&mut round.unseen);
        result.previous_pending = previous.len();
        for slot in previous {
            if slot >= limit {
                continue;
            }
            match take_writer(&mut current, slot) {
                Some(Writer::Rhi) => result.rhi += 1,
                Some(Writer::Device) => result.device += 1,
                None => result.missed.push(slot),
            }
        }
        // A write can fall after the watch takes its pages or be seen just
        // before its wrapper returns. Each observation gets one adjacent
        // round of tolerance. A publication is consumed at most once.
        for slot in changed {
            match take_writer(&mut round.publications, slot)
                .or_else(|| take_writer(&mut current, slot))
            {
                Some(Writer::Rhi) => result.rhi += 1,
                Some(Writer::Device) => result.device += 1,
                None => round.unseen.push(slot),
            }
        }
        current.retain(|&(_, writer)| writer.is_some());
        round.publications = current;
        result.pending = round.unseen.len();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A publication crossing summary words must not spill onto an adjacent slot.
    #[test]
    fn publishes_exact_slots_across_words() {
        let slots = Slots::new(4200);
        slots.publish(4094..4161);
        slots.publish(0..0);
        assert_eq!(slots.take(), (4094..4161).collect::<Vec<_>>());
        assert!(slots.take().is_empty());
    }

    #[test]
    fn taking_words_concurrently_preserves_new_slots() {
        let slots = Slots::new(8192);
        let mut seen = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4)
                .map(|lane| {
                    let slots = &slots;
                    scope.spawn(move || {
                        for slot in (lane..8192).step_by(4) {
                            slots.publish(slot..slot + 1);
                        }
                    })
                })
                .collect();
            let mut seen = Vec::new();
            while writers.iter().any(|thread| !thread.is_finished()) {
                seen.extend(slots.take());
                std::thread::yield_now();
            }
            for writer in writers {
                writer.join().unwrap();
            }
            seen.extend(slots.take());
            seen
        });
        seen.sort_unstable();
        assert_eq!(seen, (0..8192).collect::<Vec<_>>());
    }

    #[test]
    fn reports_late_notifications_and_does_not_reuse_them() {
        let check = Check::new(128);
        let mut round = check.round.lock().unwrap();
        check.rhi.publish(4..5);
        check.device.publish(6..7);
        check.rhi.publish(127..128);
        let first = check.compare(&mut round, vec![4, 6, 9, 9], 100);
        assert_eq!((first.rhi, first.device, first.pending), (1, 1, 1));
        assert_eq!((first.rhi_slots, first.device_slots), (2, 1));
        check.rhi.publish(9..10);
        let second = check.compare(&mut round, vec![4, 9], 100);
        assert_eq!(
            (second.previous_pending, second.rhi, second.pending),
            (1, 1, 2)
        );
        assert_eq!(check.compare(&mut round, vec![], 100).missed, [4, 9]);
    }

    #[test]
    fn a_publication_waits_at_most_one_round_for_the_watch() {
        let check = Check::new(64);
        let mut round = check.round.lock().unwrap();
        check.rhi.publish(0..2);
        check.compare(&mut round, vec![], 64);
        assert_eq!(check.compare(&mut round, vec![0], 64).rhi, 1);
        assert_eq!(check.compare(&mut round, vec![1], 64).pending, 1);
        assert_eq!(check.compare(&mut round, vec![], 64).missed, [1]);
    }
}
