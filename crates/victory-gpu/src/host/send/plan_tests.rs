use super::{Run, SPARE_PLANS, SendPlan, Shadow, fill_upload, with_lists};
use std::{cell::Cell, hint::black_box, time::Instant};

type Ranges = Vec<Vec<(usize, usize)>>;

struct BaselineCopy {
    runs: Vec<Run>,
    pairs: (u64, u32),
}

// Layout before the port: each resource owns its runs, then aligned pairs follow.
fn original_layout(input: &Ranges) -> (u64, Vec<BaselineCopy>) {
    let mut cursor = 0;
    let mut copies = Vec::with_capacity(input.len());
    for ranges in input {
        let mut runs = Vec::new();
        let mut words = 0;
        for &(start, end) in ranges {
            let n = end - start;
            if start % 4 == 0 && n <= 256 && n % 4 == 0 {
                words += (n / 4) as u32;
            } else {
                runs.push((start, cursor, n));
                cursor += (n as u64).next_multiple_of(16);
            }
        }
        copies.push(BaselineCopy {
            runs,
            pairs: (cursor, words),
        });
        cursor += (u64::from(words) * 8).next_multiple_of(16);
    }
    (cursor, copies)
}

fn mixed(n: usize, seed: usize) -> Vec<(usize, usize)> {
    let mut cursor = 0usize;
    (0..n)
        .map(|i| {
            let k = i + seed;
            let offset = cursor.next_multiple_of(4) + usize::from(k % 11 == 0);
            let len = [4, 16, 256, 257, 7, 24, 0, 260, 32][k % 9];
            cursor = offset + len + 2;
            (offset, offset + len)
        })
        .collect()
}

fn compare_output(input: Ranges) {
    let (size, original) = original_layout(&input);
    let mut sources: Vec<Vec<u8>> = input
        .iter()
        .enumerate()
        .map(|(i, ranges)| {
            let end = ranges.iter().map(|&(_, end)| end).max().unwrap_or(0);
            (0..end.max(1))
                .map(|j| ((j * 13 + j / 31 + 109 * i) % 251) as u8)
                .collect()
        })
        .collect();
    let dirty: Vec<_> = sources
        .iter_mut()
        .zip(&input)
        .map(|(bytes, ranges)| {
            let start = bytes.as_mut_ptr();
            (
                Shadow::unbacked(start as u64, start, bytes.len() as u64, false),
                ranges.clone(),
            )
        })
        .collect();

    // Assemble the old per-resource representation independently. Padding gets a
    // sentinel as well, so moving a run across an alignment hole is observable.
    let mut expected = vec![0xd6; size as usize];
    for ((ranges, from), copy) in input.iter().zip(&sources).zip(&original) {
        for &(start, dest, n) in &copy.runs {
            let at = dest as usize;
            expected[at..at + n].copy_from_slice(&from[start..start + n]);
        }
        let mut next = copy.pairs.0 as usize;
        for &(start, end) in ranges {
            if start % 4 != 0 || end - start > 256 || (end - start) % 4 != 0 {
                continue;
            }
            for word in (start..end).step_by(4) {
                expected[next..next + 4].copy_from_slice(&(word as u32).to_ne_bytes());
                expected[next + 4..next + 8].copy_from_slice(&from[word..word + 4]);
                next += 8;
            }
        }
        assert_eq!(next as u64, copy.pairs.0 + u64::from(copy.pairs.1) * 8);
    }
    for reuse in [false, true] {
        let mut plan = SendPlan::take(reuse);
        assert_eq!(plan.prepare(input.iter().map(Vec::as_slice)), size);
        assert_eq!(plan.copies.len(), original.len());
        let mut previous = 0;
        for (copy, old) in plan.copies.iter().zip(&original) {
            assert_eq!(copy.runs.start, previous);
            assert_eq!(plan.runs[copy.runs.clone()], old.runs);
            assert_eq!(copy.pairs, old.pairs);
            previous = copy.runs.end;
        }
        assert_eq!(previous, plan.runs.len());
        // Real production packing code. Reserve 8 extra bytes at both ends so
        // accidental writes past a logical extent also show up in the check.
        let mut words = vec![u64::from_ne_bytes([0xd6; 8]); size as usize / 8 + 2];
        let dst = words.as_mut_ptr().wrapping_add(1) as usize;
        // SAFETY: the aligned output holds the planned length and both guards,
        // separate from the CPU mirrors retained by this test.
        for parallel in [false, true] {
            words.fill(u64::from_ne_bytes([0xd6; 8]));
            unsafe { fill_upload(dst, &dirty, &plan, &mut Vec::new(), &mut Vec::new(), parallel) };
            let actual: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
            assert!(
                actual[..8]
                    .iter()
                    .chain(&actual[actual.len() - 8..])
                    .all(|&v| v == 0xd6)
            );
            assert_eq!(actual[8..8 + size as usize], expected);
        }
    }
}

