//! Folder indexing for any path: local folders, mapped drives and SMB shares (UNC).
//!
//! * Directories are enumerated with `GetFileInformationByHandleEx(FileFullDirectoryInfo)`
//!   into a large buffer, so a directory with millions of entries over SMB needs few round
//!   trips (the redirector issues QUERY_DIRECTORY with up to the negotiated transact size).
//! * Many directories are listed concurrently (work-stealing LIFO stack) to hide network
//!   latency; results stream into the index per buffer, so even a single huge directory
//!   never has to be held in memory as a whole.
//! * Rescans are diffs: existing entries keep their ids, only changes are applied, and
//!   directories that fail to list (offline, access denied) keep their previous contents.
//! * Quick scans list only directories whose modification time changed; resumed scans skip
//!   what an interrupted first scan already listed (see `ScanMode`).
//! * Network errors are retried in rounds; the number of parallel requests can auto-tune.
//! * Servers that refuse some of these requests (see `ListCompat`) get smaller or simpler
//!   ones, down to FindFirstFileExW.

use super::Shared;
use crate::db::{f, flags_from_attrs, NONE};
use crate::util::{filetime_to_unix, long_path_w, thousands, OwnedHandle};
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileBasicInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FindClose, FindExInfoStandard, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileAttributesExW,
    GetFileExInfoStandard, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
};

#[derive(Clone)]
pub struct RawEntry {
    pub name: String,
    pub attrs: u32,
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub atime: u32,
    /// Reparse tag when `attrs` has FILE_ATTRIBUTE_REPARSE_POINT, else 0.
    pub tag: u32,
}

impl RawEntry {
    pub fn as_entry(&self) -> Entry<'_> {
        Entry { name: &self.name, attrs: self.attrs, size: self.size, mtime: self.mtime, ctime: self.ctime, atime: self.atime, tag: self.tag }
    }
}

/// A listed entry whose name is borrowed (from the `Batch` it was read into).
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub name: &'a str,
    pub attrs: u32,
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub atime: u32,
    /// Reparse tag when `attrs` has FILE_ATTRIBUTE_REPARSE_POINT, else 0.
    pub tag: u32,
}

impl Entry<'_> {
    pub fn to_raw(&self) -> RawEntry {
        RawEntry { name: self.name.to_string(), attrs: self.attrs, size: self.size, mtime: self.mtime, ctime: self.ctime, atime: self.atime, tag: self.tag }
    }
}

struct BatchItem {
    /// Where the entry's name ends in `Batch::names` (it starts where the previous one ends).
    name_end: u32,
    attrs: u32,
    size: u64,
    mtime: u32,
    ctime: u32,
    atime: u32,
    tag: u32,
}

/// The entries of one listing request. Their names sit back to back in one string and the
/// batch is reused from directory to directory, so listing allocates nothing per entry (a scan
/// used to make two allocations per entry and one of 28 KB per directory, which had the
/// scanning threads queue for the heap).
#[derive(Default)]
pub struct Batch {
    names: String,
    items: Vec<BatchItem>,
}

impl Batch {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn clear(&mut self) {
        self.names.clear();
        self.items.clear();
    }

    /// Remove the last entry.
    fn pop(&mut self) {
        if self.items.pop().is_some() {
            self.names.truncate(self.items.last().map_or(0, |it| it.name_end as usize));
        }
    }

    /// Bytes held (to give a batch grown by a huge directory back).
    fn capacity_bytes(&self) -> usize {
        self.names.capacity() + self.items.capacity() * std::mem::size_of::<BatchItem>()
    }

    /// The name of entry `i`.
    fn name(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.items[i - 1].name_end as usize };
        &self.names[start..self.items[i].name_end as usize]
    }

    pub fn iter(&self) -> impl Iterator<Item = Entry<'_>> {
        let mut start = 0usize;
        self.items.iter().map(move |it| {
            let name = &self.names[start..it.name_end as usize];
            start = it.name_end as usize;
            Entry { name, attrs: it.attrs, size: it.size, mtime: it.mtime, ctime: it.ctime, atime: it.atime, tag: it.tag }
        })
    }

    /// Append the entries of one FILE_FULL_DIR_INFO buffer (`.` and `..` are left out).
    /// Returns the number of bytes of `b` that held entries.
    fn parse(&mut self, b: &[u8]) -> usize {
        let mut used = 0usize;
        let mut off = 0usize;
        loop {
            if off + 68 > b.len() {
                break;
            }
            let rd32 = |o: usize| u32::from_le_bytes(b[off + o..off + o + 4].try_into().unwrap());
            let rd64 = |o: usize| u64::from_le_bytes(b[off + o..off + o + 8].try_into().unwrap());
            let next = rd32(0) as usize;
            let name_len = rd32(60) as usize;
            if off + 68 + name_len > b.len() {
                break;
            }
            used = off + 68 + name_len;
            let name = &b[off + 68..off + 68 + name_len];
            if name != [b'.', 0] && name != [b'.', 0, b'.', 0] {
                push_utf16le(&mut self.names, name);
                let attrs = rd32(56);
                self.items.push(BatchItem {
                    name_end: self.names.len() as u32,
                    attrs,
                    size: rd64(40),
                    mtime: filetime_to_unix(rd64(24)),
                    ctime: filetime_to_unix(rd64(8)),
                    atime: filetime_to_unix(rd64(16)),
                    // FILE_FULL_DIR_INFO.EaSize holds the reparse tag for reparse points.
                    tag: if attrs & 0x400 != 0 { rd32(64) } else { 0 },
                });
            }
            if next == 0 {
                break;
            }
            off += next;
        }
        used
    }

    /// Append one entry found by FindFirstFileExW / FindNextFileW (`.` and `..` included).
    fn push_found(&mut self, fd: &WIN32_FIND_DATAW) {
        let n = fd.cFileName.iter().position(|&c| c == 0).unwrap_or(fd.cFileName.len());
        let name = &fd.cFileName[..n];
        if name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16] {
            return;
        }
        if name.iter().all(|&c| c < 0x80) {
            self.names.extend(name.iter().map(|&c| c as u8 as char));
        } else {
            self.names.extend(char::decode_utf16(name.iter().copied()).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)));
        }
        let ft = |t: &windows_sys::Win32::Foundation::FILETIME| filetime_to_unix(((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64);
        self.items.push(BatchItem {
            name_end: self.names.len() as u32,
            attrs: fd.dwFileAttributes,
            size: ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64,
            mtime: ft(&fd.ftLastWriteTime),
            ctime: ft(&fd.ftCreationTime),
            atime: ft(&fd.ftLastAccessTime),
            // WIN32_FIND_DATAW.dwReserved0 holds the reparse tag for reparse points.
            tag: if fd.dwFileAttributes & 0x400 != 0 { fd.dwReserved0 } else { 0 },
        });
    }
}

/// Append a UTF-16 (little endian) name as UTF-8; unpaired surrogates become U+FFFD, as with
/// `String::from_utf16_lossy`.
fn push_utf16le(out: &mut String, name: &[u8]) {
    let units = name.as_chunks::<2>().0;
    out.reserve(units.len());
    if units.iter().all(|c| c[1] == 0 && c[0] < 0x80) {
        out.extend(units.iter().map(|c| c[0] as char));
    } else {
        out.extend(char::decode_utf16(units.iter().map(|c| u16::from_le_bytes(*c))).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)));
    }
}

/// A path as `list_dir` takes it (extended-length, maybe NUL-terminated) as users write it.
fn display_path(w: &[u16]) -> String {
    let s = crate::util::from_wide(w);
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    }
}

/// Should a folder scan descend into this directory? Junctions and symbolic links ("name
/// surrogates") are skipped: they point elsewhere and can loop. Other reparse points (OneDrive
/// and other cloud-file folders, DFS links, dedup…) are ordinary folders with content.
pub fn descend_into(attrs: u32, tag: u32) -> bool {
    const DIRECTORY: u32 = 0x10;
    const REPARSE_POINT: u32 = 0x400;
    const NAME_SURROGATE: u32 = 0x2000_0000;
    attrs & DIRECTORY != 0 && (attrs & REPARSE_POINT == 0 || tag & NAME_SURROGATE == 0)
}

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_CANCELLED: u32 = 1223;

/// Errors worth retrying (network hiccups).
pub fn is_transient(e: u32) -> bool {
    matches!(e, 21 | 53 | 54 | 55 | 59 | 64 | 121 | 240 | 1222 | 1231 | 1236 | 1450 | 2250 | 6118)
}

/// Errors with which a server refuses a kind of listing request (rather than failing to read
/// the folder): "the parameter is incorrect" (87, also for an unknown information class),
/// "incorrect function", "not supported" and "invalid level".
fn refused(e: u32) -> bool {
    matches!(e, 1 | 50 | 87 | 124)
}

/// The smallest listing request; one refused at this size is not tried smaller.
const MIN_REQUEST: usize = 4096;
/// A first request up to this size that is refused is tried again without asking to restart
/// the listing before it is tried smaller. (Larger ones are refused for their size: SMB servers
/// that negotiate older versions take at most 64 KB.)
const RESTART_SUSPECT: usize = 64 << 10;

/// What the server of a folder volume accepts for listings. Windows servers take every request
/// `list_dir` makes, but others may refuse some (error 87, "the parameter is incorrect"):
/// requests larger than the size they negotiated, the request that restarts a listing, or the
/// listing class altogether. A refused request is made again smaller or simpler, and once that
/// is accepted, later listings of the volume start out that way (until the program restarts).
/// If no form is accepted, the folder is listed with FindFirstFileExW, which asks for the class
/// that every server supports.
pub struct ListCompat {
    /// The volume, for the log.
    name: String,
    /// Largest request to make (no limit until a request is refused for its size).
    max_bytes: AtomicUsize,
    /// The first request of a listing doesn't ask to restart it (a new handle starts at the
    /// beginning anyway).
    no_restart: AtomicBool,
    /// List with FindFirstFileExW.
    use_find: AtomicBool,
    sim: SimServer,
}

/// Refusals made up for testing (`ANY_SIM_LIST`, or set by unit tests).
#[derive(Default)]
struct SimServer {
    /// Requests larger than this are refused (0: any size is fine).
    max_bytes: AtomicUsize,
    /// Requests that restart a listing are refused.
    restart: AtomicBool,
    /// Every request is refused (FindFirstFileExW still works).
    all: AtomicBool,
    /// A listing's requests after the first fail with this error (0: they don't).
    later: AtomicU32,
}

impl SimServer {
    /// The error the simulated server answers this request with, if any.
    fn answer(&self, first: bool, restart: bool, bytes: usize) -> Option<u32> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        if self.all.load(Ordering::Relaxed) || (restart && self.restart.load(Ordering::Relaxed)) || (max > 0 && bytes > max) {
            return Some(87);
        }
        match self.later.load(Ordering::Relaxed) {
            e if e != 0 && !first => Some(e),
            _ => None,
        }
    }
}

impl ListCompat {
    pub fn new(name: &str) -> ListCompat {
        let c = ListCompat { name: name.to_string(), max_bytes: AtomicUsize::new(usize::MAX), no_restart: AtomicBool::new(false), use_find: AtomicBool::new(false), sim: SimServer::default() };
        // ANY_SIM_LIST=<largest request accepted, in bytes>,restart,all (any of them, in any
        // order): has every volume's server refuse those requests. Not set = no effect.
        if let Ok(v) = std::env::var("ANY_SIM_LIST") {
            for t in v.split(',').map(str::trim) {
                match t {
                    "restart" => c.sim.restart.store(true, Ordering::Relaxed),
                    "all" => c.sim.all.store(true, Ordering::Relaxed),
                    _ => c.sim.max_bytes.store(t.parse().unwrap_or(0), Ordering::Relaxed),
                }
            }
        }
        c
    }

