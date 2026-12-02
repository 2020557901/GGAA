//! Prior PSO recipes may be requested by a shader container that was just
//! loaded from game assets. Only complete recipes requested by earlier draws or dispatches qualify.
//! The foreground always builds its own live PSO from the title's state.

mod catalog;
use self::catalog::Catalog;
use super::make;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicU8, AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const PER_EVENT: usize = 4;
const IN_LINE: usize = 16;
const PER_RUN: usize = 64;
const SEEN_TITLE: u8 = 1;
const USED: u8 = 2;
const STARTED: u8 = 4;
const FINISHED: u8 = 8;
const FAILED: u8 = 16;
type Hash = [u8; 32];

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASSET_PIPELINES").is_some_and(|v| v == "1"))
}

struct Inputs {
    assets: SyncSender<Hash>,
    variants: SyncSender<Arc<make::Pending>>,
}
static INPUTS: OnceLock<Option<Inputs>> = OnceLock::new();
static KEYS: OnceLock<HashMap<String, Arc<Marker>>> = OnceLock::new();
// Creation can race asynchronous catalogue loading. A bounded filter only
// suppresses speculation on a collision. The final lookup covers publication
// between the first lookup and insertion, without blocking the title.
static BEFORE_INDEX: [AtomicU64; 8192] = [const { AtomicU64::new(0) }; 8192];
fn early_bits(key: &str) -> Option<[usize; 2]> {
    Some(
        [
            u32::from_str_radix(key.get(..8)?, 16).ok()? as usize,
            u32::from_str_radix(key.get(8..16)?, 16).ok()? as usize,
        ]
        .map(|n| n % (BEFORE_INDEX.len() * 64)),
    )
}
fn lookup_event(key: &str) -> Option<&'static Arc<Marker>> {
    if let Some(keys) = KEYS.get() {
        return keys.get(key);
    }
    if !enabled() {
        return None;
    }
    for bit in early_bits(key)? {
        BEFORE_INDEX[bit / 64].fetch_or(1 << (bit % 64), std::sync::atomic::Ordering::SeqCst);
    }
    KEYS.get()?.get(key)
}

#[derive(Default)]
struct Marker {
    state: AtomicU8,
    completed_us: AtomicU64,
    first_use: AtomicU64,
}
impl Marker {
    fn claim(&self) -> bool {
        self.state
            .compare_exchange(0, STARTED, AcqRel, Acquire)
            .is_ok()
    }
    fn complete(&self, ok: bool, us: u64) {
        if ok {
            self.completed_us.store(us, Relaxed);
        }
        self.state
            .fetch_or(if ok { FINISHED } else { FAILED }, Release);
    }
}

