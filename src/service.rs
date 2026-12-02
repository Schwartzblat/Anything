//! The Anything service, the counterpart of the Everything Service.
//!
//! Reading the NTFS master file table and USN journal needs administrator rights. Instead of
//! running the whole app elevated (a UAC prompt at every start, and an elevated process can't
//! see mapped drives or drag files to Explorer), a small Windows service running as LocalSystem
//! does the raw volume access and streams the parsed *metadata* to the normal, non-elevated app
//! over a local named pipe.
//!
//! What the service will do for a client is deliberately narrow:
//! * only local fixed/removable NTFS volumes (`A:`–`Z:`), nothing else;
//! * only metadata (names, sizes, dates, attributes, parent links, USN change records), never
//!   file contents;
//! * the pipe rejects remote clients and admits only SYSTEM, administrators and interactively
//!   logged-on users, who may connect but not create instances of the pipe themselves;
//! * the journal is created on a volume that has none, but an existing one is never changed;
//! * at most 32 concurrent sessions (12 per logon session), two full MFT reads at a time,
//!   bounded request and reply sizes, idle sessions time out.
//!
//! The client checks that the pipe is served by the process the service control manager
//! reports for the Anything service, so another program can't pose as the service.
//!
//! The installer copies the executable to `%ProgramFiles%\Anything` (writable only by
//! administrators) and registers the service from there, so a normal user can't swap the
//! binary that runs as SYSTEM.

use crate::index::ntfs::{self, ChunkOut, FullRecord, MftSink, NameRec, Slot};
use crate::index::usn::{self, Journal, ReadResult, UsnRecord};
use crate::util::{wide, OwnedHandle};
use crate::{log_error, log_info, log_warn};
use parking_lot::Mutex;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

pub const SERVICE_NAME: &str = "Anything";
const DISPLAY_NAME: &str = "Anything Service";
const DESCRIPTION: &str = "Reads NTFS file names and changes for Anything, so the app doesn't need administrator rights.";
pub const PIPE_NAME: &str = r"\\.\pipe\Anything.Service";
/// Bumped whenever the wire protocol changes; client and service must agree.
pub const PROTO: u32 = 5;
const MAX_SESSIONS: usize = 32;
/// Per logon (terminal services) session, so one user can't take every slot.
const MAX_SESSIONS_PER_USER: usize = 12;
/// Full MFT reads running at once (each reads the volume as fast as it can, with some 40 MB
/// of buffers).
const MAX_MFT_READS: usize = 2;
/// A records reply stops growing past this; the client asks again for the rest.
const MAX_RECORDS_REPLY: usize = 16 << 20;
const MAX_FRAME: usize = 64 << 20;

// ------------------------------------------------------------------ wire format
//
// Every message is a frame: u32 length (of what follows) | u8 type | payload, little endian.

const C_HELLO: u8 = 1; // u32 proto
const C_OPEN: u8 = 2; // u8 letter
const C_JQUERY: u8 = 3;
const C_JCREATE: u8 = 4;
const C_READMFT: u8 = 5;
const C_RECORDS: u8 = 6; // u32 n, n x u32
const C_USNREAD: u8 = 7; // i64 start, u64 journal id, u32 wait ms
const C_USNCANCEL: u8 = 8;

const S_HELLO: u8 = 101; // u32 proto, str version
const S_OK: u8 = 102; // request specific payload
const S_ERR: u8 = 103; // u32 code, str message
const S_PROGRESS: u8 = 104; // u64 done, u64 total (0, 0: the MFT read waits for a free slot)
                            // 105-107 were the whole parsed MFT in three parts, up to protocol 4.
const S_MFT_END: u8 = 108; // u64 slots, u64 names, u64 name bytes: what the chunks held in all
const S_RECORDS: u8 = 109; // u32 n, n x record state (n may be fewer than asked: ask again)
const S_USN: u8 = 110; // i64 next, u32 n, n x (u64 frn, u32 reason)
const S_TIMEOUT: u8 = 111;
const S_MFT_BEGIN: u8 = 112; // u64 records in the MFT, u64 records in use (0 = unknown)
const S_CHUNK: u8 = 113; // a parsed run of MFT records, see `encode_chunk`

struct Out {
    buf: Vec<u8>,
}

impl Out {
    fn new(ty: u8) -> Out {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0, 0, 0, 0, ty]);
        Out { buf }
    }
    fn with_capacity(ty: u8, cap: usize) -> Out {
        let mut buf = Vec::with_capacity(cap + 5);
        buf.extend_from_slice(&[0, 0, 0, 0, ty]);
        Out { buf }
    }
    fn u8(mut self, v: u8) -> Self {
        self.buf.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(mut self, v: u64) -> Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i64(mut self, v: i64) -> Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(mut self, s: &str) -> Self {
        let mut n = s.len().min(u16::MAX as usize);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf.extend_from_slice(&(n as u16).to_le_bytes());
        self.buf.extend_from_slice(&s.as_bytes()[..n]);
        self
    }
    #[cfg(test)]
    fn bytes(mut self, b: &[u8]) -> Self {
        self.buf.extend_from_slice(b);
        self
    }
    fn finish(mut self) -> Vec<u8> {
        let len = (self.buf.len() - 4) as u32;
        self.buf[..4].copy_from_slice(&len.to_le_bytes());
        self.buf
    }
}

fn proto_err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

struct In<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> In<'a> {
    fn new(b: &'a [u8]) -> In<'a> {
        In { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.b.len() - self.p < n {
            return Err(proto_err("truncated message"));
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u16()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.p..];
        self.p = self.b.len();
        s
    }
}

const SLOT_BYTES: usize = 8 + 4 + 4 + 4 + 2 + 2 + 1;
const NAME_BYTES: usize = 4 + 4 + 2 + 4 + 2;

/// A parsed run of MFT records as an S_CHUNK frame, built in `buf` (reused from one chunk to
/// the next): u32 first record, u32 slots, u32 names, u32 sizes; then the slots, the names, the
/// sizes (u32 base record, u64 size) and the names' bytes.
fn encode_chunk(c: &ChunkOut, buf: &mut Vec<u8>) {
    buf.clear();
    let len = 1 + 16 + c.slots.len() * SLOT_BYTES + c.names.len() * NAME_BYTES + c.ext_sizes.len() * 12 + c.arena.len();
    buf.reserve(4 + len);
    buf.extend_from_slice(&(len as u32).to_le_bytes());
    buf.push(S_CHUNK);
    for n in [c.first_rec, c.slots.len() as u32, c.names.len() as u32, c.ext_sizes.len() as u32] {
        buf.extend_from_slice(&n.to_le_bytes());
    }
    for s in &c.slots {
        let mut b = [0u8; SLOT_BYTES];
        b[0..8].copy_from_slice(&s.size.to_le_bytes());
        b[8..12].copy_from_slice(&s.mtime.to_le_bytes());
        b[12..16].copy_from_slice(&s.ctime.to_le_bytes());
        b[16..20].copy_from_slice(&s.atime.to_le_bytes());
        b[20..22].copy_from_slice(&s.flags.to_le_bytes());
        b[22..24].copy_from_slice(&s.seq.to_le_bytes());
        b[24] = s.state;
        buf.extend_from_slice(&b);
    }
    for n in &c.names {
        let mut b = [0u8; NAME_BYTES];
        b[0..4].copy_from_slice(&n.rec.to_le_bytes());
        b[4..8].copy_from_slice(&n.parent.to_le_bytes());
        b[8..10].copy_from_slice(&n.parent_seq.to_le_bytes());
        b[10..14].copy_from_slice(&n.off.to_le_bytes());
        b[14..16].copy_from_slice(&n.len.to_le_bytes());
        buf.extend_from_slice(&b);
    }
    for (base, size) in &c.ext_sizes {
        buf.extend_from_slice(&base.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
    }
    buf.extend_from_slice(&c.arena);
}

/// The body of an S_CHUNK frame into `out` (reused from one chunk to the next). Only the
/// framing is checked here; `MftBuilder` checks what the chunk says.
fn decode_chunk(body: &[u8], out: &mut ChunkOut) -> io::Result<()> {
    let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let le16 = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
    let mut r = In::new(body);
    out.first_rec = r.u32()?;
    let (slots, names, sizes) = (r.u32()? as usize, r.u32()? as usize, r.u32()? as usize);
    out.slots.clear();
    out.slots.reserve(slots.min(body.len() / SLOT_BYTES));
    for b in r.take(slots.checked_mul(SLOT_BYTES).ok_or_else(|| proto_err("bad chunk"))?)?.as_chunks::<SLOT_BYTES>().0 {
        out.slots.push(Slot {
            size: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            mtime: le32(&b[8..12]),
            ctime: le32(&b[12..16]),
            atime: le32(&b[16..20]),
            flags: le16(&b[20..22]),
            seq: le16(&b[22..24]),
            state: b[24],
        });
    }
    out.names.clear();
    out.names.reserve(names.min(body.len() / NAME_BYTES));
    for b in r.take(names.checked_mul(NAME_BYTES).ok_or_else(|| proto_err("bad chunk"))?)?.as_chunks::<NAME_BYTES>().0 {
        out.names.push(NameRec { rec: le32(&b[0..4]), parent: le32(&b[4..8]), parent_seq: le16(&b[8..10]), off: le32(&b[10..14]), len: le16(&b[14..16]) });
    }
    out.ext_sizes.clear();
    for b in r.take(sizes.checked_mul(12).ok_or_else(|| proto_err("bad chunk"))?)?.as_chunks::<12>().0 {
        out.ext_sizes.push((le32(&b[0..4]), u64::from_le_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]])));
    }
    out.arena.clear();
    out.arena.extend_from_slice(r.rest());
    Ok(())
}

