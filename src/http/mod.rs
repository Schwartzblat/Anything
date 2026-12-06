//! Built-in HTTP server: web UI, Everything-compatible JSON API, folder browsing and file
//! downloads (with Range support). A small bounded worker pool with timeouts keeps it robust
//! against slow or misbehaving clients.
//!
//! JSON API (compatible with Everything's HTTP server):
//!   /?search=<q>&json=1&offset=0&count=100&sort=name|path|size|date_modified|date_created|date_accessed&ascending=1
//!     &case=0&wholeword=0&path=0&regex=0&path_column=1&size_column=1&date_modified_column=1
//! Short forms s/q, o, c, j, i, w, p, r, a are accepted too. `/api/search` always returns JSON.

use crate::db::Db;
use crate::index::Shared;
use crate::search::{search, Options, SortKey};
use crate::util::{eq_fold, unix_to_filetime};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod agent;
mod files;
pub mod home;
mod json;
mod zip;

use home::Home;

const MAX_HEADER: usize = 16 * 1024;
/// Largest request body (only MCP requests have one, and they are small).
const MAX_BODY: usize = 1 << 20;
/// Connections served at once (the next 256 wait their turn, the rest get "503 busy").
const WORKERS: usize = 32;
/// A worker thread without a connection for this long ends (they start again when needed).
const WORKER_IDLE: Duration = Duration::from_secs(10);
/// Connections one client address may have open at once (the rest get "503 busy").
const MAX_CONN_PER_IP: usize = 8;
/// How long a connection over that limit waits for one of its address's connections to end
/// before it is turned away. A client working at the limit closes one connection and opens
/// the next at the same moment; while this server looked for connections only every 15 ms,
/// the old one was always gone by then.
const LIMIT_GRACE: Duration = Duration::from_millis(50);
/// A request's headers must arrive within this, however slowly the client trickles them.
const HEADER_DEADLINE: Duration = Duration::from_secs(10);
/// How long a new connection may stay silent before its first request.
const FIRST_IDLE: Duration = Duration::from_secs(10);
/// How long a kept-alive connection waits for the next request. Shorter than the page's
/// 3-second status poll, so an open page doesn't hold a worker between polls.
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(2);
/// A search running longer than this is stopped (it holds the index's read lock).
const SEARCH_LIMIT: Duration = Duration::from_secs(15);
/// A write to a client that doesn't take the data fails after this long.
const WRITE_LIMIT: Duration = Duration::from_secs(120);
const MAX_COUNT: usize = 100_000;
/// A page of at least this many rows is formatted by several threads (see [`write_rows_parallel`]).
const PARALLEL_ROWS: usize = 2048;
/// Result ids kept in the search cache (4 bytes each: ~24 MB), besides the newest result.
const CACHE_MAX_IDS: usize = 6_000_000;
/// A cached result no request has used for this long is dropped (a page that continues with
/// it later gets the current result, as after any eviction).
const CACHE_IDLE: Duration = Duration::from_secs(300);

pub struct Server {
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    accept: Option<std::thread::JoinHandle<()>>,
    pub addrs: Vec<String>,
}

/// What the accept thread sleeps on: `accept` is set by Windows when a connection waits on
/// one of the listeners, `stop` by [`Server::stop`]. (It used to look every 15 ms: 66 wake-ups
/// a second for as long as the server was on, and 15 ms added to every new connection.)
struct Wake {
    stop: crate::util::OwnedHandle,
    accept: crate::util::OwnedHandle,
}

impl Wake {
    fn new() -> io::Result<Wake> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        let event = |manual: i32| {
            let h = unsafe { CreateEventW(std::ptr::null(), manual, 0, std::ptr::null()) };
            if h.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(crate::util::OwnedHandle(h))
            }
        };
        // `stop` stays set once set; `accept` resets when a wait returns for it.
        Ok(Wake { stop: event(1)?, accept: event(0)? })
    }

    /// Have `accept` set whenever a connection is waiting on `l`. This also makes the listener
    /// (and the connections accepted from it, see [`make_blocking`]) non-blocking.
    fn watch(&self, l: &TcpListener) -> io::Result<()> {
        use windows_sys::Win32::Networking::WinSock::{WSAEventSelect, FD_ACCEPT};
        if unsafe { WSAEventSelect(l.as_raw_socket() as usize, self.accept.0 as isize, FD_ACCEPT as i32) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Sleep until a connection waits, a stop is requested, `limit` has passed or someone
    /// called [`Wake::nudge`]. A wake-up with nothing to accept is possible (the caller just
    /// looks again).
    fn wait(&self, limit: Option<Duration>) {
        use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};
        let h = [self.stop.0, self.accept.0];
        let ms = limit.map_or(INFINITE, |d| d.as_millis().min(INFINITE as u128 - 1) as u32);
        unsafe { WaitForMultipleObjects(2, h.as_ptr(), 0, ms) };
    }

    /// Sleep for `d`, or less when a stop is requested.
    fn pause(&self, d: Duration) {
        unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(self.stop.0, d.as_millis() as u32) };
    }

    fn stop(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.stop.0) };
    }

    /// Make the accept thread look again now (it then works out anew how long it may sleep).
    fn nudge(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.accept.0) };
    }
}

/// An accepted connection starts out like its listener: non-blocking and tied to the accept
/// event. The workers read with timeouts on a blocking socket: undo both. False = failed
/// (the connection is then closed rather than served in the wrong mode).
fn make_blocking(s: &TcpStream) -> bool {
    use windows_sys::Win32::Networking::WinSock::WSAEventSelect;
    unsafe { WSAEventSelect(s.as_raw_socket() as usize, 0, 0) == 0 && s.set_nonblocking(false).is_ok() }
}

type Job = (TcpStream, IpAddr, ConnSlot);

/// What the accept thread does with a new connection.
struct Acceptor {
    conns: ConnCounts,
    tx: crossbeam_channel::Sender<Job>,
    pool: Arc<Pool>,
    /// To the thread that answers turned-away connections with "503 busy" (started when the
    /// first one is turned away).
    reject_tx: Option<crossbeam_channel::Sender<TcpStream>>,
    /// Connections over their address's limit, waiting up to `LIMIT_GRACE` for a slot.
    over: std::collections::VecDeque<(TcpStream, IpAddr, Instant)>,
}

impl Acceptor {
    /// One of `ip`'s connection slots, unless it has `MAX_CONN_PER_IP` connections already.
    fn slot(&self, ip: IpAddr) -> Option<ConnSlot> {
        let mut m = self.conns.lock();
        let n = m.entry(ip).or_insert(0);
        if *n >= MAX_CONN_PER_IP {
            return None;
        }
        *n += 1;
        Some(ConnSlot(self.conns.clone(), ip))
    }

    fn connection(&mut self, s: TcpStream, ip: IpAddr) {
        match self.slot(ip) {
            Some(slot) => self.serve(s, ip, slot),
            // Bounded like the "503" queue: beyond 64 waiting they are turned away at once.
            None if self.over.len() < 64 => self.over.push_back((s, ip, Instant::now())),
            None => self.reject(s),
        }
    }

    /// The connections waiting for a slot: served if one came free, turned away when their
    /// time is up.
    fn look_at_waiting(&mut self) {
        for _ in 0..self.over.len() {
            let Some((s, ip, since)) = self.over.pop_front() else { break };
            match self.slot(ip) {
                Some(slot) => self.serve(s, ip, slot),
                None if since.elapsed() < LIMIT_GRACE => self.over.push_back((s, ip, since)),
                None => self.reject(s),
            }
        }
    }

    /// Hand the connection to the workers (the next 256 wait their turn; beyond: "503").
    fn serve(&mut self, s: TcpStream, ip: IpAddr, slot: ConnSlot) {
        match self.tx.try_send((s, ip, slot)) {
            Ok(()) => self.pool.queued(),
            Err(crossbeam_channel::TrySendError::Full((s, _, _))) => self.reject(s),
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {}
        }
    }

    fn reject(&mut self, s: TcpStream) {
        if self.reject_tx.is_none() {
            self.reject_tx = busy_thread();
        }
        if let Some(tx) = &self.reject_tx {
            let _ = tx.try_send(s);
        }
    }
}

/// The threads that serve connections. One is started when a connection arrives and no
/// worker is free for it, up to `WORKERS`; a worker that has had nothing to do for
/// `WORKER_IDLE` ends. (All 32 used to start with the server and stay: 32 threads and 1.7 MB
/// for a server that mostly waits.)
struct Pool {
    rx: crossbeam_channel::Receiver<Job>,
    ctx: Arc<Ctx>,
    stop: Arc<AtomicBool>,
    /// Workers waiting for a connection, minus queued connections that found none waiting.
    free: AtomicIsize,
    /// Worker threads alive (only the accept thread adds to it).
    count: AtomicUsize,
    started: AtomicUsize,
    /// `WORKER_IDLE` (shorter in tests).
    idle: Duration,
}

impl Pool {
    /// The accept thread has queued a connection: make sure a worker will take it.
    fn queued(self: &Arc<Self>) {
        if self.free.fetch_sub(1, Ordering::AcqRel) > 0 || self.count.load(Ordering::Acquire) >= WORKERS {
            return; // a waiting worker takes it / all are busy and it waits its turn
        }
        self.count.fetch_add(1, Ordering::AcqRel);
        let pool = self.clone();
        let name = format!("http worker {}", self.started.fetch_add(1, Ordering::Relaxed));
        if let Err(e) = std::thread::Builder::new().name(name).spawn(move || pool.work()) {
            // The connection waits for a running worker (or the next attempt to start one).
            self.count.fetch_sub(1, Ordering::AcqRel);
            crate::log_error!("HTTP server: cannot start a worker thread: {e}");
        }
    }

    fn work(&self) {
        use crossbeam_channel::RecvTimeoutError;
        loop {
            self.free.fetch_add(1, Ordering::AcqRel);
            let job = loop {
                match self.rx.recv_timeout(self.idle) {
                    Ok(job) => break Some(job),
                    Err(RecvTimeoutError::Disconnected) => break None,
                    Err(RecvTimeoutError::Timeout) => {
                        // Leave, unless a connection queued this very moment counts on this
                        // worker (then `free` was not above zero: take the offer back and wait on).
                        if self.free.fetch_sub(1, Ordering::AcqRel) > 0 {
                            break None;
                        }
                        self.free.fetch_add(1, Ordering::AcqRel);
                    }
                }
            };
            let Some((s, peer, slot)) = job else { break };
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_conn(&self.ctx, s, peer, slot, &self.stop)));
        }
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CacheEntry {
    key: String,
    generation: u64,
    /// Ids are only meaningful within one epoch (compaction renumbers them).
    epoch: u64,
    ids: Arc<Vec<u32>>,
    ms: f64,
    /// The search's errors (e.g. an invalid regex), returned again with every page.
    errors: Vec<String>,
    /// When a request last used it.
    used: Instant,
}

struct Cache {
    entries: Vec<CacheEntry>,
}

struct Ctx {
    shared: Arc<Shared>,
    cache: Mutex<Cache>,
    /// Failed sign-ins per client address: (count, time of the last one).
    fails: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    /// Latest search number per page ("tab"): a newer search from the same page cancels the
    /// older one still running (typing fires one per keystroke).
    tabs: Mutex<HashMap<String, u64>>,
    tab_seq: std::sync::atomic::AtomicU64,
    wake: Arc<Wake>,
}

impl Ctx {
    /// Drop cached results that no request has used for `CACHE_IDLE`: they used to stay for
    /// as long as the server ran (up to 24 MB of ids plus the newest result, 4 MB for a
    /// million rows), long after the page that asked was closed. Returns how long until the
    /// next one is due (None: nothing is cached); the accept thread sleeps that long at most.
    fn expire_cache(&self) -> Option<Duration> {
        self.expire_cache_after(CACHE_IDLE)
    }

    fn expire_cache_after(&self, idle: Duration) -> Option<Duration> {
        let mut c = self.cache.lock();
        c.entries.retain(|e| e.used.elapsed() < idle);
        c.entries.iter().map(|e| idle.saturating_sub(e.used.elapsed()) + Duration::from_millis(50)).min()
    }