#[derive(Default)]
struct Stats {
    received: AtomicU64,
    asset_drops: AtomicU64,
    eligible: AtomicU64,
    limited: AtomicU64,
    attempts: AtomicU64,
    prepared: AtomicU64,
    invalid: AtomicU64,
    previously_live: AtomicU64,
    used_after: AtomicU64,
    used_during: AtomicU64,
    lead_us: AtomicU64,
    library_resident: AtomicU64,
    library_stores: AtomicU64,
    later_loads: AtomicU64,
    recorded: AtomicU64,
    record_drops: AtomicU64,
}
static STATS: std::sync::LazyLock<Stats> = std::sync::LazyLock::new(Stats::default);
static ORIGIN: OnceLock<Instant> = OnceLock::new();
fn now_us() -> u64 {
    ORIGIN.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub(super) fn start(dir: PathBuf) {
    if !enabled() {
        return;
    }
    INPUTS.get_or_init(|| {
        let (assets, ar) = mpsc::sync_channel(16_384);
        let (variants, vr) = mpsc::sync_channel(32);
        let worker = std::thread::Builder::new()
            .name("whiplash-asset-pso".into())
            .stack_size(make::worker_stack());
        match worker.spawn(move || run(dir, ar, vr)) {
            Ok(_) => Some(Inputs { assets, variants }),
            Err(e) => {
                tracing::warn!(%e,"asset PSO worker could not start");
                None
            }
        }
    });
}

/// Called after a successful asset-range read, with the full container hash
/// verified by the asset index. No file reads, queue waits or shader work.
pub fn shader_asset_ready(hash: [u8; 32]) -> bool {
    let Some(Some(inputs)) = INPUTS.get() else {
        return false;
    };
    match inputs.assets.try_send(hash) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            STATS.asset_drops.fetch_add(1, Relaxed);
            false
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

pub(super) fn created(key: &str) {
    if let Some(marker) = lookup_event(key) {
        marker.state.fetch_or(SEEN_TITLE, Relaxed);
    }
}

pub(super) fn demanded(key: &str) {
    if let Some(marker) = lookup_event(key) {
        let old = marker.state.fetch_or(USED, AcqRel);
        if old & USED == 0 {
            if old & FINISHED != 0 {
                STATS.used_after.fetch_add(1, Relaxed);
                let lead = now_us().saturating_sub(marker.completed_us.load(Acquire));
                STATS.lead_us.fetch_add(lead, Relaxed);
                marker.first_use.store(lead.saturating_add(1), Release);
            } else if old & STARTED != 0 && old & FAILED == 0 {
                STATS.used_during.fetch_add(1, Relaxed);
                marker.first_use.store(u64::MAX, Release);
            }
        }
    }
}

/// A dynamic render-target variant is known exactly only when requested.
/// Learning its recipe is optional and never delays the submitting thread.
pub(super) fn drew_variant(p: &Arc<make::Pending>) {
    static BOOK: OnceLock<bool> = OnceLock::new();
    if let Some(Some(inputs)) = INPUTS.get() {
        created(p.key());
        if *BOOK.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_BOOK").is_some_and(|v| v == "1"))
            && inputs.variants.try_send(p.clone()).is_err()
        {
            STATS.record_drops.fetch_add(1, Relaxed);
        }
    }
}

thread_local! { static BUILDING: Cell<bool> = const { Cell::new(false) }; }
pub(super) fn building() -> bool {
    BUILDING.get()
}
fn isolated_build(work: impl FnOnce() -> bool) -> bool {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BUILDING.set(false);
        }
    }
    let _guard = Reset;
    BUILDING.set(true);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(false)
}
// A real driver library StorePipeline succeeded on behalf of the background
// worker. A subsequent successful LoadPipeline with that exact host name is
// counted once, even if multiple guest recipes share the same host PSO.
static STORED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
pub(super) fn library_stored(name: &str) {
    if INPUTS.get().is_some_and(Option::is_some) && BUILDING.get() {
        STATS.library_stores.fetch_add(1, Relaxed);
        let mut names = STORED.lock().unwrap_or_else(|e| e.into_inner());
        let set = names.get_or_insert_with(HashSet::new);
        if set.len() < 4 * PER_RUN {
            set.insert(name.to_owned());
        }
    }
}
pub(super) fn library_loaded(name: &str) {
    if !INPUTS.get().is_some_and(Option::is_some) {
        return;
    }
    if BUILDING.get() {
        STATS.library_resident.fetch_add(1, Relaxed);
    } else if STATS.library_stores.load(Relaxed) != 0
        && let Ok(mut names) = STORED.try_lock()
        && names.as_mut().is_some_and(|s| s.remove(name))
    {
        STATS.later_loads.fetch_add(1, Relaxed);
    }
}

struct Planner {
    by_shader: HashMap<Hash, Vec<usize>>,
    seen: HashSet<Hash>,
    remaining: Vec<usize>,
    queue: Vec<usize>,
}

impl Planner {
    fn new(stages: impl IntoIterator<Item = Vec<Hash>>) -> Self {
        let mut by_shader: HashMap<Hash, Vec<usize>> = HashMap::new();
        let mut remaining = Vec::new();
        for (i, hashes) in stages.into_iter().enumerate() {
            let distinct: HashSet<_> = hashes.into_iter().collect();
            remaining.push(distinct.len());
            for hash in distinct {
                by_shader.entry(hash).or_default().push(i);
            }
        }
        Self {
            by_shader,
            seen: HashSet::new(),
            remaining,
            queue: Vec::new(),
        }
    }

    /// Only transitions from one missing stage to none are candidates.
    /// The highest historical compile times survive both per-event and
    /// global queue limits. A busy or missed request is simply abandoned.
    fn signal(&mut self, hash: Hash, rank: impl Fn(usize) -> u64, live: impl Fn(usize) -> bool) {
        let Some(indices) = self.by_shader.get(&hash) else {
            return;
        };
        if !self.seen.insert(hash) {
            return;
        }
        let mut ready = Vec::new();
        for &i in indices {
            self.remaining[i] -= 1;
            if self.remaining[i] == 0 {
                STATS.eligible.fetch_add(1, Relaxed);
                if live(i) {
                    STATS.previously_live.fetch_add(1, Relaxed);
                } else {
                    ready.push(i);
                }
            }
        }
        let priority = |&i: &usize| (std::cmp::Reverse(rank(i)), i);
        ready.sort_unstable_by_key(priority);
        let added = ready.len();
        ready.truncate(PER_EVENT);
        self.queue.append(&mut ready);
        self.queue.sort_unstable_by_key(priority);
        let discarded = added.saturating_sub(PER_EVENT) + self.queue.len().saturating_sub(IN_LINE);
        STATS.limited.fetch_add(discarded as u64, Relaxed);
        self.queue.truncate(IN_LINE);
    }
}

