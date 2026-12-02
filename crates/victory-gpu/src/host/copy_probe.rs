//! CPU-side attribution of the "copies" submission counter. No sampled data
//! is read from GPU resources or additional title mappings.

use std::cell::Cell;
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Sample,
    Full(u64),
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        if !cfg!(feature = "diagnostics") { return Mode::Off; }
        match std::env::var("VICTORY_COPY_PROBE").as_deref() {
            Ok("1") => Mode::Sample,
            Ok("full") => match std::env::var("VICTORY_COPY_PROBE_FRAME").ok().and_then(|v| v.parse().ok()) {
                Some(n) if n >= 2 => Mode::Full(n),
                _ => { tracing::warn!("copy probe full: set VICTORY_COPY_PROBE_FRAME to a gameplay presentation number >= 2"); Mode::Off }
            },
            _ => Mode::Off,
        }
    })
}

pub(crate) fn on() -> bool {
    mode() != Mode::Off
}

static PRESENTED: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static REPORTED: AtomicBool = AtomicBool::new(false);
static BYTES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static TIMES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static FULL_BYTES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static OBSERVER_NS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn present(frame: u64) {
    if on() {
        PRESENTED.fetch_max(frame, SeqCst);
    }
}

/// A deferred list or refresh starts between the calls to present N-1 and N.
/// A refresh's workers inherit the same decision even if present N starts
/// before a worker finishes. No waits are added to the render path.
pub(super) struct Scope;
impl Scope {
    pub(super) fn enter() -> Option<Self> {
        let Mode::Full(frame) = mode() else {
            return None;
        };
        if PRESENTED.load(SeqCst) != frame - 1 {
            return None;
        }
        ACTIVE.fetch_add(1, SeqCst);
        if PRESENTED.load(SeqCst) == frame - 1 {
            Some(Self)
        } else {
            ACTIVE.fetch_sub(1, SeqCst);
            None
        }
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, SeqCst);
    }
}

thread_local! { static CAPTURE: Cell<bool> = const { Cell::new(false) }; }
pub(crate) fn inheriting() -> bool {
    matches!(mode(), Mode::Full(_)) && CAPTURE.get()
}
pub(crate) fn inherited<T>(yes: bool, work: impl FnOnce() -> T) -> T {
    if !matches!(mode(), Mode::Full(_)) {
        return work();
    }
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAPTURE.set(self.0);
        }
    }
    let _restore = Restore(CAPTURE.replace(yes));
    work()
}

pub(super) fn deferred(bytes: [u64; 3], full: bool) {
    for (i, n) in bytes.into_iter().enumerate() {
        if n != 0 {
            BYTES[i].fetch_add(n, Relaxed);
            if full {
                FULL_BYTES[i].fetch_add(n, Relaxed);
            }
        }
    }
}

pub(super) fn refresh(shadow: &crate::shadow::Shadow, from: usize, to: usize) -> usize {
    if !on() {
        return shadow.update(from, to - from);
    }
    let scope = Scope::enter();
    let started = Instant::now();
    let n = inherited(scope.is_some(), || shadow.update(from, to - from));
    finish(Some(started), Stage::Refresh);
    if n != 0 {
        BYTES[3].fetch_add(n as u64, Relaxed);
        if scope.is_some() {
            FULL_BYTES[3].fetch_add(n as u64, Relaxed);
        }
    }
    n
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Dependency,
    Copy,
    Fill,
    Placed,
    BulkFill,
    Refresh,
    DirtyQuery,
    MirrorRead,
    CopyEcho,
}
pub(crate) fn start(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}
pub(crate) fn finish(start: Option<Instant>, stage: Stage) {
    if let Some(t) = start {
        TIMES[stage as usize].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
    }
}

const WINDOW: usize = 128;
const BUDGET: usize = 64 * 1024;
const RESULTS: usize = 7;
static USED: AtomicUsize = AtomicUsize::new(0);
static SAMPLE_OUTCOME: Mutex<[u64; RESULTS]> = Mutex::new([0; RESULTS]);
static FULL_OUTCOME: Mutex<[u64; RESULTS]> = Mutex::new([0; RESULTS]);

#[derive(Clone, Copy)]
pub(crate) enum Unknown {
    FirstRefresh = 2,
    NoPrior = 3,
    NoCpuView = 4,
    Partial = 5,
    Allocation = 6,
}

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) offset: usize,
    pub(crate) len: usize,
    full: bool,
}

