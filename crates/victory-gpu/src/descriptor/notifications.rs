//! Compares explicit RHI publications with the records seen by write-watch.
//! The existing heap synchronization remains the writer of host descriptors.

use std::collections::{BTreeMap, BTreeSet};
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
pub(super) enum Writer {
    Rhi,
    Device,
}

/// The words the host uses to identify a view, from the same snapshots the
/// legacy scan compared. The rest of the record also counts as a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub(super) slot: u32,
    pub(super) before: [u32; 3],
    pub(super) after: [u32; 3],
}

impl Change {
    pub(super) fn from_records(slot: u32, before: &[u8], after: &[u8]) -> Self {
        let words = |record: &[u8]| {
            std::array::from_fn(|i| {
                u32::from_le_bytes(record[i * 4..(i + 1) * 4].try_into().unwrap())
            })
        };
        Self {
            slot,
            before: words(before),
            after: words(after),
        }
    }
}

#[derive(Default)]
pub(super) struct Round {
    publications: Vec<(u32, Option<Writer>)>,
    unseen: Vec<Change>,
    pilot: Pilot,
}

#[derive(Default)]
pub(super) struct Comparison {
    pub(super) rhi: u64,
    pub(super) device: u64,
    pub(super) missed: Vec<Change>,
    pub(super) pending: usize,
    pub(super) previous_pending: usize,
    pub(super) rhi_slots: usize,
    pub(super) device_slots: usize,
    covered_slots: Vec<u32>,
}

pub(super) struct Publications {
    rhi: Vec<u32>,
    device: Vec<u32>,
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

    /// Take the notifications before asking write-watch for changed pages.
    /// Writes observed during the scan can still match in the next round.
    pub(super) fn take_publications(&self) -> Publications {
        Publications {
            rhi: self.rhi.take(),
            device: self.device.take(),
        }
    }

    pub(super) fn restore_publications(&self, publications: Publications) {
        for slot in publications.rhi {
            self.rhi.publish(slot..slot + 1);
        }
        for slot in publications.device {
            self.device.publish(slot..slot + 1);
        }
    }
}

impl Publications {
    pub(super) fn compare(
        self,
        round: &mut Round,
        mut changed: Vec<Change>,
        limit: u32,
    ) -> Comparison {
        changed.sort_unstable_by_key(|change| change.slot);
        changed.dedup_by_key(|change| change.slot);
        let Self { rhi, device } = self;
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
        for change in previous {
            if change.slot >= limit {
                continue;
            }
            match take_writer(&mut current, change.slot) {
                Some(Writer::Rhi) => {
                    result.rhi += 1;
                    result.covered_slots.push(change.slot);
                }
                Some(Writer::Device) => {
                    result.device += 1;
                    result.covered_slots.push(change.slot);
                }
                None => result.missed.push(change),
            }
        }
        // The watch can observe bytes before a publication is collected,
        // or report a page after its publication has been collected.
        // Let the observation match an adjacent round without reusing bits.
        for change in changed {
            match take_writer(&mut round.publications, change.slot)
                .or_else(|| take_writer(&mut current, change.slot))
            {
                Some(Writer::Rhi) => {
                    result.rhi += 1;
                    result.covered_slots.push(change.slot);
                }
                Some(Writer::Device) => {
                    result.device += 1;
                    result.covered_slots.push(change.slot);
                }
                None => round.unseen.push(change),
            }
        }
        current.retain(|&(_, writer)| writer.is_some());
        round.publications = current;
        result.pending = round.unseen.len();
        result
    }
}


 // A pilot page is a 4 KiB aligned portion of the main 32-byte view heap.
 // Never admit the mixed constant ring, an unexercised page or a page with
 // an unexplained change. The pilot is explicitly opt-in: finite validation
 // cannot prove that a new writer will never appear.
const PILOT_PAGE_BYTES: usize = 4096;
const PILOT_PAGE_SLOTS: u32 = 128;
const PILOT_MIN_ROUNDS: u32 = 8;
const PILOT_MIN_CHANGES: u32 = 128;
const PILOT_AUDIT_FRAMES: u64 = 30;

#[derive(Default)]
struct Evidence {
    rounds: u32,
    changes: u32,
}

#[derive(Default)]
struct Pilot {
    evidence: BTreeMap<u32, Evidence>,
    active: BTreeSet<u32>,
    rejected: BTreeSet<u32>,
    rescan: BTreeSet<u32>,
    // Per-page audit dates avoid forcing every qualified descriptor page
    // to be read again in the same round.
    last_audit: BTreeMap<u32,u64>,
}

