//! Live change monitoring for folder volumes (local folders and SMB shares) via
//! ReadDirectoryChangesW.
//!
//! All watches of one folder volume share a reader thread and an I/O completion port, so a
//! request is always outstanding again right after each completion, however long the index
//! takes to apply earlier changes.
//!
//! On network shares each top-level folder gets a watch of its own (plus one for the share's
//! own entries, see `WatchSet`). An SMB server buffers at most 64 KB of changes per watch
//! between two requests; when a burst overflows that, only the folder whose watch overflowed
//! has to be checked again instead of the whole share. With one watch per folder the share
//! also has that 64 KB once per folder.

use crate::util::{long_path_w, OwnedHandle};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, GetOverlappedResult, GetOverlappedResultEx, GetQueuedCompletionStatusEx, PostQueuedCompletionStatus, OVERLAPPED, OVERLAPPED_ENTRY,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Added(String),
    Removed(String),
    Modified(String),
    Renamed(String, String),
}

impl Event {
    /// The same event with `folder\` in front of its path(s).
    fn prefixed(self, folder: &str) -> Event {
        let p = |r: String| format!("{folder}\\{r}");
        match self {
            Event::Added(r) => Event::Added(p(r)),
            Event::Removed(r) => Event::Removed(p(r)),
            Event::Modified(r) => Event::Modified(p(r)),
            Event::Renamed(a, b) => Event::Renamed(p(a), p(b)),
        }
    }
}

/// SMB limits change-notify buffers to 64 KB (larger requests fail).
const NET_BUF: usize = 64 << 10;
const LOCAL_BUF: usize = 512 << 10;

enum Completion {
    Events(Vec<Event>),
    Overflow,
}

/// One directory watch: an open directory handle with (at most) one ReadDirectoryChangesW
/// request outstanding, completed through the reader thread's completion port.
struct Watcher {
    h: OwnedHandle,
    ev: OwnedHandle,
    ov: Box<OVERLAPPED>,
    buf: Box<[u64]>,
    recursive: bool,
    pending: bool,
    /// Old-name half of a rename whose new-name half hasn't arrived (yet).
    pending_old: Option<String>,
    last_event: Instant,
}

// The raw pointers inside are only used by the thread that owns the watcher.
unsafe impl Send for Watcher {}

impl Watcher {
    fn open(path: &str, recursive: bool, buf_bytes: usize) -> Result<Watcher, u32> {
        let w = long_path_w(path);
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(unsafe { GetLastError() });
        }
        let h = OwnedHandle(h);
        // The event lets `Drop` wait for a cancelled request (the completion packet itself
        // still goes to the port).
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err(unsafe { GetLastError() });
        }
        Ok(Watcher {
            h,
            ev: OwnedHandle(ev),
            ov: Box::new(unsafe { std::mem::zeroed() }),
            buf: vec![0u64; buf_bytes.max(4096) / 8].into_boxed_slice(),
            recursive,
            pending: false,
            pending_old: None,
            last_event: Instant::now(),
        })
    }

    fn issue(&mut self) -> Result<(), u32> {
        *self.ov = unsafe { std::mem::zeroed() };
        self.ov.hEvent = self.ev.0;
        let mut filter =
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_ATTRIBUTES | FILE_NOTIFY_CHANGE_CREATION;
        if !self.recursive {
            // The non-recursive watch of a split share's root: every change inside a top-level
            // folder updates that folder's time, which would report the folder as modified
            // once per change and overflow this watch during any burst. Its folders have
            // watches of their own; the root's own files are still reported when created,
            // deleted, renamed, resized or their attributes change.
            filter &= !FILE_NOTIFY_CHANGE_LAST_WRITE;
        }
        let ok = unsafe { ReadDirectoryChangesW(self.h.0, self.buf.as_mut_ptr() as *mut _, (self.buf.len() * 8) as u32, self.recursive as i32, filter, std::ptr::null_mut(), &mut *self.ov, None) };
        // Success also completes through the port (completion packets aren't skipped).
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e != ERROR_IO_PENDING {
                return Err(e);
            }
        }
        self.pending = true;
        Ok(())
    }

    /// Collect the result of the request whose completion packet was just dequeued.
    fn complete(&mut self) -> Result<Completion, u32> {
        self.pending = false;
        let mut got = 0u32;
        let ok = unsafe { GetOverlappedResult(self.h.0, &*self.ov, &mut got, 0) };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e == 1022 {
                // ERROR_NOTIFY_ENUM_DIR: more changes than the buffer holds
                return Ok(Completion::Overflow);
            }
            return Err(e);
        }
        if got == 0 {
            return Ok(Completion::Overflow);
        }
        Ok(Completion::Events(self.parse(got as usize)))
    }

    fn parse(&mut self, len: usize) -> Vec<Event> {
        let b = unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const u8, len.min(self.buf.len() * 8)) };
        let mut out = Vec::new();
        let mut off = 0usize;
        loop {
            if off + 12 > b.len() {
                break;
            }
            let next = u32::from_le_bytes(b[off..off + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(b[off + 4..off + 8].try_into().unwrap());
            let nlen = u32::from_le_bytes(b[off + 8..off + 12].try_into().unwrap()) as usize;
            if off + 12 + nlen > b.len() {
                break;
            }
            let units: Vec<u16> = b[off + 12..off + 12 + nlen].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            let name = String::from_utf16_lossy(&units);
            match action {
                1 => out.push(Event::Added(name)),
                2 => out.push(Event::Removed(name)),
                3 => out.push(Event::Modified(name)),
                4 => {
                    if let Some(old) = self.pending_old.take() {
                        out.push(Event::Removed(old));
                    }
                    self.pending_old = Some(name);
                }
                5 => match self.pending_old.take() {
                    Some(old) => out.push(Event::Renamed(old, name)),
                    None => out.push(Event::Added(name)),
                },
                _ => {}
            }
            if next == 0 {
                break;
            }
            off += next;
        }
        self.last_event = Instant::now();
        out
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if self.pending {
            unsafe {
                CancelIoEx(self.h.0, &*self.ov);
                let mut got = 0u32;
                // The kernel writes into `buf` and `ov` until the request is done. Over SMB the
                // cancel is a round trip; if the server never answers, leak them rather than
                // free memory the kernel may still write to.
                if GetOverlappedResultEx(self.h.0, &*self.ov, &mut got, 10_000, 0) == 0 && GetLastError() == WAIT_TIMEOUT {
                    std::mem::forget(std::mem::replace(&mut self.ov, Box::new(std::mem::zeroed())));
                    std::mem::forget(std::mem::take(&mut self.buf));
                    std::mem::forget(std::mem::replace(&mut self.ev, OwnedHandle(std::ptr::null_mut())));
                }
            }
        }
    }
}