/// One record state in an S_RECORDS reply: 0 = read error (u32 code), 1 = not in use, 2 = record.
fn encode_record(mut o: Out, rec: u32, r: &Result<Option<FullRecord>, u32>) -> Out {
    o = o.u32(rec);
    match r {
        Err(e) => o.u8(0).u32(*e),
        Ok(None) => o.u8(1),
        Ok(Some(fr)) => {
            o = o.u8(2).u16(fr.seq).u8(fr.is_dir as u8).u64(fr.size).u32(fr.mtime).u32(fr.ctime).u32(fr.atime).u16(fr.flags).u16(fr.names.len().min(u16::MAX as usize) as u16);
            for (p, ps, name) in fr.names.iter().take(u16::MAX as usize) {
                o = o.u32(*p).u16(*ps).str(name);
            }
            o
        }
    }
}

/// A record's state: Ok(None) = not in use, Err = read error code.
pub type RecordState = Result<Option<FullRecord>, u32>;

fn decode_records(body: &[u8]) -> io::Result<Vec<(u32, RecordState)>> {
    let mut r = In::new(body);
    let n = r.u32()? as usize;
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let rec = r.u32()?;
        let st = match r.u8()? {
            0 => Err(r.u32()?),
            1 => Ok(None),
            2 => {
                let seq = r.u16()?;
                let is_dir = r.u8()? != 0;
                let size = r.u64()?;
                let mtime = r.u32()?;
                let ctime = r.u32()?;
                let atime = r.u32()?;
                let flags = r.u16()?;
                let nn = r.u16()? as usize;
                let mut names = Vec::with_capacity(nn);
                for _ in 0..nn {
                    names.push((r.u32()?, r.u16()?, r.str()?));
                }
                Ok(Some(FullRecord { seq, is_dir, size, mtime, ctime, atime, flags, names }))
            }
            _ => return Err(proto_err("bad record state")),
        };
        out.push((rec, st));
    }
    Ok(out)
}

// ------------------------------------------------------------------ pipe transport

/// An event that is set when the service is told to stop. With it the service's waits (for a
/// client, for a session's next request) end at once and need no waking up to ask: without
/// it, each of them wakes several times a second for as long as the service runs. It lives as
/// long as the process (the control handler may set it at any time).
#[derive(Clone, Copy)]
pub struct StopEvent(usize);

impl StopEvent {
    pub fn new() -> Option<StopEvent> {
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        (!ev.is_null()).then_some(StopEvent(ev as usize))
    }

    pub fn set(&self) {
        unsafe { SetEvent(self.0 as HANDLE) };
    }
}

/// With a stop event, a wait still looks at the stop function this often (in case the event
/// could not be set).
const STOP_RECHECK_MS: u32 = 5000;

/// An overlapped pipe handle with deadline- and stop-aware blocking reads/writes, so neither
/// side can hang forever on a stuck peer.
pub struct Pipe {
    h: OwnedHandle,
    ev: OwnedHandle,
    /// The service's stop event (0: none), see `StopEvent`.
    wake: usize,
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "timed out")
}

impl Pipe {
    fn new(h: HANDLE) -> io::Result<Pipe> {
        let h = OwnedHandle(h);
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Pipe { h, ev: OwnedHandle(ev), wake: 0 })
    }

    /// One read or write. `stop` ends it early: it is asked every 100 ms, or, on a pipe with
    /// a stop event, when that event is set. Without a `stop` nothing ends it but the
    /// deadline, and the thread sleeps until the peer has answered.
    fn io(&self, write: bool, ptr: *mut u8, len: usize, deadline: Instant, stop: Option<&dyn Fn() -> bool>) -> io::Result<usize> {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.ev.0;
        let len = len.min(1 << 20) as u32;
        let ok = unsafe {
            if write {
                WriteFile(self.h.0, ptr, len, std::ptr::null_mut(), &mut ov)
            } else {
                ReadFile(self.h.0, ptr, len, std::ptr::null_mut(), &mut ov)
            }
        };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
        }
        loop {
            let left = (deadline.saturating_duration_since(Instant::now()).as_millis().min(1 << 30) as u32).max(1);
            let w = unsafe {
                match (stop, self.wake) {
                    (None, _) => WaitForSingleObject(self.ev.0, left),
                    (Some(_), 0) => WaitForSingleObject(self.ev.0, left.min(100)),
                    (Some(_), wake) => WaitForMultipleObjects(2, [self.ev.0, wake as HANDLE].as_ptr(), 0, left.min(STOP_RECHECK_MS)),
                }
            };
            if w == WAIT_OBJECT_0 {
                break;
            }
            let failed = (w == WAIT_FAILED).then(io::Error::last_os_error);
            let stopped = w == WAIT_OBJECT_0 + 1 || stop.is_some_and(|f| f());
            if stopped || failed.is_some() || Instant::now() >= deadline {
                unsafe {
                    CancelIoEx(self.h.0, &ov);
                    let mut n = 0u32;
                    GetOverlappedResult(self.h.0, &ov, &mut n, 1);
                }
                return Err(match failed {
                    _ if stopped => io::Error::new(io::ErrorKind::Interrupted, "stopped"),
                    Some(e) => e,
                    None => timed_out(),
                });
            }
        }
        let mut n = 0u32;
        if unsafe { GetOverlappedResult(self.h.0, &ov, &mut n, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        Ok(n as usize)
    }

    fn read_exact(&self, buf: &mut [u8], deadline: Instant, stop: Option<&dyn Fn() -> bool>) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            done += self.io(false, buf[done..].as_mut_ptr(), buf.len() - done, deadline, stop)?;
        }
        Ok(())
    }

    fn write_all(&self, buf: &[u8], deadline: Instant, stop: &dyn Fn() -> bool) -> io::Result<()> {
        self.write_all_opt(buf, deadline, Some(stop))
    }

    fn write_all_opt(&self, buf: &[u8], deadline: Instant, stop: Option<&dyn Fn() -> bool>) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            done += self.io(true, buf[done..].as_ptr() as *mut u8, buf.len() - done, deadline, stop)?;
        }
        Ok(())
    }

    fn read_frame(&self, deadline: Instant, stop: &dyn Fn() -> bool, max: usize) -> io::Result<(u8, Vec<u8>)> {
        let mut body = Vec::new();
        let ty = self.read_frame_into(&mut body, deadline, stop, max)?;
        Ok((ty, body))
    }

    /// Read a frame's payload into `body` (a buffer the caller reuses); returns its type.
    fn read_frame_into(&self, body: &mut Vec<u8>, deadline: Instant, stop: &dyn Fn() -> bool, max: usize) -> io::Result<u8> {
        self.read_frame_opt(body, deadline, Some(stop), max)
    }

    fn read_frame_opt(&self, body: &mut Vec<u8>, deadline: Instant, stop: Option<&dyn Fn() -> bool>, max: usize) -> io::Result<u8> {
        // Length and type together, so the payload is read straight into its own buffer (not
        // shifted down by one byte afterwards: a copy of every MB of the MFT).
        let mut hdr = [0u8; 5];
        self.read_exact(&mut hdr, deadline, stop)?;
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        if len == 0 || len > max {
            return Err(proto_err("bad frame length"));
        }
        body.clear();
        body.resize(len - 1, 0);
        self.read_exact(body, deadline, stop)?;
        Ok(hdr[4])
    }

    /// Wait until the peer closes its end (or `deadline`), discarding anything it still sends.
    fn linger(&self, deadline: Instant, stop: &dyn Fn() -> bool) {
        let mut b = [0u8; 512];
        while self.io(false, b.as_mut_ptr(), b.len(), deadline, Some(stop)).is_ok() {}
    }
}