    /// The ways listings of this volume work around what the server refused (None: none).
    pub fn describe(&self) -> Option<String> {
        let mut ways = Vec::new();
        if self.use_find.load(Ordering::Relaxed) {
            ways.push("folders are listed with FindFirstFile".to_string());
        } else {
            let max = self.max_bytes.load(Ordering::Relaxed);
            if max != usize::MAX {
                ways.push(format!("listing requests of at most {} KB", max >> 10));
            }
            if self.no_restart.load(Ordering::Relaxed) {
                ways.push("listings without the restart request".to_string());
            }
        }
        (!ways.is_empty()).then(|| format!("refused some listing requests (error 87); now {}", ways.join(", ")))
    }

    /// A listing that the server refused in some form succeeded in this one: list that way from
    /// now on.
    fn learn(&self, cap: Option<usize>, no_restart: bool, find: bool, e: u32) {
        let name = &self.name;
        if no_restart && !self.no_restart.swap(true, Ordering::Relaxed) {
            crate::log_warn!("{name}: the server refused a request to restart a folder listing (error {e}); listing without it");
        }
        if let Some(cap) = cap {
            if self.max_bytes.fetch_min(cap, Ordering::Relaxed) > cap {
                crate::log_warn!("{name}: the server refused larger folder listing requests (error {e}); asking for at most {} KB at a time", cap >> 10);
            }
        }
        if find && !self.use_find.swap(true, Ordering::Relaxed) {
            crate::log_warn!("{name}: the server refused folder listing requests (error {e}); listing folders with FindFirstFile");
        }
    }
}

// ------------------------------------------------------------------ simulated network (testing)

/// `ANY_SIM_NET=<round trip ms>[,<failures per mille>]` adds that delay to every directory
/// open, listing request and attribute query, and makes that share of directory listings fail
/// with a network error. It lets latency hiding, the auto-tuner and the retries be measured on
/// a fast local disk. Not set = no effect.
struct SimNet {
    rtt: Duration,
    fail_permille: u64,
}

fn sim() -> Option<&'static SimNet> {
    static S: std::sync::OnceLock<Option<SimNet>> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        let v = std::env::var("ANY_SIM_NET").ok()?;
        let mut it = v.split(',');
        let rtt = it.next()?.trim().parse::<u64>().ok()?;
        let fail_permille = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
        Some(SimNet { rtt: Duration::from_millis(rtt), fail_permille })
    })
    .as_ref()
}

fn sim_round_trip() {
    if let Some(s) = sim() {
        if !s.rtt.is_zero() {
            std::thread::sleep(s.rtt);
        }
    }
}

fn sim_failure() -> bool {
    static SEED: AtomicU64 = AtomicU64::new(0x2545_F491_4F6C_DD1D);
    match sim() {
        Some(s) if s.fail_permille > 0 => {
            let mut x = SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^= x >> 33;
            x % 1000 < s.fail_permille
        }
        _ => false,
    }
}

/// List one directory. `sink` receives the entries per buffer (in `batch`, which is reused);
/// return false to abort. With the last entries (possibly none) it also gets `Some(the
/// directory's own modification time)`: the directory was then read completely, and the sink
/// has been called at least once. So a directory that fits one buffer, as nearly all do, is
/// handed over in a single call.
/// `path` is a NUL-terminated extended-length path. The buffer starts at whatever size it has
/// and grows (up to `max_bytes`) when a directory fills it, so a huge directory needs few round
/// trips (the redirector issues QUERY_DIRECTORY with up to the negotiated transact size) while
/// the many small ones don't tie up big buffers.
///
/// Returns the directory's own modification time, read from its handle *before* listing. The
/// time a parent's listing shows for a subfolder is a copy NTFS updates lazily (it can lag
/// until the folder is opened), so it can't tell whether the folder changed.
///
/// `compat` holds what the volume's server accepts; a request it refuses is made again in a
/// form it may accept (see `ListCompat`).
pub fn list_dir(path: &[u16], buf: &mut Vec<u64>, batch: &mut Batch, max_bytes: usize, compat: &ListCompat, mut sink: impl FnMut(&Batch, Option<u32>) -> bool) -> Result<u32, u32> {
    sim_round_trip();
    if sim_failure() {
        return Err(64); // ERROR_NETNAME_DELETED
    }
    let h = unsafe {
        CreateFileW(path.as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    let h = OwnedHandle(h);
    let own_mtime = {
        let mut bi: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandleEx(h.0, FileBasicInfo, &mut bi as *mut _ as *mut _, std::mem::size_of::<FILE_BASIC_INFO>() as u32) };
        if ok != 0 {
            filetime_to_unix(bi.LastWriteTime as u64)
        } else {
            0
        }
    };
    // The entries of the previous request stay in `batch` until the next request has
    // answered: only then is it known whether they were the last ones.
    batch.clear();
    if compat.use_find.load(Ordering::Relaxed) {
        return list_found(path, batch, own_mtime, 0, &mut sink);
    }
    // What the server accepts as far as is known. A refusal lowers these for this listing; they
    // are passed on to the volume's later listings once a request made that way is answered.
    let mut cap = max_bytes.min(compat.max_bytes.load(Ordering::Relaxed)).max(MIN_REQUEST);
    let mut cap_lowered = false;
    let mut no_restart = compat.no_restart.load(Ordering::Relaxed);
    // The error of the last refusal, until a request made the new way has been answered.
    let mut refusal: Option<u32> = None;
    buf.truncate(cap / 8);
    buf.resize(buf.len().max(MIN_REQUEST / 8), 0);
    let mut first = true;
    // Entries handed to `sink` so far.
    let mut handed = 0usize;
    loop {
        let bytes = (buf.len() * 8).min(u32::MAX as usize) as u32;
        let restart = first && !no_restart;
        let class = if restart { FileFullDirectoryRestartInfo } else { FileFullDirectoryInfo };
        sim_round_trip();
        let r = match compat.sim.answer(first, restart, bytes as usize) {
            Some(e) => Err(e),
            None if unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr() as *mut _, bytes) } != 0 => Ok(()),
            None => Err(unsafe { GetLastError() }),
        };
        if let Err(e) = r {
            // ERROR_FILE_NOT_FOUND for the first request: nothing in the folder (servers that
            // don't list "." and ".." say so).
            if e == ERROR_NO_MORE_FILES || (first && e == ERROR_FILE_NOT_FOUND) {
                if let Some(e) = refusal.take() {
                    compat.learn(cap_lowered.then_some(cap), no_restart, false, e);
                }
                return if sink(batch, Some(own_mtime)) { Ok(own_mtime) } else { Err(ERROR_CANCELLED) };
            }
            if refused(e) {
                refusal = Some(e);
                if restart && bytes as usize <= RESTART_SUSPECT {
                    no_restart = true;
                    continue;
                }
                if bytes as usize > MIN_REQUEST {
                    cap = (bytes as usize / 4).max(MIN_REQUEST);
                    cap_lowered = true;
                    buf.truncate(cap / 8);
                    continue;
                }
                // Refused in every form: the rest of the folder comes from FindFirstFileExW.
                if !batch.is_empty() {
                    if !sink(batch, None) {
                        return Err(ERROR_CANCELLED);
                    }
                    handed += batch.len();
                    batch.clear();
                }
                let r = list_found(path, batch, own_mtime, handed, &mut sink);
                if r.is_ok() {
                    compat.learn(None, false, true, e);
                }
                return r;
            }
            // What was read before the failure is still handed over.
            if !batch.is_empty() && !sink(batch, None) {
                return Err(ERROR_CANCELLED);
            }
            return Err(e);
        }
        if let Some(e) = refusal.take() {
            compat.learn(cap_lowered.then_some(cap), no_restart, false, e);
        }
        first = false;
        if !batch.is_empty() {
            if !sink(batch, None) {
                return Err(ERROR_CANCELLED);
            }
            handed += batch.len();
            batch.clear();
        }
        let used = batch.parse(unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, bytes as usize) });
        // A (nearly) full buffer means a big directory: fetch the rest in bigger requests.
        if used * 4 >= bytes as usize * 3 && (bytes as usize) < cap {
            let nb = (bytes as usize * 4).min(cap);
            buf.resize(nb / 8, 0);
        }
    }
}

/// List a folder with FindFirstFileExW, for servers that refuse `list_dir`'s own requests. It
/// asks for the class with short names, which every SMB server supports. The first `skip`
/// entries were handed over already (by requests made before the server refused one), and the
/// listing comes in the same order. `sink` and the result are as for `list_dir`.
fn list_found(path: &[u16], batch: &mut Batch, own_mtime: u32, mut skip: usize, sink: &mut impl FnMut(&Batch, Option<u32>) -> bool) -> Result<u32, u32> {
    struct FindHandle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for FindHandle {
        fn drop(&mut self) {
            unsafe { FindClose(self.0) };
        }
    }
    /// Entries handed over at a time (a folder with up to this many comes in one call).
    const AT_ONCE: usize = 2048;
    let mut pattern: Vec<u16> = path.iter().copied().take_while(|&c| c != 0).collect();
    if pattern.last() != Some(&(b'\\' as u16)) {
        pattern.push(b'\\' as u16);
    }
    pattern.extend([b'*' as u16, 0]);
    let mut fd: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    sim_round_trip();
    let h = unsafe { FindFirstFileExW(pattern.as_ptr(), FindExInfoStandard, &mut fd as *mut _ as *mut _, FindExSearchNameMatch, std::ptr::null(), 0) };
    if h == INVALID_HANDLE_VALUE {
        return match unsafe { GetLastError() } {
            // Nothing in the folder.
            ERROR_FILE_NOT_FOUND if sink(batch, Some(own_mtime)) => Ok(own_mtime),
            ERROR_FILE_NOT_FOUND => Err(ERROR_CANCELLED),
            e => Err(e),
        };
    }
    let h = FindHandle(h);
    loop {
        let before = batch.len();
        batch.push_found(&fd);
        if skip > 0 && batch.len() > before {
            batch.pop();
            skip -= 1;
        }
        if batch.len() >= AT_ONCE {
            if !sink(batch, None) {
                return Err(ERROR_CANCELLED);
            }
            batch.clear();
        }
        if unsafe { FindNextFileW(h.0, &mut fd) } == 0 {
            let e = unsafe { GetLastError() };
            if e == ERROR_NO_MORE_FILES {
                return if sink(batch, Some(own_mtime)) { Ok(own_mtime) } else { Err(ERROR_CANCELLED) };
            }
            if !batch.is_empty() && !sink(batch, None) {
                return Err(ERROR_CANCELLED);
            }
            return Err(e);
        }
    }
}

/// Attributes and modification time of a NUL-terminated (extended-length) path. One round
/// trip on SMB (the redirector compounds open + query + close), against three or four for a
/// listing.
fn quick_stat(pathz: &[u16]) -> Result<(u32, u32), u32> {
    sim_round_trip();
    let mut d: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    if unsafe { GetFileAttributesExW(pathz.as_ptr(), GetFileExInfoStandard, &mut d as *mut _ as *mut _) } == 0 {
        return Err(unsafe { GetLastError() });
    }
    let mt = ((d.ftLastWriteTime.dwHighDateTime as u64) << 32) | d.ftLastWriteTime.dwLowDateTime as u64;
    Ok((d.dwFileAttributes, filetime_to_unix(mt)))
}