pub enum WatchMsg {
    Events(Vec<Event>),
    /// Changes were lost (notification buffer overflow): a catch-up scan is needed.
    Overflow,
    /// The watch has ended with this error.
    Error(u32),
}

enum Recv {
    Msg(u32, WatchMsg),
    Timeout,
    Closed,
}

/// Most changes waiting between the reader thread and the consumer. The limit counts
/// changes, not batches: during a burst a request completes thousands of times a second with
/// a few changes each, so a limit of 1024 batches (as it used to be) was reached within a
/// second whenever the index took longer than that over one batch. Unpacking an archive into
/// a watched folder then counted as an overflow and the whole folder was checked again
/// (minutes later, if it had just been scanned). A waiting change takes 100 to 150 bytes, so
/// a full queue holds 10 to 15 MB.
const MAX_QUEUED: usize = 100_000;

impl WatchMsg {
    /// What a message counts for towards `MAX_QUEUED`.
    fn weight(&self) -> usize {
        match self {
            WatchMsg::Events(ev) => ev.len().max(1),
            _ => 1,
        }
    }
}

/// The reader thread's end of the queue to the consumer.
struct Outbox {
    tx: crossbeam_channel::Sender<(u32, WatchMsg)>,
    /// Sum of the weights of the messages in the queue.
    queued: Arc<AtomicUsize>,
    limit: usize,
}

/// The consumer is gone.
struct Closed;

impl Outbox {
    fn has_room(&self) -> bool {
        self.queued.load(Ordering::Relaxed) < self.limit
    }

    /// Queue a message if there is room for it (false: there wasn't, nothing was queued).
    fn offer(&self, id: u32, m: WatchMsg) -> Result<bool, Closed> {
        let w = m.weight();
        if self.queued.load(Ordering::Relaxed) + w > self.limit {
            return Ok(false);
        }
        self.force(id, m).map(|_| true)
    }

    /// Queue a message whatever the limit (the end of a watch must reach the consumer).
    fn force(&self, id: u32, m: WatchMsg) -> Result<(), Closed> {
        self.queued.fetch_add(m.weight(), Ordering::Relaxed);
        self.tx.send((id, m)).map_err(|_| Closed)
    }
}

enum Cmd {
    Add(u32, Watcher, crossbeam_channel::Sender<Result<(), u32>>),
    Remove(u32),
}

const WAKE_KEY: usize = usize::MAX;