impl Sample {
    pub(crate) fn pick(address: usize, len: usize) -> Option<Self> {
        if len == 0 {
            return None;
        }
        match mode() {
            Mode::Off => return None,
            Mode::Full(_) => {
                return CAPTURE.get().then_some(Self {
                    offset: 0,
                    len,
                    full: true,
                });
            }
            Mode::Sample => (),
        }
        let frame = PRESENTED.load(Relaxed);
        if frame == 0 || frame % 8 != 0 {
            return None;
        }
        let take = len.min(WINDOW);
        if USED.load(Relaxed) > BUDGET - take
            || USED
                .fetch_update(Relaxed, Relaxed, |n| {
                    (n <= BUDGET - take).then_some(n + take)
                })
                .is_err()
        {
            return None;
        }
        let mut mix = (address as u64).wrapping_add(frame.wrapping_mul(0x9e3779b97f4a7c15));
        mix = (mix ^ (mix >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        let offset = ((mix ^ (mix >> 27)) as usize) % (len - take + 1);
        Some(Self {
            offset,
            len: take,
            full: false,
        })
    }

    fn counts(self) -> &'static Mutex<[u64; RESULTS]> {
        if self.full {
            &FULL_OUTCOME
        } else {
            &SAMPLE_OUTCOME
        }
    }

    pub(crate) fn unknown(self, why: Unknown) {
        self.counts().lock().unwrap_or_else(|e| e.into_inner())[why as usize] += self.len as u64;
    }

    pub(crate) fn compare(self, old: &[u8], now: &[u8]) {
        let t = self.full.then(Instant::now);
        debug_assert_eq!(self.len, old.len());
        debug_assert_eq!(self.len, now.len());
        let changed = diff(old, now);
        let mut counts = self.counts().lock().unwrap_or_else(|e| e.into_inner());
        counts[0] += changed as u64;
        counts[1] += (self.len - changed) as u64;
        if let Some(t) = t {
            OBSERVER_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        }
    }

    pub(crate) fn piece(self, bytes: &[u8]) -> &[u8] {
        &bytes[self.offset..self.offset + self.len]
    }
}

fn diff(old: &[u8], now: &[u8]) -> usize {
    old.iter().zip(now).filter(|(a, b)| a != b).count()
}

/// Private CPU mirror immediately before the original bulk copy. No new title
/// read, no extra fence, no reordering/splitting of the original operation.
pub(crate) enum Before {
    Short([u8; WINDOW]),
    All(Vec<u8>),
}
impl Before {
    pub(crate) fn mirror(s: Sample, old: &[u8]) -> Option<Self> {
        if old.len() <= WINDOW {
            let mut bytes = [0; WINDOW];
            bytes[..old.len()].copy_from_slice(old);
            return Some(Self::Short(bytes));
        }
        let start = Instant::now();
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(old.len()).is_err() {
            s.unknown(Unknown::Allocation);
            return None;
        }
        bytes.extend_from_slice(old);
        OBSERVER_NS.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        Some(Self::All(bytes))
    }

