//! Optional multi-range card hashing/comparison adapted from VIctory-NVIDIA
//! 330d1c27 and Foxhound 40b7f157. Each GPU group reads one (piece, output)
//! entry. The result and hash buffers keep their original layouts.
use super::{CARD_PASSES, card_batch_pass, card_pass};
use crate::shadow::CardSpan;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION, ID3D12GraphicsCommandList, ID3D12PipelineState,
    ID3D12Resource, ID3D12RootSignature,
};

const SWITCH: &str = "VICTORY_CARD_COMPARE_BATCH";

pub(super) fn enabled() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick(SWITCH) { return on; }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os(SWITCH).is_some_and(|v| v == "1"))
}

pub(super) fn requested() -> bool {
    #[cfg(feature = "diagnostics")]
    if crate::ab::bit(SWITCH).is_some() { return true; }
    enabled()
}

pub(crate) struct Program {
    pub(crate) root: ID3D12RootSignature,
    pub(crate) pso: ID3D12PipelineState,
}

pub(crate) struct JobTable {
    program: Program,
    buffer: ID3D12Resource,
    mapped: *mut [u32; 2],
    capacity: u32,
    used: u32,
}

impl JobTable {
    pub(crate) fn new(program: Program, resource: ID3D12Resource, mapped: *mut u8, capacity: u32) -> Self {
        Self { program, buffer: resource, mapped: mapped.cast(), capacity, used: 0 }
    }

    /// Called after the last command list referencing this mapping retires.
    pub(crate) fn reset(&mut self) { self.used = 0; }
}

pub(crate) struct Recorder<'a> {
    list: &'a ID3D12GraphicsCommandList,
    original: &'a Program,
    jobs: Option<&'a mut JobTable>,
    differs: u64,
    bound_batch: Option<bool>,
    pub(crate) dispatches: u64,
    pub(crate) runs: u64,
    pieces: u64,
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(list: &'a ID3D12GraphicsCommandList, original: &'a Program, jobs: Option<&'a mut JobTable>, differs: u64) -> Self {
        Self { list, original, jobs, differs, bound_batch: None, dispatches: 0, runs: 0, pieces: 0 }
    }

    /// Records one resource's ordered ranges. Output offsets are in dwords.
    ///
    /// # Safety
    /// The command list is open, the GPU addresses and spans reference live
    /// buffers in the required states, and the table, when present, is a
    /// writable persistent mapping with at least `capacity` uint2 entries.
    /// All resources must live until GPU completion.
    pub(crate) unsafe fn record<'s>(
        &mut self, data: u64, hashes: u64, size: u32, mode: u32,
        spans: impl ExactSizeIterator<Item = (&'s CardSpan, u32)> + Clone,
    ) {
        let Some((first, _)) = spans.clone().next() else { return };
        self.runs += spans.len() as u64;
        let fits = self.jobs.as_ref().and_then(|table| {
            if spans.len() < 2 { return None; }
            batch_count(spans.clone().map(|(span, _)| span), first.skew, mode, table.capacity - table.used)
        });
        // SAFETY: see the calling contract. A batch is reserved before any
        // GPU command can refer to it and its cursor is not rewound in flight.
        unsafe {
            if let (Some(jobs), Some(count)) = (self.jobs.as_deref_mut(), fits) {
                if self.bound_batch != Some(true) {
                    self.list.SetComputeRootSignature(&jobs.program.root);
                    self.list.SetPipelineState(&jobs.program.pso);
                    self.list.SetComputeRootShaderResourceView(2, jobs.buffer.GetGPUVirtualAddress());
                    self.list.SetComputeRootUnorderedAccessView(4, self.differs);
                    self.bound_batch = Some(true);
                }
                self.list.SetComputeRootShaderResourceView(1, data);
                self.list.SetComputeRootUnorderedAccessView(3, hashes);
                let start = jobs.used;
                let mut output = jobs.mapped.add(start as usize);
                for (span, at) in spans {
                    for index in 0..span.pieces {
                        output.write([span.first + index, (at + index) * 4]);
                        output = output.add(1);
                    }
                }
                jobs.used += count;
                self.pieces += u64::from(count);
                self.dispatches += card_batch_pass(self.list, first.skew, size, start, count, mode);
            } else {
                if self.bound_batch != Some(false) {
                    self.list.SetComputeRootSignature(&self.original.root);
                    self.list.SetPipelineState(&self.original.pso);
                    self.list.SetComputeRootUnorderedAccessView(3, self.differs);
                    self.bound_batch = Some(false);
                }
                self.list.SetComputeRootShaderResourceView(1, data);
                self.list.SetComputeRootUnorderedAccessView(2, hashes);
                for (span, at) in spans {
                    card_pass(self.list, span, size, at, mode);
                    self.pieces += u64::from(span.pieces);
                    self.dispatches += u64::from(span.pieces.div_ceil(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION));
                }
            }
        }
    }

    pub(super) fn note(&self, kind: usize, took: std::time::Duration) {
        if kind == 0 { CARD_PASSES[1].fetch_add(self.pieces, Ordering::Relaxed); }
        CARD_PASSES[kind * 2].fetch_add(self.dispatches, Ordering::Relaxed);
        RUNS[kind].fetch_add(self.runs, Ordering::Relaxed);
        NANOS[kind].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }
}

/// A store or compare-and-store must never run two workgroups on the same
/// hash. Byte-disjoint spans may still cover the same 64 KiB piece. Keep
/// such groups on the original ordered path.
fn batch_count<'s>(spans: impl Iterator<Item = &'s CardSpan>, skew: u32, mode: u32, remaining: u32) -> Option<u32> {
    let mut end = 0;
    let mut count = 0u32;
    for span in spans {
        if span.skew != skew || (mode != 1 && span.first < end) { return None; }
        end = span.first.checked_add(span.pieces)?;
        count = count.checked_add(span.pieces)?;
        if count > remaining { return None; }
    }
    (count != 0).then_some(count)
}

static RUNS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static NANOS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(super) fn line(frames: f64) {
    let [hash_runs, compare_runs] = [0, 1].map(|k| RUNS[k].swap(0, Ordering::Relaxed) as f64 / frames);
    let [hash_ms, compare_ms] = [0, 1].map(|k| NANOS[k].swap(0, Ordering::Relaxed) as f64 / 1e6 / frames);
    if hash_runs + compare_runs != 0.0 {
        tracing::info!("card range recording per frame: {hash_runs:.1} hash ranges, {compare_runs:.1} compare ranges; {hash_ms:.3} ms recording hashes, {compare_ms:.3} ms recording comparisons");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_batch_capacity_aliases_and_writes() {
        let span = |first, pieces, from, to| CardSpan { first, pieces, from, to, skew: 0 };
        let overlapping = [span(4, 1, 262144, 262208), span(4, 2, 262400, 327744)];
        for mode in [0, 2] { assert_eq!(batch_count(overlapping.iter(), 0, mode, 3), None); }
        assert_eq!(batch_count(overlapping.iter(), 0, 1, 3), Some(3));
        let separated = [span(4, 1, 262144, 262208), span(6, 2, 393216, 458880)];
        for mode in 0..=2 {
            assert_eq!(batch_count(separated.iter(), 0, mode, 3), Some(3));
            assert_eq!(batch_count(separated.iter(), 0, mode, 2), None);
            assert_eq!(batch_count(separated.iter(), 4096, mode, 3), None);
        }
    }
}