fn never() -> bool {
    false
}

// ------------------------------------------------------------------ service host

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
/// Set with `STOP` (once the process has made one).
static STOP_EVENT: std::sync::OnceLock<StopEvent> = std::sync::OnceLock::new();

/// Tell the pipe server of this process to stop.
fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
    if let Some(ev) = STOP_EVENT.get() {
        ev.set();
    }
}

/// The stop event of this process's pipe server (None if the system couldn't make one: the
/// server then asks `STOP` a few times a second, as it always did).
fn stop_event() -> Option<StopEvent> {
    if STOP_EVENT.get().is_none() {
        if let Some(ev) = StopEvent::new() {
            let _ = STOP_EVENT.set(ev);
        }
    }
    STOP_EVENT.get().copied()
}

fn set_status(state: u32, accept: u32, exit_code: u32) {
    use windows_sys::Win32::System::Services::*;
    let h = STATUS_HANDLE.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accept,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED { 0 } else { 5000 },
    };
    unsafe { SetServiceStatus(h as SERVICE_STATUS_HANDLE, &st) };
}

unsafe extern "system" fn control_handler(ctrl: u32, _ty: u32, _data: *mut core::ffi::c_void, _ctx: *mut core::ffi::c_void) -> u32 {
    use windows_sys::Win32::System::Services::*;
    match ctrl {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            request_stop();
            set_status(SERVICE_STOP_PENDING, 0, 0);
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    use windows_sys::Win32::System::Services::*;
    let name = wide(SERVICE_NAME);
    let h = RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), std::ptr::null());
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h as usize, Ordering::SeqCst);
    set_status(SERVICE_START_PENDING, 0, 0);
    init_service_log();
    log_info!("service {} (build {}) starting", env!("CARGO_PKG_VERSION"), build_id());
    set_status(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN, 0);
    let r = serve_with(PIPE_NAME, &|| STOP.load(Ordering::Relaxed), stop_event());
    let code = match r {
        Ok(()) => 0,
        Err(e) => {
            log_error!("service pipe failed: {e}");
            e.raw_os_error().unwrap_or(1) as u32
        }
    };
    log_info!("service stopped");
    set_status(SERVICE_STOPPED, 0, code);
}

fn init_service_log() {
    // Next to the service binary, in the install folder only administrators can write to. (Not
    // %ProgramData%: any user can create a folder there first, or turn it into a junction, and
    // make a SYSTEM process write or rename files wherever they like.)
    let dir = crate::util::exe_path().parent().map(|d| d.to_path_buf()).unwrap_or_else(install_dir);
    crate::log::init(dir.join("service.log"), false);
}

/// Entry point for `Anything.exe --service` (started by the service control manager).
pub fn run_dispatcher() -> i32 {
    use windows_sys::Win32::System::Services::*;
    let mut name = wide(SERVICE_NAME);
    let table = [SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) }, SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None }];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return unsafe { GetLastError() } as i32;
    }
    0
}

/// Run the pipe server in the foreground (for testing as an elevated user, without the SCM).
pub fn run_console(pipe: &str) -> i32 {
    crate::log::init(std::env::temp_dir().join("any-service-console.log"), true);
    log_info!("serving {pipe} in the foreground (Ctrl+C to stop)");
    let ev = stop_event();
    crate::app::on_ctrl_c(request_stop);
    match serve_with(pipe, &|| STOP.load(Ordering::Relaxed), ev) {
        Ok(()) => 0,
        Err(e) => {
            log_error!("{e}");
            1
        }
    }
}

struct SecDesc(*mut core::ffi::c_void);
impl Drop for SecDesc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

