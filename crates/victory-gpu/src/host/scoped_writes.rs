//! Known CPU writes within a submission. An arbitrary callback still uses
//! the full title barrier. Only a proven disjoint read can cross a write.

use super::Batch;
use crate::{shadow::Shadow, texture::Staging, watch};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

static TOTAL: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(super) fn enabled() -> bool {
    crate::asked_for!("VICTORY_SCOPED_WRITES")
}

#[derive(Default)]
pub(super) struct State {
    // Epoch of the batch's last full barrier or initial preparation.
    epoch: Option<u64>,
    pub(super) retained_epoch: Option<u64>,
    later: Vec<(Arc<Shadow>, usize, usize)>,
    later_due: Vec<Arc<Staging>>,
    // Known writes scoped, full fallbacks, pending buffers/textures deferred,
    // already-checked buffers/textures preserved, cache-only writes with
    // pending work, mapping changes that invalidated retained proofs.
    counts: [u64; 8],
}

impl State {
    pub(super) fn begin(&mut self) {
        self.epoch = enabled().then(watch::changes);
    }

    pub(super) fn end(&mut self) {
        self.retained_epoch = None;
        for (total, count) in TOTAL.iter().zip(&mut self.counts) {
            if *count != 0 {
                total.fetch_add(std::mem::take(count), Relaxed);
            }
        }
    }
}

pub(super) fn log(frames: f64) {
    if !enabled() || frames <= 0.0 {
        return;
    }
    let [scoped, full, buffers, textures, ahead, checked, cache_only, remaps] =
        TOTAL.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames);
    if scoped + full > 0.0 {
        tracing::info!(
            "known title writes per frame (VICTORY_SCOPED_WRITES): {scoped:.1} scoped, {full:.1} full fallbacks; pending reads deferred {buffers:.1} buffers / {textures:.1} textures; refresh proofs retained at writes {ahead:.1} buffers / {checked:.1} textures; {cache_only:.1} cache-only writes with pending reads, {remaps:.1} remap invalidations"
        );
    }
}

/// Holds a mapping stable only while the CPU actually writes. When a copy
/// could materialize pages itself, pending reads were all drained before it.
pub(super) struct Write {
    epoch: u64,
    _pin: Option<watch::Reading>,
}

fn overlaps(from: usize, to: usize, dst: usize, end: usize, aliases: &[usize]) -> bool {
    if to < from || end < dst {
        return true;
    }
    if from == to || dst == end {
        return false;
    }
    if from < end && dst < to {
        return true;
    }
    aliases
        .iter()
        .any(|&page| page < to && (from < page || from - page < watch::PAGE))
}

impl Batch {
    pub(super) fn title_wrote(&mut self, dst: usize, len: usize) -> Option<Write> {
        self.title_wrote_as(enabled(), dst, len)
    }

    pub(super) fn title_wrote_as(&mut self, scoped: bool, dst: usize, len: usize) -> Option<Write> {
        if !scoped {
            self.title_written();
            return None;
        }
        // A front pass can still be running when callers use this barrier
        // directly. Never partition or forget its proofs before joining it.
        self.join_front();
        if len == 0
            || (self.refreshes.is_empty()
                && self.due.is_empty()
                && self.ahead.is_empty()
                && self.textures.is_empty()
                && self.last_ahead.0 == 0)
        {
            return None;
        }
        let epoch = watch::changes();
        let aliases = if epoch.is_multiple_of(2) && self.scoped.epoch.is_none_or(|old| old == epoch) {
            watch::scoped_write_aliases(dst, len)
        } else {
            None
        };
        let Some(aliases) = aliases else {
            self.full_write_fallback();
            return None;
        };

        let has_reads = !self.refreshes.is_empty() || !self.due.is_empty();
        let pin = if has_reads && watch::can_pin_scoped_copy() {
            self.flush_touching(dst, len, &aliases);
            // Join all helpers before taking the short-lived pin. Some
            // helpers take their own mapping read lock. If a remap began
            // between lookup and pinning, drain every survivor before write.
            let pin = watch::title_memory_reading_now();
            if pin.is_none() || watch::changes() != epoch {
                drop(pin);
                self.full_write_fallback();
                return None;
            }
            self.scoped.counts[2] += self.refreshes.len() as u64;
            self.scoped.counts[3] += self.due.len() as u64;
            pin
        } else {
            // Source or destination materialization may itself need the
            // mapping write lock. Do not hold a read lock across that copy.
            if has_reads {
                self.flush();
                self.scoped.counts[6] += 1;
            }
            None
        };
        self.invalidate_written(dst, len, &aliases);
        self.scoped.epoch = Some(epoch);
        self.scoped.retained_epoch = (!self.ahead.is_empty() || !self.textures.is_empty()).then_some(epoch);
        self.scoped.counts[0] += 1;
        self.scoped.counts[4] += self.ahead.len() as u64;
        self.scoped.counts[5] += self.textures.len() as u64;
        Some(Write { epoch, _pin: pin })
    }

