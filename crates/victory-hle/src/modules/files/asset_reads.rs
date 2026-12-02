//! Optional archive-range hints from Win32. Only an explicit file offset and
//! the original synchronous read's transferred count can publish a range.
use std::ffi::{CStr, c_char, c_void};
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GetLastError, SetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::{Handle, INVALID_HANDLE_VALUE};
use crate::modules::shader_archive;

// A hint with bounded storage, not proof of file identity. A collision skips
// an opportunity. No duplicate file handle is retained after a ReadFile call.
static HINTS: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];

fn slot(h: Handle) -> &'static AtomicUsize {
    &HINTS[((h as usize) >> 2) % HINTS.len()]
}

fn preserve_error<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: both functions refer only to this thread's TEB.
    let error = unsafe { GetLastError() };
    let value = f();
    unsafe { SetLastError(error) };
    value
}

fn opened(h: Handle, flags: u32, named: impl FnOnce() -> bool) -> Handle {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
    if !h.is_null() && h != INVALID_HANDLE_VALUE && flags & FILE_FLAG_OVERLAPPED == 0 {
        preserve_error(|| {
            if shader_archive::enabled() && named() {
                slot(h).store(h as usize, Ordering::Relaxed);
            }
        });
    }
    h
}

fn archive_name<I: DoubleEndedIterator<Item = u16>>(path: I) -> bool {
    let mut chars = path.rev();
    for &c in b"shaders.rpf".iter().rev() {
        if !chars
            .next()
            .is_some_and(|v| v == u16::from(c) || v == u16::from(c.to_ascii_uppercase()))
        {
            return false;
        }
    }
    matches!(chars.next(), None | Some(47 | 92))
}

pub(super) fn wide(h: Handle, flags: u32, path: *const u16) -> Handle {
    opened(h, flags, || {
        if path.is_null() {
            return false;
        }
        // SAFETY: the successful CreateFile call received a NUL-terminated name.
        let n = unsafe { (0..).take_while(|&i| *path.add(i) != 0).count() };
        archive_name(
            unsafe { std::slice::from_raw_parts(path, n) }
                .iter()
                .copied(),
        )
    })
}

pub(super) fn narrow(h: Handle, flags: u32, path: *const c_char) -> Handle {
    opened(h, flags, || {
        if path.is_null() {
            return false;
        }
        // SAFETY: the successful ANSI CreateFile call received this name.
        archive_name(
            unsafe { CStr::from_ptr(path) }
                .to_bytes()
                .iter()
                .copied()
                .map(u16::from),
        )
    })
}

// FileModeInformation belongs to the file object, not the numeric HANDLE.
// Recheck it because non-HLE opens/closes can reuse a recorded handle value.
#[repr(C)]
struct ModeQuery {
    status_block: [usize; 2],
    mode: u32,
}

fn synchronous(file: &File) -> bool {
    static QUERY: Mutex<ModeQuery> = Mutex::new(ModeQuery {
        status_block: [0; 2],
        mode: 0,
    });
    static DISABLED: AtomicBool = AtomicBool::new(false);
    // Attribution is optional; a concurrent metadata query must not serialize
    // another title I/O thread behind it.
    let Ok(mut query) = QUERY.try_lock() else { return false };
    if DISABLED.load(Ordering::Relaxed) {
        return false;
    }
    query.mode = 0;
    let query = &raw mut *query;
    let nt_query = super::host!("ntdll.dll", "NtQueryInformationFile":
        extern "system" fn(Handle, *mut [usize; 2], *mut u32, u32, u32) -> i32);
    // SAFETY: native IO_STATUS_BLOCK is two pointer-sized words; the mode
    // query writes one ULONG. Both outputs reside in permanent static storage.
    let status = unsafe {
        nt_query(
            file.as_raw_handle(),
            &raw mut (*query).status_block,
            &raw mut (*query).mode,
            4,
            16,
        )
    };
    if status == 0x103 {
        // STATUS_PENDING: let the OS finish in its permanent storage; never
        // reuse it or wait on a title file handle from an instrumentation path.
        DISABLED.store(true, Ordering::Relaxed);
        return false;
    }
    // FILE_SYNCHRONOUS_IO_ALERT | FILE_SYNCHRONOUS_IO_NONALERT.
    status == 0 && unsafe { (*query).mode & 0x30 != 0 }
}

pub(super) struct Read {
    file: File,
    offset: u64,
}

impl Read {
    pub(super) fn handle(&self) -> Handle {
        self.file.as_raw_handle()
    }