    pub(crate) fn finish(self, s: Sample, full: bool, now: &[u8]) {
        if !full {
            s.unknown(Unknown::Partial);
            return;
        }
        let old = match &self {
            Self::Short(a) => &a[..s.len],
            Self::All(a) => a.as_slice(),
        };
        s.compare(old, now);
    }
}

pub(super) fn log(frames: f64) {
    if !on() {
        return;
    }
    let bytes = BYTES.each_ref().map(|c| c.swap(0, Relaxed));
    let ms = TIMES
        .each_ref()
        .map(|c| c.swap(0, Relaxed) as f64 / 1e6 / frames);
    tracing::info!(target: "victory_gpu::host", frames, ?bytes, ?ms,
        "copy probe: window requested bytes [title copy, upload fill, placed, shadow refresh]; ms/frame [dependency incl fill, title move, immediate fill, placed prepare, bulk fill, shadow workers, shadow dirty query, shadow guest-to-CPU reads, title copy propagation]; dirty query and guest-to-CPU reads are worker subphases; overlapping phases");
    if let Mode::Full(frame) = mode() {
        if PRESENTED.load(SeqCst) >= frame
            && ACTIVE.load(SeqCst) == 0
            && !REPORTED.swap(true, SeqCst)
        {
            let requested = FULL_BYTES.each_ref().map(|c| c.load(Relaxed));
            let mirror = *FULL_OUTCOME.lock().unwrap_or_else(|e| e.into_inner());
            let covered: u64 = mirror.iter().sum();
            let remaining_refresh = requested[3].checked_sub(covered);
            tracing::info!(target: "victory_gpu::host", frame, ?requested, ?mirror, ?remaining_refresh,
                observer_snapshot_compare_worker_ms = OBSERVER_NS.load(Relaxed) as f64 / 1e6,
                "copy probe full: list/refresh starts between guest presents N-1 and N; requested=[title copy, upload fill, placed, shadow refresh]; CPU mirror bytes=[changed, unchanged, first tracked refresh, no proven prior, no eligible CPU view, incomplete read, allocation failed]; title/fill/placed have no proven CPU baseline; uncovered refreshes excluded; observer time sums worker snapshot and comparison only");
        }
    } else {
        let sample = std::mem::take(&mut *SAMPLE_OUTCOME.lock().unwrap_or_else(|e| e.into_inner()));
        USED.store(0, Relaxed);
        tracing::info!(target: "victory_gpu::host", ?sample, "copy probe sample: CPU mirror bytes [changed, unchanged, first tracked refresh, no proven prior, no eligible CPU view, incomplete read, allocation failed]; title/fill/placed and unsampled refresh bytes excluded");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Run in its own test process with VICTORY_COPY_PROBE=full and
    /// VICTORY_COPY_PROBE_FRAME=320, so unrelated tests cannot advance frames.
    #[test]
    #[ignore]
    fn actual_refresh_balances_frame_volume_and_known_mirror_deltas() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        assert!(matches!(mode(), Mode::Full(320)));
        const LEN: usize = 2 << 20;
        // SAFETY: a fresh, writable, write-watched guest allocation for this test.
        let title = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                LEN,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        }
        .cast::<u8>();
        assert!(!title.is_null());
        let addr = title as usize;
        let shadow = crate::shadow::Shadow::unbacked_plain(addr, LEN);
        present(318);
        assert!(Scope::enter().is_none());
        present(319);
        // The initial refresh must classify every touched byte as first seen.
        assert_eq!(refresh(&shadow, addr, addr + LEN), LEN);
        let first = *FULL_OUTCOME.lock().unwrap();
        assert_eq!(
            first[Unknown::FirstRefresh as usize],
            LEN as u64,
            "{first:?}"
        );
        // Change two actual bytes, with an unchanged byte written in between.
        unsafe {
            title.add(13).write_volatile(1);
            title.add(14).write_volatile(0);
            title.add(17).write_volatile(9);
        }
        let second = refresh(&shadow, addr, addr + LEN);
        assert!(second >= 2);
        let flight = Scope::enter().unwrap();
        // Advancing presentation does not cut an ongoing refresh's work out of
        // the observation, including a child running on another thread.
        present(320);
        assert!(Scope::enter().is_none());
        assert_eq!(ACTIVE.load(SeqCst), 1);
        inherited(true, || {
            let parent = inheriting();
            std::thread::scope(|threads| {
                threads.spawn(move || inherited(parent, || assert!(inheriting())));
            });
        });
        drop(flight);
        unsafe {
            title.add(15).write_volatile(21);
        }
        refresh(&shadow, addr, addr + LEN);
        assert_eq!(FULL_BYTES[3].load(Relaxed), (LEN + second) as u64);
        let m = *FULL_OUTCOME.lock().unwrap();
        assert_eq!(m, [2, second as u64 - 2, LEN as u64, 0, 0, 0, 0]);
        assert_eq!(m.iter().sum::<u64>(), FULL_BYTES[3].load(Relaxed));
        assert!(TIMES[Stage::DirtyQuery as usize].load(Relaxed) > 0);
        assert!(TIMES[Stage::MirrorRead as usize].load(Relaxed) > 0);
        println!(
            "captured requested={}, changed={}, unchanged={}, first={}",
            LEN + second,
            m[0],
            m[1],
            m[2]
        );
        unsafe {
            VirtualFree(title.cast(), 0, MEM_RELEASE);
        }
    }
    #[test]
    fn scan_counts_individual_bytes_and_ignores_failed_bulk_reads() {
        let old = vec![3; 301];
        let mut now = old.clone();
        now[1] = 1;
        now[299] = 2;
        let s = Sample {
            offset: 0,
            len: old.len(),
            full: true,
        };
        Before::mirror(s, &old).unwrap().finish(s, true, &now);
        Before::mirror(s, &old).unwrap().finish(s, false, &now);
        assert_eq!(
            std::mem::take(&mut *FULL_OUTCOME.lock().unwrap()),
            [2, 299, 0, 0, 0, 301, 0]
        );
        assert_eq!(diff(&[], &[]), 0);
    }
}