/// Accept connections until `stop`. Each session runs on its own thread. `stopped`: an event
/// that is set when `stop` turns true (see `StopEvent`).
pub fn serve_with(pipe_name: &str, stop: &(dyn Fn() -> bool + Sync), stopped: Option<StopEvent>) -> io::Result<()> {
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    // Protected DACL: SYSTEM and Administrators full access; interactive users may read and
    // write (FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES) but not create pipe
    // instances (FILE_APPEND_DATA, part of GENERIC_WRITE), so they can't serve the pipe's name
    // to other users' clients. OW (owner rights): whoever created the pipe keeps full access,
    // i.e. SYSTEM for the service (and the test user for the unit test's private pipe).
    let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12018b;;;IU)");
    let mut psd: *mut core::ffi::c_void = std::ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut psd, std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sd = SecDesc(psd);
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: 0 };
    let name = wide(pipe_name);
    let active = AtomicUsize::new(0);
    let per_user: Mutex<std::collections::HashMap<u32, usize>> = Mutex::new(std::collections::HashMap::new());
    let create = |first: bool| -> io::Result<Pipe> {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            // Fail instead of joining a pipe someone else created first (pipe squatting).
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h =
            unsafe { CreateNamedPipeW(name.as_ptr(), open_mode, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, 1 << 20, 64 << 10, 0, &sa) };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut p = Pipe::new(h)?;
        p.wake = stopped.map_or(0, |ev| ev.0);
        Ok(p)
    };
    // Always keep one instance listening: the next one is created as soon as a client
    // connects, before its session is handed off, so simultaneous clients don't find no pipe.
    // If the name is taken (someone created it before the service started), keep trying.
    let mut next = loop {
        match create(true) {
            Ok(p) => break Some(p),
            Err(e) => {
                log_warn!("cannot create {pipe_name} ({e}); retrying");
                for _ in 0..25 {
                    if stop() {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    };
    std::thread::scope(|sc| -> io::Result<()> {
        while !stop() {
            let pipe = match next.take() {
                Some(p) => p,
                // With no instance of ours alive the name may be free again: insist on creating
                // it rather than joining a pipe someone else created meanwhile.
                None => match create(active.load(Ordering::SeqCst) == 0) {
                    Ok(p) => p,
                    Err(e) => {
                        log_warn!("CreateNamedPipe failed: {e}");
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                },
            };
            if !wait_connect(&pipe, stop) {
                // A client that left before the connection completed (or stopping): keep this
                // instance listening, so the name is never released.
                unsafe { DisconnectNamedPipe(pipe.h.0) };
                next = Some(pipe);
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            next = create(false).ok();
            let mut user = u32::MAX;
            unsafe { GetNamedPipeClientSessionId(pipe.h.0, &mut user) };
            let mine = per_user.lock().get(&user).copied().unwrap_or(0);
            if active.load(Ordering::SeqCst) >= MAX_SESSIONS || mine >= MAX_SESSIONS_PER_USER {
                log_warn!("too many sessions (logon session {user} has {mine}); refusing a client");
                unsafe { DisconnectNamedPipe(pipe.h.0) };
                if next.is_none() {
                    next = Some(pipe);
                }
                continue;
            }
            active.fetch_add(1, Ordering::SeqCst);
            *per_user.lock().entry(user).or_insert(0) += 1;
            let active = &active;
            let per_user = &per_user;
            sc.spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session(&pipe, stop)));
                match r {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::Interrupted) => {}
                    Ok(Err(e)) => log_warn!("session ended: {e}"),
                    Err(_) => log_error!("session panicked"),
                }
                // Give the client a moment to read the last reply (disconnecting discards
                // unread data) and close its end. Not FlushFileBuffers: it waits until the
                // client has read everything, so one that never reads would hold this session,
                // and the service's stop, forever.
                pipe.linger(Instant::now() + Duration::from_secs(2), stop);
                unsafe { DisconnectNamedPipe(pipe.h.0) };
                {
                    let mut pu = per_user.lock();
                    if let Some(n) = pu.get_mut(&user) {
                        *n -= 1;
                        if *n == 0 {
                            pu.remove(&user);
                        }
                    }
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        Ok(())
    })
}

fn wait_connect(p: &Pipe, stop: &dyn Fn() -> bool) -> bool {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = p.ev.0;
    if unsafe { ConnectNamedPipe(p.h.0, &mut ov) } != 0 {
        return true;
    }
    match unsafe { GetLastError() } {
        ERROR_PIPE_CONNECTED => return true,
        ERROR_IO_PENDING => {}
        _ => return false,
    }
    loop {
        // With a stop event the wait for a client needs no waking up to ask `stop`.
        let w = unsafe {
            match p.wake {
                0 => WaitForSingleObject(p.ev.0, 200),
                wake => WaitForMultipleObjects(2, [p.ev.0, wake as HANDLE].as_ptr(), 0, STOP_RECHECK_MS),
            }
        };
        if w == WAIT_OBJECT_0 {
            let mut n = 0u32;
            return unsafe { GetOverlappedResult(p.h.0, &ov, &mut n, 0) } != 0;
        }
        if w == WAIT_OBJECT_0 + 1 || w == WAIT_FAILED || stop() {
            unsafe {
                CancelIoEx(p.h.0, &ov);
                let mut n = 0u32;
                GetOverlappedResult(p.h.0, &ov, &mut n, 1);
            }
            return false;
        }
    }
}

/// Is `letter` a local fixed (or removable) NTFS volume? Returns Some(removable).
pub fn local_ntfs_kind(letter: char) -> Option<bool> {
    use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let root = wide(&format!("{}:\\", letter.to_ascii_uppercase()));
    let t = unsafe { GetDriveTypeW(root.as_ptr()) };
    if t != DRIVE_FIXED && t != DRIVE_REMOVABLE {
        return None;
    }
    let mut fs = [0u16; 64];
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), fs.as_mut_ptr(), fs.len() as u32) };
    if ok == 0 || !crate::util::from_wide(&fs).eq_ignore_ascii_case("NTFS") {
        return None;
    }
    Some(t == DRIVE_REMOVABLE)
}

fn err_frame(code: u32, msg: &str) -> Vec<u8> {
    Out::new(S_ERR).u32(code).str(msg).finish()
}

fn io_code(e: &io::Error) -> u32 {
    e.raw_os_error().unwrap_or(1) as u32
}

fn session(p: &Pipe, stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
    let send = |f: Vec<u8>| p.write_all(&f, Instant::now() + Duration::from_secs(60), stop);
    let (ty, body) = p.read_frame(Instant::now() + Duration::from_secs(10), stop, 64)?;
    if ty != C_HELLO {
        return Err(proto_err("expected hello"));
    }
    let client_proto = In::new(&body).u32()?;
    send(Out::new(S_HELLO).u32(PROTO).str(&format!("{} {}", env!("CARGO_PKG_VERSION"), build_id())).finish())?;
    if client_proto != PROTO {
        return Ok(());
    }
    let mut vol: Option<ntfs::NtfsVolume> = None;
    let mut reader: Option<usn::Reader> = None;
    loop {
        // Clients poll the journal every few hundred ms; a silent client is gone.
        let (ty, body) = p.read_frame(Instant::now() + Duration::from_secs(600), stop, 4 << 20)?;
        let mut r = In::new(&body);
        if ty == C_OPEN {
            let letter = (r.u8()? as char).to_ascii_uppercase();
            if local_ntfs_kind(letter).is_none() {
                send(err_frame(ERROR_INVALID_DRIVE, "not a local NTFS volume"))?;
                continue;
            }
            reader = None;
            match ntfs::NtfsVolume::open(letter) {
                Ok(v) => {
                    let serial = v.serial;
                    vol = Some(v);
                    send(Out::new(S_OK).u64(serial).finish())?;
                }
                Err(e) => send(err_frame(io_code(&e), &e.to_string()))?,
            }
            continue;
        }
        let Some(v) = vol.as_ref() else {
            send(err_frame(ERROR_INVALID_HANDLE, "no volume opened"))?;
            continue;
        };
        match ty {
            C_JQUERY => match usn::query(&v.h) {
                Ok(j) => send(Out::new(S_OK).u64(j.id).i64(j.first_usn).i64(j.next_usn).i64(j.lowest_valid).finish())?,
                Err(e) => send(err_frame(e, "query journal"))?,
            },
            // Only where there is no journal: creating over an existing one would change its
            // size, which other software (backup, replication) relies on.
            C_JCREATE => match usn::query(&v.h) {
                Ok(_) => send(Out::new(S_OK).finish())?,
                Err(usn::ERROR_JOURNAL_NOT_ACTIVE) => match usn::create(&v.h) {
                    Ok(()) => send(Out::new(S_OK).finish())?,
                    Err(e) => send(err_frame(e, "create journal"))?,
                },
                Err(e) => send(err_frame(e, "query journal"))?,
            },
            C_READMFT => {
                let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
                stream_mft(p, &v.letter.to_string(), &|sink, stopf| ntfs::read_mft(v, threads, sink, &|_, _| {}, stopf), stop)?
            }
            C_RECORDS => {
                let n = r.u32()? as usize;
                if n > 100_000 {
                    send(err_frame(ERROR_INVALID_PARAMETER, "too many records"))?;
                    continue;
                }
                // The reply is capped in bytes (a record with many long names is large); the
                // client asks again for the records that didn't fit.
                let mut o = Out::with_capacity(S_RECORDS, (n * 48).min(MAX_RECORDS_REPLY)).u32(0);
                let mut done = 0u32;
                for _ in 0..n {
                    if o.buf.len() >= MAX_RECORDS_REPLY {
                        break;
                    }
                    if stop() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "service stopping"));
                    }
                    let rec = r.u32()?;
                    o = encode_record(o, rec, &ntfs::read_full_record(v, rec));
                    done += 1;
                }
                o.buf[5..9].copy_from_slice(&done.to_le_bytes());
                send(o.finish())?;
            }
            C_USNREAD => {
                let start = r.i64()?;
                let jid = r.u64()?;
                let wait = r.u32()?.min(2000);
                if reader.is_none() {
                    match usn::Reader::new(v.letter) {
                        Ok(rd) => reader = Some(rd),
                        Err(e) => {
                            send(err_frame(io_code(&e), "open journal reader"))?;
                            continue;
                        }
                    }
                }
                let rd = reader.as_mut().unwrap();
                match rd.read(start, jid, wait) {
                    Ok(ReadResult::Timeout) => send(Out::new(S_TIMEOUT).finish())?,
                    Ok(ReadResult::Records(next, recs)) => {
                        let mut o = Out::with_capacity(S_USN, 12 + recs.len() * 12).i64(next).u32(recs.len() as u32);
                        for x in &recs {
                            o = o.u64(x.frn).u32(x.reason);
                        }
                        send(o.finish())?;
                    }
                    Err(e) => send(err_frame(e, "read journal"))?,
                }
            }
            C_USNCANCEL => {
                if let Some(rd) = reader.as_mut() {
                    rd.cancel();
                }
                send(Out::new(S_OK).finish())?;
            }
            _ => {
                send(err_frame(ERROR_INVALID_FUNCTION, "unknown request"))?;
                return Err(proto_err("unknown request"));
            }
        }
    }
}

/// Reads and parses a whole MFT into the sink it is given, until done or the stop function
/// says so.
type MftReader<'a> = dyn Fn(&mut dyn MftSink, &(dyn Fn() -> bool + Sync)) -> io::Result<()> + 'a;

/// Sends the parsed MFT to the client chunk by chunk, as it is read: the service never holds
/// more of it than the chunks on their way.
struct ChunkSender<'a> {
    p: &'a Pipe,
    stop: &'a (dyn Fn() -> bool + Sync),
    buf: Vec<u8>,
    /// Writing to the pipe failed (the client left, or the service is stopping).
    broken: bool,
    slots: u64,
    names: u64,
    name_bytes: u64,
}

impl ChunkSender<'_> {
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        let r = self.p.write_all(frame, Instant::now() + Duration::from_secs(60), self.stop);
        self.broken |= r.is_err();
        r
    }
}

impl MftSink for ChunkSender<'_> {
    fn begin(&mut self, total_recs: u64, in_use: u64) -> io::Result<()> {
        self.send(&Out::new(S_MFT_BEGIN).u64(total_recs).u64(in_use).finish())
    }

    fn chunk(&mut self, c: &ChunkOut) -> io::Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        encode_chunk(c, &mut buf);
        let r = self.send(&buf);
        self.buf = buf;
        self.slots += c.slots.len() as u64;
        self.names += c.names.len() as u64;
        self.name_bytes += c.arena.len() as u64;
        r
    }
}