/// `stat` many paths concurrently (applying a batch of change notifications from a share costs
/// one round trip per path; done one by one that is seconds for a few thousand changes).
pub fn stat_many(paths: &[String], threads: usize) -> Vec<Option<RawEntry>> {
    let n = paths.len();
    let mut out: Vec<Option<RawEntry>> = (0..n).map(|_| None).collect();
    let workers = threads.clamp(1, 128).min(n.div_ceil(4)).max(1);
    if workers <= 1 {
        for (i, p) in paths.iter().enumerate() {
            out[i] = stat(p);
        }
        return out;
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                sc.spawn(|| {
                    let mut got = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        got.push((i, stat(&paths[i])));
                    }
                    got
                })
            })
            .collect();
        for h in handles {
            for (i, r) in h.join().unwrap_or_default() {
                out[i] = r;
            }
        }
    });
    out
}

/// Is this a bare server path like `\\nas` (no share component)?
pub fn is_bare_server(path: &str) -> bool {
    path.strip_prefix(r"\\").is_some_and(|r| !r.is_empty() && !r.contains('\\'))
}

/// List the disk shares of a server (`\\nas` -> `\\nas\media`, `\\nas\backup`, …),
/// skipping administrative/special shares such as C$ and ADMIN$.
pub fn list_shares(server: &str) -> Result<Vec<String>, u32> {
    use windows_sys::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
    use windows_sys::Win32::Storage::FileSystem::{NetShareEnum, SHARE_INFO_1, STYPE_SPECIAL};
    let srv = crate::util::wide(server);
    let mut out = Vec::new();
    let mut resume = 0u32;
    loop {
        let mut buf: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let r = unsafe { NetShareEnum(srv.as_ptr(), 1, &mut buf, u32::MAX, &mut read, &mut total, &mut resume) };
        if r != 0 && r != 234 {
            if !buf.is_null() {
                unsafe { NetApiBufferFree(buf as *const _) };
            }
            return Err(r);
        }
        if !buf.is_null() {
            let items = unsafe { std::slice::from_raw_parts(buf as *const SHARE_INFO_1, read as usize) };
            for it in items {
                // low bits = type (0 = disk); high bit = special/admin share
                if it.shi1_type & 0xFF == 0 && it.shi1_type & STYPE_SPECIAL == 0 && !it.shi1_netname.is_null() {
                    let name = unsafe {
                        let mut n = 0;
                        while *it.shi1_netname.add(n) != 0 {
                            n += 1;
                        }
                        String::from_utf16_lossy(std::slice::from_raw_parts(it.shi1_netname, n))
                    };
                    if !name.ends_with('$') {
                        out.push(format!(r"{}\{}", server.trim_end_matches('\\'), name));
                    }
                }
            }
            unsafe { NetApiBufferFree(buf as *const _) };
        }
        if r != 234 {
            break; // 234 = ERROR_MORE_DATA
        }
    }
    out.sort();
    Ok(out)
}

/// Stat a single path. None = does not exist / inaccessible.
pub fn stat(path: &str) -> Option<RawEntry> {
    sim_round_trip();
    let w = long_path_w(path);
    let mut d: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileAttributesExW(w.as_ptr(), GetFileExInfoStandard, &mut d as *mut _ as *mut _) };
    if ok == 0 {
        return None;
    }
    let name = path.rsplit('\\').next().unwrap_or(path).to_string();
    let ft = |t: &windows_sys::Win32::Foundation::FILETIME| filetime_to_unix(((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64);
    let mt = ((d.ftLastWriteTime.dwHighDateTime as u64) << 32) | d.ftLastWriteTime.dwLowDateTime as u64;
    let tag = if d.dwFileAttributes & 0x400 != 0 { reparse_tag(&w) } else { 0 };
    Some(RawEntry {
        name,
        attrs: d.dwFileAttributes,
        size: ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64,
        mtime: filetime_to_unix(mt),
        ctime: ft(&d.ftCreationTime),
        atime: ft(&d.ftLastAccessTime),
        tag,
    })
}

/// The reparse tag of a path (NUL-terminated wide string), 0 if unknown.
fn reparse_tag(w: &[u16]) -> u32 {
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    let mut fd: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let h = unsafe { FindFirstFileW(w.as_ptr(), &mut fd) };
    if h == INVALID_HANDLE_VALUE {
        return 0;
    }
    unsafe { FindClose(h) };
    fd.dwReserved0
}

/// Precompute exclusion keys (lower-cased extended-length UTF-16 paths).
pub fn exclude_keys(paths: &[String]) -> Vec<Vec<u16>> {
    paths
        .iter()
        .map(|p| {
            let mut w = long_path_w(&crate::util::normalize_folder_path(p));
            w.pop();
            w.iter().map(|&c| if c < 128 { (c as u8).to_ascii_lowercase() as u16 } else { c }).collect()
        })
        .collect()
}

#[derive(Default, Debug)]
pub struct ScanResult {
    /// Directories listed.
    pub dirs: u64,
    /// Known directories that didn't need listing (unchanged in a quick scan, or already
    /// listed by an interrupted first scan).
    pub skipped: u64,
    pub entries: u64,
    pub errors: u64,
    /// Directories that still couldn't be read after the retry rounds (network errors).
    pub failed: u64,
    pub removed: u64,
    pub root_error: Option<u32>,
    pub completed: bool,
    /// Most parallel requests used (the auto-tuner's peak).
    pub peak_parallel: usize,
}

/// How a scan treats the directories it already knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanMode {
    /// List every directory (first index, nightly/periodic rescans, "Rescan now").
    Full,
    /// List only directories whose modification time changed: a directory's time changes
    /// whenever an entry is added, removed or renamed in it. A known, unchanged directory
    /// costs one attribute query (one round trip) instead of a listing (three or four).
    /// `since` = start of the last full scan (unix seconds): directories modified after it
    /// are always listed, which covers changes within the same second as the last listing.
    /// Sizes and dates of files edited in place are refreshed by live monitoring and by the
    /// next full scan.
    Quick { since: u64 },
    /// Continue an interrupted first scan: directories it already listed completely are not
    /// listed again (only their subdirectories are visited).
    Resume,
}

/// Scan settings.
pub struct ScanParams<'a> {
    /// Parallel directory requests (the maximum, when `adaptive`).
    pub threads: usize,
    /// Largest listing buffer per request (buffers start at 64 KB and grow for big folders).
    pub max_buf: usize,
    pub mode: ScanMode,
    /// Auto-tune the number of parallel requests to what the share sustains (network shares).
    pub adaptive: bool,
    pub exclude: &'a super::exclude::Excluder,
    pub status_key: &'a str,
}

#[derive(Clone, Copy)]
struct KnownDir {
    old_mtime: u32,
    listed_before: bool,
}

#[derive(Clone)]
struct Job {
    dir: u32,
    path: Vec<u16>,
    /// For directories already in the index before this scan: what was known about them, and
    /// their current modification time if already known (otherwise it is queried).
    known: Option<(KnownDir, Option<u32>)>,
}

/// Subfolders of one folder that are waiting to be scanned. They share their parent's path
/// and one string of names; a subfolder's own path is put together only when a thread takes
/// it. (A queued path per subfolder was a large part of a scan's peak memory when one folder
/// holds very many of them: C:\Windows\WinSxS has 110,000.)
#[derive(Default)]
struct Group {
    /// The parent's path (extended-length UTF-16, no NUL).
    parent: Vec<u16>,
    names: String,
    /// (id, where its name ends in `names`).
    dirs: Vec<(u32, u32)>,
    /// What was known about each before the scan (quick and resumed scans). May be shorter
    /// than `dirs`: nothing is known about the rest.
    known: Vec<Option<KnownDir>>,
}

impl Group {
    fn clear(&mut self) {
        self.names.clear();
        self.dirs.clear();
        self.known.clear();
    }

    fn push(&mut self, id: u32, name: &str, known: Option<KnownDir>) {
        if known.is_some() {
            self.known.resize(self.dirs.len(), None);
            self.known.push(known);
        }
        self.names.push_str(name);
        self.dirs.push((id, self.names.len() as u32));
    }

    fn job(&self, i: usize) -> Job {
        let start = if i == 0 { 0 } else { self.dirs[i - 1].1 as usize };
        let (dir, end) = self.dirs[i];
        let mut path = Vec::new();
        child_path_into(&mut path, &self.parent, &self.names[start..end as usize]);
        Job { dir, path, known: self.known.get(i).copied().flatten().map(|k| (k, None)) }
    }
}

/// Collects the subfolders of the folder being listed, in groups of bounded size: a folder
/// with very many subfolders then needs no single big block, and the memory is given back
/// group by group as the scan works through them.
#[derive(Default)]
struct Subdirs {
    full: Vec<Group>,
    cur: Group,
}

impl Subdirs {
    const GROUP_MAX: usize = 4096;

    fn clear(&mut self) {
        self.full.clear();
        self.cur.clear();
    }

    fn push(&mut self, id: u32, name: &str, known: Option<KnownDir>) {
        if self.cur.dirs.len() >= Self::GROUP_MAX {
            self.full.push(std::mem::take(&mut self.cur));
        }
        self.cur.push(id, name, known);
    }

    /// The finished groups of the subfolders of `parent` (none if it has no subfolders).
    fn under(mut self, mut parent: Vec<u16>) -> Vec<Group> {
        if !self.cur.dirs.is_empty() {
            self.full.push(self.cur);
        }
        let n = self.full.len();
        for (i, g) in self.full.iter_mut().enumerate() {
            g.parent = if i + 1 == n { std::mem::take(&mut parent) } else { parent.clone() };
        }
        self.full
    }
}

enum Work {
    One(Job),
    /// The subfolders of a group from this one on.
    Rest(std::sync::Arc<Group>, usize),
}

enum Taken {
    Job(Job),
    /// This subfolder of a group.
    Sub(std::sync::Arc<Group>, usize),
}

impl Taken {
    fn into_job(self) -> Job {
        match self {
            Taken::Job(j) => j,
            Taken::Sub(g, i) => g.job(i),
        }
    }
}

#[derive(Default)]
struct Queue {
    work: Vec<Work>,
    /// Folders waiting in `work`.
    waiting: usize,
    /// Folders being scanned right now.
    active: usize,
}

impl Queue {
    fn push_jobs(&mut self, jobs: Vec<Job>) {
        self.waiting += jobs.len();
        self.work.extend(jobs.into_iter().map(Work::One));
    }

    fn push_groups(&mut self, groups: Vec<Group>) {
        for g in groups {
            self.waiting += g.dirs.len();
            self.work.push(Work::Rest(std::sync::Arc::new(g), 0));
        }
    }

    /// The next folder to scan, which then counts as active. The newest work first: the scan
    /// goes depth first, which keeps the queue short.
    fn take(&mut self) -> Option<Taken> {
        let t = match self.work.pop()? {
            Work::One(j) => Taken::Job(j),
            Work::Rest(g, i) => {
                if i + 1 < g.dirs.len() {
                    self.work.push(Work::Rest(g.clone(), i + 1));
                }
                Taken::Sub(g, i)
            }
        };
        self.waiting -= 1;
        self.active += 1;
        Some(t)
    }

    fn idle(&self) -> bool {
        self.waiting == 0 && self.active == 0
    }
}

/// What a scanning thread reuses from folder to folder.
#[derive(Default)]
struct Scratch {
    buf: Vec<u64>,
    batch: Batch,
    /// Per entry of the current batch: left out by an exclusion rule?
    skip: Vec<bool>,
    /// (index in the batch, id) of the subfolders to scan from the current batch.
    new_dirs: Vec<(u32, u32)>,
    pathz: Vec<u16>,
    child: Vec<u16>,
}