#[derive(Default)]
pub(super) struct PilotPlan {
    pub(super) parts: Vec<(usize, usize)>,
    pub(super) native_pages: u64,
    pub(super) native_slots: u64,
    pub(super) audit_pages: u64,
}

impl Pilot {
    fn reject(&mut self, page: u32) {
        self.rejected.insert(page);
        self.evidence.remove(&page);
        self.last_audit.remove(&page);
        if self.active.remove(&page) {
            // Recover any bytes deliberately skipped by earlier native rounds.
            self.rescan.insert(page);
        }
    }

    fn observe(&mut self, compared: &Comparison, pending: &[Change], limit: u32) {
        for change in &compared.missed {
            self.reject(change.slot / PILOT_PAGE_SLOTS);
        }
        let pending: BTreeSet<_> = pending.iter()
            .map(|change| change.slot / PILOT_PAGE_SLOTS).collect();
        let mut counts = BTreeMap::<u32, u32>::new();
        for &slot in &compared.covered_slots {
            let page = slot / PILOT_PAGE_SLOTS;
            if (page + 1) * PILOT_PAGE_SLOTS <= limit
                && !self.active.contains(&page)
                && !self.rejected.contains(&page)
                && !pending.contains(&page)
            {
                *counts.entry(page).or_default() += 1;
            }
        }
        for (page, count) in counts {
            let evidence = self.evidence.entry(page).or_default();
            evidence.rounds = evidence.rounds.saturating_add(1);
            evidence.changes = evidence.changes.saturating_add(count);
            if evidence.rounds >= PILOT_MIN_ROUNDS && evidence.changes >= PILOT_MIN_CHANGES {
                self.active.insert(page);
                self.evidence.remove(&page);
            }
        }
    }

    fn plan(
        &mut self,
        start: usize,
        limit: u32,
        frame: u64,
        parts: Vec<(usize, usize)>,
        publications: &Publications,
        pending: &[Change],
    ) -> PilotPlan {
        if start % PILOT_PAGE_BYTES != 0 || (self.active.is_empty() && self.rescan.is_empty()) {
            return PilotPlan { parts, ..Default::default() };
        }
        let complete_pages = limit / PILOT_PAGE_SLOTS;
        let selected: BTreeSet<_> = self.active.union(&self.rescan)
            .copied().filter(|&p| p < complete_pages).collect();
        if selected.is_empty() {
            return PilotPlan { parts, ..Default::default() };
        }
        let mut plan = PilotPlan::default();
        let mut dirty = BTreeSet::new();
        // Keep the legacy ranges outside selected pages exactly as before.
        // Cut the selected pages out before appending disjoint exact ranges.
        for (from, to) in parts {
            let first = ((from - start) / PILOT_PAGE_BYTES) as u32;
            let last = ((to - 1 - start) / PILOT_PAGE_BYTES) as u32;
            let mut cursor = from;
            for &page in selected.range(first..=last) {
                let base = start + page as usize * PILOT_PAGE_BYTES;
                if cursor < base {
                    plan.parts.push((cursor, base));
                }
                cursor = cursor.max(base + PILOT_PAGE_BYTES);
                dirty.insert(page);
            }
            if cursor < to {
                plan.parts.push((cursor, to));
            }
        }
        let pending: BTreeSet<_> = pending.iter()
            .map(|change| change.slot / PILOT_PAGE_SLOTS).collect();
        let mut by_page = BTreeMap::<u32, Vec<u32>>::new();
        for &slot in publications.rhi.iter().chain(&publications.device) {
            let page = slot / PILOT_PAGE_SLOTS;
            if selected.contains(&page) {
                by_page.entry(page).or_default().push(slot);
            }
        }
        for page in selected {
            let base = start + page as usize * PILOT_PAGE_BYTES;
            let mut slots = by_page.remove(&page).unwrap_or_default();
            slots.sort_unstable();
            slots.dedup();
            // Periodic full reads are independent of write-watch: a skipped
            // write may no longer be present in its consumed journal. A
            // dirty page with no notifications is always scanned as well.
            let audit=self.last_audit.get(&page).is_none_or(|&last|frame.saturating_sub(last)>=PILOT_AUDIT_FRAMES);
            if audit || self.rescan.contains(&page) || pending.contains(&page)
                || (dirty.contains(&page) && slots.is_empty())
                || slots.len() >= (PILOT_PAGE_SLOTS as usize / 2)
            {
                // A failed read rejects the active pilot in observe_pilot.
                // Any complete read can reset the deadline for this page.
                if self.active.contains(&page) {self.last_audit.insert(page,frame);}
                plan.parts.push((base, base + PILOT_PAGE_BYTES));
                plan.audit_pages += 1;
            } else if !slots.is_empty() {
                plan.native_pages += 1;
                plan.native_slots += slots.len() as u64;
                let mut first = slots[0];
                let mut last = first + 1;
                for &slot in &slots[1..] {
                    if slot == last {
                        last += 1;
                    } else {
                        plan.parts.push((start + first as usize * 32, start + last as usize * 32));
                        first = slot;
                        last = slot + 1;
                    }
                }
                plan.parts.push((start + first as usize * 32, start + last as usize * 32));
            }
        }
        self.rescan.clear();
        plan.parts.sort_unstable();
        plan
    }
}