/// Answer a C_READMFT: read the MFT of `what` with `read`, sending it as it is read.
fn stream_mft(p: &Pipe, what: &str, read: &MftReader, stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
    // Wait for a free read slot, telling the client it's queued (its per-frame deadline).
    static READS: Mutex<usize> = Mutex::new(0);
    static FREED: parking_lot::Condvar = parking_lot::Condvar::new();
    loop {
        {
            let mut n = READS.lock();
            if *n < MAX_MFT_READS {
                *n += 1;
                break;
            }
            FREED.wait_for(&mut n, Duration::from_secs(5));
            if *n < MAX_MFT_READS {
                *n += 1;
                break;
            }
        }
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "service stopping"));
        }
        p.write_all(&Out::new(S_PROGRESS).u64(0).u64(0).finish(), Instant::now() + Duration::from_secs(30), stop)?;
    }
    struct ReadSlot;
    impl Drop for ReadSlot {
        fn drop(&mut self) {
            *READS.lock() -= 1;
            FREED.notify_one();
        }
    }
    let _slot = ReadSlot;
    let t0 = Instant::now();
    let mut sender = ChunkSender { p, stop, buf: Vec::new(), broken: false, slots: 0, names: 0, name_bytes: 0 };
    if let Err(e) = read(&mut sender, stop) {
        if sender.broken {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "client left"));
        }
        return p.write_all(&err_frame(io_code(&e), &e.to_string()), Instant::now() + Duration::from_secs(30), stop);
    }
    let end = Out::new(S_MFT_END).u64(sender.slots).u64(sender.names).u64(sender.name_bytes).finish();
    p.write_all(&end, Instant::now() + Duration::from_secs(60), stop)?;
    log_info!("{what}: sent MFT ({} records, {} names) in {:.2}s", sender.slots, sender.names, t0.elapsed().as_secs_f64());
    Ok(())
}

/// Benchmark stand-in for the service: on the private pipe `pipe_name`, answer one client's
/// MFT reads with the synthetic volume in `image` (see `index::ntfs::synth`) the way the
/// service answers them for a real volume, and its journal reads the way the service answers
/// them for a volume without changes (after the wait asked for: nothing new). It waits for
/// requests as a session of the service does. Returns when that client has left.
#[doc(hidden)]
pub fn bench_serve_image(pipe_name: &str, image: &std::path::Path, buffered: bool) -> io::Result<()> {
    // Like a session of the service: with a stop function and the service's stop event.
    let running = AtomicBool::new(true);
    let stop = || !running.load(Ordering::Relaxed);
    let stopped = StopEvent::new();
    let name = wide(pipe_name);
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            1 << 20,
            64 << 10,
            0,
            std::ptr::null(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut p = Pipe::new(h)?;
    p.wake = stopped.map_or(0, |ev| ev.0);
    if !wait_connect(&p, &stop) {
        return Err(io::Error::other("no client"));
    }
    let send = |f: Vec<u8>| p.write_all(&f, Instant::now() + Duration::from_secs(60), &never);
    let (ty, _) = p.read_frame(Instant::now() + Duration::from_secs(10), &never, 64)?;
    if ty != C_HELLO {
        return Err(proto_err("expected hello"));
    }
    send(Out::new(S_HELLO).u32(PROTO).str("bench").finish())?;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    loop {
        let (ty, body) = match p.read_frame(Instant::now() + Duration::from_secs(600), &stop, 64) {
            Ok(x) => x,
            Err(_) => return Ok(()), // the client is done
        };
        match ty {
            C_READMFT => stream_mft(&p, "image", &|sink, stopf| ntfs::synth::read_image(image, buffered, threads, sink, &|_, _| {}, stopf), &stop)?,
            C_USNREAD => {
                let mut r = In::new(&body);
                let (_start, _journal, wait) = (r.i64()?, r.u64()?, r.u32()?.min(2000));
                // What `usn::Reader::read` does while the journal has nothing new: one wait.
                std::thread::sleep(Duration::from_millis(wait.max(1) as u64));
                send(Out::new(S_TIMEOUT).finish())?;
            }
            _ => send(err_frame(ERROR_INVALID_FUNCTION, "unknown request"))?,
        }
    }
}

// ------------------------------------------------------------------ client

/// A session with the service for one volume.
pub struct Client {
    p: Pipe,
    pub server_version: String,
    serial: u64,
}

fn service_error(code: u32, msg: &str) -> io::Error {
    io::Error::other(format!("{msg} (error {code})"))
}

impl Client {
    /// Connect and handshake. Fails if the service isn't running, speaks another protocol, or
    /// the pipe isn't served from session 0 (i.e. by a service).
    pub fn connect(timeout: Duration) -> io::Result<Client> {
        Self::connect_to(PIPE_NAME, timeout, true)
    }

    pub fn connect_to(pipe: &str, timeout: Duration, require_service: bool) -> io::Result<Client> {
        let name = wide(pipe);
        let end = Instant::now() + timeout;
        let not_found_end = Instant::now() + timeout.min(Duration::from_secs(1));
        let h = loop {
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    // Exactly what the pipe's ACL grants users (GENERIC_WRITE would include
                    // the right to create pipe instances, which users don't get).
                    FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    std::ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                break h;
            }
            let e = unsafe { GetLastError() };
            if e == ERROR_PIPE_BUSY && Instant::now() < end {
                unsafe { WaitNamedPipeW(name.as_ptr(), 500) };
                continue;
            }
            // Between two listening instances the name briefly doesn't exist.
            if e == ERROR_FILE_NOT_FOUND && Instant::now() < not_found_end {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            return Err(io::Error::from_raw_os_error(e as i32));
        };
        let p = Pipe::new(h)?;
        if require_service {
            // The server must be the process the service control manager runs as the
            // Anything service. (Normal users can query a service's process id, but
            // can't open a SYSTEM process to ask for its session.)
            let mut pid = 0u32;
            let ok = unsafe { GetNamedPipeServerProcessId(p.h.0, &mut pid) } != 0 && pid != 0 && running_pid() == Some(pid);
            if !ok {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the service pipe is not served by the Anything service"));
            }
        }
        let deadline = Instant::now() + timeout.max(Duration::from_secs(5));
        p.write_all(&Out::new(C_HELLO).u32(PROTO).finish(), deadline, &never)?;
        let (ty, body) = p.read_frame(deadline, &never, 4096)?;
        if ty != S_HELLO {
            return Err(proto_err("unexpected reply"));
        }
        let mut r = In::new(&body);
        let proto = r.u32()?;
        let version = r.str()?;
        if proto != PROTO {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("the installed service is a different version ({version}); update it in Tools → Options")));
        }
        Ok(Client { p, server_version: version, serial: 0 })
    }

    fn request(&self, frame: Vec<u8>, wait: Duration) -> io::Result<(u8, Vec<u8>)> {
        // Nothing ends a request but its deadline, so the thread sleeps until the reply is
        // there (an idle volume's journal is asked every 400 ms: waking every 100 ms to ask
        // a stop function that never says yes was four of five wake-ups).
        let deadline = Instant::now() + wait;
        self.p.write_all_opt(&frame, deadline, None)?;
        let mut body = Vec::new();
        let ty = self.p.read_frame_opt(&mut body, deadline, None, MAX_FRAME)?;
        Ok((ty, body))
    }

    pub fn open(&mut self, letter: char) -> io::Result<u64> {
        let (ty, body) = self.request(Out::new(C_OPEN).u8(letter as u8).finish(), Duration::from_secs(30))?;
        let mut r = In::new(&body);
        match ty {
            S_OK => {
                self.serial = r.u64()?;
                Ok(self.serial)
            }
            S_ERR => {
                let code = r.u32()?;
                Err(service_error(code, &r.str()?))
            }
            _ => Err(proto_err("unexpected reply")),
        }
    }

    pub fn serial(&self) -> u64 {
        self.serial
    }

    fn simple(&self, frame: Vec<u8>) -> Result<Vec<u8>, u32> {
        match self.request(frame, Duration::from_secs(30)) {
            Ok((S_OK, body)) => Ok(body),
            Ok((S_ERR, body)) => Err(In::new(&body).u32().unwrap_or(1)),
            Ok(_) => Err(ERROR_INVALID_DATA),
            Err(e) => Err(io_code(&e)),
        }
    }

    pub fn journal_query(&self) -> Result<Journal, u32> {
        let body = self.simple(Out::new(C_JQUERY).finish())?;
        let mut r = In::new(&body);
        let j = (|| -> io::Result<Journal> { Ok(Journal { id: r.u64()?, first_usn: r.i64()?, next_usn: r.i64()?, lowest_valid: r.i64()? }) })();
        j.map_err(|_| ERROR_INVALID_DATA)
    }

    pub fn journal_create(&self) -> Result<(), u32> {
        self.simple(Out::new(C_JCREATE).finish()).map(|_| ())
    }

    /// Receive the parsed MFT into `sink`, chunk by chunk as the service reads it. `stop`
    /// aborts (the service notices the closed pipe). After an error the session is of no
    /// further use (chunks may still be on their way).
    pub fn read_mft(&self, sink: &mut dyn MftSink, progress: &(dyn Fn(u64, u64) + Sync), stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
        self.p.write_all(&Out::new(C_READMFT).finish(), Instant::now() + Duration::from_secs(30), stop)?;
        let mut body = Vec::new();
        let mut chunk = ChunkOut::default();
        let mut total: Option<u64> = None;
        let (mut slots, mut names, mut name_bytes) = (0u64, 0u64, 0u64);
        loop {
            // The service sends something at least every few seconds: a notice while it waits
            // for a free read slot, then the chunks as it reads them.
            let ty = self.p.read_frame_into(&mut body, Instant::now() + Duration::from_secs(120), stop, MAX_FRAME)?;
            match ty {
                S_PROGRESS => {
                    let mut r = In::new(&body);
                    progress(r.u64()?, r.u64()?);
                }
                S_MFT_BEGIN => {
                    if total.is_some() {
                        return Err(proto_err("unexpected reply"));
                    }
                    let mut r = In::new(&body);
                    let (t, in_use) = (r.u64()?, r.u64()?);
                    sink.begin(t, in_use)?;
                    total = Some(t);
                }
                S_CHUNK => {
                    let Some(total) = total else { return Err(proto_err("unexpected reply")) };
                    decode_chunk(&body, &mut chunk)?;
                    slots += chunk.slots.len() as u64;
                    names += chunk.names.len() as u64;
                    name_bytes += chunk.arena.len() as u64;
                    sink.chunk(&chunk)?;
                    progress(slots, total);
                }
                S_MFT_END => {
                    let mut r = In::new(&body);
                    if total.is_none() || (r.u64()?, r.u64()?, r.u64()?) != (slots, names, name_bytes) {
                        return Err(proto_err("incomplete MFT transfer"));
                    }
                    return Ok(());
                }
                S_ERR => {
                    let mut r = In::new(&body);
                    let code = r.u32()?;
                    return Err(service_error(code, &r.str()?));
                }
                _ => return Err(proto_err("unexpected reply")),
            }
        }
    }

    pub fn read_records(&self, recs: &[u32]) -> io::Result<Vec<(u32, RecordState)>> {
        let mut out = Vec::with_capacity(recs.len());
        let mut rest = recs;
        while !rest.is_empty() {
            let chunk = &rest[..rest.len().min(50_000)];
            let mut o = Out::with_capacity(C_RECORDS, 4 + chunk.len() * 4).u32(chunk.len() as u32);
            for &r in chunk {
                o = o.u32(r);
            }
            match self.request(o.finish(), Duration::from_secs(120))? {
                // A reply may hold fewer records than asked (size cap): ask again for the rest.
                (S_RECORDS, body) => {
                    let got = decode_records(&body)?;
                    if got.is_empty() || got.len() > chunk.len() {
                        return Err(proto_err("bad records reply"));
                    }
                    rest = &rest[got.len()..];
                    out.extend(got);
                }
                (S_ERR, body) => {
                    let mut r = In::new(&body);
                    let code = r.u32()?;
                    return Err(service_error(code, &r.str()?));
                }
                _ => return Err(proto_err("unexpected reply")),
            }
        }
        Ok(out)
    }

    pub fn usn_read(&self, start: i64, journal_id: u64, wait_ms: u32) -> Result<ReadResult, u32> {
        let f = Out::new(C_USNREAD).i64(start).u64(journal_id).u32(wait_ms).finish();
        match self.request(f, Duration::from_millis(wait_ms as u64) + Duration::from_secs(30)) {
            Ok((S_TIMEOUT, _)) => Ok(ReadResult::Timeout),
            Ok((S_USN, body)) => {
                let mut r = In::new(&body);
                let mut parse = || -> io::Result<ReadResult> {
                    let next = r.i64()?;
                    let n = r.u32()? as usize;
                    let mut v = Vec::with_capacity(n.min(1 << 20));
                    for _ in 0..n {
                        v.push(UsnRecord { frn: r.u64()?, reason: r.u32()? });
                    }
                    Ok(ReadResult::Records(next, v))
                };
                parse().map_err(|_| ERROR_INVALID_DATA)
            }
            Ok((S_ERR, body)) => Err(In::new(&body).u32().unwrap_or(1)),
            Ok(_) => Err(ERROR_INVALID_DATA),
            Err(e) => Err(io_code(&e)),
        }
    }

    pub fn usn_cancel(&self) {
        let _ = self.simple(Out::new(C_USNCANCEL).finish());
    }
}