fn run(dir: PathBuf, assets: Receiver<Hash>, variants: Receiver<Arc<make::Pending>>) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    };
    // SAFETY: sets only this worker's priority.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
    let mut catalog = match Catalog::load(&dir) {
        Ok(value) => Some(value),
        Err(e) => {
            tracing::info!(%e,"asset PSO index unavailable; new observed variants can still be recorded");
            None
        }
    };
    let markers: Vec<_> = catalog
        .iter()
        .flat_map(|c| c.recipes.iter())
        .map(|_| Arc::new(Marker::default()))
        .collect();
    let keys = catalog
        .iter()
        .flat_map(|c| c.recipes.iter())
        .zip(&markers)
        .map(|(r, m)| (r.key.clone(), m.clone()))
        .collect();
    let mut planner = Planner::new(
        catalog
            .iter()
            .flat_map(|c| c.recipes.iter().map(|r| r.stages.clone())),
    );
    let _ = KEYS.set(keys);
    for (key, marker) in KEYS.get().into_iter().flatten() {
        if early_bits(key).is_some_and(|bits| {
            bits.into_iter().all(|bit| {
                BEFORE_INDEX[bit / 64].load(std::sync::atomic::Ordering::SeqCst) & (1 << (bit % 64))
                    != 0
            })
        }) {
            marker.state.fetch_or(SEEN_TITLE, Relaxed);
        }
    }
    tracing::info!(target: "victory_gpu::host", recipes=markers.len(), shaders=planner.by_shader.len(), "asset PSO index ready");
    let mut last = Instant::now();
    let mut attempts = 0;
    let mut awaiting_use = Vec::new();
    loop {
        for p in variants.try_iter().take(8) {
            p.record_recipe();
            STATS.recorded.fetch_add(1, Relaxed);
        }
        let can_schedule = attempts < PER_RUN
            && !planner.queue.is_empty()
            && crate::host::made_host().is_some()
            && make::waiting() == 0;
        let wait = if can_schedule {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        let first = match assets.recv_timeout(wait) {
            Ok(h) => Some(h),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => None,
        };
        for h in first.into_iter().chain(assets.try_iter().take(255)) {
            STATS.received.fetch_add(1, Relaxed);
            if let Some(cat) = &catalog {
                planner.signal(
                    h,
                    |i| cat.recipes[i].slow_ms,
                    |i| markers[i].state.load(Acquire) != 0,
                );
            }
        }
        if attempts < PER_RUN
            && !planner.queue.is_empty()
            && crate::host::made_host().is_some()
            && make::waiting() == 0
        {
            let i = planner.queue.remove(0);
            if markers[i].claim() {
                attempts += 1;
                STATS.attempts.fetch_add(1, Relaxed);
                let ok = isolated_build(|| {
                    let Some(p) = catalog.as_mut().and_then(|c| c.pending(i)) else {
                        return false;
                    };
                    if markers[i].state.load(Acquire) & (SEEN_TITLE | USED) != 0 {
                        return false;
                    }
                    make::now(&p)
                });
                markers[i].complete(ok, now_us());
                awaiting_use.push(i);
                if ok {
                    STATS.prepared.fetch_add(1, Relaxed);
                } else {
                    STATS.invalid.fetch_add(1, Relaxed);
                }
            }
        }
        if let Some(cat) = &catalog {
            awaiting_use.retain(|&i| match markers[i].first_use.load(Acquire) {
                0 => true,
                stamp => {
                    let outcome = if stamp == u64::MAX { "in_progress" } else { "prepared" };
                    let lead_us = (stamp != u64::MAX).then(|| stamp - 1);
                    tracing::info!(target: "victory_gpu::host", key = %cat.recipes[i].key, outcome, ?lead_us, "asset PSO first normal use");
                    false
                }
            });
        }
        if last.elapsed() >= Duration::from_secs(5) {
            log();
            last = Instant::now();
        }
    }
}

