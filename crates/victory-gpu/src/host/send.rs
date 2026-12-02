//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;
use std::cell::Cell;
use std::thread::LocalKey;

#[cfg(test)]
mod upload_scratch_tests;
#[cfg(test)]
mod plan_tests;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at.is_multiple_of(4) && len.is_multiple_of(4)
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = compile(SCATTER, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
        // SAFETY: the code lives through the calls; the root signature is
        // inside it.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || "victory: changed words sent to the card".into());
            Some(Pass { root, pso })
        }
    })
    .as_ref()
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// At most this much is kept (of the card's memory, with [`on_card`]).
fn kept() -> u64 {
    if on_card() {
        256 << 20
    } else if crate::residency::limited_host_ram() {
        192 << 20
    } else {
        512 << 20
    }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

/// Rounds a submission upload buffer request: powers of two up to 16 MiB
/// (minimum 8 MiB so 1–8 MiB submissions share one reusable bucket without
/// fragmenting), then 8 MiB steps above 16 MiB so a 33 MiB frame allocates
/// 40 MiB instead of jumping to 64 MiB.
fn round_send_size(size: u64) -> u64 {
    const MIN: u64 = 8 << 20;
    const STEP_THRESHOLD: u64 = 16 << 20;
    const STEP: u64 = 8 << 20;
    if size <= STEP_THRESHOLD {
        size.max(MIN).next_power_of_two()
    } else {
        size.next_multiple_of(STEP)
    }
}

/// Returns indices (in descending order for safe `swap_remove`) to drop from a
/// spare pool of `sizes` so total kept bytes stay `<= keep` while retaining the
/// largest working-set buffers that fit within `keep`.
fn trim_drop_indices(sizes: &[u64], keep: u64) -> Vec<usize> {
    if keep == 0 {
        return (0..sizes.len()).rev().collect();
    }
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by(|&a, &b| sizes[b].cmp(&sizes[a]).then_with(|| a.cmp(&b)));
    let mut kept_bytes = 0u64;
    let mut drop_indices = Vec::new();
    for idx in order {
        let s = sizes[idx];
        if kept_bytes + s <= keep {
            kept_bytes += s;
        } else {
            drop_indices.push(idx);
        }
    }
    drop_indices.sort_unstable_by(|a, b| b.cmp(a));
    drop_indices
}

fn trim_spare_vec(spare: &mut Vec<Memory>, keep: u64) -> Vec<Memory> {
    if keep == 0 {
        return std::mem::take(spare);
    }
    let total: u64 = spare.iter().map(|m| m.size).sum();
    if total <= keep {
        return Vec::new();
    }
    let sizes: Vec<u64> = spare.iter().map(|m| m.size).collect();
    let mut dropped = Vec::new();
    for idx in trim_drop_indices(&sizes, keep) {
        dropped.push(spare.swap_remove(idx));
    }
    dropped
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let fit = spare.iter().enumerate().filter(|(_, m)| m.size >= size).min_by_key(|(_, m)| m.size).map(|(i, _)| i);
        if let Some(i) = fit {
            return Some(spare.swap_remove(i));
        }
    }
    let size = round_send_size(size);
    let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    name(&buffer, || "bytes a submission sends up".into());
    Some(Memory {
        buffer,
        data: data as usize,
        size,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let dropped = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        trim_spare_vec(&mut spare, kept())
    };
    drop(dropped);
}

/// Drops excess spare upload buffers until at most `keep` bytes remain,
/// retaining the largest working-set buffers that fit within `keep`.
pub(super) fn trim_to(keep: u64) {
    let dropped = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        trim_spare_vec(&mut spare, keep)
    };
    drop(dropped);
    if keep == 0 {
        SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: std::ops::Range<usize>,
    pairs: (u64, u32),
}

type Run = (usize, u64, usize);
type Move = (usize, usize, usize);
// Dirty resource index, first range, range count, address of the first pair.
type WordJob = (usize, usize, usize, usize);
type Lists<A, B> = (Vec<A>, Vec<B>);
static SPARE_PLANS: Mutex<Vec<Lists<Copy, Run>>> = Mutex::new(Vec::new());
thread_local! {
    static PREP_LISTS: Cell<Option<Lists<Move, WordJob>>> = const { Cell::new(None) };
    static BARRIER_LISTS: Cell<Option<Lists<D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER>>> = const { Cell::new(None) };
    static COPY_JOBS: Cell<Vec<CopyJob>> = const { Cell::new(Vec::new()) };
}

pub(super) fn parallel_upload() -> bool {
    crate::asked_for!("VICTORY_SEND_PARALLEL")
}

pub(super) static PARALLEL_STATS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

fn reuse_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_REUSE").is_some_and(|v| v == "1"))
}