// ------------------------------------------------------------------ install / status

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
    Unknown,
}

struct Sc(windows_sys::Win32::System::Services::SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::System::Services::CloseServiceHandle(self.0) };
        }
    }
}

/// Process id of the running Anything service (None if not installed or not running).
/// Works without administrator rights.
pub fn running_pid() -> Option<u32> {
    use windows_sys::Win32::System::Services::*;
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT));
        if scm.0.is_null() {
            return None;
        }
        let svc = Sc(OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), SERVICE_QUERY_STATUS));
        if svc.0.is_null() {
            return None;
        }
        let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut need = 0u32;
        let size = std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32;
        if QueryServiceStatusEx(svc.0, SC_STATUS_PROCESS_INFO, &mut st as *mut _ as *mut u8, size, &mut need) == 0 {
            return None;
        }
        (st.dwCurrentState == SERVICE_RUNNING && st.dwProcessId != 0).then_some(st.dwProcessId)
    }
}

/// Service state; works without administrator rights.
pub fn state() -> State {
    use windows_sys::Win32::System::Services::*;
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT));
        if scm.0.is_null() {
            return State::Unknown;
        }
        let svc = Sc(OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), SERVICE_QUERY_STATUS));
        if svc.0.is_null() {
            return if GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST { State::NotInstalled } else { State::Unknown };
        }
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        if QueryServiceStatus(svc.0, &mut st) == 0 {
            return State::Unknown;
        }
        match st.dwCurrentState {
            SERVICE_RUNNING => State::Running,
            SERVICE_STOPPED => State::Stopped,
            SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => State::Starting,
            SERVICE_STOP_PENDING | SERVICE_PAUSE_PENDING | SERVICE_PAUSED => State::Stopping,
            _ => State::Unknown,
        }
    }
}

static USABLE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// Can NTFS volumes be indexed through the service right now? (Installed, running and speaking
/// our protocol.) Cached for a few seconds; cheap enough to call from the 15 s target check.
pub fn usable() -> bool {
    if let Some((t, v)) = *USABLE.lock() {
        if t.elapsed() < Duration::from_secs(10) {
            return v;
        }
    }
    let v = match state() {
        State::Running => Client::connect(Duration::from_secs(2)).is_ok(),
        // Coming up (e.g. right after boot): count on it; the index task retries.
        State::Starting => true,
        _ => false,
    };
    *USABLE.lock() = Some((Instant::now(), v));
    v
}

/// The last result of [`usable`] without checking again (for UI hints; never blocks).
pub fn usable_cached() -> bool {
    USABLE.lock().map(|(_, v)| v).unwrap_or(false)
}

pub fn forget_cached_state() {
    *USABLE.lock() = None;
}

/// Where the installer puts the program (and the service runs from).
pub fn install_dir() -> std::path::PathBuf {
    program_files().join("Anything")
}

/// The Program Files folder, from the shell (not from environment variables, which a user can
/// override for their own processes, including elevated ones they start).
pub fn program_files() -> std::path::PathBuf {
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        if SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut p) >= 0 && !p.is_null() {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            windows_sys::Win32::System::Com::CoTaskMemFree(p as *const _);
            return s.into();
        }
        if !p.is_null() {
            windows_sys::Win32::System::Com::CoTaskMemFree(p as *const _);
        }
    }
    "C:\\Program Files".into()
}

