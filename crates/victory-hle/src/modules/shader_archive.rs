//! Turn completed reads of the indexed shader archive into shader availability hints.
//! Only offsets, lengths and full container hashes cross the I/O boundary.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
};

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("VICTORY_ASSET_PIPELINES").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    volume: u32,
    file: u64,
    written: u64,
    size: u64,
}

impl Stamp {
    fn of(file: &File) -> Option<Self> {
        // SAFETY: the File owns a live handle and info is a writable structure.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
                return None;
            }
            let pair = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
            let id = pair(info.nFileIndexHigh, info.nFileIndexLow);
            (id != 0).then(|| Self {
                volume: info.dwVolumeSerialNumber,
                file: id,
                written: pair(
                    info.ftLastWriteTime.dwHighDateTime,
                    info.ftLastWriteTime.dwLowDateTime,
                ),
                size: pair(info.nFileSizeHigh, info.nFileSizeLow),
            })
        }
    }
}

struct Record {
    begin: u64,
    end: u64,
    hash: [u8; 32],
}
struct Index {
    stamp: Stamp,
    records: Vec<Record>,
}
struct Span {
    stamp: Stamp,
    begin: u64,
    end: u64,
}

impl Index {
    fn load(path: &Path) -> io::Result<Self> {
        const LIMIT: u64 = 16 << 20;
        let mut bytes = Vec::new();
        File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize shader range index",
            ));
        }
        Self::parse(&bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid shader archive range index",
            )
        })
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let (header, body) = bytes.split_at_checked(40)?;
        if &header[..8] != b"WASPSO01" {
            return None;
        }
        let u32_at = |b: &[u8]| u32::from_le_bytes(b.try_into().expect("four bytes"));
        let u64_at = |b: &[u8]| u64::from_le_bytes(b.try_into().expect("eight bytes"));
        let stamp = Stamp {
            volume: u32_at(&header[8..12]),
            file: u64_at(&header[12..20]),
            written: u64_at(&header[20..28]),
            size: u64_at(&header[28..36]),
        };
        let count = u32_at(&header[36..40]) as usize;
        if stamp.file == 0 || count == 0 || count.checked_mul(48)? != body.len() {
            return None;
        }
        let mut records = Vec::with_capacity(count);
        let mut previous_end = 0;
        for row in body.chunks_exact(48) {
            let (begin, end) = (u64_at(&row[..8]), u64_at(&row[8..16]));
            if begin < previous_end || end <= begin || end > stamp.size {
                return None;
            }
            records.push(Record {
                begin,
                end,
                hash: row[16..].try_into().ok()?,
            });
            previous_end = end;
        }
        Some(Self { stamp, records })
    }
}

#[derive(Default)]
struct Coverage {
    intervals: BTreeMap<u64, u64>,
    announced: HashSet<[u8; 32]>,
}

impl Coverage {
    fn record(&mut self, index: &Index, span: Span, mut announce: impl FnMut([u8; 32]) -> bool) {
        if span.stamp != index.stamp || span.begin >= span.end || span.end > index.stamp.size {
            return;
        }
        let (mut begin, mut end) = (span.begin, span.end);
        if let Some((&a, &b)) = self.intervals.range(..=begin).next_back()
            && b >= begin
        {
            self.intervals.remove(&a);
            begin = a;
            end = b.max(end);
        }
        while let Some((&a, &b)) = self.intervals.range(begin..=end).next() {
            self.intervals.remove(&a);
            end = end.max(b);
        }
        // Forget fragmented history under pressure. This can only miss a hint.
        if self.intervals.len() >= 4096 {
            self.intervals.clear();
        }
        self.intervals.insert(begin, end);

        let first = index.records.partition_point(|r| r.end <= span.begin);
        for rec in index.records[first..]
            .iter()
            .take_while(|r| r.begin < span.end)
        {
            if rec.begin >= begin
                && rec.end <= end
                && !self.announced.contains(&rec.hash)
                && announce(rec.hash)
            {
                self.announced.insert(rec.hash);
            }
        }
    }
}

