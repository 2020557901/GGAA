use super::{Batch, DXGI_ADAPTER_FLAG_SOFTWARE, host};
use crate::shadow::Shadow;
use std::sync::Arc;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};

const BLOCK: usize = 64 << 10;
const SIZE: usize = 2048;

// Two real views of the same section. The second physical block supplies a
// disjoint resource; only the first physical block is ever written through an alias.
struct Views {
    at: [usize; 2],
    handle: usize,
}

impl Views {
    fn new() -> Self {
        let len = 2 * BLOCK;
        // SAFETY: this process owns the pagefile-backed section and both views.
        unsafe {
            let handle = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                len as u32,
                std::ptr::null(),
            );
            assert!(!handle.is_null());
            let at = std::array::from_fn(|_| {
                MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, len).Value as usize
            });
            assert!(at[0] != 0 && at[1] != 0 && at[0] != at[1]);
            crate::title_memory_section(handle as usize, len as u64, true);
            for addr in at {
                crate::title_memory_remapped(addr, len);
                crate::title_memory_view(addr, len, handle as usize, 0);
            }
            Self {
                at,
                handle: handle as usize,
            }
        }
    }

    fn set(&self, offset: usize, bytes: &[u8]) {
        assert!(offset <= 2 * BLOCK && bytes.len() <= 2 * BLOCK - offset);
        // SAFETY: the first writable mapping is live until this object drops.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (self.at[0] + offset) as *mut u8,
                bytes.len(),
            )
        };
    }
}

impl Drop for Views {
    fn drop(&mut self) {
        // Use the same invalidation notifications as an unmapping title.
        for addr in self.at {
            crate::title_memory_unmapping(addr, 2 * BLOCK);
            // SAFETY: each address belongs to the live view created above.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: addr as *mut _,
                })
            };
            crate::title_memory_remapped(addr, 2 * BLOCK);
        }
        crate::title_memory_section_gone(self.handle);
        // SAFETY: this fixture owns the section handle.
        unsafe { CloseHandle(self.handle as _) };
    }
}

struct Asked;
impl Drop for Asked {
    fn drop(&mut self) {
        crate::watch::ask_once_end();
    }
}

fn pattern(seed: u8) -> Vec<u8> {
    (0..SIZE)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add((i / 19) as u8 ^ seed)
        })
        .collect()
}

/// Exercise the actual batching and refresh implementation with either byte-backed
/// test shadows or mapped D3D12 shadows; the reader determines the device boundary.
fn replay(
    views: &Views,
    scoped: bool,
    shadows: &[Arc<Shadow>; 3],
    mut read: impl FnMut(usize, &Arc<Shadow>) -> Vec<u8>,
) -> [Vec<u8>; 3] {
    let [direct, alias] = views.at;
    let independent = direct + BLOCK;
    let addresses = [direct, alias, independent];
    let mut changed = pattern(0x51);
    let other = pattern(0x17);
    views.set(0, &changed);
    views.set(BLOCK, &other);
    crate::watch::wrote(direct, SIZE);
    crate::watch::wrote(independent, SIZE);
    crate::watch::ask_once(&addresses.map(|a| (a, a + SIZE)));
    let _asked = Asked;
    let mut batch = Batch::default();
    let retained = Arc::new(1u8);
    assert!(batch.texture_due_range(&retained, independent, independent + SIZE));
    for (shadow, addr) in shadows.iter().zip(addresses) {
        batch.add(shadow, addr, SIZE);
    }
    // Known destination, strictly inside the first two views; using only
    // the virtual address here would miss the second shadow.
    const AT: usize = 127;
    const REPLACE: [u8; 7] = [0x8a, 0x81, 0x29, 0xa8, 0x51, 0x4b, 0x2e];
    let write = batch.title_wrote_as(scoped, direct + AT, REPLACE.len());
    assert_eq!(
        write.is_some(),
        scoped,
        "the known physical destination was proven"
    );
    assert_eq!(
        batch.refreshes.len(),
        usize::from(scoped && crate::watch::can_pin_scoped_copy()),
        "disjoint shadow can wait"
    );
    views.set(AT, &REPLACE);
    batch.finish_title_write(write);
    crate::watch::wrote(direct + AT, REPLACE.len());
    assert_eq!(
        batch.texture_due_range(&retained, independent, independent + SIZE),
        !scoped,
        "even when all pending reads must drain, a completed disjoint texture proof survives"
    );
    // After the title mutation, both *old* refreshes must still yield the
    // original image, even through the alias. No later refresh has run yet.
    assert_eq!(read(0, &shadows[0]), changed);
    assert_eq!(read(1, &shadows[1]), changed);
    changed[AT..AT + REPLACE.len()].copy_from_slice(&REPLACE);
    for (shadow, addr) in shadows.iter().zip(addresses) {
        batch.add(shadow, addr, SIZE);
    }
    // No valid physical footprint for this address; drain before the next
    // mutation. It catches an implementation that treats unknown as disjoint.
    let write = batch.title_wrote_as(scoped, usize::MAX - 2, 16);
    assert!(
        write.is_none(),
        "an overflowing address must use the full barrier"
    );
    assert!(batch.refreshes.is_empty() && batch.index.is_empty());
    views.set(AT, &[0xce; REPLACE.len()]);
    batch.finish_title_write(write);
    crate::watch::wrote(direct + AT, REPLACE.len());
    batch.flush();
    let final_bytes = std::array::from_fn(|i| read(i, &shadows[i]));
    assert_eq!(final_bytes[0], changed);
    assert_eq!(final_bytes[1], changed);
    assert_eq!(final_bytes[2], other);
    final_bytes
}