    pub(super) fn begin(h: Handle, overlapped: *mut c_void, count: *mut u32) -> Option<Self> {
        if overlapped.is_null()
            || count.is_null()
            || h.is_null()
            || slot(h).load(Ordering::Relaxed) != h as usize
        {
            return None;
        }
        preserve_error(|| {
            let process = unsafe { GetCurrentProcess() };
            let mut own = std::ptr::null_mut();
            // A real descriptor with the same open file object stays alive up
            // to completion, even if the title closes or recycles its handle.
            if unsafe {
                DuplicateHandle(process, h, process, &mut own, 0, 0, DUPLICATE_SAME_ACCESS)
            } == 0
            {
                return None;
            }
            let own = unsafe { OwnedHandle::from_raw_handle(own) };
            if unsafe { GetFileType(own.as_raw_handle()) } != FILE_TYPE_DISK {
                return None;
            }
            let file = File::from(own);
            if !synchronous(&file) {
                return None;
            }
            // Fetch only the caller's explicit API offset before ReadFile;
            // some synchronous paths update this field by the time they return.
            // ReadProcessMemory lets the real API handle an invalid pointer.
            // The Offset/OffsetHigh pair starts at the beginning of the union.
            let pos = overlapped.wrapping_byte_add(std::mem::offset_of!(OVERLAPPED, Anonymous));
            let mut offset = 0u64;
            let mut got = 0;
            if unsafe {
                ReadProcessMemory(process, pos.cast(), (&raw mut offset).cast(), 8, &mut got)
            } == 0
                || got != 8
                || offset > i64::MAX as u64
            {
                return None;
            }
            Some(Self { file, offset })
        })
    }

    pub(super) fn finish(
        self,
        done: i32,
        count: *const u32,
        requested: u32,
        observe: impl FnOnce(&File, u64, u64),
    ) {
        if done == 0 {
            return;
        }
        // SAFETY: the native synchronous ReadFile just returned success with
        // this non-null caller-owned output pointer; the outer call is ongoing.
        let n = unsafe { count.read_unaligned() };
        if n > 0 && n <= requested && self.offset.checked_add(u64::from(n)).is_some() {
            observe(&self.file, self.offset, u64::from(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

    static TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn filenames_and_native_open_modes() {
        let _test = TEST.lock().unwrap();
        assert!(archive_name(
            r"G:\dir\SHADERS.RPF"
                .encode_utf16()
                .collect::<Vec<_>>()
                .into_iter()
        ));
        assert!(!archive_name(
            "myshaders.rpf"
                .encode_utf16()
                .collect::<Vec<_>>()
                .into_iter()
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shaders.rpf");
        std::fs::write(&path, b"0123456789").unwrap();
        let normal = File::open(&path).unwrap();
        let asynchronous = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .unwrap();
        assert!(synchronous(&normal));
        assert!(!synchronous(&asynchronous));
    }

    #[test]
    fn records_short_explicit_synchronous_read_and_excludes_other_modes() {
        let _test = TEST.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shaders.rpf");
        std::fs::write(&path, b"0123456789").unwrap();
        let file = File::open(&path).unwrap();
        let h = file.as_raw_handle();
        slot(h).store(h as usize, Ordering::Relaxed);
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.Anonymous.Anonymous.Offset = 7;
        let mut n = 0;
        let ov = (&raw mut ov).cast();
        assert!(Read::begin(h, std::ptr::null_mut(), &mut n).is_none());
        assert!(Read::begin(h, ov, std::ptr::null_mut()).is_none());
        unsafe { SetLastError(0x1247) };
        let read = Read::begin(h, ov, &mut n).unwrap();
        assert_eq!(unsafe { GetLastError() }, 0x1247);
        let mut out = [0; 8];
        let done = unsafe {
            windows_sys::Win32::Storage::FileSystem::ReadFile(
                read.handle(),
                out.as_mut_ptr(),
                8,
                &mut n,
                ov.cast(),
            )
        };
        let mut range = None;
        read.finish(done, &n, 8, |_, offset, bytes| {
            range = Some((offset, bytes))
        });
        assert_eq!(range, Some((7, 3)));
        assert_eq!(&out[..3], b"789");
        let async_file = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .unwrap();
        let async_h = async_file.as_raw_handle();
        // Even an apparent handle hit (as after handle reuse) can't make
        // asynchronous output storage or an implicit read an eligible input.
        slot(async_h).store(async_h as usize, Ordering::Relaxed);
        assert!(Read::begin(async_h, ov, &mut n).is_none());
    }
}