/// The reader thread of a `WatchSet`: owns the watches (by id), re-issues each request as soon
/// as it completes, and forwards what it read. It never blocks on a slow consumer: if the queue
/// is full (`MAX_QUEUED`), a batch is dropped and that watch reports an overflow instead.
struct WatchThread {
    rx: crossbeam_channel::Receiver<(u32, WatchMsg)>,
    queued: Arc<AtomicUsize>,
    cmd: crossbeam_channel::Sender<Cmd>,
    port: OwnedHandle,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WatchThread {
    /// `limit`: most changes waiting for the consumer (`MAX_QUEUED`).
    fn start(name: &str, limit: usize) -> Result<WatchThread, u32> {
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
        if port.is_null() {
            return Err(unsafe { GetLastError() });
        }
        let port = OwnedHandle(port);
        let (tx, rx) = crossbeam_channel::unbounded::<(u32, WatchMsg)>();
        let queued = Arc::new(AtomicUsize::new(0));
        let out = Outbox { tx, queued: queued.clone(), limit };
        let (cmd, cmd_rx) = crossbeam_channel::unbounded::<Cmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let port_raw = port.0 as usize;
        let handle = std::thread::Builder::new().name(format!("watch {name}")).spawn(move || reader(port_raw as _, cmd_rx, out, &s2)).map_err(|_| 8u32)?; // ERROR_NOT_ENOUGH_MEMORY
        Ok(WatchThread { rx, queued, cmd, port, stop, handle: Some(handle) })
    }

    fn wake(&self) {
        unsafe { PostQueuedCompletionStatus(self.port.0, 0, WAKE_KEY, std::ptr::null()) };
    }

    /// Hand a watch to the thread, which starts it; returns once it is armed (changes from
    /// then on are kept).
    fn add(&self, id: u32, w: Watcher) -> Result<(), u32> {
        let (rtx, rrx) = crossbeam_channel::bounded(1);
        self.cmd.send(Cmd::Add(id, w, rtx)).map_err(|_| 1236u32)?;
        self.wake();
        rrx.recv_timeout(Duration::from_secs(60)).unwrap_or(Err(1460)) // ERROR_TIMEOUT
    }

    fn remove(&self, id: u32) {
        let _ = self.cmd.send(Cmd::Remove(id));
        self.wake();
    }

    fn recv(&self, timeout: Duration) -> Recv {
        match self.rx.recv_timeout(timeout) {
            Ok((id, m)) => {
                self.queued.fetch_sub(m.weight(), Ordering::Relaxed);
                Recv::Msg(id, m)
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Recv::Timeout,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Recv::Closed,
        }
    }
}

impl Drop for WatchThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            // The thread sleeps until something arrives at its port: wake it until it has gone.
            while !h.is_finished() {
                self.wake();
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = h.join();
        }
    }
}

fn reader(port: windows_sys::Win32::Foundation::HANDLE, cmd_rx: crossbeam_channel::Receiver<Cmd>, out: Outbox, stop: &AtomicBool) {
    let mut ws: HashMap<u32, Watcher> = HashMap::new();
    // Watches whose batch was dropped (full queue): they owe an overflow report.
    let mut lost: Vec<u32> = Vec::new();
    let mut entries: Vec<OVERLAPPED_ENTRY> = vec![unsafe { std::mem::zeroed() }; 64];
    // Is a rename's second half outstanding (see the end of the loop)?
    let mut timer = false;
    // Errors end a watch; they must reach the consumer.
    let send_error = |id: u32, e: u32| {
        let _ = out.force(id, WatchMsg::Error(e));
    };
    while !stop.load(Ordering::Relaxed) {
        // Reported once there is room again: after everything queued before the loss, and
        // once per watch rather than once per dropped batch.
        if !lost.is_empty() && out.has_room() {
            for id in std::mem::take(&mut lost) {
                if ws.contains_key(&id) && out.force(id, WatchMsg::Overflow).is_err() {
                    return;
                }
            }
        }
        // Changes, commands and the request to stop all arrive through the port. Only an
        // overflow report or a rename's second half that is still outstanding need the clock;
        // otherwise an idle watch leaves its thread asleep (it used to wake three times a
        // second for nothing). Not forever, in case a wake-up packet could not be posted.
        let timeout = if timer || !lost.is_empty() { 300 } else { 10_000 };
        let mut n = 0u32;
        let ok = unsafe { GetQueuedCompletionStatusEx(port, entries.as_mut_ptr(), entries.len() as u32, &mut n, timeout, 0) };
        if ok == 0 {
            n = 0; // WAIT_TIMEOUT (any other failure: try again after the commands below)
        }
        for e in &entries[..n as usize] {
            if e.lpCompletionKey == WAKE_KEY {
                continue;
            }
            let id = e.lpCompletionKey as u32;
            // A packet for a watch removed meanwhile (its request was cancelled): nothing to do.
            let Some(w) = ws.get_mut(&id) else { continue };
            let msg = match w.complete() {
                Ok(Completion::Events(ev)) if ev.is_empty() => None,
                Ok(Completion::Events(_)) if sim_loss() => Some(WatchMsg::Overflow),
                Ok(Completion::Events(ev)) => Some(WatchMsg::Events(ev)),
                Ok(Completion::Overflow) => Some(WatchMsg::Overflow),
                Err(err) => {
                    ws.remove(&id);
                    send_error(id, err);
                    continue;
                }
            };
            // Re-arm before handing the batch on, so nothing is missed meanwhile.
            if let Err(err) = w.issue() {
                ws.remove(&id);
                if let Some(m) = msg {
                    let _ = out.offer(id, m);
                }
                send_error(id, err);
                continue;
            }
            if let Some(m) = msg {
                match out.offer(id, m) {
                    Ok(true) => {}
                    Ok(false) => {
                        if !lost.contains(&id) {
                            lost.push(id);
                        }
                    }
                    Err(Closed) => return,
                }
            }
        }
        while let Ok(c) = cmd_rx.try_recv() {
            match c {
                Cmd::Add(id, mut w, reply) => {
                    let r = if unsafe { CreateIoCompletionPort(w.h.0, port, id as usize, 0) }.is_null() { Err(unsafe { GetLastError() }) } else { w.issue() };
                    if r.is_ok() {
                        ws.insert(id, w);
                    }
                    let _ = reply.send(r);
                }
                Cmd::Remove(id) => {
                    ws.remove(&id); // cancels its request
                    lost.retain(|&x| x != id);
                }
            }
        }
        // An old-name event whose new-name half never came: the item moved out of the tree.
        timer = false;
        for (&id, w) in ws.iter_mut() {
            if w.pending_old.is_none() {
                continue;
            }
            if w.last_event.elapsed() >= Duration::from_millis(300) {
                let ev = w.pending_old.take().map(Event::Removed).into_iter().collect();
                if !matches!(out.offer(id, WatchMsg::Events(ev)), Ok(true)) && !lost.contains(&id) {
                    lost.push(id);
                }
            } else {
                timer = true;
            }
        }
    }
    // Dropping the watches cancels their requests and waits for them.
    drop(ws);
}