// The plan travels with its submission. Only its cleared CPU allocations can
// return to the pool, including on an early exit from take().
struct SendPlan {
    copies: Vec<Copy>,
    runs: Vec<Run>,
    reuse: bool,
}

impl SendPlan {
    fn take(reuse: bool) -> Self {
        let (copies, runs) = if reuse {
            SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default()
        } else {
            Default::default()
        };
        Self { copies, runs, reuse }
    }

    fn prepare<'a>(&mut self, dirty: impl ExactSizeIterator<Item = &'a [(usize, usize)]>) -> u64 {
        let mut at = 0u64;
        self.copies.reserve(dirty.len());
        for ranges in dirty {
            let first = self.runs.len();
            let mut words = 0usize;
            for &(a, b) in ranges {
                let len = b - a;
                if short(a, len) {
                    words += len / 4;
                } else {
                    self.runs.push((a, at, len));
                    at += (len as u64).next_multiple_of(16);
                }
            }
            self.copies.push(Copy { runs: first..self.runs.len(), pairs: (at, words as u32) });
            at += (words as u64 * 8).next_multiple_of(16);
        }
        at
    }
}

impl Drop for SendPlan {
    fn drop(&mut self) {
        if self.reuse {
            keep_capacity(&mut self.copies, 4096);
            keep_capacity(&mut self.runs, 16_384);
            if self.copies.capacity() != 0 || self.runs.capacity() != 0 {
                let mut spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
                if spare.len() < 4 {
                    spare.push((std::mem::take(&mut self.copies), std::mem::take(&mut self.runs)));
                }
            }
        }
    }
}

fn keep_capacity<T>(list: &mut Vec<T>, limit: usize) {
    if list.capacity() > limit {
        *list = Vec::new();
    } else {
        list.clear();
    }
}

// Take the slot out so a nested call gets separate storage. No borrow of the
// cache survives a worker join or any D3D12 call.
fn with_lists<A: 'static, B: 'static, R>(
    slot: &'static LocalKey<Cell<Option<Lists<A, B>>>>,
    reuse: bool,
    limit: usize,
    work: impl FnOnce(&mut Vec<A>, &mut Vec<B>) -> R,
) -> R {
    let (mut first, mut second) = if reuse { slot.take().unwrap_or_default() } else { Default::default() };
    let result = work(&mut first, &mut second);
    if reuse {
        keep_capacity(&mut first, limit);
        keep_capacity(&mut second, limit);
        slot.set(Some((first, second)));
    }
    result
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    plan: SendPlan,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    let mut plan = SendPlan::take(reuse_lists());
    let at = plan.prepare(dirty.iter().map(|(_, ranges)| ranges.as_slice()));
    if at == 0 {
        return None;
    }
    let memory = memory(host, at)?;
    with_lists(&PREP_LISTS, plan.reuse, 16_384, |moves, work| {
        // SAFETY: this submission exclusively owns at least `at` mapped bytes.
        unsafe { fill_upload(memory.data, dirty, &plan, moves, work, parallel_upload()) };
    });
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own { memory, plan })
}

