use super::*;
use std::collections::VecDeque;
use std::sync::Arc;

#[test]
#[ignore = "requires a hardware D3D12 upload buffer"]
fn mixed_upload_cpu_time() {
    let host = host().expect("D3D12 host");
    let _desc = unsafe { host.adapter.as_ref().unwrap().GetDesc1().unwrap() };
    assert_eq!(_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, 0);
    for mib in [1, 3, 5, 8] {
        let mut source = vec![0x91u8; (mib << 20) + (1 << 20)];
        let at = source.as_mut_ptr();
        let dirty = [(Shadow::unbacked(at as u64, at, source.len() as u64, false), {
            let mut ranges = (0..32768).map(|i| (i * 16, i * 16 + 8)).collect::<Vec<_>>();
            ranges.extend((0..mib * 64).map(|i| ((1 << 20) + i * 16384, (1 << 20) + (i + 1) * 16384)));
            ranges
        })];
        let mut plan = SendPlan::take(true);
        let size = plan.prepare(dirty.iter().map(|(_, ranges)| ranges.as_slice()));
        let memory = memory(host, size).unwrap();
        let (mut moves, mut work) = (Vec::new(), Vec::new());
        let fill = |parallel: bool, moves: &mut Vec<Move>, work: &mut Vec<WordJob>| {
            // SAFETY: the data and its mapped destination outlive the joined workers.
            unsafe { fill_upload(memory.data, &dirty, &plan, moves, work, parallel) };
            moves.clear();
            work.clear();
        };
        for _ in 0..12 {
            fill(false, &mut moves, &mut work);
            fill(true, &mut moves, &mut work);
        }
        let mut times = [Vec::new(), Vec::new()];
        for i in 0..101 {
            for mode in [i % 2, 1 - i % 2] {
                let start = std::time::Instant::now();
                for _ in 0..4 {
                    fill(mode != 0, &mut moves, &mut work);
                }
                times[mode].push(start.elapsed().as_secs_f64() * 1e6 / 4.0);
            }
        }
        times.iter_mut().for_each(|samples| samples.sort_by(f64::total_cmp));
        eprintln!("{mib} MiB + 65536 words CPU us p10/p50/p90: staged {:.1}/{:.1}/{:.1}, combined {:.1}/{:.1}/{:.1}",
            times[0][10], times[0][50], times[0][90], times[1][10], times[1][50], times[1][90]);
        give_back(memory);
    }
}

const CHECK: usize = 5 << 20;
const BUFFERS: usize = 3;
const FRAMES: usize = 3;
type Dirty = Vec<(Arc<Shadow>, Vec<(usize, usize)>)>;

struct Title(Box<[u8]>);

impl Title {
    fn new(bytes: usize) -> Self {
        let title = Self(vec![0; bytes].into_boxed_slice());
        let at = title.0.as_ptr() as usize;
        crate::shadow::register(at, at as u64, bytes as u64);
        title
    }

    fn shadow(&self) -> Arc<Shadow> {
        let copy = crate::shadow::find(self.0.as_ptr() as u64, self.0.len() as u64).unwrap();
        assert!(copy.carded(), "test needs distinct CPU and GPU sides");
        copy
    }
}

impl Drop for Title {
    fn drop(&mut self) {
        let at = self.0.as_ptr() as usize;
        crate::shadow::unregister(at, at as u64);
    }
}

fn prepare(host: &Host, frame: usize, copies: &[Arc<Shadow>], expected: &mut [u8]) -> (Own, Dirty) {
    let mut dirty = Vec::new();
    for (i, copy) in copies.iter().enumerate() {
        // Move the empty resource into a different position on each submission.
        let ranges = match (i + frame) % BUFFERS {
            0 => {
                let mut runs = vec![(12, 1024), (1200, 1208)];
                runs.extend((0..RUNS_AT_A_TIME + 3).map(|word| (2048 + word * 8, 2052 + word * 8)));
                runs
            }
            1 => vec![(4, 12), (2048, CHECK - 32), (CHECK - 16, CHECK)],
            _ => Vec::new(),
        };
        let bytes: Vec<u8> = (0..CHECK)
            .map(|n| (n * 73 + n / 251 + frame * 31 + i * 59) as u8)
            .collect();
        // SAFETY: a live card-backed shadow with a CPU mirror of at least CHECK bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), copy.card_data().cast_mut(), CHECK)
        };
        for &(lo, hi) in &ranges {
            expected[i * CHECK + lo..i * CHECK + hi].copy_from_slice(&bytes[lo..hi]);
        }
        dirty.push((copy.clone(), ranges));
    }
    (
        take(host, &dirty).expect("packed and mapped GPU upload"),
        dirty,
    )
}