/// `path` NUL-terminated ("\\?\C:" becomes "\\?\C:\", the root folder of the drive).
fn zpath_into(z: &mut Vec<u16>, path: &[u16]) {
    z.clear();
    z.extend_from_slice(path);
    if z.last() == Some(&(b':' as u16)) {
        z.push(b'\\' as u16);
    }
    z.push(0);
}

fn child_path_into(c: &mut Vec<u16>, parent: &[u16], name: &str) {
    c.clear();
    c.reserve(parent.len() + name.len() + 1);
    c.extend_from_slice(parent);
    c.push(b'\\' as u16);
    c.extend(name.encode_utf16());
}

struct NoCompactGuard<'a>(&'a Shared);
impl Drop for NoCompactGuard<'_> {
    fn drop(&mut self) {
        // Compaction (postponed while the scan held ids) may run now, e.g. after a large share
        // was indexed: it shares the share's repeated names.
        self.0.db.write().release_no_compact();
    }
}

/// The directories of the scanned subtree as they were when the scan started (quick and
/// resumed scans visit them without listing their parents).
#[derive(Default)]
struct KnownDirs {
    /// (parent, id, mtime) sorted by parent.
    by_parent: Vec<(u32, u32, u32)>,
    /// (id, mtime, listed by an interrupted first scan) sorted by id.
    by_id: Vec<(u32, u32, bool)>,
}

impl KnownDirs {
    fn build(db: &crate::db::Db, top: u32) -> KnownDirs {
        use rayon::prelude::*;
        let n = db.len() as u32;
        // In parallel: the whole index (every volume) is gone through, however small the subtree.
        let mut dirs: Vec<(u32, u32, u32)> = (0..n).into_par_iter().filter(|&i| db.is_live(i) && db.is_dir(i) && db.flags(i) & f::ROOT == 0).map(|i| (db.parent(i), i, db.mtime(i))).collect();
        dirs.par_sort_unstable();
        let mut keep = Vec::new();
        let mut stack = vec![top];
        while let Some(d) = stack.pop() {
            if keep.len() > dirs.len() {
                break; // a parent cycle (corrupt data) must not loop forever
            }
            let lo = dirs.partition_point(|x| x.0 < d);
            for x in dirs[lo..].iter().take_while(|x| x.0 == d) {
                keep.push(*x);
                stack.push(x.1);
            }
        }
        keep.sort_unstable();
        let mut by_id: Vec<(u32, u32, bool)> = keep.iter().map(|&(_, id, mt)| (id, mt, db.flags(id) & f::LISTED != 0)).collect();
        by_id.push((top, db.mtime(top), db.flags(top) & f::LISTED != 0));
        by_id.sort_unstable();
        KnownDirs { by_parent: keep, by_id }
    }

    fn children(&self, p: u32) -> &[(u32, u32, u32)] {
        let lo = self.by_parent.partition_point(|x| x.0 < p);
        let hi = self.by_parent.partition_point(|x| x.0 <= p);
        &self.by_parent[lo..hi]
    }

    fn get(&self, id: u32) -> Option<KnownDir> {
        self.by_id.binary_search_by_key(&id, |x| x.0).ok().map(|i| KnownDir { old_mtime: self.by_id[i].1, listed_before: self.by_id[i].2 })
    }
}

/// Finds how many parallel requests a share sustains: keep adding while throughput improves,
/// step back when it doesn't. Latency-bound links (VPN, distant sites) end up with many
/// requests in flight; a slow disk server that gets no faster with more stays low.
pub struct Tuner {
    allowed: usize,
    min: usize,
    max: usize,
    from: usize,
    base: f64,
    ewma: f64,
    probing: bool,
    cooldown: u32,
}

impl Tuner {
    pub fn new(start: usize, min: usize, max: usize) -> Tuner {
        let max = max.max(1);
        let min = min.clamp(1, max);
        Tuner { allowed: start.clamp(min, max), min, max, from: start, base: 0.0, ewma: 0.0, probing: false, cooldown: 1 }
    }

    fn up(&self) -> usize {
        (self.allowed + (self.allowed / 2).max(2)).min(self.max)
    }

    /// Feed the throughput of the last window (jobs per second); returns the new limit.
    pub fn tick(&mut self, rate: f64) -> usize {
        if self.probing {
            if rate > self.base * 1.08 {
                // More parallelism helped: keep it and try more.
                self.base = rate;
                self.ewma = rate;
                self.from = self.allowed;
                if self.allowed < self.max {
                    self.allowed = self.up();
                } else {
                    self.probing = false;
                    self.cooldown = 20;
                }
            } else {
                self.allowed = self.from.max(self.min);
                self.probing = false;
                self.cooldown = 20;
                self.ewma = self.base;
            }
        } else {
            self.ewma = if self.ewma == 0.0 { rate } else { self.ewma * 0.6 + rate * 0.4 };
            if self.cooldown > 0 {
                self.cooldown -= 1;
            } else if self.allowed < self.max && self.ewma > 0.0 {
                self.from = self.allowed;
                self.base = self.ewma;
                self.allowed = self.up();
                self.probing = true;
            }
        }
        self.allowed
    }
}

/// Upsert one listed entry under `dir`; returns its id, and whether it replaced a folder of
/// the same name (a folder that became a file): that folder's contents are then orphaned, and
/// the caller must run `delete_orphans`.
pub fn upsert(db: &mut crate::db::Db, dir: u32, e: &Entry) -> (u32, bool) {
    let fl = flags_from_attrs(e.attrs);
    let is_dir = fl & f::DIR != 0;
    let mut replaced_dir = false;
    let id = match db.find_child(dir, e.name) {
        Some(id) if db.is_dir(id) == is_dir => {
            let cur_fl = db.flags(id) & f::ATTRS;
            // A known folder keeps the time recorded when it was itself listed: the copy in a
            // parent's listing (or a change notification) may be stale or describe only part
            // of what changed, and quick scans rely on this time to find changed folders.
            let mtime = if is_dir { db.mtime(id) } else { e.mtime };
            if cur_fl != fl || db.mtime(id) != mtime || (!is_dir && db.size(id) != e.size) {
                db.set_meta(id, e.size, fl, mtime);
            }
            if db.name_bytes(id) != e.name.as_bytes() {
                // case-only rename
                db.move_child(id, dir, e.name);
            }
            id
        }
        Some(old) => {
            replaced_dir = db.is_dir(old);
            db.delete(old);
            db.add_child(dir, e.name, e.size, fl, e.mtime)
        }
        None => db.add_child(dir, e.name, e.size, fl, e.mtime),
    };
    if id != crate::db::NONE {
        db.set_extra_times(id, e.ctime, e.atime);
    }
    (id, replaced_dir)
}

/// Scan (or rescan) the subtree rooted at entry `top_hint`, whose file system path is
/// `top_path`. `hint_epoch` is the index epoch in which `top_hint` was obtained: if the index
/// was compacted since (ids renumbered), the top entry is re-resolved from its path. Ids stay
/// stable for the rest of the scan because compaction is blocked while it runs.
///
/// Directories that fail with network errors are retried in rounds with growing pauses (and
/// the scan waits while the share itself is unreachable), so a long scan of a huge share
/// survives server hiccups instead of finishing with holes.
pub fn scan_tree(shared: &Shared, top_hint: u32, hint_epoch: u64, top_path: &str, p: &ScanParams, stop: &(dyn Fn() -> bool + Sync)) -> ScanResult {
    scan_roots(shared, &[(top_hint, top_path)], hint_epoch, p, stop)
}

/// A full rescan of several subtrees of one volume in one go: the folders that a batch of
/// change notifications reported as new. They share the threads, the pass over the index that
/// looks for entries that are gone, and the commit. A scan per folder paid for each of those
/// every time: unpacking an archive of 2,000 folders into a watched folder meant 2,000 scans.
/// A subtree that can't be read (deleted again meanwhile) is counted in `errors` and doesn't
/// stop the others. `roots`: (entry, path) as for `scan_tree`.
pub fn scan_trees(shared: &Shared, roots: &[(u32, String)], hint_epoch: u64, p: &ScanParams, stop: &(dyn Fn() -> bool + Sync)) -> ScanResult {
    let roots: Vec<(u32, &str)> = roots.iter().map(|(id, path)| (*id, path.as_str())).collect();
    scan_roots(shared, &roots, hint_epoch, p, stop)
}