    /// Seconds a client must still wait after too many failed sign-ins.
    fn locked_for(&self, ip: IpAddr) -> Option<u64> {
        let f = self.fails.lock();
        let &(n, last) = f.get(&ip)?;
        if n < 5 {
            return None;
        }
        let wait = Duration::from_secs((1u64 << (n - 5).min(9)).min(300));
        let left = wait.saturating_sub(last.elapsed());
        (!left.is_zero()).then(|| left.as_secs().max(1))
    }
    fn sign_in_failed(&self, ip: IpAddr) {
        let mut f = self.fails.lock();
        if f.len() > 10_000 {
            f.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(900));
        }
        let e = f.entry(ip).or_insert((0, Instant::now()));
        if e.1.elapsed() > Duration::from_secs(900) {
            e.0 = 0;
        }
        e.0 += 1;
        e.1 = Instant::now();
    }
    fn signed_in(&self, ip: IpAddr) {
        self.fails.lock().remove(&ip);
    }
}

/// Open connections per client address; the guard gives its slot back when dropped.
type ConnCounts = Arc<Mutex<HashMap<IpAddr, usize>>>;
struct ConnSlot(ConnCounts, IpAddr);
impl Drop for ConnSlot {
    fn drop(&mut self) {
        let mut m = self.0.lock();
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

impl Server {
    pub fn start(shared: Arc<Shared>) -> io::Result<Server> {
        let (bind, port) = {
            let c = shared.config.read();
            (c.http_bind.clone(), c.http_port)
        };
        let wake = Arc::new(Wake::new()?);
        let mut listeners = Vec::new();
        let mut addrs = Vec::new();
        for b in bind.split([',', ';']).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let addr = if b.contains(':') && !b.starts_with('[') && b.matches(':').count() > 1 {
                format!("[{b}]:{port}") // IPv6
            } else {
                format!("{b}:{port}")
            };
            let l = TcpListener::bind(&addr)?;
            l.set_nonblocking(true)?;
            wake.watch(&l)?;
            addrs.push(if b == "0.0.0.0" { format!("{}:{port}", local_host_name()) } else { addr.clone() });
            listeners.push(l);
        }
        if listeners.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no bind address"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(Ctx {
            shared,
            cache: Mutex::new(Cache { entries: Vec::new() }),
            fails: Mutex::new(HashMap::new()),
            tabs: Mutex::new(HashMap::new()),
            tab_seq: std::sync::atomic::AtomicU64::new(0),
            wake: wake.clone(),
        });
        let (tx, rx) = crossbeam_channel::bounded::<Job>(256);
        let pool = Arc::new(Pool { rx, ctx, stop: stop.clone(), free: AtomicIsize::new(0), count: AtomicUsize::new(0), started: AtomicUsize::new(0), idle: WORKER_IDLE });
        let mut acceptor = Acceptor { conns: Arc::new(Mutex::new(HashMap::new())), tx, pool, reject_tx: None, over: std::collections::VecDeque::new() };
        let accept = {
            let stop = stop.clone();
            let wake = wake.clone();
            Some(
                std::thread::Builder::new()
                    .name("http accept".into())
                    .spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            let mut idle = true;
                            let mut failed = false;
                            for l in &listeners {
                                match l.accept() {
                                    Ok((s, addr)) => {
                                        idle = false;
                                        if make_blocking(&s) {
                                            acceptor.connection(s, addr.ip());
                                        }
                                    }
                                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                                    Err(_) => failed = true,
                                }
                            }
                            acceptor.look_at_waiting();
                            if failed {
                                wake.pause(Duration::from_millis(50));
                            } else if idle {
                                // Every listener had nothing waiting: Windows sets the event
                                // for a connection that arrives after that look. Otherwise
                                // this thread only wakes to drop cached results nobody uses
                                // any more (a search that caches one nudges it), and every
                                // millisecond or so while a connection waits for a slot.
                                wake.wait(if acceptor.over.is_empty() { acceptor.pool.ctx.expire_cache() } else { Some(Duration::from_millis(1)) });
                            }
                        }
                    })
                    .expect("spawn http accept"),
            )
        };
        Ok(Server { stop, wake, accept, addrs })
    }

    /// Stop accepting (the port is released right away). Workers finish their current
    /// connection and exit on their own; they are not waited for, so this never blocks the UI.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.stop();
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

/// Start the thread that answers turned-away connections with "503 busy". It reads the
/// request first (closing a socket with unread data resets the connection, and the browser
/// would show an error instead of the 503). Bounded: beyond 64 waiting, they are simply closed.
fn busy_thread() -> Option<crossbeam_channel::Sender<TcpStream>> {
    let (reject_tx, reject_rx) = crossbeam_channel::bounded::<TcpStream>(64);
    std::thread::Builder::new()
        .name("http busy".into())
        .spawn(move || {
            const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nRetry-After: 2\r\nConnection: close\r\n\r\n";
            while let Ok(mut s) = reject_rx.recv() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(BUSY);
                let _ = s.shutdown(std::net::Shutdown::Write);
                let _ = s.read(&mut buf);
            }
        })
        .ok()
        .map(|_| reject_tx)
}

fn local_host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into()).to_lowercase()
}

/// This computer's names (NetBIOS, DNS host name, fully qualified DNS name), lower-case.
fn own_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsFullyQualified, ComputerNameDnsHostname, ComputerNameNetBIOS, GetComputerNameExW};
        let mut out = vec!["localhost".to_string(), local_host_name()];
        for kind in [ComputerNameNetBIOS, ComputerNameDnsHostname, ComputerNameDnsFullyQualified] {
            let mut buf = [0u16; 512];
            let mut n = buf.len() as u32;
            if unsafe { GetComputerNameExW(kind, buf.as_mut_ptr(), &mut n) } != 0 && n > 0 {
                out.push(String::from_utf16_lossy(&buf[..n as usize]).to_lowercase());
            }
        }
        out.sort();
        out.dedup();
        out
    })
}

/// May a request with this Host header be answered? A page from another site can make the
/// browser send requests here, and with "DNS rebinding" (its own name, re-pointed at this
/// computer's address) even read the answers. Such requests carry that site's name in Host,
/// so only addresses, this computer's names and configured names are accepted.
fn host_allowed(host: &str, extra: &str) -> bool {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok());
    } else {
        match host.rsplit_once(':') {
            Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => host,
        }
    };
    let name = name.trim_end_matches('.').to_lowercase();
    if name.parse::<std::net::Ipv4Addr>().is_ok() || own_names().contains(&name) {
        return true;
    }
    extra.split([',', ';', ' ']).map(|s| s.trim().trim_end_matches('.').to_lowercase()).any(|e| e == "*" || (!e.is_empty() && e == name))
}

// ------------------------------------------------------------------ request handling

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    keep_alive: bool,
    /// HTTP/1.1, which can take a body in chunks.
    http11: bool,
    peer: Option<IpAddr>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn q(&self, names: &[&str]) -> Option<&str> {
        for n in names {
            if let Some((_, v)) = self.query.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)) {
                return Some(v.as_str());
            }
        }
        None
    }
    fn qb(&self, names: &[&str]) -> bool {
        matches!(self.q(names), Some("1") | Some("true") | Some("yes") | Some("on"))
    }
}

/// Read one request's headers. Ok(None) = the client closed the connection or stayed silent
/// for `idle` before sending anything (a quiet end, not an error). Once the first byte has
/// arrived, all headers must arrive within `HEADER_DEADLINE`: a per-read timeout alone lets a
/// client hold a worker for days by sending a byte now and then.
fn read_request(r: &mut BufReader<TcpStream>, idle: Duration) -> io::Result<Option<Request>> {
    let mut head = Vec::with_capacity(1024);
    let mut deadline = Instant::now() + idle;
    let mut started = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return if started { Err(io::Error::new(io::ErrorKind::TimedOut, "request headers too slow")) } else { Ok(None) };
        }
        r.get_ref().set_read_timeout(Some(deadline - now))?;
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if !started && matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return if started { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed mid-request")) } else { Ok(None) };
        }
        if !started {
            started = true;
            deadline = Instant::now() + HEADER_DEADLINE;
        }
        let mut used = buf.len();
        let mut done = false;
        for (i, &b) in buf.iter().enumerate() {
            head.push(b);
            if head == b"\r\n" || head == b"\n" {
                head.clear(); // tolerate leading blank lines
            } else if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
                used = i + 1;
                done = true;
                break;
            } else if head.len() > MAX_HEADER {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "header too large"));
            }
        }
        r.consume(used);
        if done {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let version = parts.next().unwrap_or("HTTP/1.0").to_string();
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let (p, qs) = target.split_once('?').unwrap_or((&target, ""));
    let path = percent_decode(p, false);
    let query = qs
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (percent_decode(k, true), percent_decode(v, true))
        })
        .collect();
    let conn = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("connection")).map(|(_, v)| v.to_ascii_lowercase());
    let keep_alive = match conn.as_deref() {
        Some(c) if c.contains("close") => false,
        Some(c) if c.contains("keep-alive") => true,
        _ => version == "HTTP/1.1",
    };
    Ok(Some(Request { method, path, query, headers, keep_alive, http11: version == "HTTP/1.1", peer: None, body: Vec::new() }))
}

/// Read the body a request announces (it must come within `HEADER_DEADLINE`, as the headers
/// must). Err: the status to answer with before closing the connection.
fn read_body(r: &mut BufReader<TcpStream>, req: &mut Request) -> Result<(), &'static str> {
    if req.header("transfer-encoding").is_some() {
        return Err("411 Length Required");
    }
    let len: usize = match req.header("content-length") {
        None => return Ok(()),
        Some(v) => v.trim().parse().map_err(|_| "400 Bad Request")?,
    };
    if len > MAX_BODY {
        return Err("413 Payload Too Large");
    }
    let mut body = vec![0u8; len];
    let deadline = Instant::now() + HEADER_DEADLINE;
    let mut got = 0;
    while got < len {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || r.get_ref().set_read_timeout(Some(left)).is_err() {
            return Err("408 Request Timeout");
        }
        match r.read(&mut body[got..]) {
            Ok(0) | Err(_) => return Err("408 Request Timeout"),
            Ok(n) => got += n,
        }
    }
    req.body = body;
    Ok(())
}

pub fn percent_decode(s: &str, plus_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = |c: u8| (c as char).to_digit(16);
                match (h(b[i + 1]), h(b[i + 2])) {
                    (Some(x), Some(y)) => {
                        out.push((x * 16 + y) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            b'+' if plus_space => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len() * 3 / 2);
    percent_encode_into(&mut out, s, keep_slash, false);
    out
}

/// Appends `s` percent-encoded (no allocation per character: JSON results encode millions).
/// `slash_for_backslash` writes '\' as '/' (a file system path turned into a URL path).
fn percent_encode_into(out: &mut String, s: &str, keep_slash: bool, slash_for_backslash: bool) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let b = s.as_bytes();
    let mut start = 0; // start of the current run of bytes copied as they are (all ASCII)
    for (i, &c) in b.iter().enumerate() {
        let keep = c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~' | b':') || (keep_slash && c == b'/');
        if keep {
            continue;
        }
        out.push_str(std::str::from_utf8(&b[start..i]).unwrap_or_default());
        start = i + 1;
        if slash_for_backslash && c == b'\\' {
            out.push('/');
        } else {
            out.push('%');
            out.push(HEX[(c >> 4) as usize] as char);
            out.push(HEX[(c & 15) as usize] as char);
        }
    }
    out.push_str(std::str::from_utf8(&b[start..]).unwrap_or_default());
}

/// Full file system path -> URL path ("C:\a b\c" -> "/C:/a%20b/c", "\\srv\s\x" -> "/UNC/srv/s/x"),
/// appended to `out`.
fn path_to_url_into(out: &mut String, p: &str) {
    let (prefix, rest) = match p.strip_prefix(r"\\") {
        Some(r) => ("/UNC/", r),
        None => ("/", p),
    };
    out.push_str(prefix);
    percent_encode_into(out, rest, true, true);
}

/// URL path (percent-decoded) -> file system path. Besides this server's own addresses
/// ("/C:/a/b", "/UNC/srv/share/x") it reads the ones Everything's HTTP server writes, so links
/// made for that server go on working here: there the ':' of a drive is %3A ("/C%3A/a/b"),
/// the "\\" of a share is %5C%5C ("/%5C%5Csrv/share/x") and a '/' at the start is %2F. As in
/// that server, after the address's own first '/' every '/' and '\' separates names, however
/// it was written. Separators at the start begin a share's path, unless a drive follows.
fn url_to_path(u: &str) -> String {
    let p = u.strip_prefix('/').unwrap_or(u).replace('/', "\\");
    let rest = p.trim_start_matches('\\');
    let lead = p.len() - rest.len();
    if lead < 2 {
        if let Some(r) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{r}");
        }
    }
    let drive = matches!(rest.as_bytes(), [d, b':', ..] if d.is_ascii_alphabetic());
    if lead > 0 && !drive && !rest.is_empty() {
        return format!(r"\\{rest}");
    }
    rest.to_string()
}