#[test]
fn broad_and_scoped_refreshes_preserve_aliases_history_and_neighbors() {
    let _lock = crate::watch::lock_standing_asking();
    let runs = [false, true].map(|scoped| {
        let views = Views::new();
        let mut mirrors = std::array::from_fn::<_, 3, _>(|_| vec![0xd5; SIZE]);
        let addresses = [views.at[0], views.at[1], views.at[0] + BLOCK];
        let shadows = std::array::from_fn(|i| {
            Shadow::unbacked(
                addresses[i] as u64,
                mirrors[i].as_mut_ptr(),
                SIZE as u64,
                false,
            )
        });
        replay(&views, scoped, &shadows, |i, _| mirrors[i].clone())
    });
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn invalidation_covers_last_hit_half_open_edges_and_physical_aliases() {
    let mut batch = Batch::default();
    let staging = [Arc::new(0u8), Arc::new(1u8), Arc::new(2u8), Arc::new(3u8)];
    let ranges = [
        (0x20_0000, 0x20_0100),
        (0x20_0100, 0x20_0200),
        (0x30_0000, 0x30_0100),
        (0x50_0000, 0x50_0100),
    ];
    for (i, &(start, end)) in ranges.iter().enumerate() {
        assert!(batch.texture_due_range(&staging[i], start, end));
        batch.ahead.insert(i + 1, (start, end));
    }
    batch.last_ahead = (3, ranges[2].0, ranges[2].1);
    batch.invalidate_written(0x20_00f8, 8, &[0x30_0000]);
    for (i, &(start, end)) in ranges.iter().enumerate() {
        let changed = i == 0 || i == 2;
        assert_eq!(batch.texture_due_range(&staging[i], start, end), changed);
        assert_eq!(batch.ahead.contains_key(&(i + 1)), !changed);
    }
    assert_ne!(batch.last_ahead.0, 3);
}

#[test]
fn a_mapping_change_during_or_after_an_unpinned_write_drops_retained_proofs() {
    let _lock = crate::watch::lock_standing_asking();
    let views = Views::new();
    let copy = Arc::new(1u8);
    let at = views.at[0] + BLOCK;
    for change_during in [false, true] {
        let mut batch = Batch::default();
        assert!(batch.texture_due_range(&copy, at, at + SIZE));
        let write = batch.title_wrote_as(true, views.at[0], 8);
        assert!(write.is_some());
        assert!(!batch.texture_due_range(&copy, at, at + SIZE));
        if change_during {
            drop(crate::title_memory_remapping());
        }
        batch.finish_title_write(write);
        if !change_during {
            drop(crate::title_memory_remapping());
            batch.check_scoped_proofs();
        }
        assert!(batch.texture_due_range(&copy, at, at + SIZE));
    }
}

#[test]
fn becoming_exact_after_a_known_write_requires_a_fresh_texture_check() {
    let _lock = crate::watch::lock_standing_asking();
    let views = Views::new();
    let tex = Arc::new(1u8);
    let at = views.at[0] + BLOCK;
    let mut batch = Batch::default();
    assert!(batch.texture_due_range(&tex, at, at + SIZE));
    let write = batch.title_wrote_as(true, views.at[0], 8);
    assert!(write.is_some());
    batch.finish_title_write(write);
    assert!(!batch.texture_due_range(&tex, at, at + SIZE));
    assert!(batch.texture_due_range(&tex, usize::MAX, 0));
    assert!(!batch.texture_due_range(&tex, usize::MAX, 0));
    let write = batch.title_wrote_as(true, views.at[0] + 16, 4);
    batch.finish_title_write(write);
    assert!(batch.texture_due_range(&tex, usize::MAX, 0));
}

#[test]
fn disjoint_titles_keep_their_texture_checks_across_known_writes() {
    let _lock = crate::watch::lock_standing_asking();
    let views = Views::new();
    let stages: Vec<_> = (0..48).map(Arc::new).collect();
    // Twelve genuine title-write boundaries; each write intersects one of
    // 48 textures. Count fresh checks, without charging hypothetical hash times.
    let checks = [false, true].map(|scoped| {
        let mut batch = Batch::default();
        let mut count = 0;
        for pass in 0..=12 {
            if pass > 0 {
                let offset = 128 * pass + 8;
                let write = batch.title_wrote_as(scoped, views.at[0] + offset, 8);
                views.set(offset, &[pass as u8; 8]);
                batch.finish_title_write(write);
                crate::watch::wrote(views.at[0] + offset, 8);
            }
            for (i, tex) in stages.iter().enumerate() {
                let at = views.at[0] + 128 * i;
                count += usize::from(batch.texture_due_range(tex, at, at + 64));
            }
        }
        count
    });
    assert_eq!(checks, [624, 60]);
    eprintln!(
        "48 slots, 12 writes: texture checks broad={} scoped={}",
        checks[0], checks[1]
    );
}

#[test]
#[ignore = "requires a hardware D3D12 adapter; run alone, with --ignored --nocapture"]
fn graphics_adapter_readback_matches_broad_flush_and_expected_bytes() {
    let gpu = host().expect("hardware D3D12 is required for this readback");
    let adapter = gpu
        .adapter
        .as_ref()
        .expect("DXGI adapter for active D3D12 device");
    // SAFETY: read-only query on the live D3D12 adapter.
    let desc = unsafe { adapter.GetDesc1() }.expect("DXGI adapter description");
    assert_eq!(
        desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32,
        0,
        "WARP cannot validate the hardware path"
    );
    eprintln!(
        "scoped title write GPU readback: {}; pending reads may cross a known write = {}",
        String::from_utf16_lossy(&desc.Description).trim_end_matches('\0'),
        crate::watch::can_pin_scoped_copy()
    );
    let _lock = crate::watch::lock_standing_asking();
    let runs = [false, true].map(|scoped| {
        let views = Views::new();
        let shadows = [views.at[0], views.at[1], views.at[0] + BLOCK].map(|at| {
            crate::shadow::exact(at as u64, SIZE as u64)
                .expect("allocate actual D3D12 mapped shadow")
        });
        replay(&views, scoped, &shadows, |_, shadow| {
            let mut bytes = vec![0xd5; SIZE];
            assert!(
                gpu.readback_buffer_now(&shadow.buffer, 0, &mut bytes),
                "D3D12 fenced copy/readback failed"
            );
            bytes
        })
    });
    assert_eq!(runs[0], runs[1]);
}