fn scan_roots(shared: &Shared, roots: &[(u32, &str)], hint_epoch: u64, p: &ScanParams, stop: &(dyn Fn() -> bool + Sync)) -> ScanResult {
    let status_key = p.status_key;
    let exclude = p.exclude;
    // Quick and resumed scans go by what was known about one subtree.
    let single = roots.len() == 1;
    let mode = if single { p.mode } else { ScanMode::Full };
    let start_len;
    // The subtrees found in the index: (entry, file system path).
    let mut tops: Vec<(u32, &str)> = Vec::with_capacity(roots.len());
    let known;
    // The path of the volume (share) the subtrees belong to.
    let mut volume_path = roots.first().map(|r| r.1).unwrap_or_default().to_string();
    {
        let mut db = shared.db.write();
        db.no_compact += 1;
        for &(hint, path) in roots {
            let top = if db.epoch == hint_epoch && db.is_live(hint) && db.is_dir(hint) { Some(hint) } else { db.resolve_path(path).filter(|&t| db.is_dir(t)) };
            if let Some(t) = top {
                tops.push((t, path));
            }
        }
        if let Some(&(mut r, _)) = tops.first() {
            let mut depth = 0;
            while db.flags(r) & f::ROOT == 0 && db.parent(r) != NONE && depth < 16384 {
                r = db.parent(r);
                depth += 1;
            }
            if db.flags(r) & f::ROOT != 0 {
                volume_path = db.name(r).to_string();
            }
        }
        db.ensure_children();
        start_len = db.len();
        // Collecting the known folders goes through the whole index: a read lock is enough
        // (searches go on meanwhile), and ids stay valid while `no_compact` is held.
        let db = parking_lot::RwLockWriteGuard::downgrade(db);
        known = match (mode, tops.first()) {
            (ScanMode::Full, _) | (_, None) => KnownDirs::default(),
            (_, Some(&(t, _))) => KnownDirs::build(&db, t),
        };
    }
    let _guard = NoCompactGuard(shared);
    if tops.is_empty() {
        return ScanResult { root_error: Some(3), ..Default::default() }; // ERROR_PATH_NOT_FOUND
    }
    let compat = shared.list_compat(&volume_path);
    // Folders that can't be read and won't be retried (the first few of a scan) are logged.
    let logged = AtomicUsize::new(0);
    let mut top_ids: Vec<u32> = tops.iter().map(|t| t.0).collect();
    top_ids.sort_unstable();
    let is_top = |id: u32| top_ids.binary_search(&id).is_ok();
    let mark_listed = mode == ScanMode::Resume;
    let words = start_len / 64 + 1;
    let seen: Vec<AtomicU64> = (0..words).map(|_| AtomicU64::new(0)).collect();
    let listed: Vec<AtomicU64> = (0..words).map(|_| AtomicU64::new(0)).collect();
    let set = |v: &Vec<AtomicU64>, id: u32| {
        if (id as usize) < start_len {
            v[id as usize / 64].fetch_or(1 << (id % 64), Ordering::Relaxed);
        }
    };
    let get = |v: &Vec<AtomicU64>, id: u32| -> bool { (id as usize) < start_len && v[id as usize / 64].load(Ordering::Relaxed) & (1 << (id % 64)) != 0 };
    let first: Vec<Job> = tops
        .iter()
        .map(|&(top, top_path)| {
            set(&seen, top);
            let mut root_path = long_path_w(top_path);
            root_path.pop(); // NUL
            if root_path.last() == Some(&(b'\\' as u16)) {
                root_path.pop();
            }
            let root_known = known.get(top).unwrap_or(KnownDir { old_mtime: 0, listed_before: false });
            Job { dir: top, path: root_path, known: if mode == ScanMode::Full { None } else { Some((root_known, None)) } }
        })
        .collect();
    let dirs = AtomicU64::new(0);
    let skipped = AtomicU64::new(0);
    let entries = AtomicU64::new(0);
    let errors = AtomicU64::new(0);
    let panics = AtomicU64::new(0);
    // A folder was replaced by a file of the same name: its old contents need removing.
    let orphans = AtomicBool::new(false);
    let root_error: Mutex<Option<u32>> = Mutex::new(None);
    let last_commit = Mutex::new(Instant::now());
    // When the status text was last set (milliseconds after `started`).
    let last_status = AtomicU64::new(0);
    let started = Instant::now();
    let max_threads = p.threads.max(1);
    // Auto-tuning starts at the old fixed default (32) so it is never slower than before.
    let allowed = AtomicUsize::new(if p.adaptive { 32.min(max_threads) } else { max_threads });
    let peak = AtomicUsize::new(allowed.load(Ordering::Relaxed));
    let start_buf = (64usize << 10).min(p.max_buf.max(4096));

    let report = || {
        // Called after every folder by every thread: no lock unless a second has passed.
        let now = started.elapsed().as_millis() as u64;
        let last = last_status.load(Ordering::Relaxed);
        if now < last + 1000 || last_status.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        let secs = started.elapsed().as_secs_f64().max(0.001);
        let (d, s, n) = (dirs.load(Ordering::Relaxed), skipped.load(Ordering::Relaxed), entries.load(Ordering::Relaxed));
        let text = match mode {
            ScanMode::Quick { .. } => format!("Checking {status_key} for changes: {} folders checked, {} re-read", thousands(d + s), thousands(d)),
            _ => format!("Indexing {status_key}: {} items ({:.0}/s)", thousands(n), n as f64 / secs),
        };
        shared.set_status(status_key, text);
    };

    // Handles one directory: decide (quick/resume) whether it needs listing, list it and apply
    // its entries. Returns its subdirectories to scan, and the job itself if it should be
    // retried.
    let process = |job: Job, st: &mut Scratch| -> (Vec<Group>, Option<Job>) {
        let Scratch { buf, batch, skip, new_dirs, pathz, child } = st;
        zpath_into(pathz, &job.path);
        if let Some((k, cur)) = job.known {
            let list = match mode {
                ScanMode::Full => true,
                ScanMode::Resume => !k.listed_before,
                ScanMode::Quick { since } => {
                    let cur = match cur {
                        Some(m) => Some(m),
                        None => match quick_stat(pathz) {
                            Ok((attrs, m)) if attrs & 0x10 != 0 => Some(m),
                            Ok(_) => None, // replaced by a file: handled where its parent is listed
                            Err(e) => {
                                if is_top(job.dir) {
                                    *root_error.lock() = Some(e);
                                    return (Vec::new(), None);
                                }
                                if is_transient(e) {
                                    return (Vec::new(), Some(job));
                                }
                                None // gone: its parent changed and is listed
                            }
                        },
                    };
                    match cur {
                        Some(m) => m != k.old_mtime || m as u64 + 2 >= since,
                        None => return (Vec::new(), None),
                    }
                }
            };
            if !list {
                skipped.fetch_add(1, Ordering::Relaxed);
                // Unchanged: its own entries stand, but its subdirectories still need a look.
                let mut subs = Subdirs::default();
                {
                    let db = shared.db.read();
                    for &(_, id, mt) in known.children(job.dir) {
                        if db.is_live(id) && db.parent(id) == job.dir {
                            subs.push(id, db.name(id), Some(KnownDir { old_mtime: mt, listed_before: known.get(id).is_some_and(|k| k.listed_before) }));
                        }
                    }
                }
                return (subs.under(job.path), None);
            }
        }
        let entry_rules = exclude.has_entry_rules();
        let path_rules = !exclude.path_keys.is_empty();
        let mut subdirs = Subdirs::default();
        let mut attempt = 0u32;
        // Did the (last) listing hand over entries (before it failed, if it did)?
        let mut read_some;
        let res = loop {
            subdirs.clear();
            read_some = false;
            let r = list_dir(pathz, buf, batch, p.max_buf, &compat, |batch, done| {
                read_some = true;
                // The exclusion rules are matched before the index is locked.
                skip.clear();
                if entry_rules || path_rules {
                    skip.extend(batch.iter().map(|e| {
                        let fl = flags_from_attrs(e.attrs);
                        (entry_rules && exclude.excludes(e.name, fl))
                            || (path_rules && fl & f::DIR != 0 && {
                                child_path_into(child, &job.path, e.name);
                                exclude.excludes_path_key(child)
                            })
                    }));
                }
                new_dirs.clear();
                let mut notify = false;
                {
                    let mut db = shared.db.write();
                    // The folder may have been deleted meanwhile (change notification,
                    // volume removed): don't attach new entries under a dead parent.
                    if !db.is_live(job.dir) {
                        return false;
                    }
                    for (i, e) in batch.iter().enumerate() {
                        // Excluded entries are not marked seen: the sweep removes any
                        // previously indexed copy (and a folder takes its subtree with it).
                        if skip.get(i).is_some_and(|&s| s) {
                            continue;
                        }
                        let (id, replaced_dir) = upsert(&mut db, job.dir, &e);
                        if replaced_dir {
                            orphans.store(true, Ordering::Relaxed);
                        }
                        if id == NONE {
                            continue;
                        }
                        set(&seen, id);
                        if descend_into(e.attrs, e.tag) {
                            new_dirs.push((i as u32, id));
                        }
                    }
                    // Read completely: record that along with its last entries, under the
                    // same lock (one exclusive lock per folder instead of two).
                    if let Some(own_mtime) = done {
                        if own_mtime != 0 && db.flags(job.dir) & f::ROOT == 0 {
                            db.mtime[job.dir as usize] = own_mtime;
                        }
                        if mark_listed {
                            db.meta[job.dir as usize] |= f::LISTED as u64;
                        }
                    }
                    let mut lc = last_commit.lock();
                    if lc.elapsed() > Duration::from_millis(1500) {
                        db.commit();
                        *lc = Instant::now();
                        notify = true;
                    }
                }
                for &(i, id) in new_dirs.iter() {
                    // Known subdirectories may be skipped by quick/resumed scans; new ones
                    // are always listed.
                    let k = if mode != ScanMode::Full && (id as usize) < start_len { known.get(id) } else { None };
                    subdirs.push(id, batch.name(i as usize), k);
                }
                entries.fetch_add(batch.len() as u64, Ordering::Relaxed);
                if notify {
                    report();
                    shared.notify();
                }
                // A folder that was read completely counts as read even when the scan is
                // stopping (the workers check that themselves before the next folder).
                done.is_some() || !stop()
            });
            match r {
                Err(e) if is_transient(e) && attempt < 3 && !stop() => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(300 * attempt as u64));
                }
                r => break r,
            }
        };
        match res {
            Ok(_) => {
                dirs.fetch_add(1, Ordering::Relaxed);
                set(&listed, job.dir);
                (subdirs.under(job.path), None)
            }
            // Cancelled: the scan is stopping, or the folder was deleted meanwhile.
            Err(1223) => (subdirs.under(job.path), None),
            Err(e) => {
                errors.fetch_add(1, Ordering::Relaxed);
                // Shown under Index → Health, unless the folder is gone (deleted meanwhile).
                // Logged too, unless the user may not open it: that is common.
                let gave_up = || {
                    if matches!(e, 2 | 3) {
                        return;
                    }
                    shared.health.folder_error(&volume_path, &display_path(&job.path), e);
                    if e != 5 && logged.fetch_add(1, Ordering::Relaxed) < 10 {
                        crate::log_warn!("{}: can't be read (error {e})", display_path(&job.path));
                    }
                };
                if is_top(job.dir) {
                    // The only subtree: the scan has failed (the share is offline, say), and
                    // the volume's task tries again later. Not if the folder was read in part
                    // and the error doesn't look like a network hiccup: each try would scan
                    // everything below it again and fail the same way, again and again. It
                    // then counts as one more unreadable folder: its entries stay as they
                    // were, and the next scan reads it again. One of several subtrees (a new
                    // folder that was deleted again before its turn): the others go on.
                    if single && (!read_some || is_transient(e)) {
                        *root_error.lock() = Some(e);
                    } else if single {
                        gave_up();
                    }
                    return (subdirs.under(job.path), None);
                }
                // Subfolders found before the failure are still worth scanning; the folder
                // itself is retried later if the error looks like a network hiccup.
                let retry = if is_transient(e) && !stop() { Some(job.clone()) } else { None };
                if retry.is_none() && !stop() {
                    gave_up();
                }
                (subdirs.under(job.path), retry)
            }
        }
    };

    // Runs the worker pool over `jobs` until the queue drains; returns the jobs to retry.
    // Workers are started as the queue grows (up to the allowed number), so the many small
    // scans (a new folder, a folder's catch-up) don't each start dozens of threads.
    let run_pool = |jobs: Vec<Job>| -> Vec<Job> {
        let q = Mutex::new(Queue::default());
        q.lock().push_jobs(jobs);
        let cv = Condvar::new();
        let failed: Mutex<Vec<Job>> = Mutex::new(Vec::new());
        // Set when the queue has drained (wakes the tuner at once).
        let done = (Mutex::new(false), Condvar::new());
        std::thread::scope(|sc| {
            if p.adaptive && max_threads > 4 {
                sc.spawn(|| {
                    let mut tuner = Tuner::new(allowed.load(Ordering::Relaxed), 4, max_threads);
                    let progress = || dirs.load(Ordering::Relaxed) + skipped.load(Ordering::Relaxed);
                    let mut last = progress();
                    let mut t = Instant::now();
                    while !stop() {
                        {
                            let mut d = done.0.lock();
                            if !*d {
                                done.1.wait_for(&mut d, Duration::from_millis(100));
                            }
                            if *d {
                                break;
                            }
                        }
                        if t.elapsed() < Duration::from_millis(1500) {
                            continue;
                        }
                        let now = progress();
                        let rate = (now - last) as f64 / t.elapsed().as_secs_f64();
                        last = now;
                        t = Instant::now();
                        let a = tuner.tick(rate);
                        allowed.store(a, Ordering::Relaxed);
                        peak.fetch_max(a, Ordering::Relaxed);
                        cv.notify_all();
                    }
                });
            }
            let worker = |wi: usize| {
                let (q, cv, failed) = (&q, &cv, &failed);
                let process = &process;
                let report = &report;
                let allowed = &allowed;
                let panics = &panics;
                let errors = &errors;
                move || {
                    let mut st = Scratch { buf: vec![0u64; start_buf / 8], ..Default::default() };
                    'work: loop {
                        let taken = {
                            let mut g = q.lock();
                            loop {
                                if stop() {
                                    break 'work;
                                }
                                if wi < allowed.load(Ordering::Relaxed) {
                                    if let Some(t) = g.take() {
                                        break t;
                                    }
                                }
                                if g.idle() {
                                    cv.notify_all();
                                    break 'work;
                                }
                                cv.wait_for(&mut g, Duration::from_millis(200));
                            }
                        };
                        // A panic while handling one directory must not wedge the other
                        // workers (they wait for `active` to drop to zero) or the whole task.
                        let (subdirs, retry) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(taken.into_job(), &mut st))).unwrap_or_else(|_| {
                            errors.fetch_add(1, Ordering::Relaxed);
                            panics.fetch_add(1, Ordering::Relaxed);
                            (Vec::new(), None)
                        });
                        if let Some(j) = retry {
                            failed.lock().push(j);
                        }
                        // Big listings are rare: give their buffers back.
                        if st.buf.len() * 8 > start_buf {
                            st.buf = vec![0u64; start_buf / 8];
                        }
                        if st.batch.capacity_bytes() > start_buf {
                            st.batch = Batch::default();
                        }
                        report();
                        // Wake the others only when there is something for them: new work,
                        // or nothing left at all.
                        let wake = {
                            let mut g = q.lock();
                            g.active -= 1;
                            if subdirs.is_empty() {
                                g.idle()
                            } else {
                                g.push_groups(subdirs);
                                true
                            }
                        };
                        if wake {
                            cv.notify_all();
                        }
                    }
                }
            };
            let mut started = 0usize;
            let mut g = q.lock();
            loop {
                let want = (g.waiting + g.active).min(allowed.load(Ordering::Relaxed)).min(max_threads);
                while started < want {
                    sc.spawn(worker(started));
                    started += 1;
                }
                if stop() || g.idle() {
                    break;
                }
                cv.wait_for(&mut g, Duration::from_millis(200));
            }
            drop(g);
            *done.0.lock() = true;
            done.1.notify_all();
        });
        failed.into_inner()
    };

    let mut jobs = first;
    let mut round = 0usize;
    let failed_final = loop {
        let failed = run_pool(jobs);
        if failed.is_empty() || stop() || root_error.lock().is_some() {
            break failed;
        }
        const PAUSES: [u64; 6] = [5, 15, 30, 60, 120, 240];
        if round >= PAUSES.len() {
            break failed;
        }
        let pause = PAUSES[round];
        round += 1;
        crate::log_warn!("{status_key}: {} folders couldn't be read (network errors); retrying them in {pause}s", failed.len());
        shared.set_status(status_key, format!("{status_key}: {} folders couldn't be read; retrying in {pause}s", thousands(failed.len() as u64)));
        sleep_while(stop, Duration::from_secs(pause));
        // While the share itself is unreachable, wait for it (up to 30 minutes) instead of
        // using up the retry rounds. The share, not the scanned folder: that may be a folder
        // deleted meanwhile (rescans after change notifications, per-folder catch-ups), which
        // would hold up the share's live updates for those 30 minutes.
        let mut vol = long_path_w(&volume_path);
        vol.pop(); // NUL
        if vol.last() == Some(&(b'\\' as u16)) {
            vol.pop();
        }
        let mut rootz = Vec::new();
        zpath_into(&mut rootz, &vol);
        let mut waited = 0u64;
        while !stop() && waited < 1800 && quick_stat(&rootz).is_err() {
            shared.set_status(status_key, format!("{status_key}: unreachable; waiting to finish the scan"));
            sleep_while(stop, Duration::from_secs(10));
            waited += 10;
        }
        jobs = failed;
    };

    if panics.load(Ordering::Relaxed) > 0 {
        crate::log_error!("{status_key}: {} directory listings panicked during the scan", panics.load(Ordering::Relaxed));
    }
    let mut res = ScanResult {
        dirs: dirs.load(Ordering::Relaxed),
        skipped: skipped.load(Ordering::Relaxed),
        entries: entries.load(Ordering::Relaxed),
        errors: errors.load(Ordering::Relaxed),
        failed: failed_final.len() as u64,
        root_error: *root_error.lock(),
        completed: !stop(),
        removed: 0,
        peak_parallel: peak.load(Ordering::Relaxed),
    };
    // Sweep: an old entry that wasn't seen although its parent was listed successfully is gone.
    // (Directories that were skipped or failed keep their entries.)
    if res.completed && res.root_error.is_none() {
        use rayon::prelude::*;
        let mut db = shared.db.write();
        let n = start_len.min(db.len());
        // Only children of listed folders can be gone (none listed, as in a quick check that
        // found nothing changed: nothing to look for). The index can be far bigger than the
        // scanned subtree, so look in parallel.
        let gone: Vec<u32> = if res.dirs == 0 {
            Vec::new()
        } else {
            let d = &*db;
            (0..n as u32)
                .into_par_iter()
                .filter(|&id| {
                    !is_top(id) && !get(&seen, id) && d.is_live(id) && {
                        let par = d.parent(id);
                        par != NONE && get(&listed, par)
                    }
                })
                .collect()
        };
        for &id in &gone {
            db.delete(id);
        }
        let removed = gone.len() as u64;
        // Deleted folders take their contents with them (files orphan nothing).
        if gone.iter().any(|&id| db.is_dir(id)) || orphans.load(Ordering::Relaxed) {
            db.delete_orphans();
        }
        // A finished first scan no longer needs its resume marks.
        if mark_listed && res.failed == 0 {
            for id in 0..db.len() as u32 {
                if db.flags(id) & f::LISTED != 0 && (get(&listed, id) || known.get(id).is_some()) {
                    db.meta[id as usize] &= !(f::LISTED as u64);
                }
            }
        }
        db.commit();
        res.removed = removed;
    } else {
        let mut db = shared.db.write();
        if orphans.load(Ordering::Relaxed) {
            db.delete_orphans();
        }
        db.commit();
    }
    shared.clear_status(status_key);
    shared.notify();
    res
}