fn base64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

/// Pages are revalidated on every load but stay eligible for the browser's back/forward
/// cache, so "Back" returns to the previous view instantly with its scroll position.
const PAGE_CACHE: &str = "Cache-Control: no-cache\r\n";

fn respond(s: &mut TcpStream, status: &str, ctype: &str, body: &[u8], keep: bool, extra: &str, head_only: bool) -> io::Result<()> {
    respond_pieces(s, status, ctype, &[body], keep, extra, head_only)
}

/// Refuse a file or folder path: with a small page when a browser asked for a page (a link
/// to something deleted since, or that may not be sent), as plain text for scripts.
fn refuse(s: &mut TcpStream, req: &Request, status: &str, why: &str) -> io::Result<()> {
    let head = req.method == "HEAD";
    if !req.header("accept").is_some_and(|a| a.contains("text/html")) {
        return respond(s, status, "text/plain; charset=utf-8", why.as_bytes(), req.keep_alive, "", head);
    }
    let (title, text) = if status.starts_with("404") {
        ("Not found", "This file or folder is not in the index. It may have been moved, renamed or deleted.".to_string())
    } else {
        // (the reasons are worded to follow a status line: no capital, no full stop)
        let mut c = why.chars();
        let mut text: String = c.next().map(|first| first.to_uppercase().chain(c).collect()).unwrap_or_default();
        if !text.ends_with(['.', '!', '?']) {
            text.push('.');
        }
        ("Can't be sent", text)
    };
    let page = REFUSAL_PAGE.replace("{{STATUS}}", title).replace("{{WHY}}", &home::html_escape(&text));
    respond(s, status, "text/html; charset=utf-8", page.as_bytes(), req.keep_alive, "", head)
}