#[test]
#[ignore = "requires a hardware D3D12 adapter; run VICTORY_SEND_REUSE=0 and 1 in separate processes"]
fn upload_scratch_plans_preserve_gpu_bytes() {
    let selected = std::env::var("VICTORY_SEND_REUSE").expect("set VICTORY_SEND_REUSE=0 or 1");
    assert!(matches!(selected.as_str(), "0" | "1"));
    assert_eq!(reuse_lists(), selected == "1");
    let host = host().expect("hardware D3D12 host");
    // SAFETY: descriptor query on the selected device's own adapter.
    let desc = unsafe { host.adapter.as_ref().unwrap().GetDesc1().unwrap() };
    assert_eq!(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, 0);
    let adapter = String::from_utf16_lossy(&desc.Description);
    let resource_len = (crate::shadow::card_limits().0 as usize).max(CHECK);
    let titles: Vec<_> = (0..BUFFERS).map(|_| Title::new(resource_len)).collect();
    let copies: Vec<_> = titles.iter().map(Title::shadow).collect();
    let mut rig = crate::inplace::Rig::new(&host.device).unwrap();
    let initial = vec![0xa5; CHECK];
    for copy in &copies {
        rig.store(&copy.buffer, 0, &initial).unwrap();
    }
    let empty: Dirty = copies
        .iter()
        .map(|copy| (copy.clone(), Vec::new()))
        .collect();
    assert!(take(host, &empty).is_none());
    let stride = CHECK * BUFFERS;
    let mut expected = vec![0xa5; stride];
    let mut snapshots = Vec::new();
    let mut pending = VecDeque::new();
    let mut commands = Vec::new();
    let mut uploads = Vec::new();
    let readback = host.read_back_buffer((stride * FRAMES) as u64).unwrap();
    for frame in 0..=FRAMES {
        if frame < FRAMES {
            pending.push_back(prepare(host, frame, &copies, &mut expected));
            snapshots.extend_from_slice(&expected);
        }
        if frame == 0 {
            continue;
        }
        let (send, dirty) = pending.pop_front().unwrap();
        let list = host.new_list().unwrap();
        // SAFETY: send owns its upload buffer; this open list uses the snapshots in dirty's order.
        unsafe { send.record(host, &list.list, &dirty, |_| false) };
        list.close();
        commands.push(list);
        // Return the CPU plan here so it may be reused by prepare() while
        // the corresponding GPU upload memory remains in flight.
        uploads.push(send.memory());
        let read = host.new_list().unwrap();
        for (i, copy) in copies.iter().enumerate() {
            let offset = ((frame - 1) * stride + i * CHECK) as u64;
            // SAFETY: separate list executions let buffers decay to COMMON.
            unsafe {
                read.list
                    .CopyBufferRegion(&readback, offset, &copy.buffer, 0, CHECK as u64)
            };
        }
        read.close();
        commands.push(read);
    }
    // SAFETY: all lists are closed and allocator/buffer lifetimes span the
    // fence. Queue every upload behind a gate before letting any execute.
    let actual = unsafe {
        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let gate: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let complete: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let lists: Vec<ID3D12CommandList> = commands
            .iter()
            .map(|item| item.list.cast().unwrap())
            .collect();
        queue.Wait(&gate, 1).unwrap();
        for list in lists {
            queue.ExecuteCommandLists(&[Some(list)]);
        }
        gate.Signal(1).unwrap();
        queue.Signal(&complete, 1).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        complete.SetEventOnCompletion(1, event).unwrap();
        let waited = WaitForSingleObject(event, 10_000);
        windows::Win32::Foundation::CloseHandle(event).unwrap();
        assert_eq!(waited, WAIT_OBJECT_0);
        host.device.GetDeviceRemovedReason().unwrap();
        let mut data = std::ptr::null_mut();
        readback
            .Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: snapshots.len(),
                }),
                Some(&mut data),
            )
            .unwrap();
        let result = std::slice::from_raw_parts(data.cast::<u8>(), snapshots.len()).to_vec();
        readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        result
    };
    uploads.into_iter().for_each(give_back);
    if let Some(i) = actual.iter().zip(&snapshots).position(|(a, b)| a != b) {
        panic!(
            "frame {}, resource {}, byte {}: GPU {}, expected {}",
            i / stride,
            i % stride / CHECK,
            i % CHECK,
            actual[i],
            snapshots[i]
        );
    }
    let digest = actual.iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    let parallel = parallel_upload();
    let batches = PARALLEL_STATS[0].load(Ordering::Relaxed);
    assert_eq!(batches, if parallel { FRAMES as u64 } else { 0 });
    eprintln!(
        "upload round-trip reuse={selected} parallel={parallel} batches={batches} adapter={} PCI={:04x}:{:04x} bytes={} fnv1a={digest:016x}",
        adapter.trim_end_matches('\0'),
        desc.VendorId,
        desc.DeviceId,
        actual.len()
    );
}