/// What a `WatchSet` reports.
pub enum SetMsg {
    /// Changes, with paths relative to the watched root.
    Events(Vec<Event>),
    /// Changes under this top-level folder were lost: check that folder again.
    LostFolder(String),
    /// Changes to the root's own entries were lost (split mode only; everything below them is
    /// watched separately). This is the root's current listing (names) to reconcile against.
    RootListing(Vec<String>),
    /// Changes anywhere may have been lost: check everything again.
    LostAll,
    /// Watching the root failed (it is offline, or was removed): the set is unusable.
    Failed(u32),
}

/// Top-level folders watched separately at most; a share with more has one watch for all.
const MAX_SPLIT: usize = 1024;
/// Total buffer budget for the per-folder watches of one share (each gets 8–64 KB).
const SPLIT_BUDGET: usize = 8 << 20;

/// Errors that mean a top-level folder can't (or no longer needs to) be watched: it is gone,
/// not readable (then nothing in it is indexed either), or not a folder.
fn skippable(e: u32) -> bool {
    matches!(e, 2 | 3 | 5 | 267)
}

/// `ANY_SIM_WATCH_BUF=<bytes>` overrides the watch buffer sizes (testing: forces overflows).
/// `ANY_SIM_WATCH_LOSS=<per mille>` reports that share of change batches as lost (as an
/// overflow would), to exercise the catch-up paths. Not set = no effect.
fn sim_loss() -> bool {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let p = *P.get_or_init(|| std::env::var("ANY_SIM_WATCH_LOSS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    if p == 0 {
        return false;
    }
    let mut x = SEED.fetch_add(0x2545_F491_4F6C_DD1D, Ordering::Relaxed);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x % 1000 < p
}

fn sim_buf() -> Option<usize> {
    std::env::var("ANY_SIM_WATCH_BUF").ok().and_then(|v| v.trim().parse().ok())
}

/// The watches of one folder volume.
///
/// *Split* (network shares with up to `MAX_SPLIT` top-level folders): the root is watched
/// non-recursively (its own files, and folders appearing, disappearing or being renamed) and
/// each top-level folder recursively. Folders are added, renamed and dropped as the root's
/// watch reports them. *Single*: one recursive watch for the whole tree (local folders, shares
/// with very many top-level folders, or when a folder can't be watched on its own).
pub struct WatchSet {
    thread: WatchThread,
    root: String,
    /// The watch covering the root (non-recursive when split); 0 = none yet.
    root_id: u32,
    split: bool,
    /// Separately watched top-level folders: (watch id, folder name).
    subs: Vec<(u32, String)>,
    /// Every watch id handed out → its top-level folder ("" = the root). Messages of watches
    /// replaced or removed meanwhile still carry changes, which need their path.
    names: HashMap<u32, String>,
    next_id: u32,
    sub_buf: usize,
    root_buf: usize,
    /// Set when switching to a single watch failed while handling a message.
    broken: Option<u32>,
    /// What the server accepts for listings (the root is listed to find its folders).
    compat: Arc<super::walk::ListCompat>,
    /// Top-level folders (lower case) whose watch failed: when the first of the failures that
    /// followed each other closely was, and how many there were.
    failures: HashMap<String, (Instant, u32)>,
}

/// A top-level folder whose watch fails this often in a row, each time within
/// `FAILURES_WITHIN` of the first, is not watched on its own any more.
const MAX_FAILURES: u32 = 3;
const FAILURES_WITHIN: Duration = Duration::from_secs(600);

/// Errors with which a server refuses a kind of watch (one with everything below a folder, or
/// this buffer size): it will refuse it again.
fn refused(e: u32) -> bool {
    matches!(e, 1 | 50 | 87 | 120 | 124)
}

impl WatchSet {
    /// Start watching `root`; returns once the watches are armed.
    pub fn open(root: &str, network: bool, name: &str, compat: Arc<super::walk::ListCompat>) -> Result<WatchSet, u32> {
        let root_buf = sim_buf().unwrap_or(if network { NET_BUF } else { LOCAL_BUF });
        Self::open_with(root, network, root_buf, sim_buf(), MAX_QUEUED, name, compat)
    }

    /// `sub_buf`: buffer per top-level folder (default: a share of `SPLIT_BUDGET`); `queue`:
    /// most changes waiting for the consumer.
    fn open_with(root: &str, split: bool, root_buf: usize, sub_buf: Option<usize>, queue: usize, name: &str, compat: Arc<super::walk::ListCompat>) -> Result<WatchSet, u32> {
        let mut s = WatchSet {
            thread: WatchThread::start(name, queue)?,
            root: root.trim_end_matches('\\').to_string(),

            root_id: 0,
            split: false,
            subs: Vec::new(),
            names: HashMap::new(),
            next_id: 1,
            sub_buf: root_buf,
            root_buf,
            broken: None,
            compat,
            failures: HashMap::new(),
        };
        if split && s.try_split(sub_buf)? {
            return Ok(s);
        }
        s.go_single()?;
        Ok(s)
    }

    /// Number of top-level folders watched separately (0 = one watch for everything).
    pub fn split_count(&self) -> usize {
        if self.split {
            self.subs.len()
        } else {
            0
        }
    }

    fn new_id(&mut self, folder: &str) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.names.insert(id, folder.to_string());
        id
    }

    fn try_split(&mut self, sub_buf: Option<usize>) -> Result<bool, u32> {
        // The root first, so folders created while the rest is set up are reported.
        let w = Watcher::open(&self.root, false, self.root_buf)?;
        let root_id = self.new_id("");
        self.thread.add(root_id, w)?;
        let dirs: Vec<String> = match top_level(&self.root, &self.compat) {
            Ok(all) => all.into_iter().filter(|e| super::walk::descend_into(e.attrs, e.tag)).map(|e| e.name).collect(),
            Err(_) => Vec::new(),
        };
        if dirs.is_empty() || dirs.len() > MAX_SPLIT {
            self.thread.remove(root_id);
            return Ok(false);
        }
        self.sub_buf = sub_buf.unwrap_or_else(|| (SPLIT_BUDGET / dirs.len()).clamp(8 << 10, NET_BUF) & !4095);
        let opened = open_many(&self.root, &dirs, self.sub_buf);
        let mut ok = true;
        for (name, r) in dirs.into_iter().zip(opened) {
            let r = r.and_then(|w| {
                let id = self.new_id(&name);
                self.thread.add(id, w).map(|_| id)
            });
            match r {
                Ok(id) => self.subs.push((id, name)),
                Err(e) if skippable(e) => {}
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            for (id, _) in self.subs.drain(..) {
                self.thread.remove(id);
            }
            self.thread.remove(root_id);
            return Ok(false);
        }
        self.root_id = root_id;
        self.split = true;
        Ok(true)
    }

    /// Switch to (or start with) one recursive watch for the whole tree. The new watch is
    /// armed before the old ones go, so the tree stays covered throughout.
    fn go_single(&mut self) -> Result<(), u32> {
        let w = Watcher::open(&self.root, true, self.root_buf)?;
        let id = self.new_id("");
        self.thread.add(id, w)?;
        for (sid, _) in std::mem::take(&mut self.subs) {
            self.thread.remove(sid);
        }
        if self.root_id != 0 {
            self.thread.remove(self.root_id);
        }
        self.root_id = id;
        self.split = false;
        Ok(())
    }

    fn sub_index(&self, name: &str) -> Option<usize> {
        let lower = name.to_lowercase();
        self.subs.iter().position(|(_, n)| n.to_lowercase() == lower)
    }

    fn add_sub(&mut self, name: &str) -> Result<(), u32> {
        let w = Watcher::open(&format!("{}\\{name}", self.root), true, self.sub_buf)?;
        let id = self.new_id(name);
        self.thread.add(id, w)?;
        self.subs.push((id, name.to_string()));
        Ok(())
    }

    /// A top-level entry appeared: watch it if it is a folder (or, past the limit or if it
    /// can't be watched, switch to one watch for everything).
    fn on_new_top_level(&mut self, name: &str) {
        if self.sub_index(name).is_some() {
            return;
        }
        let Some(st) = super::walk::stat(&format!("{}\\{name}", self.root)) else { return };
        if !super::walk::descend_into(st.attrs, st.tag) {
            return;
        }
        let r = if self.subs.len() >= MAX_SPLIT { Err(0) } else { self.add_sub(name) };
        if r.is_err_and(|e| !skippable(e)) {
            if let Err(e) = self.go_single() {
                self.broken = Some(e);
            }
        }
    }

    /// After the root's watch lost changes (split mode): list the root, watch folders that
    /// appeared, drop watches of folders that went. Returns the listed names.
    fn resync_top_level(&mut self) -> Result<Vec<String>, u32> {
        let all = top_level(&self.root, &self.compat)?;
        let lower: std::collections::HashSet<String> = all.iter().map(|e| e.name.to_lowercase()).collect();
        for (id, _) in self.subs.iter().filter(|(_, n)| !lower.contains(&n.to_lowercase())) {
            self.thread.remove(*id);
        }
        self.subs.retain(|(_, n)| lower.contains(&n.to_lowercase()));
        for e in all.iter().filter(|e| super::walk::descend_into(e.attrs, e.tag)) {
            if !self.split {
                break;
            }
            if self.sub_index(&e.name).is_none() {
                let r = if self.subs.len() >= MAX_SPLIT { Err(0) } else { self.add_sub(&e.name) };
                if r.is_err_and(|e| !skippable(e)) {
                    self.go_single()?;
                }
            }
        }
        Ok(all.into_iter().map(|e| e.name).collect())
    }

    /// Keep the per-folder watches in step with the root's own entries (split mode).
    fn track_top_level(&mut self, events: &[Event]) {
        for ev in events {
            if !self.split {
                return;
            }
            match ev {
                Event::Added(n) => self.on_new_top_level(n),
                Event::Renamed(old, new) => match self.sub_index(old) {
                    // The handle follows the folder: only its name changes.
                    Some(i) => {
                        let id = self.subs[i].0;
                        self.subs[i].1 = new.clone();
                        self.names.insert(id, new.clone());
                    }
                    None => self.on_new_top_level(new),
                },
                Event::Removed(n) => {
                    if let Some(i) = self.sub_index(n) {
                        let (id, _) = self.subs.remove(i);
                        self.thread.remove(id);
                    }
                }
                Event::Modified(_) => {}
            }
        }
    }

    /// The watch of the top-level folder `folder` (`subs[i]`) ended with error `e`. If the
    /// folder is still there (after a network blip, say), it is watched again and checked for
    /// what changed meanwhile; if it is gone, the root's watch reports that. A watch that the
    /// server refuses, or that keeps failing, would fail again at once, and each failure had
    /// the folder checked again, endlessly: then one watch covers the whole tree instead. (If
    /// the server refuses that one too, the set fails and its owner falls back to rescans.)
    fn sub_failed(&mut self, i: usize, folder: String, e: u32) -> Option<SetMsg> {
        self.subs.remove(i);
        let path = format!("{}\\{folder}", self.root);
        if !super::walk::stat(&path).is_some_and(|st| super::walk::descend_into(st.attrs, st.tag)) {
            return None;
        }
        let now = Instant::now();
        let f = self.failures.entry(folder.to_lowercase()).or_insert((now, 0));
        if now.duration_since(f.0) > FAILURES_WITHIN {
            *f = (now, 0);
        }
        f.1 += 1;
        let again = !refused(e) && f.1 < MAX_FAILURES;
        if again {
            crate::log_warn!("{path}: change monitoring stopped (error {e}); watching it again");
        } else {
            crate::log_warn!("{path}: can't be watched on its own (error {e}); watching all of {} with one watch", self.root);
        }
        if !again || self.add_sub(&folder).is_err_and(|e| !skippable(e)) {
            if let Err(e) = self.go_single() {
                return Some(SetMsg::Failed(e));
            }
        }
        Some(SetMsg::LostFolder(folder))
    }

    /// The next report, or None after `timeout` without one.
    pub fn recv(&mut self, timeout: Duration) -> Option<SetMsg> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(e) = self.broken.take() {
                return Some(SetMsg::Failed(e));
            }
            let (id, msg) = match self.thread.recv(deadline.saturating_duration_since(Instant::now())) {
                Recv::Msg(id, m) => (id, m),
                Recv::Timeout => return None,
                Recv::Closed => return Some(SetMsg::Failed(0)),
            };
            let Some(folder) = self.names.get(&id).cloned() else { continue };
            let is_root = id == self.root_id;
            let sub = self.subs.iter().position(|(sid, _)| *sid == id);
            match msg {
                WatchMsg::Events(ev) => {
                    if is_root && self.split {
                        self.track_top_level(&ev);
                    }
                    let ev: Vec<Event> = if folder.is_empty() { ev } else { ev.into_iter().map(|e| e.prefixed(&folder)).collect() };
                    if !ev.is_empty() {
                        return Some(SetMsg::Events(ev));
                    }
                }
                WatchMsg::Overflow if is_root && self.split => {
                    return Some(match self.resync_top_level() {
                        Ok(names) if self.split => SetMsg::RootListing(names),
                        // Switched to one watch, or the root couldn't be listed: catch up everywhere.
                        _ => SetMsg::LostAll,
                    });
                }
                WatchMsg::Overflow if is_root => return Some(SetMsg::LostAll),
                WatchMsg::Overflow if sub.is_some() => return Some(SetMsg::LostFolder(folder)),
                WatchMsg::Error(e) if is_root => return Some(SetMsg::Failed(e)),
                WatchMsg::Error(e) if sub.is_some() => {
                    if let Some(m) = self.sub_failed(sub.unwrap_or_default(), folder, e) {
                        return Some(m);
                    }
                }
                // From a watch replaced or removed meanwhile: its replacement covers it.
                WatchMsg::Overflow | WatchMsg::Error(_) => {}
            }
        }
    }
}