pub fn installed_exe() -> std::path::PathBuf {
    install_dir().join(crate::install::EXE_NAME)
}

/// Is the installed service binary a different build than the running executable? (Never
/// when Setup installed the program: then Setup updates the service with it.)
pub fn installed_is_outdated() -> bool {
    if crate::install::installed().is_some() {
        return false;
    }
    let meta = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
    match (meta(&installed_exe()), meta(&crate::util::exe_path())) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// A short identifier of this build (size + timestamp of the executable).
pub fn build_id() -> String {
    match std::fs::metadata(crate::util::exe_path()) {
        Ok(m) => {
            let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            format!("{:x}-{:x}", m.len(), t)
        }
        Err(_) => "unknown".into(),
    }
}

fn last_err(what: &str) -> String {
    format!("{what} failed: {}", io::Error::last_os_error())
}

fn wait_state(svc: &Sc, want: u32, timeout: Duration) -> bool {
    use windows_sys::Win32::System::Services::*;
    let end = Instant::now() + timeout;
    loop {
        let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 {
            return false;
        }
        if st.dwCurrentState == want {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn stop_service(svc: &Sc) {
    use windows_sys::Win32::System::Services::*;
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) };
    wait_state(svc, SERVICE_STOPPED, Duration::from_secs(20));
}

/// Install (or update) and start the service. Must run elevated (`--install-service`).
/// Copies this executable to the install folder first, unless it already runs from there or
/// Setup installed the program there.
pub fn install() -> Result<(), String> {
    if !crate::util::is_elevated() {
        return Err("installing the service requires administrator rights".into());
    }
    // Installed by Setup: the service runs that installation's program, which Setup keeps up
    // to date. Copying another copy over it (a portable one, say) would leave "Installed apps"
    // naming a version that isn't the one there.
    if let Some(i) = crate::install::installed() {
        let exe = i.dir.join(crate::install::EXE_NAME);
        if exe.exists() {
            return register(&exe);
        }
    }
    let src = crate::util::exe_path();
    let dir = install_dir();
    let dst = installed_exe();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    stop_if_installed();
    let same = std::fs::canonicalize(&src).ok() == std::fs::canonicalize(&dst).ok();
    if !same {
        // The old service process may need a moment to exit and release the file.
        let mut tries = 0;
        loop {
            match std::fs::copy(&src, &dst) {
                Ok(_) => break,
                Err(_) if tries < 40 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => return Err(format!("cannot copy the program to {}: {e}", dst.display())),
            }
        }
    }
    register(&dst)
}

/// Stop the service, if it is installed and running, and wait until it has. Must run elevated.
pub fn stop_if_installed() {
    use windows_sys::Win32::System::Services::*;
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT));
        if scm.0.is_null() {
            return;
        }
        let svc = Sc(OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS));
        if !svc.0.is_null() {
            stop_service(&svc);
        }
    }
}

/// Start the service, if it is installed and not running. Must run elevated.
pub fn start_if_installed() {
    use windows_sys::Win32::System::Services::*;
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT));
        if scm.0.is_null() {
            return;
        }
        let svc = Sc(OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS));
        if !svc.0.is_null() && StartServiceW(svc.0, 0, std::ptr::null()) != 0 {
            wait_state(&svc, SERVICE_RUNNING, Duration::from_secs(15));
        }
    }
    forget_cached_state();
}

/// Is the service registered (running or not)?
pub fn is_installed() -> bool {
    !matches!(state(), State::NotInstalled)
}

/// Register (or re-register) the service to run `exe`, and start it. Must run elevated.
pub fn register(exe: &std::path::Path) -> Result<(), String> {
    use windows_sys::Win32::System::Services::*;
    if !crate::util::is_elevated() {
        return Err("installing the service requires administrator rights".into());
    }
    let dst = exe;
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS));
        if scm.0.is_null() {
            return Err(last_err("OpenSCManager"));
        }
        let name = wide(SERVICE_NAME);
        let existing = Sc(OpenServiceW(scm.0, name.as_ptr(), SERVICE_ALL_ACCESS));
        if !existing.0.is_null() {
            stop_service(&existing);
        }
        let bin = wide(&format!("\"{}\" --service", dst.display()));
        let display = wide(DISPLAY_NAME);
        let svc = if existing.0.is_null() {
            let h = CreateServiceW(
                scm.0,
                name.as_ptr(),
                display.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(), // LocalSystem
                std::ptr::null(),
            );
            if h.is_null() {
                return Err(last_err("CreateService"));
            }
            Sc(h)
        } else {
            let ok = ChangeServiceConfigW(
                existing.0,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                display.as_ptr(),
            );
            if ok == 0 {
                return Err(last_err("ChangeServiceConfig"));
            }
            existing
        };
        let mut desc = wide(DESCRIPTION);
        let d = SERVICE_DESCRIPTIONW { lpDescription: desc.as_mut_ptr() };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, &d as *const _ as *const _);
        // Restart automatically if it ever crashes (5 s, 3 times, counter reset daily).
        let mut actions = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 }, SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 }, SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30000 }];
        let fa =
            SERVICE_FAILURE_ACTIONSW { dwResetPeriod: 86400, lpRebootMsg: std::ptr::null_mut(), lpCommand: std::ptr::null_mut(), cActions: actions.len() as u32, lpsaActions: actions.as_mut_ptr() };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_FAILURE_ACTIONS, &fa as *const _ as *const _);
        if StartServiceW(svc.0, 0, std::ptr::null()) == 0 && GetLastError() != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(last_err("StartService"));
        }
        if !wait_state(&svc, SERVICE_RUNNING, Duration::from_secs(15)) {
            return Err("the service did not start".into());
        }
    }
    forget_cached_state();
    Ok(())
}

