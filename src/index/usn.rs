//! NTFS USN change journal: query/create and a cancellable (overlapped) reader.

use crate::util::OwnedHandle;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows_sys::Win32::System::Ioctl::{CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

pub const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
pub const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;

#[derive(Clone, Copy, Debug)]
pub struct Journal {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid: i64,
}

pub fn query(h: &OwnedHandle) -> Result<Journal, u32> {
    let mut d: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
    let mut ret = 0u32;
    let ok =
        unsafe { DeviceIoControl(h.0, FSCTL_QUERY_USN_JOURNAL, std::ptr::null(), 0, &mut d as *mut _ as *mut _, std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32, &mut ret, std::ptr::null_mut()) };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(Journal { id: d.UsnJournalID, first_usn: d.FirstUsn, next_usn: d.NextUsn, lowest_valid: d.LowestValidUsn })
}

/// Create (or keep) the journal: 32 MB max, 8 MB allocation delta (Windows defaults).
pub fn create(h: &OwnedHandle) -> Result<(), u32> {
    let c = CREATE_USN_JOURNAL_DATA { MaximumSize: 32 << 20, AllocationDelta: 8 << 20 };
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(h.0, FSCTL_CREATE_USN_JOURNAL, &c as *const _ as *const _, std::mem::size_of::<CREATE_USN_JOURNAL_DATA>() as u32, std::ptr::null_mut(), 0, &mut ret, std::ptr::null_mut())
    };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(())
}

pub struct UsnRecord {
    pub frn: u64,
    pub reason: u32,
}

pub enum ReadResult {
    Records(i64, Vec<UsnRecord>),
    Timeout,
}

/// Reader with one outstanding overlapped FSCTL_READ_USN_JOURNAL at a time.
pub struct Reader {
    h: OwnedHandle,
    ev: OwnedHandle,
    ov: Box<OVERLAPPED>,
    buf: Box<[u64]>,
    input: Box<READ_USN_JOURNAL_DATA_V0>,
    pending: bool,
}

unsafe impl Send for Reader {}

impl Reader {
    pub fn new(letter: char) -> std::io::Result<Reader> {
        let h = super::ntfs::open_volume_handle(letter, FILE_FLAG_OVERLAPPED)?;
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Reader {
            h,
            ev: OwnedHandle(ev),
            ov: Box::new(unsafe { std::mem::zeroed() }),
            buf: vec![0u64; 64 * 1024 / 8].into_boxed_slice(),
            input: Box::new(unsafe { std::mem::zeroed() }),
            pending: false,
        })
    }

    /// Read records starting at `start`. With `wait_ms > 0` blocks up to that long for new
    /// data (the request stays queued across timeouts).
    pub fn read(&mut self, start: i64, journal_id: u64, wait_ms: u32) -> Result<ReadResult, u32> {
        if !self.pending {
            *self.input =
                READ_USN_JOURNAL_DATA_V0 { StartUsn: start, ReasonMask: 0xFFFF_FFFF, ReturnOnlyOnClose: 0, Timeout: 0, BytesToWaitFor: if wait_ms > 0 { 1 } else { 0 }, UsnJournalID: journal_id };
            *self.ov = unsafe { std::mem::zeroed() };
            self.ov.hEvent = self.ev.0;
            let mut ret = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.h.0,
                    FSCTL_READ_USN_JOURNAL,
                    &*self.input as *const _ as *const _,
                    std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                    self.buf.as_mut_ptr() as *mut _,
                    (self.buf.len() * 8) as u32,
                    &mut ret,
                    &mut *self.ov,
                )
            };
            if ok == 0 {
                let e = unsafe { GetLastError() };
                if e != ERROR_IO_PENDING {
                    return Err(e);
                }
            }
            self.pending = true;
        }
        let w = unsafe { WaitForSingleObject(self.ev.0, wait_ms.max(1)) };
        if w == WAIT_TIMEOUT {
            return Ok(ReadResult::Timeout);
        }
        if w != WAIT_OBJECT_0 {
            self.cancel();
            return Err(unsafe { GetLastError() });
        }
        let mut got = 0u32;
        let ok = unsafe { GetOverlappedResult(self.h.0, &*self.ov, &mut got, 0) };
        self.pending = false;
        if ok == 0 {
            return Err(unsafe { GetLastError() });
        }
        Ok(parse(&self.buf, got as usize, start))
    }

    pub fn cancel(&mut self) {
        if self.pending {
            unsafe {
                CancelIoEx(self.h.0, &*self.ov);
                let mut got = 0u32;
                GetOverlappedResult(self.h.0, &*self.ov, &mut got, 1);
            }
            self.pending = false;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn parse(buf: &[u64], len: usize, start: i64) -> ReadResult {
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 8) };
    let len = len.min(bytes.len());
    if len < 8 {
        return ReadResult::Records(start, Vec::new());
    }
    let next = i64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let mut recs = Vec::new();
    let mut p = 8;
    while p + 60 <= len {
        let rl = u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()) as usize;
        if rl < 60 || p + rl > len {
            break;
        }
        let major = u16::from_le_bytes(bytes[p + 4..p + 6].try_into().unwrap());
        let r = &bytes[p..p + rl];
        let rd = |o: usize| u64::from_le_bytes(r[o..o + 8].try_into().unwrap());
        let rd32 = |o: usize| u32::from_le_bytes(r[o..o + 4].try_into().unwrap());
        match major {
            2 => recs.push(UsnRecord { frn: rd(8), reason: rd32(40) }),
            3 if rl >= 76 => recs.push(UsnRecord { frn: rd(8), reason: rd32(56) }),
            _ => {}
        }
        p += rl;
    }
    ReadResult::Records(next, recs)
}