/// The page of [`refuse`], in the colours of the built-in page.
const REFUSAL_PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark"><title>{{STATUS}}</title><link rel="icon" href="/favicon.ico">
<style>
html{height:100%;font:15px/1.5 "Segoe UI Variable Text","Segoe UI",system-ui,-apple-system,sans-serif;background:#f4f5f8;color:#1b2030}
body{margin:0;min-height:100%;display:flex;align-items:center;justify-content:center}
main{max-width:460px;margin:24px;padding:28px 32px;background:#fff;border:1px solid #e3e6ed;border-radius:14px;text-align:center}
h1{margin:0 0 6px;font-size:19px;font-weight:600}
p{margin:0 0 20px;color:#5f6779;overflow-wrap:anywhere}
a,button{display:inline-block;margin:0 4px;padding:8px 16px;border-radius:8px;border:1px solid #d5d9e2;background:none;color:inherit;font:inherit;text-decoration:none;cursor:pointer}
a{background:#2563eb;border-color:#2563eb;color:#fff}
@media (prefers-color-scheme:dark){html{background:#101216;color:#e7e9ef}main{background:#181b21;border-color:#262a33}p{color:#959dac}a,button{border-color:#353a46}a{background:#3b74f0;border-color:#3b74f0}}
</style></head>
<body><main><h1>{{STATUS}}</h1><p>{{WHY}}</p><button onclick="history.back()">Go back</button><a href="/">Search</a></main></body></html>
"##;

/// [`respond`] with a body that comes in pieces (sent in order).
fn respond_pieces(s: &mut TcpStream, status: &str, ctype: &str, body: &[&[u8]], keep: bool, extra: &str, head_only: bool) -> io::Result<()> {
    let len: usize = body.iter().map(|b| b.len()).sum();
    let cache = if extra.contains("Cache-Control:") { "" } else { "Cache-Control: no-store\r\n" };
    let h = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {len}\r\nConnection: {}\r\n{cache}X-Content-Type-Options: nosniff\r\n{extra}\r\n",
        if keep { "keep-alive" } else { "close" }
    );
    // The header and a small body go out in one write: two writes are two system calls and,
    // without Nagle's algorithm, two packets for every status poll and result page.
    if !head_only && len <= 64 * 1024 {
        let mut out = h.into_bytes();
        for b in body {
            out.extend_from_slice(b);
        }
        return s.write_all(&out);
    }
    s.write_all(h.as_bytes())?;
    if head_only {
        return Ok(());
    }
    write_pieces(s, body, WRITE_LIMIT)
}

/// Write `body` piece by piece. `limit` is for all of it, as it was while a body was one
/// write: with the limit applying to each piece, a client reading very slowly could hold a
/// worker for the limit times the number of pieces.
fn write_pieces(s: &mut TcpStream, body: &[&[u8]], limit: Duration) -> io::Result<()> {
    if let [one] = body {
        return s.write_all(one);
    }
    let deadline = Instant::now() + limit;
    let mut r = Ok(());
    for b in body {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            r = Err(io::Error::new(io::ErrorKind::TimedOut, "the response was not taken in time"));
            break;
        }
        r = s.set_write_timeout(Some(left)).and_then(|_| s.write_all(b));
        if r.is_err() {
            break;
        }
    }
    let _ = s.set_write_timeout(Some(WRITE_LIMIT));
    r
}

/// Answer with what [`json_search`] returned.
fn respond_json(s: &mut TcpStream, body: &[String], keep: bool, head_only: bool) -> io::Result<()> {
    let pieces: Vec<&[u8]> = body.iter().map(|p| p.as_bytes()).collect();
    respond_pieces(s, "200 OK", "application/json; charset=utf-8", &pieces, keep, "", head_only)
}

fn handle_conn(ctx: &Ctx, stream: TcpStream, peer: IpAddr, slot: ConnSlot, stop: &AtomicBool) {
    let _ = stream.set_write_timeout(Some(WRITE_LIMIT));
    let _ = stream.set_nodelay(true);
    let Ok(mut w) = stream.try_clone() else { return };
    let mut r = BufReader::with_capacity(8192, stream);
    // Declared last, so given back first when this returns: before the sockets are closed
    // (tens of microseconds in which the client, done with this connection, may already be
    // back with its next one).
    let _slot = slot;
    const MAX_REQUESTS: usize = 1000;
    for n in 0..MAX_REQUESTS {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let req = match read_request(&mut r, if n == 0 { FIRST_IDLE } else { KEEP_ALIVE_IDLE }) {
            // The last request on this connection is answered with "Connection: close".
            Ok(Some(mut req)) => {
                if n + 1 == MAX_REQUESTS || stop.load(Ordering::Relaxed) {
                    req.keep_alive = false;
                }
                req.peer = Some(peer);
                if let Err(status) = read_body(&mut r, &mut req) {
                    let _ = respond(&mut w, status, "text/plain", status.as_bytes(), false, "", false);
                    return;
                }
                req
            }
            Ok(None) => return,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let _ = respond(&mut w, "400 Bad Request", "text/plain", b"bad request", false, "", false);
                return;
            }
            Err(_) => return,
        };
        let keep = req.keep_alive;
        match route(ctx, &req, &mut w) {
            Ok(true) if keep => continue,
            _ => return,
        }
    }
}

/// Returns Ok(true) if the connection may be kept alive.
fn route(ctx: &Ctx, req: &Request, w: &mut TcpStream) -> io::Result<bool> {
    let head = req.method == "HEAD";
    // MCP requests are POSTs; everything else is read with GET.
    let mcp = req.path == "/mcp";
    if (mcp && req.method != "POST") || (!mcp && req.method != "GET" && !head) {
        let allow = if mcp { "Allow: POST\r\n" } else { "Allow: GET, HEAD\r\n" };
        respond(w, "405 Method Not Allowed", "text/plain", b"method not allowed", false, allow, false)?;
        return Ok(false);
    }
    let (user, pass, allow_dl, page_size, hosts, port, zip_max) = {
        let c = ctx.shared.config.read();
        (c.http_username.clone(), c.http_password.clone(), c.http_allow_download, c.http_page_size, c.http_hosts.clone(), c.http_port, c.http_zip_max_gb as u64 * (1 << 30))
    };
    if let Some(h) = req.header("host") {
        if !host_allowed(h, &hosts) {
            let msg = format!(
                "This server doesn't answer to the name \"{}\". If that is a real name for this computer, add it to hosts= in the [http] section of Anything.ini.",
                h.chars().take(200).collect::<String>()
            );
            respond(w, "421 Misdirected Request", "text/plain; charset=utf-8", msg.as_bytes(), false, "", head)?;
            return Ok(false);
        }
    }
    if !user.is_empty() || !pass.is_empty() {
        if let Some(wait) = req.peer.and_then(|ip| ctx.locked_for(ip)) {
            let msg = format!("Too many failed sign-ins. Try again in {wait} s.");
            respond(w, "429 Too Many Requests", "text/plain; charset=utf-8", msg.as_bytes(), false, &format!("Retry-After: {wait}\r\n"), head)?;
            return Ok(false);
        }
        let given = req.header("authorization");
        let ok = given
            .and_then(|a| a.strip_prefix("Basic ").or_else(|| a.strip_prefix("basic ")))
            .map(|b| base64_decode(b.trim()))
            .map(|d| {
                let s = String::from_utf8_lossy(&d).into_owned();
                let (u, p) = s.split_once(':').unwrap_or((&s, ""));
                constant_eq(u.as_bytes(), user.as_bytes()) & constant_eq(p.as_bytes(), pass.as_bytes())
            })
            .unwrap_or(false);
        if let Some(ip) = req.peer {
            if ok {
                ctx.signed_in(ip);
            } else if given.is_some() {
                // Only wrong credentials count (browsers first ask without any).
                ctx.sign_in_failed(ip);
            }
        }
        if !ok {
            respond(w, "401 Unauthorized", "text/plain", b"authentication required", req.keep_alive, "WWW-Authenticate: Basic realm=\"Anything\", charset=\"UTF-8\"\r\n", head)?;
            return Ok(req.keep_alive);
        }
    }
    let keep = req.keep_alive;
    // The JSON API first: it needs nothing from the home folder, and finding that folder
    // means asking the file system (every status poll and search used to pay for that).
    match req.path.as_str() {
        "/api/status" => {
            let db = ctx.shared.read_db();
            let body = format!(
                "{{\"entries\":{},\"generation\":{},\"status\":{},\"allow_download\":{},\"date_created\":{},\"date_accessed\":{},\"version\":\"{}\"}}",
                db.live(),
                db.generation,
                json_str(&ctx.shared.status_text()),
                allow_dl,
                db.has_ctime,
                db.has_atime,
                env!("CARGO_PKG_VERSION")
            );
            drop(db);
            respond(w, "200 OK", "application/json; charset=utf-8", body.as_bytes(), keep, "", head)?;
            return Ok(keep);
        }
        "/api/search" => {
            respond_json(w, &json_search(ctx, req, page_size), keep, head)?;
            return Ok(keep);
        }
        "/" if req.qb(&["j", "json"]) => {
            respond_json(w, &json_search(ctx, req, page_size), keep, head)?;
            return Ok(keep);
        }
        "/agent" | "/agent/" | "/llms.txt" | "/agent/search" | "/agent/read" | "/agent/file" | "/agent/health" | "/mcp" => {
            // This server as agents reach it, for the URLs in what they are told.
            let base = format!("http://{}", req.header("host").map(str::to_string).unwrap_or_else(|| format!("{}:{port}", local_host_name())));
            let env = agent::Env { allow_dl, auth: !user.is_empty() || !pass.is_empty(), base, hosts, zip_max };
            return agent::route(ctx, req, w, &env);
        }
        _ => {}
    }
    let (home, pf) = {
        // The settings are copied before the folder is looked up: it may be on a slow share,
        // and the settings lock must not be held while waiting for it.
        let (dir, default_page, title, pf) = {
            let c = ctx.shared.config.read();
            (c.http_home.clone(), c.http_default_page.clone(), c.http_title.clone(), PageFlags { allow_dl, zip_max, dc: c.index_date_created, da: c.index_date_accessed })
        };
        (Home::new(&dir, &default_page, &title, &ctx.shared.data_dir), pf)
    };
    if req.path == "/" {
        // A custom default page from the home folder replaces the built-in page.
        if let Some(p) = home.default_page_file() {
            return send_home_file(w, req, &p, &home, pf, head);
        }
        let page = page_html(&home, home::BUILTIN_PAGE, &FolderInfo::default(), pf);
        respond(w, "200 OK", "text/html; charset=utf-8", page.as_bytes(), keep, PAGE_CACHE, head)?;
        return Ok(keep);
    }
    // Files in the home folder override everything below (main.css, favicon.ico, logos, …).
    if let Some(p) = home.file(&req.path) {
        return send_home_file(w, req, &p, &home, pf, head);
    }
    match req.path.as_str() {
        "/favicon.ico" | "/favicon.svg" => {
            respond(w, "200 OK", "image/svg+xml", FAVICON.as_bytes(), keep, "Cache-Control: max-age=86400\r\n", head)?;
            return Ok(keep);
        }
        // Hooks the built-in page always references; empty unless the home folder provides them.
        "/main.css" => {
            respond(w, "200 OK", "text/css; charset=utf-8", b"", keep, PAGE_CACHE, head)?;
            return Ok(keep);
        }
        "/main.js" => {
            respond(w, "200 OK", "text/javascript; charset=utf-8", b"", keep, PAGE_CACHE, head)?;
            return Ok(keep);
        }
        _ => {}
    }
    // A file or folder path.
    let fs_path = url_to_path(&req.path);
    let fs_path = fs_path.trim_end_matches('\\').to_string();
    let (id, is_dir, full, reparse, folder) = {
        let db = ctx.shared.read_db();
        match db.resolve_path_exact(&fs_path) {
            Some(id) => {
                let full = db.path(id);
                let folder = if db.is_dir(id) { FolderInfo::of(&db, id, &full) } else { FolderInfo::default() };
                (Some(id), db.is_dir(id), full, db.flags(id) & crate::db::f::REPARSE != 0, folder)
            }
            None => (None, false, String::new(), false, FolderInfo::default()),
        }
    };
    match id {
        None => {
            refuse(w, req, "404 Not Found", "not found in index")?;
            Ok(keep)
        }
        Some(_) if is_dir && req.qb(&["zip"]) => {
            // The whole folder as one .zip (/C:/Users/me/?zip=1).
            let plan = zip::prepare(&ctx.shared.read_db(), &full, allow_dl, zip_max);
            match plan {
                Ok(plan) => zip::send(w, req, &plan, zip_max),
                Err((status, why)) => {
                    refuse(w, req, status, &why)?;
                    Ok(keep)
                }
            }
        }
        Some(_) if is_dir => {
            // Every folder is its own page (/C:/Users/), so the browser's Back button works.
            let page = page_html(&home, home::BUILTIN_PAGE, &folder, pf);
            respond(w, "200 OK", "text/html; charset=utf-8", page.as_bytes(), keep, PAGE_CACHE, head)?;
            Ok(keep)
        }
        Some(_) => {
            if let Some(why) = file_refusal(allow_dl, reparse, &full) {
                refuse(w, req, "403 Forbidden", why)?;
                return Ok(keep);
            }
            send_file(w, req, &full, head, false, false)
        }
    }
}

/// Why the indexed file `full` may not be sent, if it may not. `reparse`: it is a link.
fn file_refusal(allow_dl: bool, reparse: bool, full: &str) -> Option<&'static str> {
    if !allow_dl {
        return Some("file download is disabled");
    }
    if reparse {
        // A symbolic link could point anywhere, including outside the index.
        return Some("links are not served");
    }
    // A ':' after the drive would name an alternate data stream of another file (such names
    // exist on disks written by other systems); '/' is a separator to Windows.
    let after_root = full.strip_prefix(r"\\").unwrap_or_else(|| full.get(2..).unwrap_or(""));
    if after_root.contains([':', '/']) {
        return Some("this name can't be opened on Windows");
    }
    None
}

/// Open an indexed file to send it. A folder on the way may have been replaced by a link since
/// it was indexed, leading outside the indexed folders: the file actually opened must be the
/// one asked for (`trusted`: one of the site's own files, which may be anywhere).
fn open_served(path: &str, trusted: bool) -> Result<std::fs::File, String> {
    let lp = crate::util::from_wide(&crate::util::long_path_w(path));
    let f = std::fs::File::open(&lp).map_err(|e| format!("cannot open file: {e}"))?;
    if !trusted && !opened_as_named(&f, path) {
        return Err("the path leads elsewhere (a link was created after indexing)".into());
    }
    Ok(f)
}

/// Serve a file from the home folder. HTML pages there get their placeholders filled in.
fn send_home_file(w: &mut TcpStream, req: &Request, path: &std::path::Path, home: &Home, pf: PageFlags, head: bool) -> io::Result<bool> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.ends_with(".html") || name.ends_with(".htm") {
        let template = match std::fs::metadata(path) {
            Ok(m) if m.len() <= 4 << 20 => std::fs::read_to_string(path).unwrap_or_default(),
            _ => String::new(),
        };
        let page = page_html(home, &template, &FolderInfo::default(), pf);
        respond(w, "200 OK", "text/html; charset=utf-8", page.as_bytes(), req.keep_alive, PAGE_CACHE, head)?;
        return Ok(req.keep_alive);
    }
    send_file(w, req, &path.display().to_string(), head, true, false)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The folder a page shows, its parent page ("" = the search page) and the root of its
/// indexed volume/folder (breadcrumbs only link to folders that are in the index).
#[derive(Default)]
struct FolderInfo {
    path: String,
    parent: String,
    root: String,
    /// The size of everything in it.
    size: u64,
}

impl FolderInfo {
    fn of(db: &Db, id: u32, full: &str) -> FolderInfo {
        let mut parent = String::new();
        let mut root = full.to_string();
        if db.flags(id) & crate::db::f::ROOT == 0 {
            db.parent_path_into(id, &mut parent);
            let mut cur = id;
            let mut guard = 0;
            while db.flags(cur) & crate::db::f::ROOT == 0 && db.parent(cur) != crate::db::NONE && guard < 16384 {
                cur = db.parent(cur);
                guard += 1;
            }
            root = db.name(cur).to_string();
        }
        FolderInfo { path: full.to_string(), parent, root, size: db.size(id) }
    }
}

/// What a page may show: downloads allowed (and folders as .zip up to `zip_max` bytes), date
/// created / date accessed indexed.
#[derive(Clone, Copy)]
struct PageFlags {
    allow_dl: bool,
    zip_max: u64,
    dc: bool,
    da: bool,
}

fn page_html(home: &Home, template: &str, folder: &FolderInfo, pf: PageFlags) -> String {
    let host = local_host_name();
    // Escape '<' so a file or folder name containing "</script>" can't end the script element.
    let js = |s: &str| json_str(s).replace('<', "\\u003c");
    let init = format!(
        "<script>window.ANY_INIT={{folder:{},parent:{},root:{},folderSize:{},allowDownload:{},zipLimit:{},dateCreated:{},dateAccessed:{},host:{},title:{}}};</script>",
        js(&folder.path),
        js(&folder.parent),
        js(&folder.root),
        folder.size,
        pf.allow_dl,
        if pf.allow_dl { pf.zip_max } else { 0 },
        pf.dc,
        pf.da,
        js(&host),
        js(&home.title)
    );
    home.render(template, &init, &host)
}

/// Send a file: shown by the browser when it can display it, otherwise downloaded (always
/// downloaded with `download`). `trusted` = one of the site's own files (home folder).
fn send_file(w: &mut TcpStream, req: &Request, path: &str, head: bool, trusted: bool, download: bool) -> io::Result<bool> {
    let keep = req.keep_alive;
    let mut f = match open_served(path, trusted) {
        Ok(f) => f,
        Err(msg) => {
            refuse(w, req, "403 Forbidden", &msg)?;
            return Ok(keep);
        }
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let name = path.rsplit(['\\', '/']).next().unwrap_or("file");
    // Peek at the start of the file so unknown types that are really text get displayed.
    let mut sample = vec![0u8; 8192];
    let mut got = 0;
    while got < sample.len() {
        match f.read(&mut sample[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => break,
        }
    }
    sample.truncate(got);
    let kind = files::classify(name, &sample, len, trusted);
    let mut disp = format!("Content-Disposition: {}; filename*=UTF-8''{}\r\n", if kind.inline && !download { "inline" } else { "attachment" }, percent_encode(name, false));
    if kind.sandbox {
        disp.push_str("Content-Security-Policy: sandbox\r\n");
    }
    if trusted {
        disp.push_str(PAGE_CACHE);
    }
    let ctype = kind.ctype;
    let mut start = 0u64;
    let mut end = len.saturating_sub(1);
    let mut status = "200 OK";
    if let Some(r) = req.header("range").and_then(|r| r.strip_prefix("bytes=")) {
        if let Some((a, b)) = r.split(',').next().unwrap_or("").split_once('-') {
            let (a, b) = (a.trim(), b.trim());
            let ok = if a.is_empty() {
                b.parse::<u64>().ok().map(|n| (len.saturating_sub(n), len.saturating_sub(1)))
            } else {
                a.parse::<u64>().ok().map(|s| (s, b.parse::<u64>().unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1))))
            };
            match ok {
                Some((s, e)) if s <= e && s < len => {
                    start = s;
                    end = e;
                    status = "206 Partial Content";
                }
                _ => {
                    let extra = format!("Content-Range: bytes */{len}\r\n");
                    respond(w, "416 Range Not Satisfiable", "text/plain", b"", keep, &extra, head)?;
                    return Ok(keep);
                }
            }
        }
    }
    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut h = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\n{disp}X-Content-Type-Options: nosniff\r\nConnection: {}\r\n",
        if keep { "keep-alive" } else { "close" }
    );
    if status.starts_with("206") {
        h.push_str(&format!("Content-Range: bytes {start}-{end}/{len}\r\n"));
    }
    h.push_str("\r\n");
    w.write_all(h.as_bytes())?;
    if head || count == 0 {
        return Ok(keep);
    }
    use std::io::Seek;
    f.seek(io::SeekFrom::Start(start))?;
    let mut left = count;
    let mut buf = vec![0u8; 256 * 1024];
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Ok(false);
        }
        w.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(keep)
}

/// Is `f` (opened from `path`) really the file at that path? Checked for paths on local
/// drives, where a junction or symbolic link would show as a different final path. (Network
/// paths are resolved by the server; subst drives map to another path by design.)
fn opened_as_named(f: &std::fs::File, path: &str) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetFinalPathNameByHandleW, QueryDosDeviceW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS};
    use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
    let b = path.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return true;
    }
    let drive = &path[..2];
    let t = unsafe { GetDriveTypeW(crate::util::wide(&format!("{drive}\\")).as_ptr()) };
    if t != DRIVE_FIXED && t != DRIVE_REMOVABLE {
        return true;
    }
    let mut dev = [0u16; 512];
    let n = unsafe { QueryDosDeviceW(crate::util::wide(drive).as_ptr(), dev.as_mut_ptr(), dev.len() as u32) };
    if n > 0 && String::from_utf16_lossy(&dev[..4.min(n as usize)]) == "\\??\\" {
        return true; // a subst drive
    }
    let mut buf = vec![0u16; 1024];
    let mut len = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS) };
    if len as usize >= buf.len() {
        buf.resize(len as usize + 1, 0);
        len = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS) };
    }
    if len == 0 || len as usize >= buf.len() {
        return true; // can't tell (e.g. a volume without a drive letter): don't block
    }
    let fin = String::from_utf16_lossy(&buf[..len as usize]);
    let fin = fin.strip_prefix(r"\\?\").unwrap_or(&fin);
    if eq_fold(fin.as_bytes(), path.as_bytes()) {
        return true;
    }
    // The path may name a folder by its short name (C:\Users\RUNNER~1\AppData\Local\Temp is the
    // temporary folder on some machines), while the final path has the long names.
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let short = crate::util::long_path_w(path);
    let mut long = vec![0u16; 1024];
    let mut n = unsafe { GetLongPathNameW(short.as_ptr(), long.as_mut_ptr(), long.len() as u32) };
    if n as usize >= long.len() {
        long.resize(n as usize + 1, 0);
        n = unsafe { GetLongPathNameW(short.as_ptr(), long.as_mut_ptr(), long.len() as u32) };
    }
    if n == 0 || n as usize >= long.len() {
        return false;
    }
    let long = String::from_utf16_lossy(&long[..n as usize]);
    eq_fold(fin.as_bytes(), long.strip_prefix(r"\\?\").unwrap_or(&long).as_bytes())
}

// ------------------------------------------------------------------ JSON

pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    json_str_into(&mut o, s);
    o
}

/// Appends `s` as a JSON string, copying the runs that need no escaping in one go.
fn json_str_into(o: &mut String, s: &str) {
    o.push('"');
    let mut start = 0;
    for (i, &c) in s.as_bytes().iter().enumerate() {
        let esc = match c {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0..=0x1F => "",
            _ => continue,
        };
        // Only ASCII bytes are escaped, so `i` is always a character boundary.
        o.push_str(&s[start..i]);
        if esc.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(o, "\\u{c:04x}");
        } else {
            o.push_str(esc);
        }
        start = i + 1;
    }
    o.push_str(&s[start..]);
    o.push('"');
}

