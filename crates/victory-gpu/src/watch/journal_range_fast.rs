use super::*;

#[test]
fn journal_range_fast_preserves_order_and_early_exit() {
    let mut notes = Notes::new();
    for page in (0..20_000).step_by(11) {
        notes.note(page, WHOLE, 1 + page as u64);
    }
    for (first, last) in [
        (11, 10),
        (0, 0),
        (11, 12),
        (12, 13),
        (63, 66),
        (0, 64),
        (1, 2800),
        (63, 64 * 256),
        (63, 64 * 256 + 1),
        (4070, 8320),
        (3, 19_000),
    ] {
        for stop_at in [0, 1, 7, 277, usize::MAX] {
            let visit = |fast| {
                let mut seen = Vec::new();
                let finished = notes.each_with(first, last, fast, |page, at| {
                    seen.push((page, at));
                    seen.len() <= stop_at
                });
                (finished, seen)
            };
            assert_eq!(
                visit(false),
                visit(true),
                "range {first}..{last}, cutoff {stop_at}"
            );
        }
    }
    notes.remove_range(20, 98);
    notes.note(55, WHOLE, 30000);
    notes.note(55, WHOLE, 1024);
    let mut found = Vec::new();
    assert!(notes.each_with(20, 98, true, |page, at| {
        found.push((page, at));
        true
    }));
    assert_eq!(found, [(55, 30000)]);
}

// Time just the page-journal walk that front-pass diagnostics call "the range of its
// pages", using real Notes/shard locks/maps. No resource copy or simulated GPU wait.
#[test]
#[ignore = "release-profile CPU timing; run without other benchmarking"]
fn journal_range_fast_cpu_timing() {
    use std::hint::black_box;
    use std::time::Instant;

    const CHECKS: usize = 4677;
    const FIRST: usize = 0xb10000 / PAGE;
    const LARGE: usize = 0xae00000 / PAGE;
    const BOOK_PAGES: usize = 1 << 16;
    let mut notes = Notes::new();
    let mut copied = vec![64; BOOK_PAGES];
    for (page, taken) in copied.iter_mut().enumerate() {
        if page % 5 != 0 {
            let at = (page % 47 + 1) as u64;
            notes.note(page, WHOLE, at);
            *taken = at;
        }
    }
    let mut state = 9u32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state as usize >> 8
    };
    let mut single = Vec::new();
    let mut mixed = Vec::new();
    for i in 0..CHECKS {
        let at = next();
        single.push((at % BOOK_PAGES, 1));
        let width = match i % 100 {
            0 => 65,
            1..=9 => 8,
            10..=29 => 2,
            _ => 1,
        };
        mixed.push((at % (BOOK_PAGES - width + 1), width));
    }
    for (name, queries) in [
        ("single-page sweep (4677 lookups)", single.as_slice()),
        (
            "assumed mix (70% one, 20% two, 9% eight, 1% sixty-five pages)",
            mixed.as_slice(),
        ),
        ("one complete 174 MiB sweep", [(FIRST, LARGE)].as_slice()),
    ] {
        let repetitions = if queries.len() == 1 { 128 } else { 4 };
        let measure = |fast| {
            let start = Instant::now();
            let mut all_clean = 0;
            for _ in 0..repetitions {
                for &(from, width) in black_box(queries) {
                    all_clean += usize::from(
                        notes.each_with(from, from + width, fast, |p, w| w <= copied[p]),
                    );
                }
            }
            let elapsed = start.elapsed().as_secs_f64() * 1000.0 / repetitions as f64;
            assert_eq!(black_box(all_clean), repetitions * queries.len());
            elapsed
        };
        for _ in 0..4 {
            black_box(measure(false));
            black_box(measure(true));
        }
        let (mut old, mut new, mut paired) = (Vec::new(), Vec::new(), Vec::new());
        for sample in 0..37 {
            let (a, b) = if sample % 2 == 0 {
                (measure(false), measure(true))
            } else {
                let b = measure(true);
                (measure(false), b)
            };
            old.push(a);
            new.push(b);
            paired.push(a - b);
        }
        for group in [&mut old, &mut new, &mut paired] {
            group.sort_unstable_by(f64::total_cmp);
        }
        eprintln!(
            "{name}: median old {:.5} ms, new {:.5} ms; paired saving {:.5} ms (p10 {:.5}, p90 {:.5})",
            old[18], new[18], paired[18], paired[3], paired[33]
        );
    }
}