impl Round {
    pub(super) fn observe_pilot(&mut self, compared: &Comparison, limit: u32, failed_reads: u64) {
        if failed_reads != 0 {
            // No promotion based on incomplete reads; force a full recovery
            // of every previously selected page before returning to legacy.
            let active: Vec<_> = self.pilot.active.iter().copied().collect();
            for page in active {
                self.pilot.reject(page);
            }
            self.pilot.evidence.clear();
        } else {
            self.pilot.observe(compared, &self.unseen, limit);
        }
    }

    pub(super) fn pilot_counts(&self) -> (u64, u64) {
        (self.pilot.active.len() as u64, self.pilot.rejected.len() as u64)
    }

    pub(super) fn plan_pilot(
        &mut self,
        start: usize,
        limit: u32,
        frame: u64,
        parts: Vec<(usize, usize)>,
        publications: &Publications,
    ) -> PilotPlan {
        self.pilot.plan(start, limit, frame, parts, publications, &self.unseen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(slots: &[u32]) -> Vec<Change> {
        slots
            .iter()
            .map(|&slot| Change::from_records(slot, &[0; 16], &[1; 16]))
            .collect()
    }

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
        let first = check
            .take_publications()
            .compare(&mut round, changed(&[4, 6, 9, 9]), 100);
        assert_eq!((first.rhi, first.device, first.pending), (1, 1, 1));
        assert_eq!((first.rhi_slots, first.device_slots), (2, 1));
        check.rhi.publish(9..10);
        let second = check
            .take_publications()
            .compare(&mut round, changed(&[4, 9]), 100);
        assert_eq!(
            (second.previous_pending, second.rhi, second.pending),
            (1, 1, 2)
        );
        assert_eq!(
            check
                .take_publications()
                .compare(&mut round, vec![], 100)
                .missed,
            changed(&[4, 9])
        );
    }

    #[test]
    fn a_publication_waits_at_most_one_round_for_the_watch() {
        let check = Check::new(64);
        let mut round = check.round.lock().unwrap();
        check.rhi.publish(0..2);
        check.take_publications().compare(&mut round, vec![], 64);
        let first = check
            .take_publications()
            .compare(&mut round, changed(&[0]), 64);
        assert_eq!(first.rhi, 1);
        let second = check
            .take_publications()
            .compare(&mut round, changed(&[1]), 64);
        assert_eq!(second.pending, 1);
        let third = check.take_publications().compare(&mut round, vec![], 64);
        assert_eq!(third.missed, changed(&[1]));
    }

    #[test]
    fn reports_the_original_change_even_when_the_slot_was_reused() {
        let check = Check::new(64);
        let mut round = check.round.lock().unwrap();
        let original = Change::from_records(22, &[1; 32], &[2; 32]);
        let reused = Change::from_records(22, &[2; 32], &[3; 32]);
        let first = check
            .take_publications()
            .compare(&mut round, vec![original], 64);
        assert_eq!(first.pending, 1);
        let next = check.take_publications().compare(&mut round, vec![reused], 64);
        assert_eq!(next.missed, [original]);
        assert_eq!(next.pending, 1);
    }

    #[test]
    fn keeps_a_second_write_published_after_the_scan_reads_the_slot() {
        let check = Check::new(64);
        let mut round = check.round.lock().unwrap();
        let first = Change::from_records(22, &[0; 32], &[1; 32]);
        let second = Change::from_records(22, &[1; 32], &[2; 32]);

        check.device.publish(22..23);
        let publications = check.take_publications();
        // The scan reads the first value, then the writer stores the second.
        check.device.publish(22..23);
        let first = publications.compare(&mut round, vec![first], 64);
        assert_eq!((first.device, first.pending), (1, 0));

        let second = check
            .take_publications()
            .compare(&mut round, vec![second], 64);
        assert_eq!((second.device, second.pending), (1, 0));
        assert!(second.missed.is_empty());
    }

    #[test]
    fn restoring_after_a_watch_failure_preserves_new_publications() {
        let check = Check::new(64);
        let mut round = check.round.lock().unwrap();
        check.rhi.publish(22..23);
        let publications = check.take_publications();

        check.device.publish(34..35);
        check.restore_publications(publications);
        let retry = check
            .take_publications()
            .compare(&mut round, changed(&[22, 34]), 64);
        assert_eq!((retry.rhi, retry.device, retry.pending), (1, 1, 0));
    }

    #[test]
    fn pilot_requires_repeated_coverage_and_never_admits_a_missed_page() {
        let mut pilot = Pilot::default();
        let compared = Comparison {
            covered_slots: (0..256).collect(),
            missed: vec![Change::from_records(129, &[0; 32], &[1; 32])],
            ..Default::default()
        };
        for _ in 0..PILOT_MIN_ROUNDS - 1 {
            pilot.observe(&compared, &[], 256);
            assert!(pilot.active.is_empty());
        }
        pilot.observe(&compared, &[], 256);
        assert_eq!(pilot.active.iter().copied().collect::<Vec<_>>(), vec![0]);
        assert!(pilot.rejected.contains(&1));
    }

    #[test]
    fn pilot_replaces_only_qualified_pages_and_recovers_on_audit() {
        let mut pilot = Pilot::default();
        pilot.active.insert(1);
        let start = 0x10000;
        let full = vec![(start, start + 3 * PILOT_PAGE_BYTES)];
        let pubs = Publications { rhi: vec![129, 130, 132], device: vec![130] };
        let initial = pilot.plan(start, 256, 1, full.clone(), &pubs, &[]);
        assert_eq!(initial.native_pages, 0);
        let native = pilot.plan(start, 256, 2, full.clone(), &pubs, &[]);
        assert_eq!(native.native_pages, 1);
        assert_eq!(native.native_slots, 3);
        assert_eq!(native.parts, vec![
            (start, start + 4096),
            (start + 129 * 32, start + 131 * 32),
            (start + 132 * 32, start + 133 * 32),
            (start + 8192, start + 12288),
        ]);
        // A periodic full audit needs no dirty page from the watch.
        let audit = pilot.plan(start, 256, 31, vec![], &pubs, &[]);
        assert_eq!(audit.parts, vec![(start + 4096, start + 8192)]);
        pilot.reject(1);
        let recovery = pilot.plan(start, 256, 32, vec![], &pubs, &[]);
        assert_eq!(recovery.parts, vec![(start + 4096, start + 8192)]);
        assert!(pilot.active.is_empty());
    }

    #[test]
    fn pilot_falls_back_on_unpublished_dirty_page_and_pending_change() {
        let mut pilot = Pilot::default();
        pilot.active.insert(0);
        let start = 0x10000;
        let dirty = vec![(start, start + PILOT_PAGE_BYTES)];
        let empty = Publications { rhi: vec![], device: vec![] };
        pilot.plan(start, 128, 1, vec![], &empty, &[]);
        let fallback = pilot.plan(start, 128, 2, dirty.clone(), &empty, &[]);
        assert_eq!(fallback.parts, dirty);
        let pubs = Publications { rhi: vec![9], device: vec![] };
        let pending = [Change::from_records(10, &[0; 32], &[1; 32])];
        let fallback = pilot.plan(start, 128, 3, vec![], &pubs, &pending);
        assert_eq!(fallback.parts, dirty);
    }
}

#[cfg(test)]
#[test]
fn native_audits_follow_each_pages_qualification() {
    let mut pilot=Pilot::default();
    let start=0x10000;
    let pubs=Publications{rhi:vec![1,129],device:vec![]};
    pilot.active.insert(0);
    assert_eq!(pilot.plan(start,256,1,vec![],&pubs,&[]).audit_pages,1);
    pilot.active.insert(1);
    assert_eq!(pilot.plan(start,256,10,vec![],&pubs,&[]).audit_pages,1);
    let a=pilot.plan(start,256,31,vec![],&pubs,&[]);
    assert_eq!(a.audit_pages,1);assert_eq!(a.native_pages,1);
    let b=pilot.plan(start,256,40,vec![],&pubs,&[]);
    assert_eq!(b.audit_pages,1);assert_eq!(b.native_pages,1);
}