    pub(super) fn finish_title_write(&mut self, write: Option<Write>) {
        if let Some(write) = write
            && watch::changes() != write.epoch
        {
            // An unpinned write may have changed its own mapping. All
            // pending reads were drained before that write, so only cached
            // proofs can survive here.
            self.forget_scoped_proofs();
        }
    }

    fn full_write_fallback(&mut self) {
        self.title_written();
        self.scoped.epoch = Some(watch::changes());
        self.scoped.counts[1] += 1;
    }

    pub(super) fn check_scoped_proofs(&mut self) {
        if self.scoped.retained_epoch.is_some_and(|before| watch::changes() != before) {
            self.forget_scoped_proofs();
        }
    }

    fn forget_scoped_proofs(&mut self) {
        self.ahead.clear();
        self.textures.clear();
        self.last_ahead = (0, 0, 0);
        self.scoped.retained_epoch = None;
        self.scoped.counts[7] += 1;
    }

    pub(super) fn invalidate_written(&mut self, dst: usize, len: usize, aliases: &[usize]) {
        let end = dst.wrapping_add(len);
        self.ahead.retain(|_, (from, to)| !overlaps(*from, *to, dst, end, aliases));
        let (_, from, to) = self.last_ahead;
        if overlaps(from, to, dst, end, aliases) {
            self.last_ahead = (0, 0, 0);
        }
        self.textures.retain(|_, (from, to)| !overlaps(*from, *to, dst, end, aliases));
    }

    fn flush_touching(&mut self, dst: usize, len: usize, aliases: &[usize]) {
        let end = dst.wrapping_add(len);
        let mut later_due = std::mem::take(&mut self.scoped.later_due);
        if !self.due.is_empty() {
            later_due.extend(self.due.extract_if(.., |staging| {
                let (from, to) = staging.scoped_read_range();
                !overlaps(from, to, dst, end, aliases)
            }));
            self.refresh_textures();
            self.due.append(&mut later_due);
        }
        self.scoped.later_due = later_due;

        if self.refreshes.is_empty() {
            return;
        }
        let mut later = std::mem::take(&mut self.scoped.later);
        later.extend(self.refreshes.extract_if(.., |(shadow, _, _)| {
            // A small request can cause a wider refresh. The entire host
            // shadow is the conservative bound on title bytes it may read.
            let (from, len) = shadow.span();
            let from = from as usize;
            !overlaps(from, from.wrapping_add(len as usize), dst, end, aliases)
        }));
        if self.refreshes.is_empty() {
            // All survived, still in original order. Every index is valid.
            std::mem::swap(&mut self.refreshes, &mut later);
            self.scoped.later = later;
            return;
        }
        self.flush_buffers();
        self.refreshes.append(&mut later);
        self.scoped.later = later;
        for (at, (shadow, ..)) in self.refreshes.iter().enumerate() {
            self.index.insert(Arc::as_ptr(shadow) as usize, at);
        }
    }
}