/// The JSON answer to a search request, as the pieces to send in order (one, except for a
/// big page: see [`write_rows_parallel`]).
fn json_search(ctx: &Ctx, req: &Request, page_size: u32) -> Vec<String> {
    let q = req.q(&["s", "search", "q"]).unwrap_or("").to_string();
    let offset: usize = req.q(&["o", "offset"]).and_then(|v| v.parse().ok()).unwrap_or(0);
    let count: usize = req.q(&["c", "count"]).and_then(|v| v.parse().ok()).unwrap_or(page_size as usize).min(MAX_COUNT);
    let opts = Options {
        case: req.qb(&["i", "case"]),
        whole_word: req.qb(&["w", "wholeword", "ww"]),
        path: req.qb(&["p", "path"]),
        regex: req.qb(&["r", "regex"]),
        // Remote users must not be able to make this machine read every file.
        allow_content: false,
        // A folder page: only that folder's entries, or with `subfolders` (a search on that
        // page) all that is below it.
        within: req.q(&["folder"]).filter(|f| !f.is_empty()).map(|f| f.to_string()),
        deep: req.qb(&["subfolders"]),
        filter: req.q(&["filter"]).and_then(type_filter).map(str::to_string),
    };
    // `gen` = the result generation of the first page: later pages come from that same
    // result (if still cached), so scrolling doesn't skip or repeat rows when the index
    // changes meanwhile.
    let want_gen: Option<u64> = req.q(&["gen"]).and_then(|v| v.parse().ok());
    let tab = req.q(&["tab"]).filter(|t| !t.is_empty()).map(|t| t.chars().take(40).collect::<String>());
    let my_seq = ctx.tab_seq.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(t) = &tab {
        let mut tabs = ctx.tabs.lock();
        if tabs.len() > 1000 {
            tabs.clear();
        }
        tabs.insert(t.clone(), my_seq);
    }
    let spec = SearchSpec {
        q,
        opts,
        sort: SortKey::parse(req.q(&["sort"]).unwrap_or("name")),
        asc: !matches!(req.q(&["a", "ascending"]), Some("0") | Some("false")),
        folders_first: req.qb(&["folders_first", "ff"]),
    };
    let db = ctx.shared.read_db();
    let deadline = Instant::now() + SEARCH_LIMIT;
    let cancel = || Instant::now() > deadline || tab.as_ref().is_some_and(|t| ctx.tabs.lock().get(t).is_some_and(|&s| s != my_seq));
    let (ids, ms, gen, errors) = cached_search(ctx, &db, &spec, want_gen, &cancel, deadline);
    let page = ids.get(offset..).unwrap_or(&[]);
    let page = &page[..count.min(page.len())];
    let errs: Vec<String> = errors.iter().map(|e| json_str(e)).collect();
    let head = format!("{{\n\"totalResults\":{},\n\"searchMs\":{:.2},\n\"generation\":{gen},\n\"errors\":[{}],\n\"results\":[\n", ids.len(), ms, errs.join(","));
    const TAIL: &str = "\n]\n}\n";
    if page.len() >= PARALLEL_ROWS {
        return write_rows_parallel(&db, page, head, TAIL);
    }
    // A row is some 400-500 bytes (two paths and the fixed parts).
    let mut out = String::with_capacity(head.len() + page.len() * 480 + TAIL.len());
    out.push_str(&head);
    write_rows(&db, page, &mut out);
    out.push_str(TAIL);
    vec![out]
}

/// The search that a `filter=` name stands for: the page's file-type buttons. It is applied
/// apart from the search text, so it also works with Regex on.
fn type_filter(name: &str) -> Option<&'static str> {
    Some(match name {
        "folder" => "folder:",
        "file" => "file:",
        "pic" => "pic:",
        "video" => "video:",
        "audio" => "audio:",
        "doc" => "doc:",
        "zip" => "zip:",
        "exe" => "exe:",
        _ => return None,
    })
}

/// What to search for, and the result's order.
struct SearchSpec {
    q: String,
    opts: Options,
    sort: SortKey,
    asc: bool,
    folders_first: bool,
}

/// Run a search, or take its result from the cache (scrolling through a result asks for it
/// page by page). `want_gen` = the result generation of the first page: later pages come from
/// that same result (if still cached), so they don't skip or repeat rows when the index
/// changes meanwhile. Returns (ids, search ms, generation, errors).
fn cached_search(ctx: &Ctx, db: &Db, spec: &SearchSpec, want_gen: Option<u64>, cancel: &(dyn Fn() -> bool + Sync), deadline: Instant) -> (Arc<Vec<u32>>, f64, u64, Vec<String>) {
    let SearchSpec { q, opts, sort, asc, folders_first } = spec;
    let (sort, asc, folders_first) = (*sort, *asc, *folders_first);
    let key = format!(
        "{q}\u{1}{}{}{}{}{}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
        opts.case as u8,
        opts.whole_word as u8,
        opts.path as u8,
        opts.regex as u8,
        folders_first as u8,
        opts.deep as u8,
        sort.as_str(),
        asc as u8,
        opts.filter.as_deref().unwrap_or(""),
        opts.within.as_deref().unwrap_or("")
    );
    let cached = {
        let mut c = ctx.cache.lock();
        // If the first page's result is gone (evicted, or ids renumbered), a later page takes
        // the current one, which the page then continues with (it adopts the returned
        // generation), instead of searching again for every page.
        let gens = [want_gen.unwrap_or(db.generation), db.generation];
        match gens.iter().find_map(|&g| c.entries.iter().position(|e| e.key == key && e.generation == g && e.epoch == db.epoch)) {
            Some(i) => {
                // Most recently used last (eviction takes the oldest first).
                let mut e = c.entries.remove(i);
                e.used = Instant::now();
                let hit = (e.ids.clone(), e.ms, e.generation, e.errors.clone());
                c.entries.push(e);
                Some(hit)
            }
            None => None,
        }
    };
    let mut errors: Vec<String> = Vec::new();
    let (ids, ms, gen) = match cached {
        Some((ids, ms, gen, errs)) => {
            errors = errs;
            (ids, ms, gen)
        }
        None => match search(db, q, opts, sort, asc, cancel) {
            Some(r) => {
                errors = r.errors.clone();
                let mut ids = r.ids;
                if folders_first {
                    // stable: keeps the requested order within folders and within files
                    let (mut dirs, files): (Vec<u32>, Vec<u32>) = ids.iter().partition(|&&id| db.is_dir(id));
                    dirs.extend(files);
                    ids = dirs;
                }
                let ids = Arc::new(ids);
                {
                    let mut c = ctx.cache.lock();
                    // (another request may have cached the same result meanwhile: keep one copy)
                    c.entries.retain(|e| e.epoch == db.epoch && !(e.key == key && e.generation == db.generation));
                    c.entries.push(CacheEntry { key, generation: db.generation, epoch: db.epoch, ids: ids.clone(), ms: r.elapsed_ms, errors: r.errors, used: Instant::now() });
                    // Bounded: at most 8 result sets and CACHE_MAX_IDS ids in all, oldest out first.
                    // The newest stays whatever its size (scrolling through it fetches more pages).
                    let mut total: usize = c.entries.iter().map(|e| e.ids.len()).sum();
                    while c.entries.len() > 1 && (c.entries.len() > 8 || total > CACHE_MAX_IDS) {
                        total -= c.entries[0].ids.len();
                        c.entries.remove(0);
                    }
                }
                // The accept thread drops it again once it has gone unused (see expire_cache).
                ctx.wake.nudge();
                (ids, r.elapsed_ms, db.generation)
            }
            None => {
                if Instant::now() > deadline {
                    errors.push(format!("the search took longer than {} seconds and was stopped", SEARCH_LIMIT.as_secs()));
                } else {
                    errors.push("replaced by a newer search".into());
                }
                (Arc::new(Vec::new()), 0.0, db.generation)
            }
        },
    };
    (ids, ms, gen, errors)
}

/// Appends the result objects of the live entries among `ids`, separated by ",\n".
fn write_rows(db: &Db, ids: &[u32], out: &mut String) {
    let mut full = String::new();
    let mut chain = Vec::new();
    let mut first = true;
    for &id in ids {
        if !db.is_live(id) {
            continue;
        }
        if !first {
            out.push_str(",\n");
        }
        first = false;
        write_result(db, id, &mut full, &mut chain, out);
    }
}

/// `head`, what [`write_rows`] writes for `ids`, and `tail`, as pieces to send one after the
/// other. For big pages: the rows are formatted in pieces on the search thread pool and
/// sent as they are. A row costs a walk up its folders (cache misses all the way), so
/// 100,000 rows took 60-100 ms on one thread, with the index locked for reading and the
/// text growing from 16 to 64 MB in two copies.
fn write_rows_parallel(db: &Db, ids: &[u32], head: String, tail: &str) -> Vec<String> {
    use rayon::prelude::*;
    let mut pieces: Vec<String> = ids
        .par_chunks(512)
        .map(|part| {
            let mut s = String::with_capacity(part.len() * 480);
            write_rows(db, part, &mut s);
            s
        })
        .collect();
    // (a piece is empty when none of its entries is live any more)
    pieces.retain(|p| !p.is_empty());
    let n = pieces.len();
    for p in pieces.iter_mut().take(n.saturating_sub(1)) {
        p.push_str(",\n");
    }
    // The head and the tail travel with the first and the last rows, not as tiny writes.
    match pieces.first_mut() {
        Some(first) => first.insert_str(0, &head),
        None => pieces.push(head),
    }
    if let Some(last) = pieces.last_mut() {
        last.push_str(tail);
    }
    pieces
}

/// Appends one result object. Written straight into `out` without temporary strings: a big
/// page (count up to 100,000) is formatted while the index is locked for reading.
fn write_result(db: &Db, id: u32, full: &mut String, chain: &mut Vec<u32>, out: &mut String) {
    use std::fmt::Write as _;
    db.path_into_with(id, full, chain);
    let name = db.name(id);
    // The full path ends with "\<name>" after the parent's path (roots have no parent).
    let parent = full.get(..full.len().saturating_sub(name.len() + 1)).unwrap_or("");
    // Dates are FILETIME values (100 ns since 1601) as strings, like Everything's API; 0 = unknown.
    let ft = |t: u32| if t == 0 { 0 } else { unix_to_filetime(t) };
    out.push_str(if db.is_dir(id) { "\t{\"type\":\"folder\",\"name\":" } else { "\t{\"type\":\"file\",\"name\":" });
    json_str_into(out, name);
    out.push_str(",\"path\":");
    json_str_into(out, parent);
    let _ = write!(out, ",\"size\":\"{}\",\"date_modified\":\"{}\"", db.size(id), ft(db.mtime(id)));
    if db.has_ctime {
        let _ = write!(out, ",\"date_created\":\"{}\"", ft(db.ctime(id)));
    }
    if db.has_atime {
        let _ = write!(out, ",\"date_accessed\":\"{}\"", ft(db.atime(id)));
    }
    // A URL path holds only unreserved characters, '%', '/' and ':': nothing to escape for JSON.
    out.push_str(",\"url\":\"");
    path_to_url_into(out, full);
    out.push_str("\"}");
}

const FAVICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="7" fill="#2563eb"/><circle cx="14" cy="14" r="7" fill="none" stroke="#fff" stroke-width="3"/><path d="M19 19l7 7" stroke="#fff" stroke-width="3.5" stroke-linecap="round"/></svg>"##;

// ------------------------------------------------------------------ tiny client (any remote)