/// # Safety
/// The mapped destination must hold the entire plan, disjoint from all CPU
/// mirrors. The caller owns those readable ranges until the copy workers join.
unsafe fn fill_upload(
    destination: usize,
    dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
    plan: &SendPlan,
    moves: &mut Vec<Move>,
    work: &mut Vec<WordJob>,
    parallel: bool,
) {
    let short = |&(a, b): &(usize, usize)| short(a, b - a);
    moves.reserve(plan.runs.len());
    for (i, ((shadow, ranges), copy)) in dirty.iter().zip(&plan.copies).enumerate() {
        let from = shadow.card_data() as usize;
        moves.extend(plan.runs[copy.runs.clone()].iter().map(|&(a, to, n)| (from + a, destination + to as usize, n)));
        if copy.pairs.1 == 0 {
            continue;
        }
        // (80,000 runs of some words a frame: in pieces of work.)
        let mut to = destination + copy.pairs.0 as usize;
        if ranges.len() <= RUNS_AT_A_TIME {
            work.push((i, 0, ranges.len(), to));
        } else {
            for (part, chunk) in ranges.chunks(RUNS_AT_A_TIME).enumerate() {
                let words: usize = chunk.iter().filter(|r| short(r)).map(|r| (r.1 - r.0) / 4).sum();
                if words > 0 {
                    work.push((i, part * RUNS_AT_A_TIME, chunk.len(), to));
                    to += words * 8;
                }
            }
        }
    }
    let one = |i: usize| {
        let (resource, first, count, to) = work[i];
        let (shadow, ranges) = &dirty[resource];
        let from = shadow.card_data() as usize;
        let ranges = &ranges[first..first + count];
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|r| short(r)) {
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    let bytes: usize = moves.iter().map(|m| m.2).sum();
    let words: u64 = plan.copies.iter().map(|c| u64::from(c.pairs.1)).sum();
    if parallel && bytes >= 512 << 10 && words >= 4096 {
        let mut jobs = COPY_JOBS.take();
        copy_jobs(moves, &mut jobs);
        crate::land::each_under(jobs.len() + work.len(), &|i| {
            if let Some(job) = jobs.get(i) {
                // SAFETY: each job owns a distinct interval of the packed
                // copy runs, which the send plan keeps outside the word pairs.
                unsafe { job.copy(moves) };
            } else {
                one(i - jobs.len());
            }
        });
        keep_capacity(&mut jobs, 4096);
        COPY_JOBS.set(jobs);
        PARALLEL_STATS[0].fetch_add(1, Ordering::Relaxed);
        PARALLEL_STATS[1].fetch_add(bytes as u64, Ordering::Relaxed);
    } else {
        crate::land::each_under(work.len(), &one);
        crate::shadow::copy_all(moves);
    }
    STATS[0].fetch_add(bytes as u64, Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(words, Ordering::Relaxed);
}

#[derive(Clone, Copy)]
struct CopyJob {
    first: usize,
    offset: usize,
    bytes: usize,
}

impl CopyJob {
    /// Copies this job's part of the ordered run list.
    unsafe fn copy(&self, moves: &[Move]) {
        let mut offset = self.offset;
        let mut remaining = self.bytes;
        for &(src, dst, len) in &moves[self.first..] {
            let bytes = (len - offset).min(remaining);
            // SAFETY: the caller owns these destination bytes until all jobs
            // join, and the source mirrors do not overlap the upload buffer.
            if bytes > 0 {
                unsafe { std::ptr::copy_nonoverlapping((src + offset) as *const u8, (dst + offset) as *mut u8, bytes) };
            }
            remaining -= bytes;
            if remaining == 0 {
                break;
            }
            offset = 0;
        }
    }
}

fn copy_jobs(moves: &[Move], jobs: &mut Vec<CopyJob>) {
    const CHUNK_BYTES: usize = 256 << 10;
    let mut job = CopyJob { first: 0, offset: 0, bytes: 0 };
    for (index, &(_, _, len)) in moves.iter().enumerate() {
        let mut offset = 0;
        while offset < len {
            if job.bytes == 0 {
                (job.first, job.offset) = (index, offset);
            }
            let piece = (len - offset).min(CHUNK_BYTES - job.bytes);
            offset += piece;
            job.bytes += piece;
            if job.bytes == CHUNK_BYTES {
                jobs.push(job);
                job.bytes = 0;
            }
        }
    }
    if job.bytes > 0 {
        jobs.push(job);
    }
}

impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        with_lists(&BARRIER_LISTS, self.plan.reuse, 4096, |first, last| {
            // SAFETY: same list and resource lifetimes as record().
            unsafe { self.record_with_barriers(host, list, dirty, looked, first, last) };
        });
    }

    unsafe fn record_with_barriers(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
        first: &mut Vec<D3D12_RESOURCE_BARRIER>,
        last: &mut Vec<D3D12_RESOURCE_BARRIER>,
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        for ((shadow, _), copy) in dirty.iter().zip(&self.plan.copies) {
            for &(a, from, n) in &self.plan.runs[copy.runs.clone()] {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, &self.memory.buffer, from, n as u64) };
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if copy.pairs.1 > 0 {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_meta().is_some_and(|(before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(first);
            }
            if let Some(pass) = pass(host)
                && self.plan.copies.iter().any(|c| c.pairs.1 > 0)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(1, self.memory.buffer.GetGPUVirtualAddress());
                for ((shadow, _), copy) in dirty.iter().zip(&self.plan.copies).filter(|(_, c)| c.pairs.1 > 0) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    let mut done = 0;
                    while done < words {
                        let n = (words - done).min(MOST);
                        let constants = [at as u32 + done * 8, n];
                        list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                        list.Dispatch(n.div_ceil(64), 1, 1);
                        done += n;
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_buffer_size_rounds_by_8_mib_above_16_mib() {
        assert_eq!(round_send_size(0), 8 << 20);
        assert_eq!(round_send_size(256 << 10), 8 << 20);
        assert_eq!(round_send_size(5 << 20), 8 << 20);
        assert_eq!(round_send_size(8 << 20), 8 << 20);
        assert_eq!(round_send_size((8 << 20) + 1), 16 << 20);
        assert_eq!(round_send_size(16 << 20), 16 << 20);
        assert_eq!(round_send_size((16 << 20) + 1), 24 << 20);
        assert_eq!(round_send_size(32 << 20), 32 << 20);
        assert_eq!(round_send_size(33 << 20), 40 << 20);
        assert_eq!(round_send_size(48 << 20), 48 << 20);
        assert_eq!(round_send_size(49 << 20), 56 << 20);
        assert_eq!(round_send_size(64 << 20), 64 << 20);
    }

    #[test]
    fn trim_to_retains_largest_buffer_within_budget() {
        let mib = 1u64 << 20;
        let apply = |sizes: &[u64], keep: u64| -> Vec<u64> {
            let mut v = sizes.to_vec();
            for idx in trim_drop_indices(&v, keep) {
                v.swap_remove(idx);
            }
            v.sort_unstable();
            v
        };

        // Warm 40 MiB + 8 MiB survive a 48 MiB budget; only 16 MiB is dropped.
        assert_eq!(
            apply(&[8 * mib, 16 * mib, 40 * mib], 48 * mib),
            vec![8 * mib, 40 * mib]
        );
        // Oversized 64 MiB spike buffer is dropped while 40 MiB + 8 MiB survive.
        assert_eq!(
            apply(&[64 * mib, 40 * mib, 16 * mib, 8 * mib], 48 * mib),
            vec![8 * mib, 40 * mib]
        );
        // Two relay frames (32 + 16 MiB) fit in 48 MiB; extra 16 + 8 MiB drop.
        assert_eq!(
            apply(&[32 * mib, 16 * mib, 16 * mib, 8 * mib], 48 * mib),
            vec![16 * mib, 32 * mib]
        );
        // Emergency trim (keep == 0) drops everything.
        assert!(apply(&[40 * mib, 16 * mib, 8 * mib], 0).is_empty());
    }
}