fn sleep_while(stop: &(dyn Fn() -> bool + Sync), d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !stop() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, VolKind};

    fn names(shared: &Shared) -> Vec<String> {
        let db = shared.db.read();
        let mut v: Vec<String> = db.by_name.iter().filter(|&&i| db.flags(i) & f::ROOT == 0).map(|&i| db.name(i).to_string()).collect();
        v.sort();
        v
    }

    #[test]
    fn scan_rescan_exclude_and_stale_epoch() {
        let base = std::env::temp_dir().join(format!("any_walk_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("keep").join("deep")).unwrap();
        std::fs::create_dir_all(base.join("skip").join("inner")).unwrap();
        std::fs::write(base.join("keep").join("deep").join("f1.txt"), b"1").unwrap();
        std::fs::write(base.join("skip").join("inner").join("f2.txt"), b"22").unwrap();
        std::fs::write(base.join("top.txt"), b"333").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        let full = |ex| ScanParams { threads: 4, max_buf: 64 << 10, mode: ScanMode::Full, adaptive: false, exclude: ex, status_key: "t" };
        let r = scan_tree(&shared, root, epoch, &path, &full(&none), &|| false);
        assert!(r.completed && r.root_error.is_none());
        assert_eq!(names(&shared), vec!["deep", "f1.txt", "f2.txt", "inner", "keep", "skip", "top.txt"]);
        assert_eq!(shared.db.read().size(root), 6);

        // Changes on disk + an exclusion, and the root id handed over from a stale epoch.
        std::fs::remove_file(base.join("top.txt")).unwrap();
        std::fs::write(base.join("keep").join("new.txt"), b"4444").unwrap();
        {
            let mut db = shared.db.write();
            db.compact(); // renumbers ids, bumps epoch
        }
        let skip = crate::index::exclude::Excluder::paths_only(&[format!(r"{path}\skip")]);
        let r = scan_tree(&shared, root, epoch, &path, &full(&skip), &|| false);
        assert!(r.completed && r.root_error.is_none(), "{r:?}");
        assert_eq!(names(&shared), vec!["deep", "f1.txt", "keep", "new.txt"]);
        let db = shared.db.read();
        let new_root = db.volume_by_path(&path).unwrap().root;
        assert_eq!(db.size(new_root), 5);
        drop(db);

        // Name rules: a folder-name pattern and a file pattern.
        std::fs::create_dir_all(base.join("keep").join("node_modules").join("pkg")).unwrap();
        std::fs::write(base.join("keep").join("node_modules").join("pkg").join("i.js"), b"1").unwrap();
        std::fs::write(base.join("keep").join("x.tmp"), b"1").unwrap();
        let cfg = crate::config::Config { exclude: vec!["node_modules".into()], exclude_files: "*.tmp".into(), ..Default::default() };
        let rules = crate::index::exclude::Excluder::from_config(&cfg);
        let epoch = shared.db.read().epoch;
        let r = scan_tree(&shared, new_root, epoch, &path, &full(&rules), &|| false);
        assert!(r.completed, "{r:?}");
        assert_eq!(names(&shared), vec!["deep", "f1.txt", "f2.txt", "inner", "keep", "new.txt", "skip"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn params(mode: ScanMode, ex: &crate::index::exclude::Excluder) -> ScanParams<'_> {
        ScanParams { threads: 4, max_buf: 64 << 10, mode, adaptive: false, exclude: ex, status_key: "t" }
    }

    fn size_of(shared: &Shared, name: &str) -> Option<u64> {
        let db = shared.db.read();
        db.by_name.iter().find(|&&i| db.name(i) == name).map(|&i| db.size(i))
    }

    #[test]
    fn quick_scan_reads_only_changed_folders() {
        let base = std::env::temp_dir().join(format!("any_quick_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a").join("a1").join("a2")).unwrap();
        for d in ["b", "c", "d"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
            std::fs::write(base.join(d).join(format!("{d}.txt")), b"1").unwrap();
        }
        std::fs::write(base.join("a").join("a1").join("a2").join("deep.txt"), b"1").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        let r = scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false);
        assert!(r.completed && r.dirs == 7, "{r:?}");
        // Let the folder times move on to a new second, then change things.
        std::thread::sleep(Duration::from_millis(2100));
        std::fs::write(base.join("a").join("a1").join("a2").join("new.txt"), b"22").unwrap();
        std::fs::remove_file(base.join("b").join("b.txt")).unwrap();
        std::fs::rename(base.join("c"), base.join("c2")).unwrap();
        std::fs::write(base.join("d").join("d.txt"), b"edited in place").unwrap(); // folder time unchanged
                                                                                   // `since` far ahead: only the folder-time comparison decides.
        let epoch = shared.db.read().epoch;
        let quick = ScanMode::Quick { since: u64::MAX / 4 };
        let r = scan_tree(&shared, root, epoch, &path, &params(quick, &none), &|| false);
        assert!(r.completed, "{r:?}");
        // Listed: root (rename), a2 (new file), b (deletion), c2 (new folder). Skipped: a, a1, d.
        assert_eq!((r.dirs, r.skipped), (4, 3), "{r:?} {:?}", names(&shared));
        let n = names(&shared);
        assert!(n.contains(&"new.txt".to_string()) && n.contains(&"c2".to_string()) && n.contains(&"c.txt".to_string()));
        assert!(!n.contains(&"b.txt".to_string()) && !n.contains(&"c".to_string()));
        // Edited in place: picked up by the next full scan, not by the quick check.
        assert_eq!(size_of(&shared, "d.txt"), Some(1));
        let epoch = shared.db.read().epoch;
        let r = scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false);
        assert!(r.completed && r.skipped == 0);
        assert_eq!(size_of(&shared, "d.txt"), Some(15));
        // A `since` after the folders' times re-reads everything that changed after it.
        let epoch = shared.db.read().epoch;
        let r = scan_tree(&shared, root, epoch, &path, &params(ScanMode::Quick { since: 0 }, &none), &|| false);
        assert_eq!(r.skipped, 0, "{r:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn interrupted_first_scan_resumes() {
        let base = std::env::temp_dir().join(format!("any_resume_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for i in 0..40 {
            let d = base.join(format!("dir{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("x.txt"), b"1").unwrap();
            std::fs::write(d.join("y.txt"), b"1").unwrap();
        }
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        // Interrupted part way (e.g. the PC was shut down).
        let stop = || shared.db.try_read().is_some_and(|d| d.live() >= 60);
        let r1 = scan_tree(&shared, root, epoch, &path, &params(ScanMode::Resume, &none), &stop);
        assert!(!r1.completed);
        let marked = {
            let db = shared.db.read();
            (0..db.len() as u32).filter(|&i| db.flags(i) & f::LISTED != 0).count()
        };
        assert!(marked > 0 && (r1.dirs as usize) < 41, "{r1:?} {marked}");
        let epoch = shared.db.read().epoch;
        let r2 = scan_tree(&shared, root, epoch, &path, &params(ScanMode::Resume, &none), &|| false);
        assert!(r2.completed && r2.failed == 0, "{r2:?}");
        // Folders finished before the interruption were not listed again.
        assert!(r2.skipped > 0 && r2.dirs + r2.skipped == 41, "{r2:?}");
        let db = shared.db.read();
        assert_eq!(db.live(), 1 + 40 + 80);
        assert_eq!((0..db.len() as u32).filter(|&i| db.flags(i) & f::LISTED != 0).count(), 0);
        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn folder_replaced_by_file_takes_its_contents() {
        let base = std::env::temp_dir().join(format!("any_replaced_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("x").join("sub")).unwrap();
        std::fs::write(base.join("x").join("a.txt"), b"12345").unwrap();
        std::fs::write(base.join("x").join("sub").join("b.txt"), b"1").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        assert!(scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false).completed);
        assert_eq!(names(&shared), vec!["a.txt", "b.txt", "sub", "x"]);
        // The folder becomes a file of the same name: nothing removed by the sweep itself (the
        // old folder was replaced while listing its parent), but its contents must go.
        std::fs::remove_dir_all(base.join("x")).unwrap();
        std::fs::write(base.join("x"), b"1").unwrap();
        let epoch = shared.db.read().epoch;
        assert!(scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false).completed);
        assert_eq!(names(&shared), vec!["x"]);
        assert_eq!(shared.db.read().size(root), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn folder_replaced_by_a_file_takes_its_contents_with_it() {
        let base = std::env::temp_dir().join(format!("any_replace_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("x").join("sub")).unwrap();
        std::fs::write(base.join("x").join("sub").join("child.txt"), b"1").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false);
        assert_eq!(names(&shared), vec!["child.txt", "sub", "x"]);
        std::fs::remove_dir_all(base.join("x")).unwrap();
        std::fs::write(base.join("x"), b"now a file").unwrap();
        for mode in [ScanMode::Quick { since: u64::MAX / 4 }, ScanMode::Full] {
            let epoch = shared.db.read().epoch;
            let r = scan_tree(&shared, root, epoch, &path, &params(mode, &none), &|| false);
            assert!(r.completed, "{r:?}");
            assert_eq!(names(&shared), vec!["x"], "{mode:?}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One FILE_FULL_DIR_INFO record (8-byte aligned; `last` = no next entry).
    fn dir_info(out: &mut Vec<u8>, name: &[u16], attrs: u32, size: u64, times: [u64; 3], ea: u32, last: bool) {
        let start = out.len();
        let len = (68 + name.len() * 2).div_ceil(8) * 8;
        out.resize(start + len, 0);
        let b = &mut out[start..];
        b[0..4].copy_from_slice(&(if last { 0 } else { len as u32 }).to_le_bytes());
        b[8..16].copy_from_slice(&times[0].to_le_bytes()); // created
        b[16..24].copy_from_slice(&times[1].to_le_bytes()); // accessed
        b[24..32].copy_from_slice(&times[2].to_le_bytes()); // written
        b[40..48].copy_from_slice(&size.to_le_bytes());
        b[56..60].copy_from_slice(&attrs.to_le_bytes());
        b[60..64].copy_from_slice(&((name.len() * 2) as u32).to_le_bytes());
        b[64..68].copy_from_slice(&ea.to_le_bytes());
        for (i, u) in name.iter().enumerate() {
            b[68 + i * 2..70 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
    }

    #[test]
    fn batch_reads_a_listing_buffer() {
        let ft = |unix: u64| crate::util::unix_to_filetime(unix as u32);
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        // An unpaired surrogate (allowed in NTFS names) between two letters.
        let odd: Vec<u16> = vec![b'a' as u16, 0xD800, b'b' as u16];
        let mut buf = Vec::new();
        dir_info(&mut buf, &w("."), 0x10, 0, [0; 3], 0, false);
        dir_info(&mut buf, &w(".."), 0x10, 0, [0; 3], 0, false);
        dir_info(&mut buf, &w("Report.txt"), 0x20, 1234, [ft(100), ft(200), ft(300)], 77, false);
        dir_info(&mut buf, &w("\u{5e9}\u{5dc}\u{5d5}\u{5dd} caf\u{e9} \u{1F600}"), 0x10, 0, [ft(1), ft(2), ft(3)], 0, false);
        dir_info(&mut buf, &odd, 0x20, 5, [0; 3], 0, false);
        dir_info(&mut buf, &w("link"), 0x410, 0, [0; 3], 0xA000_0003, false);
        dir_info(&mut buf, &w("..."), 0x20, 1, [0; 3], 0, true);
        let mut batch = Batch::default();
        let used = batch.parse(&buf);
        assert_eq!(used, buf.len() - 6); // without the padding after the last name (68 + 6 bytes)
        let got: Vec<RawEntry> = batch.iter().map(|e| e.to_raw()).collect();
        let names: Vec<&str> = got.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Report.txt", "\u{5e9}\u{5dc}\u{5d5}\u{5dd} caf\u{e9} \u{1F600}", String::from_utf16_lossy(&odd).as_str(), "link", "..."]);
        assert_eq!(names[2], "a\u{FFFD}b");
        assert_eq!((got[0].attrs, got[0].size, got[0].ctime, got[0].atime, got[0].mtime, got[0].tag), (0x20, 1234, 100, 200, 300, 0));
        assert_eq!((got[1].attrs, got[1].mtime), (0x10, 3));
        // The reparse tag is kept for reparse points only.
        assert_eq!((got[3].attrs, got[3].tag), (0x410, 0xA000_0003));
        assert_eq!(batch.len(), names.len());
        for (i, name) in names.iter().enumerate() {
            assert_eq!(batch.name(i), *name);
        }
        // A record cut off by the end of the buffer is left out, and the batch can be reused.
        batch.clear();
        let cut = buf.len() - 8;
        batch.parse(&buf[..cut]);
        assert_eq!(batch.len(), 4);
        assert!(batch.capacity_bytes() > 0);
    }

    #[test]
    fn list_dir_hands_a_small_folder_over_in_one_call() {
        let base = std::env::temp_dir().join(format!("any_listdir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("empty")).unwrap();
        std::fs::create_dir_all(base.join("big")).unwrap();
        for i in 0..300 {
            std::fs::write(base.join("big").join(format!("a file with a rather long name {i:04}.txt")), b"").unwrap();
        }
        let list = |sub: &str, max: usize| {
            let p = base.join(sub);
            let mut calls: Vec<(usize, bool)> = Vec::new();
            let mut names: Vec<String> = Vec::new();
            let mut buf = vec![0u64; 512];
            let r = list_dir(&long_path_w(&p.display().to_string()), &mut buf, &mut Batch::default(), max, &ListCompat::new("t"), |b, done| {
                calls.push((b.len(), done.is_some()));
                names.extend(b.iter().map(|e| e.name.to_string()));
                true
            });
            assert!(r.is_ok(), "{r:?}");
            names.sort();
            (calls, names)
        };
        // The root holds two folders: one call, which also says the listing is complete.
        let (calls, names) = list("", 64 << 10);
        assert_eq!(calls, vec![(2, true)]);
        assert_eq!(names, vec!["big", "empty"]);
        // An empty folder is still reported (so the caller can mark it read).
        assert_eq!(list("empty", 64 << 10).0, vec![(0, true)]);
        // A folder that needs several requests: only the last call says it is complete.
        let (calls, names) = list("big", 4096);
        assert!(calls.len() > 2, "{calls:?}");
        assert!(calls[..calls.len() - 1].iter().all(|c| c.0 > 0 && !c.1) && calls[calls.len() - 1].1, "{calls:?}");
        assert_eq!(calls.iter().map(|c| c.0).sum::<usize>(), 300);
        assert_eq!(names.len(), 300);
        assert_eq!(names[299], "a file with a rather long name 0299.txt");
        // Stopped by the sink.
        let mut buf = vec![0u64; 512];
        let r = list_dir(&long_path_w(&base.join("big").display().to_string()), &mut buf, &mut Batch::default(), 4096, &ListCompat::new("t"), |_, _| false);
        assert_eq!(r, Err(1223));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A folder holding `n` files with long names (about 150 bytes each in a listing, so 1,000
    /// of them need more than 64 KB).
    fn big_folder(name: &str, n: usize) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("any_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..n {
            std::fs::write(base.join(format!("a file with a rather long name, number {i:05}.txt")), b"").unwrap();
        }
        base
    }

    /// List `dir` as a scan of a share does (requests grow up to 1 MB); the names (sorted),
    /// or the error.
    fn list_all(dir: &std::path::Path, compat: &ListCompat) -> Result<Vec<String>, u32> {
        let mut names = Vec::new();
        let mut done = false;
        list_dir(&long_path_w(&dir.display().to_string()), &mut Vec::new(), &mut Batch::default(), 1 << 20, compat, |b, last| {
            assert!(!done, "entries after the last call");
            names.extend(b.iter().map(|e| e.name.to_string()));
            done = last.is_some();
            true
        })?;
        assert!(done);
        names.sort();
        Ok(names)
    }

    #[test]
    fn listings_the_server_refuses_are_made_in_a_form_it_accepts() {
        let base = big_folder("refused_test", 3000);
        std::fs::create_dir_all(base.join("empty")).unwrap();
        let want = list_all(&base, &ListCompat::new("t")).unwrap();
        assert_eq!(want.len(), 3001);
        let sim = |f: &dyn Fn(&SimServer)| {
            let c = ListCompat::new("t");
            f(&c.sim);
            c
        };
        // Requests over 64 KB refused (older SMB versions): the rest comes in 64 KB requests,
        // and later listings ask for no more.
        let c = sim(&|s| s.max_bytes.store(64 << 10, Ordering::Relaxed));
        assert_eq!(list_all(&base, &c).as_ref(), Ok(&want));
        assert_eq!(c.max_bytes.load(Ordering::Relaxed), 64 << 10);
        assert!(!c.no_restart.load(Ordering::Relaxed) && !c.use_find.load(Ordering::Relaxed));
        assert_eq!(list_all(&base, &c).as_ref(), Ok(&want));
        // The request that restarts a listing refused.
        let c = sim(&|s| s.restart.store(true, Ordering::Relaxed));
        assert_eq!(list_all(&base, &c).as_ref(), Ok(&want));
        assert!(c.no_restart.load(Ordering::Relaxed));
        assert_eq!(c.max_bytes.load(Ordering::Relaxed), usize::MAX);
        // Every request refused: FindFirstFileExW, also for an empty folder.
        let c = sim(&|s| s.all.store(true, Ordering::Relaxed));
        assert_eq!(list_all(&base, &c).as_ref(), Ok(&want));
        assert!(c.use_find.load(Ordering::Relaxed));
        assert_eq!(list_all(&base.join("empty"), &c), Ok(Vec::new()));
        // Refused part way through: FindFirstFileExW goes on after the entries handed over
        // already, with none twice (`list_all` would show them twice) and none missing.
        let c = sim(&|s| s.later.store(87, Ordering::Relaxed));
        assert_eq!(list_all(&base, &c).as_ref(), Ok(&want));
        assert!(c.use_find.load(Ordering::Relaxed));
        // Other errors are not refusals: nothing is learned from them.
        let c = sim(&|s| s.later.store(59, Ordering::Relaxed));
        assert_eq!(list_all(&base, &c), Err(59));
        assert!(c.max_bytes.load(Ordering::Relaxed) == usize::MAX && !c.no_restart.load(Ordering::Relaxed) && !c.use_find.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_top_folder_that_fails_part_way_does_not_fail_the_scan() {
        let base = big_folder("partial_top_test", 1500);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("inner.txt"), b"1").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let none = crate::index::exclude::Excluder::default();
        let scan = |f: &dyn Fn(&SimServer)| {
            let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
            let (root, epoch) = {
                let mut db = shared.db.write();
                let v = db.add_volume(VolKind::Folder, &path);
                (db.volume(v).unwrap().root, db.epoch)
            };
            f(&shared.list_compat(&path).sim);
            let p = ScanParams { threads: 4, max_buf: 1 << 20, mode: ScanMode::Full, adaptive: false, exclude: &none, status_key: "t" };
            let r = scan_tree(&shared, root, epoch, &path, &p, &|| false);
            (r, names(&shared))
        };
        let (r, all) = scan(&|_| {});
        assert!(r.completed && r.root_error.is_none() && r.errors == 0, "{r:?}");
        assert_eq!(all.len(), 1500 + 2);
        // A server that refuses requests over 64 KB: the whole share is indexed.
        let (r, got) = scan(&|s| s.max_bytes.store(64 << 10, Ordering::Relaxed));
        assert!(r.completed && r.root_error.is_none() && r.errors == 0, "{r:?}");
        assert_eq!(got, all);
        // The top folder fails after its first request, with an error that won't pass: the
        // scan finishes with what it could read (it used to count as the share being
        // offline, so it was scanned again and again).
        let (r, got) = scan(&|s| s.later.store(1117, Ordering::Relaxed));
        assert!(r.completed && r.root_error.is_none() && r.errors > 0, "{r:?}");
        assert!(!got.is_empty() && got.len() < all.len());
        // Failing at once is still a failed scan (offline, say).
        std::fs::remove_dir_all(&base).unwrap();
        let (r, _) = scan(&|_| {});
        assert!(r.root_error.is_some(), "{r:?}");
    }

    #[test]
    fn queued_subfolders_come_out_with_their_paths() {
        let parent: Vec<u16> = r"\\?\C:\top".encode_utf16().collect();
        let known = KnownDir { old_mtime: 7, listed_before: true };
        let mut subs = Subdirs::default();
        let n = Subdirs::GROUP_MAX * 2 + 1;
        for i in 0..n {
            // Only one of them was known before the scan.
            subs.push(i as u32, &format!("d\u{e9}{i}"), if i == 1 { Some(known) } else { None });
        }
        let groups = subs.under(parent.clone());
        assert_eq!(groups.iter().map(|g| g.dirs.len()).collect::<Vec<_>>(), vec![Subdirs::GROUP_MAX, Subdirs::GROUP_MAX, 1]);
        assert!(groups.iter().all(|g| g.parent == parent));
        assert!(Subdirs::default().under(parent.clone()).is_empty());
        let mut q = Queue::default();
        let single = Job { dir: 999_999, path: parent.clone(), known: None };
        q.push_jobs(vec![single]);
        q.push_groups(groups);
        assert_eq!((q.waiting, q.active), (n + 1, 0));
        let mut seen = vec![false; n];
        let mut order = Vec::new();
        while let Some(t) = q.take() {
            let j = t.into_job();
            if j.dir == 999_999 {
                assert_eq!(j.path, parent);
                assert_eq!(q.waiting, 0, "what was queued first comes out last");
                continue;
            }
            assert_eq!(String::from_utf16_lossy(&j.path), format!("\\\\?\\C:\\top\\d\u{e9}{}", j.dir));
            assert_eq!(j.known.map(|k| (k.0.old_mtime, k.0.listed_before, k.1)), if j.dir == 1 { Some((7, true, None)) } else { None });
            assert!(!std::mem::replace(&mut seen[j.dir as usize], true));
            order.push(j.dir);
        }
        assert!(seen.iter().all(|&s| s));
        // The newest group first, each group front to back.
        assert_eq!(order[0], (Subdirs::GROUP_MAX * 2) as u32);
        assert_eq!(&order[1..3], &[Subdirs::GROUP_MAX as u32, Subdirs::GROUP_MAX as u32 + 1]);
        assert_eq!((q.waiting, q.active), (0, n + 1));
        assert!(!q.idle());
        q.active = 0;
        assert!(q.idle());
    }

    /// A tool rather than a test: compares two saved index files entry by entry (path, size,
    /// attributes, dates), whatever order their entries are stored in. Used to check that a
    /// change to the scan leaves the index as it was:
    ///   any index <tree> --db a.db   (before)      any index <tree> --db b.db   (after)
    ///   ANY_CMP_A=a.db ANY_CMP_B=b.db cargo test --release --lib compare_index_files -- --ignored --nocapture
    /// Prints counts only, unless ANY_CMP_SHOW is set (then also the first differing paths).
    #[test]
    #[ignore = "tool: set ANY_CMP_A and ANY_CMP_B to two index files"]
    fn compare_index_files() {
        let (Ok(a), Ok(b)) = (std::env::var("ANY_CMP_A"), std::env::var("ANY_CMP_B")) else { return };
        type Row = (String, u64, u16, u32, u32, u32);
        let dump = |p: &str| -> Vec<Row> {
            let db = crate::db::persist::load(std::path::Path::new(p)).expect("load index file");
            let mut v: Vec<Row> = db.by_name.iter().map(|&i| (db.path(i), db.size(i), db.flags(i) & (f::ATTRS | f::ROOT), db.mtime(i), db.ctime(i), db.atime(i))).collect();
            v.sort();
            v
        };
        let (ra, rb) = (dump(&a), dump(&b));
        let show = std::env::var("ANY_CMP_SHOW").is_ok();
        let (mut only_a, mut only_b, mut size, mut attrs, mut mtime, mut other, mut dirs_differ) = (0, 0, 0, 0, 0, 0, 0);
        let mut shown = 0;
        let mut note = |what: &str, path: &str| {
            if show && shown < 40 {
                println!("  {what}: {path}");
                shown += 1;
            }
        };
        let (mut i, mut j) = (0, 0);
        while i < ra.len() || j < rb.len() {
            let ord = match (ra.get(i), rb.get(j)) {
                (Some(x), Some(y)) => x.0.cmp(&y.0),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            match ord {
                std::cmp::Ordering::Less => {
                    only_a += 1;
                    note("only in A", &ra[i].0);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    only_b += 1;
                    note("only in B", &rb[j].0);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    let (x, y) = (&ra[i], &rb[j]);
                    if x != y {
                        if x.2 & f::DIR != 0 {
                            dirs_differ += 1;
                        } else if x.1 != y.1 {
                            size += 1;
                        } else if x.2 != y.2 {
                            attrs += 1;
                        } else if x.3 != y.3 {
                            mtime += 1;
                        } else {
                            other += 1;
                        }
                        note("differs", &x.0);
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        println!(
            "A: {} entries, B: {} entries; only in A {only_a}, only in B {only_b}; files differing in size {size}, attributes {attrs}, date modified {mtime}, other dates {other}; folders differing (size or dates) {dirs_differ}",
            ra.len(),
            rb.len()
        );
    }

    #[test]
    fn several_subtrees_are_rescanned_in_one_go() {
        let base = std::env::temp_dir().join(format!("any_multi_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for d in ["a", "b", "c", "d"] {
            std::fs::create_dir_all(base.join(d).join("sub")).unwrap();
            std::fs::write(base.join(d).join(format!("{d}1.txt")), b"1").unwrap();
            std::fs::write(base.join(d).join("sub").join(format!("{d}2.txt")), b"22").unwrap();
        }
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), Db::new());
        let (root, epoch) = {
            let mut db = shared.db.write();
            let v = db.add_volume(VolKind::Folder, &path);
            (db.volume(v).unwrap().root, db.epoch)
        };
        let none = crate::index::exclude::Excluder::default();
        assert!(scan_tree(&shared, root, epoch, &path, &params(ScanMode::Full, &none), &|| false).completed);
        assert_eq!(shared.db.read().live(), 1 + 4 * 4);
        // Changes in a, b and d; c is deleted altogether.
        std::fs::write(base.join("a").join("new.txt"), b"333").unwrap();
        std::fs::remove_file(base.join("b").join("sub").join("b2.txt")).unwrap();
        std::fs::remove_dir_all(base.join("c")).unwrap();
        std::fs::write(base.join("d").join("untouched.txt"), b"4444").unwrap();
        let roots = |shared: &Shared| -> Vec<(u32, String)> {
            let mut db = shared.db.write();
            let root = db.volume_by_path(&path).unwrap().root;
            ["a", "b", "c"].iter().map(|d| (db.find_child(root, d).unwrap(), format!("{path}\\{d}"))).collect()
        };
        let full = ScanParams { threads: 4, max_buf: 64 << 10, mode: ScanMode::Full, adaptive: false, exclude: &none, status_key: "t" };
        let (r3, epoch) = (roots(&shared), shared.db.read().epoch);
        let r = scan_trees(&shared, &r3, epoch, &full, &|| false);
        // a, a\sub, b and b\sub were read; c failed without stopping the others.
        assert!(r.completed && r.root_error.is_none(), "{r:?}");
        assert_eq!((r.dirs, r.errors, r.removed), (4, 1, 1), "{r:?}");
        let n = names(&shared);
        assert!(n.contains(&"new.txt".to_string()) && !n.contains(&"b2.txt".to_string()));
        // Not among the rescanned subtrees: c's entries (removed when its own notification is
        // applied) and d's new file.
        assert!(n.contains(&"c1.txt".to_string()) && !n.contains(&"untouched.txt".to_string()));
        let root = shared.db.write().volume_by_path(&path).unwrap().root;
        assert_eq!(shared.db.read().size(root), 4 * 3 - 2 + 3);
        // Ids from before a compaction: the subtrees are found by their paths.
        std::fs::write(base.join("b").join("later.txt"), b"1").unwrap();
        shared.db.write().compact();
        let r = scan_trees(&shared, &r3, epoch, &full, &|| false);
        assert_eq!((r.dirs, r.errors), (4, 1), "{r:?}"); // c: still a folder in the index, gone on disk
        assert!(names(&shared).contains(&"later.txt".to_string()));
        // None of them found: reported like a missing single subtree.
        let r = scan_trees(&shared, &[(999_999, format!("{path}\\nowhere")), (999_998, format!("{path}\\nothing"))], epoch, &full, &|| false);
        assert_eq!(r.root_error, Some(3));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tuner_climbs_only_when_it_helps() {
        // Latency-bound: throughput grows with parallel requests up to 100.
        let mut t = Tuner::new(16, 4, 128);
        let mut a = 16;
        for _ in 0..200 {
            a = t.tick((a.min(100) * 10) as f64);
        }
        assert!(a >= 90, "{a}");
        // Server-bound: more requests don't help, so it stays near where it started.
        let mut t = Tuner::new(16, 4, 128);
        let mut a = 16;
        for _ in 0..200 {
            a = t.tick(500.0);
        }
        assert!(a <= 24, "{a}");
    }
}