#[test]
fn production_packing_is_byte_identical_for_empty_mixed_and_chunked_jobs() {
    compare_output(Vec::new());
    compare_output(vec![vec![], vec![(0, 0), (16, 16)], vec![]]);
    compare_output(vec![
        vec![(0, 4), (4, 260), (260, 520), (521, 524), (528, 533)],
        vec![],
        vec![(1, 18), (20, 28), (256, 276)],
        // More than two pair-job partitions, with mixed words and copies in both.
        mixed(2 * super::RUNS_AT_A_TIME + 23, 3),
        vec![(5, 262)],
        vec![(3, 200_001), (200_005, 200_005), (200_007, 5 << 20)],
    ]);
}

#[test]
fn two_active_submissions_own_independent_plans() {
    let first = vec![mixed(128, 0), vec![], mixed(37, 19)];
    let second = vec![vec![(1, 19)], mixed(57, 11)];
    let (len, expected) = original_layout(&first);
    let mut held = SendPlan::take(true);
    assert_eq!(held.prepare(first.iter().map(Vec::as_slice)), len);
    // Prepare and retire another submission while the first plan is in flight.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut next = SendPlan::take(true);
            let (len, _) = original_layout(&second);
            assert_eq!(next.prepare(second.iter().map(Vec::as_slice)), len);
            assert_ne!(held.copies.as_ptr(), next.copies.as_ptr());
            assert_ne!(held.runs.as_ptr(), next.runs.as_ptr());
        });
    });
    for (copy, old) in held.copies.iter().zip(expected) {
        assert_eq!(held.runs[copy.runs.clone()], old.runs);
        assert_eq!(copy.pairs, old.pairs);
    }
}

#[test]
fn temporary_lists_are_cleared_reentrant_and_bounded() {
    thread_local! {
        static TEMP: Cell<Option<(Vec<u32>, Vec<u16>)>> = const { Cell::new(None) };
    }
    let address = with_lists(&TEMP, true, 64, |a, b| {
        a.extend([1, 2, 3, 4]);
        b.push(9);
        let ptr = a.as_ptr();
        with_lists(&TEMP, true, 64, |inner, other| {
            assert!(inner.is_empty() && other.is_empty());
            inner.push(99);
            assert_ne!(inner.as_ptr(), ptr);
        });
        assert_eq!(a, &[1, 2, 3, 4]);
        ptr
    });
    with_lists(&TEMP, true, 64, |a, b| {
        assert!(a.is_empty() && b.is_empty());
        assert_eq!(a.as_ptr(), address);
        assert!(a.capacity() >= 4 && b.capacity() >= 1);
        b.reserve_exact(65);
    });
    with_lists(&TEMP, true, 64, |a, b| {
        assert!(a.is_empty() && b.is_empty());
        assert_eq!(a.as_ptr(), address);
        assert_eq!(b.capacity(), 0);
    });
    let mut huge = SendPlan::take(true);
    huge.copies.reserve_exact(4097);
    huge.runs.reserve_exact(16_385);
    drop(huge);
    let spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
    assert!(spare.len() <= 4);
    assert!(spare.iter().all(|(copies, runs)| copies.is_empty()
        && copies.capacity() <= 4096
        && runs.is_empty()
        && runs.capacity() <= 16_384));
}

#[test]
#[ignore = "planning-only CPU microbenchmark; use release and --nocapture"]
fn compare_interleaved_original_and_pooled_planning() {
    let input: Ranges = (0..384).map(|i| mixed(24 + i % 15, i)).collect();
    let old = || {
        let (n, plan) = original_layout(black_box(&input));
        black_box((n, &plan));
    };
    let new = || {
        let mut plan = SendPlan::take(true);
        let n = plan.prepare(black_box(&input).iter().map(Vec::as_slice));
        black_box((n, &plan));
    };
    for _ in 0..10 {
        old();
        new();
    }
    let mut samples = [Vec::with_capacity(81), Vec::with_capacity(81)];
    for i in 0..81 {
        for mode in [i % 2, 1 - i % 2] {
            let begin = Instant::now();
            for _ in 0..4 {
                if mode == 0 {
                    old();
                } else {
                    new();
                }
            }
            samples[mode].push(begin.elapsed().as_secs_f64() * 1e6 / 4.0);
        }
    }
    for (name, mut data) in ["original", "pooled"].into_iter().zip(samples) {
        data.sort_by(f64::total_cmp);
        eprintln!(
            "planning only, 384 resources / {} ranges, {name} p10/p50/p90 {:.1}/{:.1}/{:.1} us",
            input.iter().map(Vec::len).sum::<usize>(),
            data[8],
            data[40],
            data[72]
        );
    }
}