/// The root's own entries.
fn top_level(root: &str, compat: &super::walk::ListCompat) -> Result<Vec<super::walk::RawEntry>, u32> {
    let mut buf = Vec::new();
    let mut out = Vec::new();
    super::walk::list_dir(&long_path_w(root), &mut buf, &mut super::walk::Batch::default(), 256 << 10, compat, |batch, _| {
        out.extend(batch.iter().map(|e| e.to_raw()));
        true
    })?;
    Ok(out)
}

/// Open watches for many folders in parallel (one round trip each on a share).
fn open_many(root: &str, names: &[String], buf: usize) -> Vec<Result<Watcher, u32>> {
    let n = names.len();
    let workers = n.div_ceil(8).clamp(1, 16);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<Option<Result<Watcher, u32>>> = (0..n).map(|_| None).collect();
    std::thread::scope(|sc| {
        let hs: Vec<_> = (0..workers)
            .map(|_| {
                sc.spawn(|| {
                    let mut got = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        got.push((i, Watcher::open(&format!("{root}\\{}", names[i]), true, buf)));
                    }
                    got
                })
            })
            .collect();
        for h in hs {
            for (i, r) in h.join().unwrap_or_default() {
                out[i] = Some(r);
            }
        }
    });
    out.into_iter().map(|r| r.unwrap_or(Err(8))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("any_watch_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn compat() -> Arc<super::super::walk::ListCompat> {
        Arc::new(super::super::walk::ListCompat::new("test"))
    }

    /// Collect events until `pred` holds for one of them (or fail after a few seconds).
    fn wait_for(s: &mut WatchSet, what: &str, pred: impl Fn(&SetMsg) -> bool) -> Vec<SetMsg> {
        let t = Instant::now();
        let mut seen = Vec::new();
        while t.elapsed() < Duration::from_secs(5) {
            if let Some(m) = s.recv(Duration::from_millis(100)) {
                let hit = pred(&m);
                seen.push(m);
                if hit {
                    return seen;
                }
            }
        }
        panic!("timed out waiting for {what}");
    }

    fn has_event(m: &SetMsg, want: &Event) -> bool {
        matches!(m, SetMsg::Events(ev) if ev.contains(want))
    }

    #[test]
    fn split_watches_follow_top_level_folders() {
        let d = tmp("split");
        for f in ["a", "b"] {
            std::fs::create_dir(d.join(f)).unwrap();
        }
        let mut s = WatchSet::open_with(d.to_str().unwrap(), true, 64 << 10, None, MAX_QUEUED, "test", compat()).unwrap();
        assert_eq!(s.split_count(), 2);
        // Changes deep in a folder arrive with the folder's name in front.
        std::fs::create_dir(d.join("a").join("deep")).unwrap();
        std::fs::write(d.join("a").join("deep").join("x.txt"), b"x").unwrap();
        wait_for(&mut s, "a\\deep\\x.txt", |m| has_event(m, &Event::Added("a\\deep\\x.txt".into())));
        // Files directly in the root come from the root's own watch.
        std::fs::write(d.join("top.txt"), b"t").unwrap();
        wait_for(&mut s, "top.txt", |m| has_event(m, &Event::Added("top.txt".into())));
        // A renamed folder keeps its watch under the new name.
        std::fs::rename(d.join("b"), d.join("c")).unwrap();
        wait_for(&mut s, "rename b -> c", |m| has_event(m, &Event::Renamed("b".into(), "c".into())));
        std::fs::write(d.join("c").join("y.txt"), b"y").unwrap();
        wait_for(&mut s, "c\\y.txt", |m| has_event(m, &Event::Added("c\\y.txt".into())));
        // A new folder gets a watch of its own.
        std::fs::create_dir(d.join("new")).unwrap();
        wait_for(&mut s, "new", |m| has_event(m, &Event::Added("new".into())));
        assert_eq!(s.split_count(), 3);
        std::fs::write(d.join("new").join("z.txt"), b"z").unwrap();
        wait_for(&mut s, "new\\z.txt", |m| has_event(m, &Event::Added("new\\z.txt".into())));
        // A deleted folder's watch goes away without failing the set.
        std::fs::remove_dir_all(d.join("a")).unwrap();
        let seen = wait_for(&mut s, "a removed", |m| has_event(m, &Event::Removed("a".into())));
        assert!(!seen.iter().any(|m| matches!(m, SetMsg::Failed(_))));
        let t = Instant::now();
        while s.split_count() != 2 && t.elapsed() < Duration::from_secs(5) {
            let _ = s.recv(Duration::from_millis(100));
        }
        assert_eq!(s.split_count(), 2);
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn overflow_is_reported_for_its_folder_only() {
        let d = tmp("overflow");
        for f in ["busy", "quiet"] {
            std::fs::create_dir(d.join(f)).unwrap();
        }
        // A burst in one folder while the consumer is busy elsewhere, with room for only 1000
        // waiting changes: the rest of that folder's changes are dropped, and its watch (not
        // the whole share) reports them lost once the consumer is back.
        let mut s = WatchSet::open_with(d.to_str().unwrap(), true, 64 << 10, Some(4096), 1000, "test", compat()).unwrap();
        for i in 0..3000 {
            std::fs::write(d.join("busy").join(format!("file number {i:05} with a long name.txt")), b"").unwrap();
        }
        let lost = |m: &SetMsg| matches!(m, SetMsg::LostFolder(_) | SetMsg::LostAll | SetMsg::RootListing(_));
        let mut seen = wait_for(&mut s, "an overflow", lost);
        while let Some(m) = s.recv(Duration::from_millis(500)) {
            seen.push(m);
        }
        let reports: Vec<String> = seen
            .iter()
            .filter(|m| lost(m))
            .map(|m| match m {
                SetMsg::LostFolder(f) => f.clone(),
                SetMsg::RootListing(_) => "<root listing>".into(),
                _ => "<all>".into(),
            })
            .collect();
        assert!(!reports.is_empty() && reports.iter().all(|r| r == "busy"), "{reports:?}");
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_watch_that_keeps_failing_is_replaced_by_one_watch() {
        let d = tmp("failing");
        for f in ["a", "b"] {
            std::fs::create_dir(d.join(f)).unwrap();
        }
        let open = || WatchSet::open_with(d.to_str().unwrap(), true, 64 << 10, None, MAX_QUEUED, "test", compat()).unwrap();
        let fail = |s: &mut WatchSet, e: u32| {
            let i = s.subs.iter().position(|(_, n)| n == "a").unwrap();
            match s.sub_failed(i, "a".into(), e) {
                Some(SetMsg::LostFolder(f)) => assert_eq!(f, "a"),
                _ => panic!("the folder must be checked"),
            }
        };
        // Refused by the server: it would be refused again at once, and each refusal had the
        // folder checked again, without end. One watch for everything instead.
        let mut s = open();
        assert_eq!(s.split_count(), 2);
        fail(&mut s, 87);
        assert_eq!(s.split_count(), 0);
        drop(s);
        // Another error: watched again, until it has failed three times in a row.
        let mut s = open();
        fail(&mut s, 64);
        fail(&mut s, 64);
        assert_eq!(s.split_count(), 2);
        fail(&mut s, 64);
        assert_eq!(s.split_count(), 0);
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn queue_limit_counts_changes() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let queued = Arc::new(AtomicUsize::new(0));
        let out = Outbox { tx, queued: queued.clone(), limit: 10 };
        let batch = |n: usize| WatchMsg::Events((0..n).map(|i| Event::Added(format!("f{i}"))).collect());
        // Many small batches fit as long as their changes do.
        for _ in 0..4 {
            assert!(matches!(out.offer(1, batch(2)), Ok(true)));
        }
        assert!(out.has_room());
        assert!(matches!(out.offer(1, batch(3)), Ok(false)), "8 + 3 changes are over the limit of 10");
        assert!(matches!(out.offer(1, batch(2)), Ok(true)));
        assert!(!out.has_room());
        // No room for an overflow report either (it is sent once there is), but the end of a
        // watch always gets through.
        assert!(matches!(out.offer(1, WatchMsg::Overflow), Ok(false)));
        assert!(out.force(1, WatchMsg::Error(5)).is_ok());
        assert_eq!(queued.load(Ordering::Relaxed), 11);
        // The consumer takes a batch: room again.
        let (_, m) = rx.recv().unwrap();
        queued.fetch_sub(m.weight(), Ordering::Relaxed);
        assert!(out.has_room());
        assert!(matches!(out.offer(1, WatchMsg::Overflow), Ok(true)));
        drop(rx);
        assert!(out.force(1, batch(1)).is_err());
    }

    #[test]
    fn burst_while_the_consumer_is_busy_is_kept() {
        let d = tmp("busy");
        let mut s = WatchSet::open(d.to_str().unwrap(), false, "test", compat()).unwrap();
        // Thousands of small batches before the consumer takes the first one (as while the
        // index is busy with an earlier batch).
        let n = 4000;
        for i in 0..n {
            std::fs::write(d.join(format!("f{i:04}.txt")), b"").unwrap();
        }
        let mut added = std::collections::HashSet::new();
        let t = Instant::now();
        while added.len() < n && t.elapsed() < Duration::from_secs(20) {
            match s.recv(Duration::from_millis(200)) {
                Some(SetMsg::Events(ev)) => {
                    for e in ev {
                        if let Event::Added(name) = e {
                            added.insert(name);
                        }
                    }
                }
                Some(_) => panic!("changes were reported as lost"),
                None => {}
            }
        }
        assert_eq!(added.len(), n);
        assert_eq!(s.thread.queued.load(Ordering::Relaxed), s.thread.rx.iter().take(s.thread.rx.len()).map(|(_, m)| m.weight()).sum::<usize>());
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A benchmark, not a test: what do watches cost while nothing changes?
    ///   cargo test --release --lib bench_idle_watches -- --ignored --nocapture
    #[test]
    #[ignore = "benchmark: run with --ignored --nocapture"]
    fn bench_idle_watches() {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;
        let cycles = || {
            let mut c = 0u64;
            unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut c) };
            c
        };
        let d = tmp("idle");
        let n = 40;
        let sets: Vec<WatchSet> = (0..n)
            .map(|i| {
                let p = d.join(format!("w{i}"));
                std::fs::create_dir(&p).unwrap();
                WatchSet::open(p.to_str().unwrap(), false, "bench", compat()).unwrap()
            })
            .collect();
        std::thread::sleep(Duration::from_secs(1));
        let secs = 10;
        let c0 = cycles();
        std::thread::sleep(Duration::from_secs(secs));
        let per_watch = (cycles() - c0) as f64 / (n as u64 * secs) as f64;
        println!("idle: {n} watched folders use {:.0} thousand CPU cycles per folder per second", per_watch / 1000.0);
        drop(sets);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn single_watch_reports_relative_paths() {
        let d = tmp("single");
        std::fs::create_dir(d.join("a")).unwrap();
        let mut s = WatchSet::open(d.to_str().unwrap(), false, "test", compat()).unwrap();
        assert_eq!(s.split_count(), 0);
        std::fs::write(d.join("a").join("x.txt"), b"x").unwrap();
        wait_for(&mut s, "a\\x.txt", |m| has_event(m, &Event::Added("a\\x.txt".into())));
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }
}
