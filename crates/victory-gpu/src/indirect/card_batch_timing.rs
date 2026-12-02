use crate::host::card_batch::{JobTable, Program, Recorder};
use crate::shadow::CardSpan;
use std::time::Instant;

const PIECE_BYTES: u32 = 64 << 10;
const HASH_RUNS: usize = 200;
const COMPARE_RUNS: usize = 335;

struct BufferPair {
    _data: ID3D12Resource,
    _hashes: ID3D12Resource,
    data_gpu: u64,
    hashes_gpu: u64,
    size: u32,
}

struct Item {
    buffer: usize,
    mode: u32,
    span: CardSpan,
    output: u32,
}

// Hash ranges arrive grouped per dirty buffer. Compare ranges arrive individually.
// Each group contains ascending, disjoint pieces with a one-piece gap.
fn items(runs: usize, widths: &[usize], comparing: bool) -> Vec<Item> {
    let mut out = Vec::with_capacity(runs);
    for (buffer, &width) in widths.iter().cycle().enumerate() {
        for i in 0..width.min(runs - out.len()) {
            let piece = 2 * i as u32;
            let mode = if !comparing {
                0
            } else if buffer % 3 == 0 {
                1
            } else {
                2
            };
            out.push(Item {
                buffer,
                mode,
                span: CardSpan {
                    first: piece,
                    pieces: 1,
                    skew: 0,
                    from: piece * PIECE_BYTES,
                    to: (piece + 1) * PIECE_BYTES,
                },
                output: out.len() as u32,
            });
        }
        if out.len() == runs {
            break;
        }
    }
    out
}

struct Sample {
    us: f64,
    calls: u64,
}

struct Frame<'a> {
    gpu: &'a WarpHarness,
    program: Program,
    differs_gpu: u64,
    buffers: Vec<BufferPair>,
    hash: Vec<Item>,
    compare: Vec<Item>,
}

impl Frame<'_> {
    // Production resource addresses are available here in both paths. This timer
    // covers scanning the compare run boundaries, job table filling, binding and
    // recording actual D3D12 calls, and closing the two lists. No list is executed.
    fn sample(&self, mut table: Option<&mut JobTable>) -> Sample {
        if let Some(t) = table.as_deref_mut() {
            t.reset();
        }
        let mut us = 0.0;
        let mut calls = 0;
        for (comparing, items) in [(false, &self.hash), (true, &self.compare)] {
            let batch = table.is_some();
            // SAFETY: the list is closed and was never submitted; all resource
            // addresses and job ranges refer to allocations live for the sample.
            unsafe {
                self.gpu.allocator.Reset().unwrap();
                self.gpu.list.Reset(&self.gpu.allocator, None).unwrap();
                let start = Instant::now();
                let mut rec = Recorder::new(
                    &self.gpu.list,
                    &self.program,
                    table.as_deref_mut(),
                    self.differs_gpu,
                );
                if comparing && !batch {
                    for item in items {
                        let b = &self.buffers[item.buffer];
                        rec.record(
                            b.data_gpu,
                            b.hashes_gpu,
                            b.size,
                            item.mode,
                            std::iter::once((&item.span, item.output)),
                        );
                    }
                } else {
                    for group in items.chunk_by(|a, b| a.buffer == b.buffer && a.mode == b.mode) {
                        let first = &group[0];
                        let b = &self.buffers[first.buffer];
                        rec.record(
                            b.data_gpu,
                            b.hashes_gpu,
                            b.size,
                            first.mode,
                            group.iter().map(|i| (&i.span, i.output)),
                        );
                    }
                }
                calls += rec.dispatches;
                assert_eq!(rec.runs, items.len() as u64);
                self.gpu.list.Close().unwrap();
                us += start.elapsed().as_secs_f64() * 1e6;
            }
        }
        Sample { us, calls }
    }
}

