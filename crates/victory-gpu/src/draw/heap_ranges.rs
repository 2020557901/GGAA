//! Cached descriptor ranges grouped by the residue used by the rotating heap sweep.
type Slot<T> = Option<(T, u64, u64)>;

pub(super) enum HeapRanges<T, const PARTS: usize> {
    Flat(Vec<Slot<T>>),
    Partitioned(Box<[Vec<Slot<T>>; PARTS]>),
}

impl<T, const PARTS: usize> HeapRanges<T, PARTS> {
    pub(super) fn new(partitioned: bool) -> Self {
        const { assert!(PARTS.is_power_of_two()) };
        if partitioned {
            Self::Partitioned(Box::new(std::array::from_fn(|_| Vec::new())))
        } else {
            Self::Flat(Vec::new())
        }
    }

    pub(super) fn clear(&mut self) {
        match self {
            Self::Flat(slots) => slots.clear(),
            Self::Partitioned(parts) => parts.iter_mut().for_each(Vec::clear),
        }
    }

    pub(super) fn replace(&mut self, slot: u32, range: Slot<T>) -> Slot<T> {
        let slot = slot as usize;
        let (slots, index) = match self {
            Self::Flat(slots) => (slots, slot),
            Self::Partitioned(parts) => (&mut parts[slot % PARTS], slot / PARTS),
        };
        if index >= slots.len() {
            range.as_ref()?;
            slots.resize_with(index + 1, || None);
        }
        std::mem::replace(&mut slots[index], range)
    }

    pub(super) fn forget_part(&mut self, part: usize) {
        match self {
            Self::Flat(slots) => slots.iter_mut().skip(part).step_by(PARTS).for_each(|v| *v = None),
            Self::Partitioned(parts) => parts[part].clear(),
        }
    }

    pub(super) fn part_ranges(&self, part: usize) -> impl Iterator<Item = &(T, u64, u64)> {
        let (slots, skip, step) = match self {
            Self::Flat(slots) => (slots, part, PARTS),
            Self::Partitioned(parts) => (&parts[part], 0, 1),
        };
        slots.iter().skip(skip).step_by(step).flatten()
    }

    #[cfg(test)]
    pub(super) fn get(&self, slot: u32) -> Option<&(T, u64, u64)> {
        let slot = slot as usize;
        match self {
            Self::Flat(slots) => slots.get(slot)?.as_ref(),
            Self::Partitioned(parts) => parts[slot % PARTS].get(slot / PARTS)?.as_ref(),
        }
    }

    #[cfg(test)]
    pub(super) fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        (0..PARTS).flat_map(|p| self.part_ranges(p))
    }
}

#[cfg(test)]
mod tests {
    use super::HeapRanges;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    type Ranges<T> = HeapRanges<T, 16>;