type Sender = SyncSender<Span>;
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn sender() -> Option<&'static Sender> {
    static TX: OnceLock<Option<Sender>> = OnceLock::new();
    TX.get_or_init(|| {
        let path = PathBuf::from(std::env::var_os("VICTORY_ASSET_PIPELINE_INDEX")?);
        let (tx, rx) = sync_channel::<Span>(512);
        std::thread::Builder::new()
            .name("whiplash-shader-reads".into())
            .spawn(move || {
                let index = match Index::load(&path) {
                    Ok(index) => index,
                    Err(error) => {
                        tracing::warn!(%error, ?path, "shader archive index unavailable");
                        return;
                    }
                };
                let mut coverage = Coverage::default();
                let mut reads = 0u64;
                let mut stale = false;
                for span in rx {
                    if span.stamp != index.stamp {
                        if !stale {
                            tracing::warn!(
                                "shader archive identity changed; rebuild the range index"
                            );
                            stale = true;
                        }
                        continue;
                    }
                    coverage.record(&index, span, victory_gpu::shader_asset_ready);
                    reads += 1;
                    if reads.is_power_of_two() {
                        tracing::info!(
                            reads,
                            shaders = coverage.announced.len(),
                            dropped = DROPPED.load(Ordering::Relaxed),
                            "completed shader archive reads for pipeline prefetch"
                        );
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}

pub(crate) fn observe_read(file: &File, offset: u64, bytes: u64) {
    if !enabled() || bytes == 0 {
        return;
    }
    let Some(tx) = sender() else {
        return;
    };
    let Some(end) = offset.checked_add(bytes) else {
        return;
    };
    let Some(stamp) = Stamp::of(file) else {
        return;
    };
    if tx
        .try_send(Span {
            stamp,
            begin: offset,
            end,
        })
        .is_err()
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_only_completed_bytes_from_the_same_archive_and_retries_a_busy_worker() {
        let stamp = Stamp {
            volume: 4,
            file: 5,
            written: 6,
            size: 500,
        };
        let records = vec![
            Record {
                begin: 100,
                end: 200,
                hash: [1; 32],
            },
            Record {
                begin: 210,
                end: 320,
                hash: [2; 32],
            },
        ];
        let index = Index { stamp, records };
        let mut coverage = Coverage::default();
        let mut events = Vec::new();
        let mut note = |stamp, begin, end, accepted| {
            coverage.record(&index, Span { stamp, begin, end }, |h| {
                events.push(h[0]);
                accepted
            })
        };
        note(stamp, 151, 250, true);
        note(
            Stamp {
                written: 7,
                ..stamp
            },
            100,
            151,
            true,
        );
        note(stamp, 100, 150, true);
        note(stamp, 150, 151, false);
        note(stamp, 111, 112, true);
        note(stamp, 250, 320, true);
        note(stamp, 100, 320, true);
        assert_eq!(events, [1, 1, 2]);
    }

    #[test]
    fn invalid_or_truncated_offset_tables_are_rejected() {
        let mut header = [0u8; 40];
        header[..8].copy_from_slice(b"WASPSO01");
        header[12..20].copy_from_slice(&1u64.to_le_bytes());
        header[28..36].copy_from_slice(&100u64.to_le_bytes());
        header[36..40].copy_from_slice(&1u32.to_le_bytes());
        let mut data = header.to_vec();
        let mut row = [0u8; 48];
        row[8..16].copy_from_slice(&100u64.to_le_bytes());
        data.extend(row);
        assert!(Index::parse(&data).is_some());
        assert!(Index::parse(&data[..data.len() - 1]).is_none());
        data[48] = 101;
        assert!(Index::parse(&data).is_none());
        data[48] = 100;
        data[36..40].copy_from_slice(&2u32.to_le_bytes());
        data.extend(row);
        assert!(Index::parse(&data).is_none());
    }

    #[test]
    #[ignore = "reads the selected local archive and its generated range index"]
    fn physical_archive_notifies_after_the_second_half_of_a_real_record() {
        use std::os::windows::fs::FileExt;
        let file = File::open(std::env::var_os("VICTORY_TEST_SHADER_ARCHIVE").unwrap()).unwrap();
        let index = Index::load(Path::new(
            &std::env::var_os("VICTORY_ASSET_PIPELINE_INDEX").unwrap(),
        ))
        .unwrap();
        let stamp = Stamp::of(&file).unwrap();
        assert!(stamp == index.stamp);
        let record = &index.records[0];
        let mid = (record.begin + record.end) / 2;
        let mut coverage = Coverage::default();
        let mut notified = Vec::new();
        for (from, to) in [(mid, record.end), (record.begin, mid)] {
            let mut data = vec![0; usize::try_from(to - from).unwrap()];
            let n = file.seek_read(&mut data, from).unwrap();
            assert_eq!(n, data.len());
            coverage.record(
                &index,
                Span {
                    stamp,
                    begin: from,
                    end: from + n as u64,
                },
                |h| {
                    notified.push(h);
                    true
                },
            );
            if from == mid {
                assert!(notified.is_empty());
            }
        }
        assert_eq!(notified, [record.hash]);
        println!(
            "archive {} bytes; exact indexed record {}..{}; notifications before/after completion: 0/1",
            stamp.size, record.begin, record.end
        );
    }
}