/// Query an Anything / Everything HTTP server. Returns (total, full paths).
pub fn client_search(url: &str, q: &str, count: usize) -> Result<(u64, Vec<String>), String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs are supported")?;
    let (hostport, base) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let hostport = if hostport.contains(':') { hostport.to_string() } else { format!("{hostport}:80") };
    let mut s = TcpStream::connect(&hostport).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let target = format!("{}?search={}&json=1&count={count}&path_column=1&size_column=1&date_modified_column=1", base.trim_end_matches('/').to_string() + "/", percent_encode(q, false));
    let host = hostport.split(':').next().unwrap_or("");
    let req = format!("GET {target} HTTP/1.0\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&resp);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("bad response")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(head.lines().next().unwrap_or("error").to_string());
    }
    let total = body.split("\"totalResults\":").nth(1).and_then(|r| r.trim_start().split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut rows = Vec::new();
    for obj in body.split("{\"type\"").skip(1).chain(body.split("{\"name\"").skip(1)) {
        let name = json_field(obj, "name").unwrap_or_default();
        let path = json_field(obj, "path").unwrap_or_default();
        if !name.is_empty() {
            rows.push(if path.is_empty() { name } else { format!("{path}\\{name}") });
        }
    }
    Ok((total, rows))
}

fn json_field(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = obj.find(&pat)? + pat.len();
    let mut out = String::new();
    let mut it = obj[start..].chars();
    while let Some(c) = it.next() {
        match c {
            '"' => return Some(out),
            '\\' => match it.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = it.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?).unwrap_or('\u{FFFD}'));
                }
                o => out.push(o),
            },
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_to_url(p: &str) -> String {
        let mut out = String::new();
        path_to_url_into(&mut out, p);
        out
    }

    #[test]
    fn urls() {
        assert_eq!(path_to_url(r"C:\a b\ü.txt"), "/C:/a%20b/%C3%BC.txt");
        assert_eq!(url_to_path(&percent_decode("/C:/a%20b/%C3%BC.txt", false)), r"C:\a b\ü.txt");
        assert_eq!(path_to_url(r"\\srv\share\x"), "/UNC/srv/share/x");
        assert_eq!(url_to_path("/UNC/srv/share/x"), r"\\srv\share\x");
        assert_eq!(percent_decode("a+b%2", true), "a b%2");
        assert_eq!(base64_decode("dXNlcjpwYXNz"), b"user:pass");
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        assert_eq!(json_field(r#"{"name":"x\"y","path":"C:\\z"}"#, "path").as_deref(), Some(r"C:\z"));
        assert_eq!(json_str("שלום\u{1}\t\u{1f}é"), "\"שלום\\u0001\\t\\u001fé\"");
        assert_eq!(path_to_url(r"\\srv\c$\תיקייה\100% a+b#.txt"), "/UNC/srv/c%24/%D7%AA%D7%99%D7%A7%D7%99%D7%99%D7%94/100%25%20a%2Bb%23.txt");
    }

    /// A path as Everything's HTTP server writes it in a link: the '\' at the start of a
    /// share's path stay and every other one becomes '/', then all but letters, digits, '/',
    /// "-_.!~*'()" and bytes outside ASCII is escaped; a '/' at the very start too.
    fn everything_url(path: &str) -> String {
        let lead = path.len() - path.trim_start_matches('\\').len();
        let text = format!("{}{}", &path[..lead], path[lead..].replace('\\', "/"));
        let mut out = String::from("/");
        for (i, c) in text.char_indices() {
            if c.is_ascii_alphanumeric() || !c.is_ascii() || "-_.!~*'()".contains(c) || (c == '/' && i > 0) {
                out.push(c);
            } else {
                out.push_str(&format!("%{:02X}", c as u32));
            }
        }
        out
    }

    #[test]
    fn everything_urls_are_read() {
        let read = |url: &str| url_to_path(&percent_decode(url, false));
        // As Everything writes them: a drive, a share, names with spaces and other signs.
        assert_eq!(everything_url(r"C:\Users\a b\x.txt"), "/C%3A/Users/a%20b/x.txt");
        assert_eq!(everything_url(r"\\domain.com\path\to\file.txt"), "/%5C%5Cdomain.com/path/to/file.txt");
        for path in [r"C:", r"C:\Users\a b\x+y & 100%#.txt", r"\\domain.com\path\to\file.txt", r"\\srv\c$\תיקייה\a 'b' (1).txt", r"\\UNC\share\x"] {
            assert_eq!(read(&everything_url(path)), path);
            assert_eq!(read(&everything_url(path).to_lowercase()), path.to_lowercase(), "escapes in small letters");
            // (this server's own address for it, before and after)
            assert_eq!(read(&path_to_url(path)), path);
        }
        // A share's path however its separators are written: each one escaped, as '/' or as
        // '\', or (a browser turns a typed '\' into '/') not escaped at all.
        for url in [
            "/%2F%2Fdomain.com%2Fpath%2Fto%2Ffile.txt",
            "/%5C%5Cdomain.com%5Cpath%5Cto%5Cfile.txt",
            "/%2F/domain.com/path/to/file.txt",
            "/%2f%2fdomain.com/path/to/file.txt",
            "///domain.com/path/to/file.txt",
            "//domain.com/path/to/file.txt",
            "/%5Cdomain.com/path/to/file.txt",
            "/UNC/domain.com/path/to/file.txt",
            "//UNC/domain.com/path/to/file.txt",
        ] {
            assert_eq!(read(url), r"\\domain.com\path\to\file.txt", "{url}");
        }
        // A drive, with or without more separators than needed.
        for url in ["/C%3A%5CUsers%5Cx.txt", "/C%3A%2FUsers%2Fx.txt", "/C:/Users/x.txt", "//C:/Users/x.txt", "///C%3A/Users/x.txt"] {
            assert_eq!(read(url), r"C:\Users\x.txt", "{url}");
        }
        assert_eq!(read("/"), "");
        assert_eq!(read("//"), "");
        // (a folder named UNC is not a share)
        assert_eq!(read("/C:/UNC/x"), r"C:\UNC\x");
    }

    /// Links made for Everything's HTTP server reach the same files and folders here.
    #[test]
    fn everything_urls_are_served() {
        use crate::db::{f, VolKind};
        let base = std::env::temp_dir().join(format!("any_ev_urls_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("a b+c.txt"), b"hello").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, &path);
        db.add_child(db.volume(v).unwrap().root, "a b+c.txt", 5, 0, 1_700_000_000);
        // A share that is only in the index: its folders have pages; its files are never opened here.
        let v = db.add_volume(VolKind::Folder, r"\\domain.example\path");
        let to = db.add_child(db.volume(v).unwrap().root, "to", 0, f::DIR, 0);
        db.add_child(to, "file 1.pdf", 9, 0, 1_700_000_000);
        db.commit();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = crate::config::Config { http_bind: "127.0.0.1".into(), http_port: port, ..Default::default() };
        let shared = Shared::new(base.clone(), cfg, db);
        let server = Server::start(shared.clone()).unwrap();
        let addr = format!("127.0.0.1:{port}");
        let get = |target: &str| raw_request(&addr, &format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"));

        // A file on a drive: "C%3A", and the file comes.
        let url = everything_url(&format!(r"{path}\a b+c.txt"));
        assert!(url.contains("%3A/") && url.ends_with("/a%20b%2Bc.txt"), "{url}");
        let (st, _, body) = get(&url);
        assert!(st.contains("200") && body == "hello", "{url}: {st} {body}");
        // A share's folder, as Everything writes it and as other programs escape the same path.
        let folder = r#"folder:"\\\\domain.example\\path\\to""#;
        for url in [
            "/%5C%5Cdomain.example/path/to",
            "/%5c%5cDOMAIN.example/Path/to/?sort=name&ascending=1",
            "/%2F%2Fdomain.example%2Fpath%2Fto",
            "/%5C%5Cdomain.example%5Cpath%5Cto",
            "///domain.example/path/to",
            "/UNC/domain.example/path/to/",
        ] {
            let (st, _, body) = get(url);
            assert!(st.contains("200") && body.contains(folder), "{url}: {st}");
        }
        // A share's file is found too. (With downloads off the answer says so before the file
        // is opened: this share doesn't exist.)
        shared.config.write().http_allow_download = false;
        for url in [everything_url(r"\\domain.example\path\to\file 1.pdf").as_str(), "/%2F%2Fdomain.example%2Fpath%2Fto%2Ffile%201.pdf"] {
            let (st, _, body) = get(url);
            assert!(st.contains("403") && body.contains("download is disabled"), "{url}: {st} {body}");
        }
        assert!(get("/%5C%5Cdomain.example/path/to/file%202.pdf").0.contains("404"));
        assert!(get("/%5C%5Cother.example/path/to/file%201.pdf").0.contains("404"));
        server.stop();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_rows() {
        use crate::db::{f, VolKind};
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"\\srv\share");
        let root = db.volume(v).unwrap().root;
        let d = db.add_child(root, "תיקייה", 0, f::DIR, 0);
        let file = db.add_child(d, "a \"b\".txt", 7, 0, 1_700_000_000);
        db.commit();
        let (mut full, mut chain, mut out) = (String::new(), Vec::new(), String::new());
        write_result(&db, file, &mut full, &mut chain, &mut out);
        assert_eq!(
            out,
            "\t{\"type\":\"file\",\"name\":\"a \\\"b\\\".txt\",\"path\":\"\\\\\\\\srv\\\\share\\\\תיקייה\",\"size\":\"7\",\"date_modified\":\"133444736000000000\",\"url\":\"/UNC/srv/share/%D7%AA%D7%99%D7%A7%D7%99%D7%99%D7%94/a%20%22b%22.txt\"}"
        );
        out.clear();
        write_result(&db, root, &mut full, &mut chain, &mut out);
        assert_eq!(out, "\t{\"type\":\"folder\",\"name\":\"\\\\\\\\srv\\\\share\",\"path\":\"\",\"size\":\"7\",\"date_modified\":\"0\",\"url\":\"/UNC/srv/share\"}");
    }

    #[test]
    fn host_names() {
        assert!(host_allowed("127.0.0.1:8080", ""));
        assert!(host_allowed("192.168.1.20", ""));
        assert!(host_allowed("[::1]:8080", ""));
        assert!(host_allowed("localhost:8080", ""));
        assert!(host_allowed(&format!("{}:8080", local_host_name().to_uppercase()), ""));
        assert!(!host_allowed("evil.example.com", ""));
        assert!(!host_allowed("evil.example.com:8080", "files.local"));
        assert!(host_allowed("files.local:8080", "nas, files.local"));
        assert!(host_allowed("anything", "*"));
    }

    /// Shared state with a small index, set up for a server on a free port of 127.0.0.1.
    fn test_shared(tag: &str) -> (Arc<Shared>, String) {
        use crate::db::{f, VolKind};
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"D:\data");
        let root = db.volume(v).unwrap().root;
        let docs = db.add_child(root, "docs", 0, f::DIR, 0);
        for i in 0..50 {
            db.add_child(docs, &format!("report{i:02}.txt"), i, 0, 1_700_000_000);
        }
        let big = db.add_child(root, "big", 0, f::DIR, 0);
        for i in 0..600 {
            db.add_child(big, &format!("wide{i:03}.bin"), i, 0, 1_700_000_000);
        }
        db.commit();
        let cfg = crate::config::Config { http_bind: "127.0.0.1".into(), http_port: port, ..Default::default() };
        let dir = std::env::temp_dir().join(format!("any_http_{tag}_{}", std::process::id()));
        (Shared::new(dir, cfg, db), format!("127.0.0.1:{port}"))
    }

    /// One response: (status line, body).
    fn read_reply(r: &mut BufReader<TcpStream>) -> (String, String) {
        let mut status = String::new();
        r.read_line(&mut status).unwrap();
        let mut len = 0;
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).unwrap();
        (status.trim().to_string(), String::from_utf8(body).unwrap())
    }

    /// Ask for `paths` one after another over one connection.
    fn requests(addr: &str, paths: &[&str]) -> Vec<(String, String)> {
        let mut r = BufReader::new(TcpStream::connect(addr).unwrap());
        r.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        paths
            .iter()
            .map(|p| {
                r.get_mut().write_all(format!("GET {p} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).unwrap();
                read_reply(&mut r)
            })
            .collect()
    }

    fn test_ctx(shared: Arc<Shared>) -> Arc<Ctx> {
        Arc::new(Ctx {
            shared,
            cache: Mutex::new(Cache { entries: Vec::new() }),
            fails: Mutex::new(HashMap::new()),
            tabs: Mutex::new(HashMap::new()),
            tab_seq: std::sync::atomic::AtomicU64::new(0),
            wake: Arc::new(Wake::new().unwrap()),
        })
    }

    /// A request for /api/search with these parameters.
    fn search_request(query: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".into(),
            path: "/api/search".into(),
            query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            headers: Vec::new(),
            keep_alive: true,
            http11: true,
            peer: None,
            body: Vec::new(),
        }
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < Duration::from_secs(20), "timed out waiting: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn serves_and_stops() {
        let (shared, addr) = test_shared("serve");
        let server = Server::start(shared).unwrap();
        // Two requests on one connection, then connections of their own.
        let r = requests(&addr, &["/api/status", "/api/search?search=report&count=3&sort=name"]);
        assert!(r[0].0.contains("200") && r[0].1.contains("\"entries\":653"), "{:?}", r[0]);
        assert!(r[1].0.contains("200") && r[1].1.contains("\"totalResults\":50"), "{:?}", r[1]);
        assert_eq!(r[1].1.matches("\"type\":\"file\"").count(), 3);
        assert!(r[1].1.contains("\"name\":\"report00.txt\",\"path\":\"D:\\\\data\\\\docs\""), "{}", r[1].1);
        // A body too big to go out in one piece with its header, then the search page, the
        // old way of asking for JSON and a folder's page, all on the same connection.
        let r = requests(&addr, &["/api/search?search=wide&count=1000", "/", "/?search=wide599&json=1", "/D:/data/docs"]);
        assert!(r[0].1.len() > 64 * 1024 && r[0].1.ends_with("\n]\n}\n"), "{} bytes", r[0].1.len());
        assert_eq!(r[0].1.matches("\"type\":\"file\"").count(), 600);
        assert!(r[1].0.contains("200") && r[1].1.contains("window.ANY_INIT=") && r[1].1.contains("</html>"), "{:?}", r[1].0);
        assert!(r[2].0.contains("200") && r[2].1.contains("\"totalResults\":1,"), "{:?}", r[2]);
        assert!(r[3].0.contains("200") && r[3].1.contains("folder:\"D:\\\\data\\\\docs\""), "{:?}", r[3].0);
        for _ in 0..20 {
            assert!(requests(&addr, &["/api/status"])[0].0.contains("200"));
        }
        // Something not in the index: plain text for a script, a small page for a browser.
        let r = &requests(&addr, &["/nothing/here"])[0];
        assert!(r.0.contains("404") && r.1 == "not found in index", "{r:?}");
        let (status, headers, body) = raw_request(&addr, &format!("GET /D:/data/gone%3Cb%3E.txt HTTP/1.1\r\nHost: {addr}\r\nAccept: text/html,*/*\r\nConnection: close\r\n\r\n"));
        assert!(status.contains("404") && headers.contains("text/html"), "{status} {headers}");
        assert!(body.contains("<h1>Not found</h1>") && body.contains("is not in the index") && body.contains("href=\"/\"") && !body.contains("gone"), "{body}");
        // Stopping doesn't wait for anything, and the port is free again at once.
        let t0 = Instant::now();
        server.stop();
        assert!(t0.elapsed() < Duration::from_secs(2), "stop took {:?}", t0.elapsed());
        TcpListener::bind(&addr).expect("the port is released");
    }

    #[test]
    fn the_page_searches_below_a_folder_and_by_type() {
        let (shared, _) = test_shared("below");
        let ctx = test_ctx(shared);
        let total = |query: &[(&str, &str)]| {
            let body = json_search(&ctx, &search_request(query), 100).concat();
            let rest = body.split_once("\"totalResults\":").expect("a total").1;
            rest[..rest.find(',').unwrap()].parse::<usize>().unwrap()
        };
        // A folder's own entries, and with `subfolders` all that is below it.
        assert_eq!(total(&[("folder", r"D:\data")]), 2);
        assert_eq!(total(&[("folder", r"D:\data"), ("subfolders", "1")]), 652);
        assert_eq!(total(&[("folder", r"D:\data"), ("subfolders", "1"), ("search", "report")]), 50);
        assert_eq!(total(&[("folder", r"D:\data\docs"), ("subfolders", "1"), ("search", "wide")]), 0);
        // (the same text without `subfolders` is another result, not the cached one)
        assert_eq!(total(&[("folder", r"D:\data"), ("search", "report")]), 0);
        // The type buttons: a name for a search, applied apart from the text (also a regex).
        assert_eq!(total(&[("filter", "folder")]), 3);
        assert_eq!(total(&[("filter", "file"), ("search", "report0")]), 10);
        assert_eq!(total(&[("filter", "folder"), ("search", "report0")]), 0);
        assert_eq!(total(&[("filter", "file"), ("search", r"^report0\d"), ("regex", "1"), ("folder", r"D:\data"), ("subfolders", "1")]), 10);
        // A name the server doesn't know is no filter, and never search text of the visitor's.
        assert_eq!(total(&[("filter", "content:x"), ("search", "report0")]), 10);
    }

    #[test]
    fn connections_per_address_are_limited() {
        let (shared, addr) = test_shared("limit");
        let server = Server::start(shared).unwrap();
        // As many connections as one address may have, each in use (so they are counted).
        let mut held: Vec<BufReader<TcpStream>> = (0..MAX_CONN_PER_IP).map(|_| BufReader::new(TcpStream::connect(&addr).unwrap())).collect();
        for r in held.iter_mut() {
            r.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            r.get_mut().write_all(format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).unwrap();
            assert!(read_reply(r).0.contains("200"));
        }
        // One more is turned away (after waiting LIMIT_GRACE for a slot)...
        let t0 = Instant::now();
        let r = requests(&addr, &["/api/status"]);
        assert!(r[0].0.contains("503"), "{:?}", r[0]);
        assert!(t0.elapsed() >= LIMIT_GRACE);
        // ...unless one of the others ends at that moment: a client working at the limit
        // closes one connection and opens the next. (Tried again if this machine was too
        // busy to notice the closed connection within the grace time.)
        let mut served = false;
        for _ in 0..5 {
            let mut next = BufReader::new(TcpStream::connect(&addr).unwrap());
            next.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            next.get_mut().write_all(format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).unwrap();
            drop(held.pop());
            served = read_reply(&mut next).0.contains("200");
            if served {
                break;
            }
            until("the slot is free", || {
                let mut again = BufReader::new(TcpStream::connect(&addr).unwrap());
                again.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                again.get_mut().write_all(format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).unwrap();
                let ok = read_reply(&mut again).0.contains("200");
                if ok {
                    held.push(again);
                }
                ok
            });
        }
        assert!(served, "a connection arriving as another ends is served");
        // And all are welcome again once the others are closed.
        drop(held);
        until("a connection is accepted again", || requests(&addr, &["/api/status"])[0].0.contains("200"));
        server.stop();
    }

    #[test]
    fn workers_start_when_needed_and_leave_when_idle() {
        let (shared, _) = test_shared("pool");
        let ctx = test_ctx(shared);
        let (tx, rx) = crossbeam_channel::bounded::<Job>(256);
        let pool =
            Arc::new(Pool { rx, ctx, stop: Arc::new(AtomicBool::new(false)), free: AtomicIsize::new(0), count: AtomicUsize::new(0), started: AtomicUsize::new(0), idle: Duration::from_millis(100) });
        let conns: ConnCounts = Arc::new(Mutex::new(HashMap::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        // Queue a connection the way the accept thread does; the client's end is returned.
        let connect = || {
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (s, _) = listener.accept().unwrap();
            *conns.lock().entry(ip).or_insert(0) += 1;
            assert!(tx.try_send((s, ip, ConnSlot(conns.clone(), ip))).is_ok());
            pool.queued();
            client
        };
        let count = || pool.count.load(Ordering::Acquire);
        assert_eq!(count(), 0, "no worker before the first connection");
        // A connection that stays open keeps its worker: each of these needs one more.
        let mut clients: Vec<TcpStream> = (0..3).map(|_| connect()).collect();
        assert_eq!(count(), 3);
        // Never more than WORKERS: the rest wait their turn.
        clients.extend((3..WORKERS + 8).map(|_| connect()));
        assert_eq!(count(), WORKERS);
        // Once the clients hang up, every connection (the waiting ones too) has been dealt
        // with, and the workers leave after their idle time.
        drop(clients);
        until("all connections are finished", || conns.lock().is_empty());
        until("idle workers have left", || count() == 0);
        assert_eq!(pool.free.load(Ordering::Acquire), 0);
        // The next connection starts one again and is served.
        let mut c = connect();
        assert_eq!(count(), 1);
        c.write_all(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(read_reply(&mut BufReader::new(c)).0.contains("200"));
        until("it leaves again", || count() == 0);
        assert_eq!(pool.free.load(Ordering::Acquire), 0);
    }

    /// Workers that give up waiting at the very moment connections arrive: every connection
    /// is still answered, and the count of free workers comes out even.
    #[test]
    fn no_connection_is_left_behind_by_a_leaving_worker() {
        let (shared, _) = test_shared("pool2");
        let (tx, rx) = crossbeam_channel::bounded::<Job>(256);
        let pool = Arc::new(Pool {
            rx,
            ctx: test_ctx(shared),
            stop: Arc::new(AtomicBool::new(false)),
            free: AtomicIsize::new(0),
            count: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            idle: Duration::from_millis(2),
        });
        let conns: ConnCounts = Arc::new(Mutex::new(HashMap::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for round in 0..300u64 {
            // A few connections at once, each with its request already sent...
            let clients: Vec<TcpStream> = (0..1 + round % 4)
                .map(|_| {
                    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                    client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                    client.write_all(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap();
                    let (s, _) = listener.accept().unwrap();
                    *conns.lock().entry(ip).or_insert(0) += 1;
                    assert!(tx.try_send((s, ip, ConnSlot(conns.clone(), ip))).is_ok());
                    pool.queued();
                    client
                })
                .collect();
            for c in clients {
                assert!(read_reply(&mut BufReader::new(c)).0.contains("200"), "round {round}");
            }
            // ...then a pause around the workers' idle time, so they leave as the next arrive.
            std::thread::sleep(Duration::from_micros(500 * (round % 7)));
        }
        until("the workers have left", || pool.count.load(Ordering::Acquire) == 0);
        assert_eq!(pool.free.load(Ordering::Acquire), 0);
        assert!(conns.lock().is_empty());
    }

    #[test]
    fn unused_cached_results_expire() {
        let (shared, _) = test_shared("cache");
        let ctx = test_ctx(shared);
        assert_eq!(ctx.expire_cache(), None, "nothing cached: nothing to wake up for");
        let first = json_search(&ctx, &search_request(&[("search", "report"), ("count", "5")]), 100).concat();
        assert!(first.contains("\"totalResults\":50"), "{first}");
        assert_eq!(ctx.cache.lock().entries.len(), 1);
        // Due CACHE_IDLE after its last use.
        let due = ctx.expire_cache().expect("a cached result to watch");
        assert!(due > CACHE_IDLE - Duration::from_secs(10) && due <= CACHE_IDLE + Duration::from_secs(1), "{due:?}");
        // A later page taken from it counts as use.
        std::thread::sleep(Duration::from_millis(80));
        let page2 = json_search(&ctx, &search_request(&[("search", "report"), ("count", "5"), ("offset", "5")]), 100).concat();
        assert!(page2.contains("report05.txt") && !page2.contains("report04.txt"), "{page2}");
        assert!(ctx.expire_cache_after(Duration::from_millis(70)).is_some(), "used a moment ago: kept");
        assert_eq!(ctx.cache.lock().entries.len(), 1);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(ctx.expire_cache_after(Duration::from_millis(70)), None);
        assert!(ctx.cache.lock().entries.is_empty());
        // A page that continues with the dropped result gets the current one.
        let page3 = json_search(&ctx, &search_request(&[("search", "report"), ("count", "5"), ("offset", "10"), ("gen", "1")]), 100).concat();
        assert!(page3.contains("\"totalResults\":50") && page3.contains("report10.txt"), "{page3}");
        assert_eq!(ctx.cache.lock().entries.len(), 1);
    }

    /// A big page (formatted in pieces by several threads) is byte for byte what the same
    /// rows give when written one after the other.
    #[test]
    fn big_pages_in_pieces() {
        use crate::db::{f, VolKind};
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"D:\data");
        let root = db.volume(v).unwrap().root;
        let mut ids = Vec::new();
        for d in 0..40 {
            let dir = db.add_child(root, &format!("dir {d}"), 0, f::DIR, 0);
            ids.push(dir);
            for i in 0..150 {
                ids.push(db.add_child(dir, &format!("file \"{i}\" ü.txt"), i, 0, 1_700_000_000 + i as u32));
            }
        }
        db.commit();
        // Entries deleted since the search: left out, whole pieces of them too.
        for &id in ids[1000..2100].iter().chain(&ids[2500..2503]).chain(&ids[6039..]) {
            db.delete(id);
        }
        db.commit();
        let expect = |ids: &[u32]| {
            let mut s = String::from("HEAD[");
            write_rows(&db, ids, &mut s);
            s + "]TAIL"
        };
        for range in [0..ids.len(), 0..1, 3..515, 1000..2100, 990..2110, 5000..ids.len(), 0..0] {
            let pieces = write_rows_parallel(&db, &ids[range.clone()], "HEAD[".into(), "]TAIL");
            assert!(pieces.concat() == expect(&ids[range.clone()]), "rows {range:?}");
            assert!(pieces.iter().all(|p| !p.is_empty()));
        }
        assert!(write_rows_parallel(&db, &ids, "HEAD[".into(), "]TAIL").len() > 8, "several pieces");
        // And through a request: a page of 2048 rows or more comes in pieces.
        let files = ids.iter().filter(|&&id| db.is_live(id) && !db.is_dir(id)).count();
        assert!(files > 4000);
        let shared = Shared::new(std::env::temp_dir().join("any_http_pieces"), crate::config::Config::default(), db);
        let ctx = test_ctx(shared);
        let big = json_search(&ctx, &search_request(&[("search", "file"), ("count", "100000")]), 100);
        let small = json_search(&ctx, &search_request(&[("search", "file"), ("count", "2000"), ("offset", "100")]), 100);
        assert!(big.len() > 1 && small.len() == 1);
        let (big, small) = (big.concat(), small.concat());
        assert!(big.starts_with(&format!("{{\n\"totalResults\":{files},")) && big.ends_with("\n]\n}\n"), "{}", &big[..80]);
        assert_eq!(big.matches("\"type\":\"file\"").count(), files);
        // The small page's rows are rows 100.. of the big one.
        let rows = |s: &str| s[s.find("\"results\":[\n").unwrap()..].trim_end_matches("\n]\n}\n").split(",\n\t{").map(str::to_string).collect::<Vec<_>>();
        assert_eq!(rows(&small)[1..], rows(&big)[101..2100]);
    }

    /// A body sent in pieces has one time limit for all of them: a client that takes nothing
    /// is given up on after the limit, not after the limit for every piece.
    #[test]
    fn pieces_share_one_time_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut s, _) = listener.accept().unwrap();
        let piece = vec![b'x'; 1 << 20];
        let body: Vec<&[u8]> = (0..64).map(|_| piece.as_slice()).collect();
        let t0 = Instant::now();
        let r = write_pieces(&mut s, &body, Duration::from_millis(400));
        assert!(r.is_err(), "64 MB can't have gone to a client that reads nothing");
        assert!(t0.elapsed() < Duration::from_secs(5), "gave up after {:?}", t0.elapsed());
        drop(client);
        // A client that reads gets all of it, in order.
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut s, _) = listener.accept().unwrap();
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            client.read_to_end(&mut got).unwrap();
            got
        });
        write_pieces(&mut s, &[b"one,", b"two,", b"three"], Duration::from_secs(20)).unwrap();
        drop(s);
        assert_eq!(reader.join().unwrap(), b"one,two,three");
    }

    /// Send one raw request; returns (status line, headers in lower case, body).
    fn raw_request(addr: &str, req: &str) -> (String, String, String) {
        let mut r = BufReader::new(TcpStream::connect(addr).unwrap());
        r.get_ref().set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        r.get_mut().write_all(req.as_bytes()).unwrap();
        let mut status = String::new();
        r.read_line(&mut status).unwrap();
        let (mut headers, mut len) = (String::new(), 0);
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            let l = line.to_ascii_lowercase();
            if let Some(v) = l.strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            headers.push_str(&l);
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).unwrap();
        (status.trim().to_string(), headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[test]
    fn agents_search_read_download_and_use_mcp() {
        use crate::db::{f, VolKind};
        // Real files, so they can be read: three notes, a long log and a binary file.
        let base = std::env::temp_dir().join(format!("any_agent_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let log: String = (1..=300).map(|i| if i % 100 == 0 { format!("line {i} ERROR disk full\r\n") } else { format!("line {i} ok\r\n") }).collect();
        let files: Vec<(&str, Vec<u8>)> = vec![
            ("notes1.txt", b"alpha\nbeta\ngamma\ndelta\n".to_vec()),
            ("notes2.txt", "caf\u{e9}\n".as_bytes().to_vec()),
            ("notes3.txt", b"x".to_vec()),
            ("big.log", log.into_bytes()),
            ("tool.exe", b"MZ\x90\0\x03\0\0\0".to_vec()),
        ];
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, &path);
        let root = db.volume(v).unwrap().root;
        for (name, data) in &files {
            std::fs::write(base.join(name), data).unwrap();
            db.add_child(root, name, data.len() as u64, 0, 1_700_000_000);
        }
        db.add_child(root, "sub", 0, f::DIR, 0);
        db.commit();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = crate::config::Config { http_bind: "127.0.0.1".into(), http_port: port, ..Default::default() };
        let server = Server::start(Shared::new(base.clone(), cfg, db)).unwrap();
        let addr = format!("127.0.0.1:{port}");
        let get = |target: &str| raw_request(&addr, &format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n\r\n"));
        let enc = |s: &str| percent_encode(s, false);
        let notes1 = format!(r"{path}\notes1.txt");

        // The guide, with this server's address in it.
        let (st, _, body) = get("/agent");
        assert!(
            st.contains("200") && body.contains(&format!("http://{addr}/agent/search?q=")) && body.contains("QUERY SYNTAX") && body.contains("one .zip of all that is in it, up to 10 GB"),
            "{body}"
        );

        // Search: a header line, then full paths; folders end with \.
        let (st, _, body) = get("/agent/search?q=notes&n=2&columns=size");
        assert!(st.contains("200"), "{st}");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines[0], "3 results; 1-2 shown; more with offset=2; columns: path, size (local time)");
        assert_eq!(lines[1], format!("{notes1}\t23B"));
        assert_eq!(lines.len(), 3);
        // The query syntax and regex work as in the window.
        let (_, _, body) = get(&format!("/agent/search?q={}&regex=1", enc(r"^notes[13]\.txt$")));
        assert!(body.starts_with("2 results;"), "{body}");
        // Grouped: each folder once, its entries indented under it.
        let (_, _, body) = get("/agent/search?q=notes&group=1");
        assert_eq!(body, format!("3 results; 1-3 shown; grouped: a folder, then its entries indented\n{path}\\\n  notes1.txt\n  notes2.txt\n  notes3.txt\n"));

        // Read: numbered lines, and where to go on.
        let (st, _, body) = get(&format!("/agent/read?path={}&from=2&lines=2", enc(&notes1)));
        assert!(st.contains("200"), "{st} {body}");
        assert_eq!(body, format!("{notes1}: 23B, 4 lines; lines 2-3 shown\n2:beta\n3:gamma\nmore with from=4\n"));
        // grep: only the matching lines, with context, in grep's notation.
        let log_path = format!(r"{path}\big.log");
        let (_, _, body) = get(&format!("/agent/read?path={}&grep=ERROR&context=1&lines=2", enc(&log_path)));
        assert_eq!(body, format!("{log_path}: 3.7K, 300 lines; 3 matching lines; the first 2 shown\n99-line 99 ok\n100:line 100 ERROR disk full\n101-line 101 ok\n--\n199-line 199 ok\n200:line 200 ERROR disk full\n201-line 201 ok\nmore with from=300\n"));
        // A binary file: refused, with a way to download it instead.
        let (st, _, body) = get(&format!("/agent/read?path={}", enc(&format!(r"{path}\tool.exe"))));
        assert!(st.contains("415") && body.contains(&format!("curl -o 'tool.exe' 'http://{addr}/")), "{st} {body}");

        // Download: the file itself, as an attachment.
        let (st, headers, body) = get(&format!("/agent/file?path={}", enc(&notes1)));
        assert!(st.contains("200") && headers.contains("content-disposition: attachment") && body == "alpha\nbeta\ngamma\ndelta\n", "{st} {headers}");
        // A folder: one .zip of all that is in it, in chunks.
        let mut s = TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(format!("GET /agent/file?path={} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n", enc(&path)).as_bytes()).unwrap();
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).unwrap();
        let end = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&reply[..end]).to_ascii_lowercase();
        assert!(head.contains("200 ok") && head.contains("transfer-encoding: chunked") && head.contains("application/zip"), "{head}");
        let names: Vec<String> = zip::tests::unzip(&zip::tests::unchunk(&reply[end + 4..])).into_iter().map(|e| e.0).collect();
        assert_eq!(names, ["big.log", "notes1.txt", "notes2.txt", "notes3.txt", "sub/", "tool.exe"]);

        // MCP over HTTP.
        let post =
            |body: &str, extra: &str| raw_request(&addr, &format!("POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len()));
        let (st, _, body) = post(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#, "");
        assert!(st.contains("200") && body.contains(r#""id":1,"result":{"protocolVersion":"2025-06-18""#) && body.contains(r#""tools":{}"#), "{body}");
        assert!(post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "").0.contains("202"));
        let (_, _, body) = post(r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#, "");
        let list = json::parse(&body).unwrap();
        let Some(json::Json::Arr(tools)) = list.get("result").and_then(|r| r.get("tools")) else { panic!("{body}") };
        assert_eq!(tools.len(), 3);
        let call = |id: u32, tool: &str, args: &str| {
            let (_, _, body) = post(&format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#), "");
            let v = json::parse(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
            let r = v.get("result").unwrap_or_else(|| panic!("{body}"));
            let text = r.get("content").and_then(|c| if let json::Json::Arr(a) = c { a.first() } else { None }).and_then(|c| c.get("text")).and_then(json::Json::str).unwrap().to_string();
            (text, r.get("isError") == Some(&json::Json::Bool(true)))
        };
        let (text, err) = call(3, "search", r#"{"query":"ext:txt","count":1,"sort":"name","descending":true,"columns":["size"]}"#);
        assert!(!err && text.starts_with("3 results; 1-1 shown; more with offset=1") && text.contains("notes3.txt\t1B"), "{text}");
        let (text, err) = call(4, "read_file", &format!(r#"{{"path":{},"grep":"(?i)ALPHA|delta"}}"#, json_str(&notes1)));
        assert!(!err && text.ends_with("2 matching lines\n1:alpha\n4:delta\n"), "{text}");
        let (text, err) = call(5, "download", &format!(r#"{{"path":{}}}"#, json_str(&notes1)));
        assert!(!err && text.contains(&format!("curl -o 'notes1.txt' 'http://{addr}/")), "{text}");
        let (text, err) = call(7, "download", &format!(r#"{{"path":{}}}"#, json_str(&path)));
        assert!(!err && text.contains("(a folder: 5 files, 1 folder; about ") && text.ends_with("/?zip=1'\n"), "{text}");
        // A page of another site is turned away.
        assert!(post(
            r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#,
            "Origin: http://evil.example
"
        )
        .0
        .contains("403"));
        server.stop();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn agents_get_nothing_to_read_when_downloads_are_off_and_must_sign_in() {
        let (shared, addr) = test_shared("agent_off");
        {
            let mut c = shared.config.write();
            c.http_allow_download = false;
            c.http_username = "u".into();
            c.http_password = "p".into();
        }
        let server = Server::start(shared).unwrap();
        let get = |target: &str, auth: bool| raw_request(&addr, &format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n{}\r\n", if auth { "Authorization: Basic dTpw\r\n" } else { "" }));
        assert!(get("/agent/search?q=report", false).0.contains("401"));
        assert!(get("/agent/search?q=report", true).2.starts_with("50 results;"));
        let (st, _, body) = get(&format!("/agent/read?path={}", percent_encode(r"D:\data\docs\report01.txt", false)), true);
        assert!(st.contains("403") && body.contains("file download is disabled"), "{st} {body}");
        let (st, _, body) = get(&format!("/agent/file?path={}", percent_encode(r"D:\data\docs\", false)), true);
        assert!(st.contains("403") && body.contains("file download is disabled"), "{st} {body}");
        let guide = get("/agent", true).2;
        assert!(guide.contains("turned off on this server") && guide.contains("curl -u USER:PASSWORD"), "{guide}");
        server.stop();
    }
}