    #[test]
    fn mixed_updates_match_a_flat_reference_in_every_partition() {
        let mut old = Ranges::new(false);
        let mut new = Ranges::new(true);
        let mut state = 42u32;
        for pass in 0..128 {
            for _ in 0..161 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let slot = if state % 11 == 0 { 224_000 + state % 100 } else { (state >> 12) % 4099 };
                let range = (state % 5 != 0).then_some((state % 37, u64::from(slot), u64::from(slot) + 64));
                assert_eq!(old.replace(slot, range), new.replace(slot, range));
            }
            for p in 0..16 {
                assert!(old.part_ranges(p).eq(new.part_ranges(p)));
            }
            let p = pass % 16;
            old.forget_part(p);
            new.forget_part(p);
            assert_eq!(new.part_ranges(p).count(), 0);
            if pass % 31 == 0 {
                old.clear();
                new.clear();
            }
        }
    }

    #[test]
    fn sweeping_and_replacement_release_the_right_resource_references() {
        for mode in [false, true] {
            let a = Arc::new(17u64);
            let b = Arc::new(37u64);
            let mut r = Ranges::new(mode);
            let _ = r.replace(0, Some((a.clone(), 1, 2)));
            let _ = r.replace(16, Some((a.clone(), 3, 4)));
            let _ = r.replace(1, Some((a.clone(), 5, 6)));
            drop(r.replace(16, Some((b.clone(), 7, 8))));
            assert_eq!(Arc::strong_count(&a), 3);
            r.forget_part(0);
            assert_eq!(Arc::strong_count(&a), 2);
            assert_eq!(Arc::strong_count(&b), 1);
            assert!(r.get(16).is_none());
            assert_eq!(r.get(1).unwrap().1, 5);
            assert_eq!(r.replace(u32::MAX, None), None);
            r.clear();
            assert_eq!(Arc::strong_count(&a), 1);
        }
    }

    type Range = (Arc<i32>, u64, u64);

    trait Sweep {
        fn put(&mut self, slot: usize, value: Range);
        fn forget(&mut self, part: usize);
        fn entries(&self, part: usize) -> impl Iterator<Item = &Range>;
    }

    // Preserve the pre-experiment flat implementation as the timing reference.
    impl Sweep for Vec<Option<Range>> {
        fn put(&mut self, slot: usize, value: Range) {
            if slot >= self.len() {
                self.resize_with(slot + 1, || None);
            }
            self[slot] = Some(value);
        }
        fn forget(&mut self, part: usize) {
            self.iter_mut().skip(part).step_by(16).for_each(|v| *v = None);
        }
        fn entries(&self, part: usize) -> impl Iterator<Item = &Range> {
            self.iter().skip(part).step_by(16).flatten()
        }
    }

    impl Sweep for Ranges<Arc<i32>> {
        fn put(&mut self, slot: usize, value: Range) {
            let _ = self.replace(slot as u32, Some(value));
        }
        fn forget(&mut self, part: usize) {
            self.forget_part(part);
        }
        fn entries(&self, part: usize) -> impl Iterator<Item = &Range> {
            self.part_ranges(part)
        }
    }

    fn timed_sweep(mut ranges: impl Sweep, slots: &[Vec<usize>; 16], resources: &[Arc<i32>]) -> (f64, u64) {
        const PASSES: usize = 48;
        let fill = |ranges: &mut _, part: usize| {
            for &slot in &slots[part] {
                let id = slot % resources.len();
                let offset = slot as u64;
                Sweep::put(ranges, slot, (resources[id].clone(), offset, offset + 64));
            }
        };
        for part in 0..16 {
            fill(&mut ranges, part);
        }
        let started = Instant::now();
        let mut sum = 0u64;
        for round in 0..PASSES {
            let part = round % 16;
            ranges.forget(part);
            fill(&mut ranges, part);
            for dirty in [part, (part + 1) % 16, (part + 7) % 16, (part + 13) % 16] {
                for (resource, from, to) in ranges.entries(dirty) {
                    sum = sum.wrapping_add(**resource as u64 + from + to);
                }
            }
        }
        (started.elapsed().as_secs_f64() * 1000.0 / PASSES as f64, black_box(sum))
    }

    #[test]
    #[ignore]
    fn measure_range_table_sweep() {
        const ACTIVE: usize = 72_000;
        let resources: Vec<_> = (0..4400).map(Arc::new).collect();
        for extent in [90_000usize, 393_216] {
            // Spread active slots across the heap while keeping the round's modulo distribution.
            let mut slots: [Vec<usize>; 16] = Default::default();
            for n in 0..ACTIVE {
                let slot = n / 16 * (extent / 16) / (ACTIVE / 16) * 16 + n % 16;
                slots[n % 16].push(slot);
            }
            let mut samples = [Vec::new(), Vec::new()];
            let mut checksum = None;
            for repetition in 0..10 {
                for mode in [repetition % 2 == 0, repetition % 2 != 0] {
                    let (ms, sum) = if mode {
                        timed_sweep(Ranges::new(true), &slots, &resources)
                    } else {
                        timed_sweep(Vec::new(), &slots, &resources)
                    };
                    assert_eq!(checksum.get_or_insert(sum), &sum);
                    if repetition > 0 {
                        samples[usize::from(mode)].push(ms);
                    }
                }
            }
            for group in &mut samples { group.sort_by(f64::total_cmp); }
            println!(
                "active={ACTIVE} extent={extent} flat_median_ms={:.3} partitioned_median_ms={:.3} flat_range={:.3}..{:.3} partitioned_range={:.3}..{:.3}",
                samples[0][4], samples[1][4], samples[0][0], samples[0][8], samples[1][0], samples[1][8]
            );
        }
    }
}