/// Stop and remove the service and its program copy. Must run elevated.
pub fn uninstall() -> Result<(), String> {
    use windows_sys::Win32::System::Services::*;
    if !crate::util::is_elevated() {
        return Err("removing the service requires administrator rights".into());
    }
    unsafe {
        let scm = Sc(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS));
        if scm.0.is_null() {
            return Err(last_err("OpenSCManager"));
        }
        let svc = Sc(OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), SERVICE_ALL_ACCESS));
        if !svc.0.is_null() {
            stop_service(&svc);
            if DeleteService(svc.0) == 0 && GetLastError() != ERROR_SERVICE_MARKED_FOR_DELETE {
                return Err(last_err("DeleteService"));
            }
        }
    }
    let dst = installed_exe();
    // The program copy goes too, unless Setup installed the program there (then it is the
    // program itself; the uninstaller removes it).
    if dst.exists() && dst != crate::util::exe_path() && crate::install::installed().is_none() {
        let mut removed = false;
        for _ in 0..40 {
            if std::fs::remove_file(&dst).is_ok() {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if !removed {
            let w = wide(&dst.display().to_string());
            unsafe { MoveFileExW(w.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
        }
        let _ = std::fs::remove_dir(install_dir());
    }
    forget_cached_state();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip() {
        let chunk = ChunkOut {
            first_rec: 4096,
            slots: vec![Slot { size: 123, mtime: 456, ctime: 11, atime: 22, flags: 7, seq: 8, state: 3 }, Slot { size: u64::MAX >> 16, mtime: 0, ctime: 0, atime: 0, flags: 0, seq: 65535, state: 5 }],
            names: vec![NameRec { rec: 4096, parent: 5, parent_seq: 5, off: 0, len: 3 }, NameRec { rec: 4097, parent: 4096, parent_seq: 8, off: 3, len: 7 }],
            arena: b"dirw\xC3\xB6.txt".to_vec(),
            ext_sizes: vec![(4097, 5_000_000_000)],
        };
        let mut f = Vec::new();
        encode_chunk(&chunk, &mut f);
        assert_eq!(f[4], S_CHUNK);
        assert_eq!(u32::from_le_bytes(f[..4].try_into().unwrap()) as usize, f.len() - 4);
        // Decoded into a chunk that held another one before (the client reuses it).
        let mut back = ChunkOut { first_rec: 1, slots: vec![Slot::default(); 9], names: chunk.names.clone(), arena: vec![1; 99], ext_sizes: vec![(1, 1); 5] };
        decode_chunk(&f[5..], &mut back).unwrap();
        assert_eq!((back.first_rec, back.slots.len(), back.names.len()), (4096, 2, 2));
        let (s0, s1) = (back.slots[0], back.slots[1]);
        assert_eq!((s0.size, s0.mtime, s0.ctime, s0.atime, s0.flags, s0.seq, s0.state), (123, 456, 11, 22, 7, 8, 3));
        assert_eq!((s1.size, s1.seq, s1.state), (u64::MAX >> 16, 65535, 5));
        let n1 = back.names[1];
        assert_eq!((n1.rec, n1.parent, n1.parent_seq, n1.off, n1.len), (4097, 4096, 8, 3, 7));
        assert_eq!((&back.arena, &back.ext_sizes), (&chunk.arena, &chunk.ext_sizes));
        // A frame cut short anywhere, or counts that claim more than is there, are errors.
        for cut in [0, 3, 15, 16, 40, 16 + 2 * SLOT_BYTES + NAME_BYTES, 16 + 2 * SLOT_BYTES + 2 * NAME_BYTES + 11] {
            assert!(decode_chunk(&f[5..5 + cut], &mut back).is_err(), "cut at {cut}");
        }
        let mut huge = f[5..].to_vec();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_chunk(&huge, &mut back).is_err());

        let fr = FullRecord { seq: 3, is_dir: true, size: 0, mtime: 99, ctime: 7, atime: 8, flags: 1, names: vec![(5, 5, "Wörld".into()), (9, 1, "x".into())] };
        let o = Out::new(S_RECORDS).u32(3);
        let o = encode_record(o, 40, &Ok(Some(fr)));
        let o = encode_record(o, 41, &Ok(None));
        let o = encode_record(o, 42, &Err(87));
        let f = o.finish();
        assert_eq!(u32::from_le_bytes(f[..4].try_into().unwrap()) as usize, f.len() - 4);
        let recs = decode_records(&f[5..]).unwrap();
        assert_eq!(recs.len(), 3);
        let Ok(Some(r0)) = &recs[0].1 else { panic!() };
        assert_eq!(r0.names[0].2, "Wörld");
        assert!(r0.is_dir && r0.mtime == 99 && r0.ctime == 7 && r0.atime == 8);
        assert!(matches!(recs[1].1, Ok(None)));
        assert!(matches!(recs[2].1, Err(87)));
        // Truncated input is an error, not a panic.
        assert!(decode_records(&f[5..f.len() - 3]).is_err());
    }

    #[test]
    fn pipe_session_roundtrip() {
        // A non-service server on a private pipe name: handshake + error paths, no admin needed.
        let name = format!(r"\\.\pipe\any-test-{}", std::process::id());
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let n2 = name.clone();
            let stop_ref = &stop;
            sc.spawn(move || serve_with(&n2, &|| stop_ref.load(Ordering::Relaxed), None).unwrap());
            // Stop the server even if an assertion below fails (else the scope waits forever).
            struct StopOnDrop<'a>(&'a AtomicBool);
            impl Drop for StopOnDrop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _guard = StopOnDrop(&stop);
            let mut c = None;
            for _ in 0..50 {
                match Client::connect_to(&name, Duration::from_secs(1), false) {
                    Ok(x) => {
                        c = Some(x);
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            let mut c = c.expect("connect");
            assert!(c.server_version.starts_with(env!("CARGO_PKG_VERSION")));
            // No volume opened yet.
            assert!(c.journal_query().is_err());
            // Not a local NTFS volume.
            assert!(c.open('@').is_err());
            // Only the registered service passes the check; this test server isn't it.
            assert!(Client::connect_to(&name, Duration::from_secs(1), true).is_err());
            // One logon session gets at most MAX_SESSIONS_PER_USER sessions (`c` is one).
            let more: Vec<Client> = (1..MAX_SESSIONS_PER_USER).map(|_| Client::connect_to(&name, Duration::from_secs(2), false).expect("within the limit")).collect();
            assert!(Client::connect_to(&name, Duration::from_secs(2), false).is_err(), "over the per-user limit");
            drop(more);
            std::thread::sleep(Duration::from_millis(300));
            assert!(Client::connect_to(&name, Duration::from_secs(2), false).is_ok(), "slots are freed when sessions end");
            drop(c);
        });
    }

    /// Connect to a test pipe without the handshake (retrying while the server starts).
    fn raw_connect(name: &str) -> Pipe {
        let w = wide(name);
        for _ in 0..100 {
            let h = unsafe { CreateFileW(w.as_ptr(), FILE_GENERIC_READ | FILE_WRITE_DATA, 0, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, std::ptr::null_mut()) };
            if h != INVALID_HANDLE_VALUE {
                return Pipe::new(h).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("cannot connect to {name}");
    }

    #[test]
    fn frames_of_any_size() {
        // Payloads from empty to several pipe buffers long arrive whole and in order (reads
        // and writes are split at 1 MB); a zero length is refused.
        let name = format!(r"\\.\pipe\any-test-frames-{}", std::process::id());
        let w = wide(&name);
        let h = unsafe { CreateNamedPipeW(w.as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1, 1 << 20, 64 << 10, 0, std::ptr::null()) };
        assert!(h != INVALID_HANDLE_VALUE);
        let server = Pipe::new(h).unwrap();
        let sizes = [0usize, 1, 4, 5, (1 << 20) - 5, 1 << 20, (1 << 20) + 3, 5 << 20];
        let payload = |i: usize, n: usize| (0..n).map(|k| (k * 31 + i) as u8).collect::<Vec<u8>>();
        let t = std::thread::spawn(move || {
            assert!(wait_connect(&server, &never));
            let deadline = Instant::now() + Duration::from_secs(30);
            for (i, &n) in sizes.iter().enumerate() {
                server.write_all(&Out::new(i as u8 + 1).bytes(&payload(i, n)).finish(), deadline, &never).unwrap();
            }
            server.write_all(&[0, 0, 0, 0, 1], deadline, &never).unwrap();
            server.linger(deadline, &never);
        });
        let c = raw_connect(&name);
        let deadline = Instant::now() + Duration::from_secs(30);
        for (i, &n) in sizes.iter().enumerate() {
            let (ty, body) = c.read_frame(deadline, &never, MAX_FRAME).unwrap();
            assert_eq!(ty as usize, i + 1);
            assert!(body == payload(i, n), "payload of {n} bytes");
        }
        assert!(c.read_frame(deadline, &never, MAX_FRAME).is_err());
        drop(c);
        t.join().unwrap();
    }

    #[test]
    fn stop_event_ends_the_servers_waits() {
        // With a stop event the server's waits (for a client, for a session's next request, for
        // a peer to close) only look at the stop function every few seconds: setting the event
        // must end them at once.
        let name = format!(r"\\.\pipe\any-test-event-{}", std::process::id());
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let ev = StopEvent::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (n2, s2) = (name.clone(), stop.clone());
        std::thread::spawn(move || {
            let _ = serve_with(&n2, &|| s2.load(Ordering::Relaxed), Some(ev));
            let _ = tx.send(());
        });
        // A session whose client asks nothing, and the listening instance waiting for another.
        let mut c = None;
        for _ in 0..100 {
            c = Client::connect_to(&name, Duration::from_secs(1), false).ok();
            if c.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let c = c.expect("connect");
        // A request is answered as ever (and its reply waited for without a stop function).
        assert!(c.journal_query().is_err(), "no volume opened");
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        stop.store(true, Ordering::Relaxed);
        ev.set();
        let stopped = rx.recv_timeout(Duration::from_secs(STOP_RECHECK_MS as u64 / 1000 - 2)).is_ok();
        assert!(stopped, "the server still waits {:?} after its stop event", t.elapsed());
        drop(c);
    }

    #[test]
    fn unread_reply_does_not_block_stop() {
        // A client that never reads the service's last reply (here: the hello of a protocol
        // mismatch) must not keep its session, and with it the service's stop, waiting.
        let name = format!(r"\\.\pipe\any-test-unread-{}", std::process::id());
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (n2, s2) = (name.clone(), stop.clone());
        std::thread::spawn(move || {
            let _ = serve_with(&n2, &|| s2.load(Ordering::Relaxed), None);
            let _ = tx.send(());
        });
        let p = raw_connect(&name);
        p.write_all(&Out::new(C_HELLO).u32(PROTO + 1).finish(), Instant::now() + Duration::from_secs(5), &never).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        let stopped = rx.recv_timeout(Duration::from_secs(10)).is_ok();
        drop(p);
        assert!(stopped, "the server did not stop while a client left a reply unread");
    }
}