#[test]
#[ignore = "CPU recording benchmark; requires a D3D12 adapter"]
fn card_batch_cpu_recording() {
    let software = std::env::var_os("VICTORY_CARD_BATCH_TIMING_WARP").is_some();
    let gpu = WarpHarness::on(software).expect("requested D3D12 adapter");
    // SAFETY: the adapter comes from the device's own LUID; its name is UTF-16.
    let name = unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory
            .EnumAdapterByLuid(gpu.device.GetAdapterLuid())
            .unwrap();
        let desc = adapter.GetDesc1().unwrap();
        String::from_utf16_lossy(
            &desc.Description[..desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len())],
        )
    };
    println!(
        "adapter={name} hash_ranges={HASH_RUNS} compare_ranges={COMPARE_RUNS} pieces_per_range=1; no GPU execution"
    );
    let legacy = compile_cs(&gpu.device, crate::host::CARD_COMPARE).unwrap();
    let batch = compile_cs(&gpu.device, crate::host::CARD_COMPARE_BATCH).unwrap();
    let cap = (HASH_RUNS + COMPARE_RUNS) as u32;
    let (resource, mapped, _) = gpu.upload_buffer(u64::from(cap) * 8);
    let mut table = JobTable::new(
        Program {
            root: batch.root,
            pso: batch.pso,
        },
        resource,
        mapped,
        cap,
    );
    let differs = gpu.default_uav((COMPARE_RUNS * 4) as u64);
    // SAFETY: the harness creates an open list; no commands are in flight.
    unsafe { gpu.list.Close().unwrap() };
    for (scenario, widths) in [
        ("groups-of-eight", &[8usize][..]),
        ("mixed-groups", &[1, 1, 2, 7, 3, 1, 1, 9][..]),
        ("singletons", &[1][..]),
    ] {
        let hash = items(HASH_RUNS, widths, false);
        let compare = items(COMPARE_RUNS, widths, true);
        let buffers: Vec<_> = (0..=compare.last().unwrap().buffer)
            .map(|i| {
                let size = 2 * widths[i % widths.len()] as u32 * PIECE_BYTES;
                let data = gpu.default_uav(u64::from(size));
                let hashes = gpu.default_uav(u64::from(size / PIECE_BYTES) * 16);
                // SAFETY: both resources are live and have GPU addresses.
                let (data_gpu, hashes_gpu) =
                    unsafe { (data.GetGPUVirtualAddress(), hashes.GetGPUVirtualAddress()) };
                BufferPair {
                    _data: data,
                    _hashes: hashes,
                    data_gpu,
                    hashes_gpu,
                    size,
                }
            })
            .collect();
        let frame = Frame {
            gpu: &gpu,
            program: Program {
                root: legacy.root.clone(),
                pso: legacy.pso.clone(),
            },
            // SAFETY: retained until all command lists are discarded.
            differs_gpu: unsafe { differs.GetGPUVirtualAddress() },
            buffers,
            hash,
            compare,
        };
        let mut samples = [Vec::new(), Vec::new()];
        let mut counts = [0, 0];
        for round in 0..80 {
            for use_batch in [round % 2 == 0, round % 2 != 0] {
                let sample = frame.sample(use_batch.then_some(&mut table));
                let idx = usize::from(use_batch);
                if round >= 16 {
                    samples[idx].push(sample.us);
                }
                if round > 0 {
                    assert_eq!(counts[idx], sample.calls);
                }
                counts[idx] = sample.calls;
            }
        }
        assert_eq!(counts[0], (HASH_RUNS + COMPARE_RUNS) as u64);
        if scenario == "singletons" {
            assert_eq!(counts[0], counts[1]);
        } else {
            assert!(counts[1] < counts[0]);
        }
        for series in &mut samples {
            series.sort_by(f64::total_cmp);
        }
        println!(
            "{scenario} dispatches={}/{} adapter_record_median_us={:.2}/{:.2} p95_us={:.2}/{:.2} samples=64_per_mode",
            counts[0],
            counts[1],
            (samples[0][31] + samples[0][32]) / 2.0,
            (samples[1][31] + samples[1][32]) / 2.0,
            samples[0][60],
            samples[1][60]
        );
    }
}