fn log() {
    let v = |c: &AtomicU64| c.load(Relaxed);
    tracing::info!(target: "victory_gpu::host",
        received=v(&STATS.received), dropped_events=v(&STATS.asset_drops), eligible=v(&STATS.eligible),
        already_live=v(&STATS.previously_live), excluded_by_limit=v(&STATS.limited), attempts=v(&STATS.attempts),
        prepared=v(&STATS.prepared), refused_or_superseded=v(&STATS.invalid), first_use_after=v(&STATS.used_after),
        first_use_during=v(&STATS.used_during), lead_us_sum=v(&STATS.lead_us), background_library_hits=v(&STATS.library_resident),
        background_library_stores=v(&STATS.library_stores), later_normal_library_hits=v(&STATS.later_loads),
        variant_records_offered=v(&STATS.recorded), variant_records_dropped=v(&STATS.record_drops), "asset PSO prediction totals");
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The fixture contains exactly one actual compute container and recipe,
    /// copied to an isolated directory with an empty host PSO library.
    #[test]
    #[ignore]
    fn real_asset_prepares_a_pso_before_normal_guest_creation_and_use() {
        use super::super::{Bytecode, ComputeHead, PIPELINE_IIDS, create_compute, pipeline};
        let dir =
            PathBuf::from(std::env::var_os("VICTORY_ASSET_PSO_FIXTURE").expect("isolated fixture"));
        assert!(dir.join("isolated-test-fixture").is_file());
        assert!(enabled());
        let data = std::fs::read(dir.join("known-shaders.bin")).unwrap();
        let shader = &data[37..];
        assert_eq!(
            data.len() - 37,
            u32::from_le_bytes(data[33..37].try_into().unwrap()) as usize
        );
        let sha = *blake3::hash(shader).as_bytes();
        assert_eq!(&sha, &data[1..33]);
        let key = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap();
        let key = key.trim();
        super::super::use_pipeline_cache(dir.clone());
        crate::shader_cache::use_shader_cache(dir.with_file_name("shaders"));
        assert!(
            crate::host::host().is_some(),
            "test needs a software or hardware D3D12 device"
        );
        assert!(shader_asset_ready(sha));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = KEYS
                .get()
                .and_then(|k| k.get(key))
                .map_or(0, |m| m.state.load(Acquire));
            assert_eq!(status & FAILED, 0, "historical compute PSO refused");
            if status & FINISHED != 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no background PSO completion for {key}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(STATS.used_after.load(Relaxed), 0);
        let desc = ComputeHead {
            root: std::ptr::null(),
            stage: Bytecode {
                code: shader.as_ptr(),
                size: shader.len(),
            },
        };
        let mut live = std::ptr::null();
        assert_eq!(
            create_compute(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut live),
            crate::object::S_OK
        );
        let pending = &pipeline(live).host;
        assert_eq!(pending.key(), key);
        let _ = make::ready(pending);
        assert!(make::now(pending));
        assert_eq!(STATS.used_after.load(Relaxed), 1);
        assert_eq!(STATS.attempts.load(Relaxed), 1);
        println!(
            "actual guest compute {key}: prepared={}, used_after={}, lead_us={}, background_cached={}, background_stores={}, later_library_hits={}",
            STATS.prepared.load(Relaxed),
            STATS.used_after.load(Relaxed),
            STATS.lead_us.load(Relaxed),
            STATS.library_resident.load(Relaxed),
            STATS.library_stores.load(Relaxed),
            STATS.later_loads.load(Relaxed)
        );
    }
    #[test]
    fn requires_every_distinct_shader_and_limits_fanout_to_slow_recipes() {
        let a = [1; 32];
        let b = [2; 32];
        let c = [3; 32];
        let mut stages = vec![vec![a, b], vec![a, a], vec![a, c]];
        stages.extend((0..8).map(|_| vec![a, b]));
        let mut p = Planner::new(stages);
        p.signal(a, |i| i as u64, |_| false);
        assert_eq!(p.queue, [1]);
        p.signal(a, |i| i as u64, |_| false);
        p.signal(b, |i| i as u64, |i| i == 10);
        assert_eq!(p.queue, [9, 8, 7, 6, 1]);
        p.signal(c, |i| i as u64, |_| false);
        assert_eq!(p.queue, [9, 8, 7, 6, 2, 1]);
    }
    #[test]
    fn normal_title_creation_or_demand_blocks_speculation_without_waiting() {
        let created = Marker::default();
        created.state.fetch_or(SEEN_TITLE, Relaxed);
        assert!(!created.claim());
        let active = Marker::default();
        assert!(active.claim());
        assert!(!active.claim());
        active.state.fetch_or(USED, Relaxed);
        active.complete(true, 19);
        assert_eq!(active.completed_us.load(Acquire), 19);
        assert_eq!(active.state.load(Acquire), STARTED | USED | FINISHED);
    }
}
