//! Index orchestration: decides which volumes/folders to index, runs one supervised thread
//! per target, and applies live changes.

pub mod access;
pub mod exclude;
pub mod health;
pub mod ntfs;
pub mod usn;
pub mod walk;
pub mod watch;

use crate::config::Config;
use crate::db::{Db, VolKind, NONE};
use crate::util::{eq_fold, is_elevated, thousands};
use crate::{log_error, log_info, log_warn};
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Listener = Arc<dyn Fn() + Send + Sync>;

/// State shared by the indexer, GUI, HTTP server and saver.
pub struct Shared {
    pub db: RwLock<Db>,
    pub config: RwLock<Config>,
    pub data_dir: PathBuf,
    pub shutdown: AtomicBool,
    pub dirty: AtomicBool,
    status: Mutex<Vec<(String, String)>>,
    listeners: Mutex<Vec<Listener>>,
    save_lock: Mutex<()>,
    /// Readers that hold the index for a long time (writing the index file, a `content:`
    /// search): see [`Shared::read_db`].
    long_reads: AtomicUsize,
    /// Readers waiting in [`Shared::read_db`] or [`Shared::try_read_db_for`] for a change to
    /// the index to finish: see [`Shared::readers_waiting`].
    waiting: AtomicUsize,
    /// What the server of each folder volume accepts for listings (lower-case path).
    list_compat: Mutex<HashMap<String, Arc<walk::ListCompat>>>,
    /// What each volume is doing and what went wrong lately (Index → Health).
    pub health: health::Health,
}

/// Marks a long read for as long as it lives (see [`Shared::long_read`]).
pub struct LongRead<'a>(&'a AtomicUsize);

impl Drop for LongRead<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Counts a reader waiting for the index for as long as it lives (see
/// [`Shared::readers_waiting`]).
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Waiting<'a> {
        count.fetch_add(1, Ordering::AcqRel);
        Waiting(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Shared {
    pub fn new(data_dir: PathBuf, config: Config, db: Db) -> Arc<Shared> {
        Arc::new(Shared {
            db: RwLock::new(db),
            config: RwLock::new(config),
            data_dir,
            shutdown: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            status: Mutex::new(Vec::new()),
            listeners: Mutex::new(Vec::new()),
            save_lock: Mutex::new(()),
            long_reads: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            list_compat: Mutex::new(HashMap::new()),
            health: health::Health::default(),
        })
    }

    /// What the server of the folder volume `path` accepts for listings, as learned so far.
    pub fn list_compat(&self, path: &str) -> Arc<walk::ListCompat> {
        self.list_compat.lock().entry(path.to_lowercase()).or_insert_with(|| Arc::new(walk::ListCompat::new(path))).clone()
    }

    /// [`Shared::list_compat`] if the volume was listed at all.
    pub fn list_compat_if_known(&self, path: &str) -> Option<Arc<walk::ListCompat>> {
        self.list_compat.lock().get(&path.to_lowercase()).cloned()
    }

    /// Read access for searches and pages. Normally a reader waits behind an indexer waiting to
    /// change the index (so changes aren't held off forever). While a long read is going on
    /// (writing the index file, a `content:` search), that indexer waits for it anyway: then
    /// searches join the readers already in, instead of stalling until the long read ends.
    pub fn read_db(&self) -> RwLockReadGuard<'_, Db> {
        if let Some(db) = self.try_read_db() {
            return db;
        }
        let _waiting = Waiting::new(&self.waiting);
        if self.long_reads.load(Ordering::Acquire) > 0 {
            self.db.read_recursive()
        } else {
            self.db.read()
        }
    }

    /// Is a search (or the result list's painting) waiting for the index? Whoever changes the
    /// index in a long batch can let it in between two parts of the batch (the NTFS journal
    /// apply does), so a burst of changes doesn't hold searches up for its whole length.
    pub fn readers_waiting(&self) -> bool {
        self.waiting.load(Ordering::Acquire) > 0
    }

    /// [`Shared::read_db`] without waiting (None when the index is being changed).
    pub fn try_read_db(&self) -> Option<RwLockReadGuard<'_, Db>> {
        if self.long_reads.load(Ordering::Acquire) > 0 {
            self.db.try_read_recursive()
        } else {
            self.db.try_read()
        }
    }

    /// [`Shared::read_db`] waiting at most `limit`.
    pub fn try_read_db_for(&self, limit: Duration) -> Option<RwLockReadGuard<'_, Db>> {
        if let Some(db) = self.try_read_db() {
            return Some(db);
        }
        let _waiting = Waiting::new(&self.waiting);
        if self.long_reads.load(Ordering::Acquire) > 0 {
            self.db.try_read_recursive_for(limit)
        } else {
            self.db.try_read_for(limit)
        }
    }

    /// Announce a read that will hold the index for long (until the guard is dropped).
    pub fn long_read(&self) -> LongRead<'_> {
        self.long_reads.fetch_add(1, Ordering::AcqRel);
        LongRead(&self.long_reads)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("index.db")
    }

    pub fn stopping(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    /// Called after every committed change.
    pub fn notify(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        let ls: Vec<Listener> = self.listeners.lock().clone();
        for l in ls {
            l();
        }
    }

    pub fn add_listener(&self, f: Listener) {
        self.listeners.lock().push(f);
    }

    pub fn set_status(&self, key: &str, text: String) {
        let mut s = self.status.lock();
        if let Some(e) = s.iter_mut().find(|e| e.0 == key) {
            e.1 = text;
        } else {
            s.push((key.to_string(), text));
        }
    }

    pub fn clear_status(&self, key: &str) {
        self.status.lock().retain(|e| e.0 != key);
    }

    pub fn status_text(&self) -> String {
        let s = self.status.lock();
        s.iter().map(|e| e.1.as_str()).collect::<Vec<_>>().join("  |  ")
    }

    /// Save the index if it changed (or `force`). Holds a read lock while writing.
    pub fn save_db(&self, force: bool) -> std::io::Result<bool> {
        let _g = self.save_lock.lock();
        if !force && !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(false);
        }
        let t0 = Instant::now();
        let r = {
            // Commit first so pending additions/renames/deletions are reflected in the sorted
            // list that gets written, then keep only a read lock while writing the file.
            let mut w = self.db.write();
            w.commit();
            let db = parking_lot::RwLockWriteGuard::downgrade(w);
            // Writing a big index takes seconds: searches keep running meanwhile (changes wait).
            let _long = self.long_read();
            crate::db::persist::save(&db, &self.db_path())
        };
        match &r {
            Ok(()) => log_info!("index saved in {:.2}s", t0.elapsed().as_secs_f64()),
            Err(e) => {
                self.dirty.store(true, Ordering::Relaxed);
                log_error!("saving index failed: {e}");
            }
        }
        r.map(|_| true)
    }
}

// ------------------------------------------------------------------ targets

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Ntfs(char),
    Folder { path: String, monitor: bool, rescan_minutes: u32, rescan_at: Option<u16>, network: bool },
}

impl Target {
    pub fn path(&self) -> String {
        match self {
            Target::Ntfs(c) => format!("{c}:"),
            Target::Folder { path, .. } => path.clone(),
        }
    }
}

/// Fixed (and optionally removable) local volumes formatted NTFS.
pub fn local_ntfs_drives(include_removable: bool) -> Vec<char> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        match crate::service::local_ntfs_kind(letter) {
            Some(removable) if !removable || include_removable => out.push(letter),
            _ => {}
        }
    }
    out
}

/// Can NTFS volumes be read directly (MFT + USN journal)? Yes when elevated, or through the
/// Anything service when it is installed and running.
pub fn ntfs_available() -> bool {
    is_elevated() || crate::service::usable()
}

fn within(path: &str, base: &str) -> bool {
    let (p, b) = (path.as_bytes(), base.as_bytes());
    if p.len() < b.len() || !eq_fold(&p[..b.len()], b) {
        return false;
    }
    p.len() == b.len() || p[b.len()] == b'\\'
}

/// What to index. `ntfs_direct`: NTFS volumes can be read through the MFT (see
/// `ntfs_available`); otherwise they are indexed by walking folders.
pub fn targets(cfg: &Config, ntfs_direct: bool) -> Vec<Target> {
    let mut t = Vec::new();
    let mut covered: Vec<String> = Vec::new();
    if cfg.index_ntfs {
        for letter in local_ntfs_drives(cfg.index_removable) {
            if ntfs_direct {
                t.push(Target::Ntfs(letter));
            } else {
                t.push(Target::Folder { path: format!("{letter}:"), monitor: true, rescan_minutes: 0, rescan_at: None, network: false });
            }
            covered.push(format!("{letter}:"));
        }
    }
    for f in &cfg.folders {
        if let Some(c) = covered.iter().find(|c| within(&f.path, c)) {
            let _ = c; // already covered by an indexed drive or folder
            continue;
        }
        t.push(Target::Folder { path: f.path.clone(), monitor: f.monitor, rescan_minutes: f.rescan_minutes, rescan_at: f.rescan_at, network: crate::util::is_network_path(&f.path) });
        covered.push(f.path.clone());
    }
    t
}

// ------------------------------------------------------------------ task supervisor

struct Task {
    target: Target,
    stop: Arc<AtomicBool>,
    rescan: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

pub struct Indexer {
    shared: Arc<Shared>,
    tasks: Mutex<Vec<Task>>,
    retired: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

fn sleep_until(stop: &dyn Fn() -> bool, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stop() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Indexer {
    pub fn new(shared: Arc<Shared>) -> Indexer {
        Indexer { shared, tasks: Mutex::new(Vec::new()), retired: Mutex::new(Vec::new()) }
    }

    /// Bring running tasks and stored volumes in line with the current configuration.
    pub fn reconcile(&self) {
        let cfg = self.shared.config.read().clone();
        let want = targets(&cfg, ntfs_available());
        let mut tasks = self.tasks.lock();
        tasks.retain_mut(|t| {
            if want.contains(&t.target) {
                true
            } else {
                t.stop.store(true, Ordering::Relaxed);
                if let Some(h) = t.handle.take() {
                    self.retired.lock().push(h);
                }
                self.shared.clear_status(&t.target.path());
                false
            }
        });
        {
            let mut db = self.shared.db.write();
            let stale: Vec<u32> = db.volumes.iter().filter(|v| !want.iter().any(|w| eq_fold(w.path().as_bytes(), v.path.as_bytes()))).map(|v| v.id).collect();
            for id in stale {
                log_info!("removing volume {} from the index", db.volume(id).map(|v| v.path.clone()).unwrap_or_default());
                db.remove_volume(id);
            }
        }
        self.shared.notify();
        for w in want {
            if tasks.iter().any(|t| t.target == w) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let rescan = Arc::new(AtomicBool::new(false));
            let handle = spawn_task(self.shared.clone(), w.clone(), stop.clone(), rescan.clone());
            tasks.push(Task { target: w, stop, rescan, handle: Some(handle) });
        }
    }

    /// Request a rescan of everything (NTFS volumes are re-read from the MFT).
    pub fn rescan_all(&self) {
        for t in self.tasks.lock().iter() {
            t.rescan.store(true, Ordering::Relaxed);
        }
    }

    pub fn rescan(&self, path: &str) {
        for t in self.tasks.lock().iter() {
            if eq_fold(t.target.path().as_bytes(), path.as_bytes()) {
                t.rescan.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn targets(&self) -> Vec<Target> {
        self.tasks.lock().iter().map(|t| t.target.clone()).collect()
    }

    /// Stop all tasks, waiting up to `timeout` for them to exit.
    pub fn stop(&self, timeout: Duration) {
        let mut handles = Vec::new();
        for t in self.tasks.lock().iter_mut() {
            t.stop.store(true, Ordering::Relaxed);
            if let Some(h) = t.handle.take() {
                handles.push(h);
            }
        }
        handles.extend(self.retired.lock().drain(..));
        let end = Instant::now() + timeout;
        for h in handles {
            while !h.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

fn spawn_task(shared: Arc<Shared>, target: Target, stop: Arc<AtomicBool>, rescan: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let name = format!("index {}", target.path());
    std::thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            let stopf = || stop.load(Ordering::Relaxed) || shared.stopping();
            loop {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &target {
                    Target::Ntfs(letter) => ntfs_task(&shared, *letter, &stopf, &rescan),
                    Target::Folder { path, monitor, rescan_minutes, rescan_at, network } => folder_task(&shared, path, *monitor, *rescan_minutes, *rescan_at, *network, &stopf, &rescan),
                }));
                match r {
                    Ok(()) => break,
                    Err(e) => {
                        let msg = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                        log_error!("{name} crashed: {msg}; restarting in 10s");
                        shared.set_status(&target.path(), format!("{}: error, restarting", target.path()));
                        sleep_until(&stopf, Duration::from_secs(10));
                        if stopf() {
                            break;
                        }
                    }
                }
            }
            shared.clear_status(&target.path());
        })
        .expect("spawn index thread")
}

// ------------------------------------------------------------------ NTFS volumes

fn ntfs_task(shared: &Shared, letter: char, stop: &(dyn Fn() -> bool + Sync), rescan: &AtomicBool) {
    let key = format!("{letter}:");
    let mut delay = Duration::from_secs(15);
    while !stop() {
        match ntfs_session(shared, letter, stop, rescan) {
            Ok(false) => return, // stopped
            Ok(true) => {
                // user asked for a rescan: start over right away
                delay = Duration::from_secs(15);
                shared.clear_status(&key);
            }
            Err(e) => {
                if stop() {
                    return;
                }
                log_warn!("{key}: {e}");
                shared.set_status(&key, format!("{key}: {e} (retrying)"));
                shared.health.problem(&key, Some(format!("{e}; trying again in {} s", delay.as_secs())));
                sleep_until(stop, delay);
                delay = (delay * 2).min(Duration::from_secs(600));
            }
        }
    }
}

/// Records of the excluded folders found in the index, with their excluded path.
fn excluded_records(db: &Db, vol_id: u32, excludes: &[String]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Some(v) = db.volume(vol_id) else { return map };
    for ex in excludes {
        if !within(ex, &v.path) {
            continue;
        }
        if let Some(id) = db.resolve_path(ex) {
            if let Some(rec) = v.frn.iter().position(|&x| x == id) {
                map.insert(rec as u32, ex.clone());
            }
        }
    }
    map
}

/// Remove entries matching name/attribute exclusions from a fresh single-volume NTFS build.
/// Returns the records of the excluded folders.
fn filter_build(db: &mut Db, excl: &exclude::Excluder) -> HashSet<u32> {
    let mut filtered = HashSet::new();
    if !excl.has_entry_rules() || db.volumes.is_empty() {
        return filtered;
    }
    let mut doomed = Vec::new();
    {
        let v = &db.volumes[0];
        let ex = |id: u32| id != NONE && db.is_live(id) && excl.excludes(db.name(id), db.flags(id));
        for (rec, &id) in v.frn.iter().enumerate() {
            if ex(id) {
                doomed.push(id);
                if db.is_dir(id) {
                    filtered.insert(rec as u32);
                }
            }
        }
        for (_, ids) in v.links.iter() {
            doomed.extend(ids.iter().copied().filter(|&id| ex(id)));
        }
    }
    if doomed.is_empty() {
        return filtered;
    }
    for id in doomed {
        db.delete(id);
    }
    db.delete_orphans();
    let v = &mut db.volumes[0];
    let mut frn = std::mem::take(&mut v.frn);
    let mut links = std::mem::take(&mut v.links);
    for x in frn.iter_mut() {
        if *x != NONE && !db.is_live(*x) {
            *x = NONE;
        }
    }
    links.remap(|i| if db.is_live(i) { i } else { NONE });
    let v = &mut db.volumes[0];
    v.frn = frn;
    v.links = links;
    db.commit();
    filtered
}

/// Can the index continue from a saved journal position? Only within the same journal
/// instance and if the journal still holds every record from there on: records below FirstUsn
/// were purged when the journal wrapped (LowestValidUsn doesn't move then), so those changes
/// are gone and the read would fail.
fn journal_resumable(j: &usn::Journal, journal_id: u64, next_usn: i64) -> bool {
    j.id == journal_id && next_usn >= j.first_usn.max(j.lowest_valid) && next_usn <= j.next_usn
}

fn ntfs_session(shared: &Shared, letter: char, stop: &(dyn Fn() -> bool + Sync), rescan: &AtomicBool) -> Result<bool, String> {
    let key = format!("{letter}:");
    let mut acc = access::NtfsAccess::open(letter)?;
    let how = if acc.via_service() { " (through the Anything service)" } else { "" };
    let journal = match acc.journal_query() {
        Ok(j) => Some(j),
        Err(e) if e == usn::ERROR_JOURNAL_NOT_ACTIVE || e == usn::ERROR_JOURNAL_DELETE_IN_PROGRESS => {
            log_info!("{key}: creating USN journal");
            let _ = acc.journal_create();
            acc.journal_query().ok()
        }
        Err(e) => {
            log_warn!("{key}: USN journal unavailable ({e}); live updates disabled");
            None
        }
    };
    shared.health.watching(
        &key,
        if journal.is_some() { format!("followed through the USN journal{how}") } else { "not followed: the USN journal is unavailable (Index → Rescan everything picks them up)".to_string() },
    );
    let excl = exclude::Excluder::from_config(&shared.config.read());
    let (resume, existing) = {
        let db = shared.db.read();
        match db.volume_by_path(&key) {
            Some(v) => {
                let ok = v.kind == VolKind::Ntfs
                    && v.complete
                    && v.serial == acc.serial() as u32
                    && !rescan.load(Ordering::Relaxed)
                    && journal.is_some_and(|j| journal_resumable(&j, v.journal_id, v.next_usn));
                (ok, Some(v.id))
            }
            None => (false, None),
        }
    };
    // Records of folders left out by name/attribute rules (so changes inside them are cheap).
    let mut filtered: HashSet<u32> = HashSet::new();
    if !resume {
        rescan.store(false, Ordering::Relaxed);
        let start_usn = journal.map(|j| j.next_usn).unwrap_or(0);
        let t0 = Instant::now();
        shared.set_status(&key, format!("Reading {key} master file table…"));
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
        let progress = |done: u64, total: u64| {
            shared.set_status(&key, format!("Reading {key} master file table… {}%", done * 100 / total.max(1)));
        };
        let times = {
            let c = shared.config.read();
            (c.index_date_created, c.index_date_accessed)
        };
        // The index is built while the MFT is read: no copy of the whole table in between.
        let mut builder = ntfs::MftBuilder::new(letter, times);
        acc.read_mft(threads, &mut builder, &progress, stop).map_err(|e| format!("reading MFT failed: {e}"))?;
        let t_read = t0.elapsed();
        let mut built = builder.finish(acc.serial());
        if let Some(j) = journal {
            let v = &mut built.volumes[0];
            v.journal_id = j.id;
            v.next_usn = start_usn;
        }
        // Apply exclusions to the fresh build.
        if !excl.paths.is_empty() {
            let vid = built.volumes[0].id;
            let recs = excluded_records(&built, vid, &excl.paths);
            let ids: Vec<u32> = recs.keys().map(|&r| built.volumes[0].frn[r as usize]).collect();
            for id in ids {
                if id != NONE {
                    built.delete(id);
                }
            }
            built.delete_orphans();
            built.commit();
        }
        filtered = filter_build(&mut built, &excl);
        // Compact the standalone build (name order, each distinct name stored once) before it
        // joins the index.
        built.compact();
        built.shrink();
        let n = built.live();
        {
            let mut db = shared.db.write();
            db.absorb(built, existing);
        }
        shared.notify();
        log_info!("{key}: indexed {} entries in {:.2}s (MFT read+parse {:.2}s){how}", thousands(n as u64), t0.elapsed().as_secs_f64(), t_read.as_secs_f64());
        shared.health.scanned(&key, format!("master file table read in {}: {} entries", health::duration_text(t0.elapsed().as_secs_f64()), thousands(n as u64)));
    } else {
        log_info!("{key}: resuming from the saved USN journal position{how}");
        shared.health.scanned(&key, "resumed from the saved USN journal position".to_string());
    }
    shared.clear_status(&key);
    let Some(j) = journal else {
        while !stop() {
            if rescan.load(Ordering::Relaxed) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        return Ok(false);
    };
    let (vol_id, mut next_usn) = {
        let db = shared.db.read();
        let v = db.volume_by_path(&key).ok_or("volume vanished from index")?;
        (v.id, v.next_usn)
    };
    let (mut excluded, mut pending_excl) = {
        let db = shared.db.read();
        let all = excl.paths.clone();
        let found = excluded_records(&db, vol_id, &all);
        // Excluded folders not in the index (left out when it was built, or not created yet)
        // get their record when the folder is first seen in the journal.
        let pending: Vec<String> = all.iter().filter(|p| within(p, &key) && db.resolve_path(p).is_none()).cloned().collect();
        // On a journal resume the index may still hold folders excluded since: purge them.
        let stale: Vec<u32> = match db.volume(vol_id) {
            Some(v) => found.keys().filter_map(|&r| v.frn.get(r as usize).copied()).filter(|&id| id != NONE && db.is_live(id)).collect(),
            None => Vec::new(),
        };
        if !stale.is_empty() {
            drop(db);
            let mut w = shared.db.write();
            for id in stale {
                w.delete(id);
            }
            w.delete_orphans();
            w.commit();
            drop(w);
            shared.notify();
        }
        (found, pending)
    };
    let session_start = Instant::now();
    let mut rescan_due: Option<Instant> = None;
    loop {
        if stop() {
            return Ok(false);
        }
        if rescan_due.is_some_and(|t| Instant::now() >= t) {
            log_info!("{key}: a folder came back into the index (unhidden, renamed or moved out of an excluded folder); re-reading the MFT");
            rescan.store(true, Ordering::Relaxed);
        }
        if rescan.load(Ordering::Relaxed) {
            if let Some(v) = shared.db.write().volume_mut(vol_id) {
                v.complete = false;
            }
            return Ok(true);
        }
        match acc.usn_read(next_usn, j.id, 400) {
            Ok(usn::ReadResult::Timeout) => continue,
            Ok(usn::ReadResult::Records(nn, recs)) => {
                let (changed, cur) = gather_changes(&mut acc, j.id, &recs, nn, USN_GATHER, stop);
                let mut frns: Vec<u32> = changed.keys().copied().collect();
                frns.sort_unstable();
                next_usn = cur;
                if frns.is_empty() {
                    if let Some(v) = shared.db.write().volume_mut(vol_id) {
                        v.next_usn = cur;
                    }
                } else {
                    // The journal position is stored with the changes, under the same lock
                    // (taking it a second time made every search wait a second time).
                    let out = apply_ntfs_changes(shared, vol_id, &|need| acc.read_records(need), &frns, &changed, Some(cur), &mut excluded, &mut pending_excl, &mut filtered, &excl);
                    if out.need_rescan && rescan_due.is_none() {
                        // Coalesce, and never re-read the MFT more than once a minute.
                        let earliest = session_start + Duration::from_secs(60);
                        rescan_due = Some((Instant::now() + Duration::from_secs(10)).max(earliest));
                    }
                    shared.notify();
                }
            }
            Err(e) => {
                if let Some(v) = shared.db.write().volume_mut(vol_id) {
                    v.complete = false;
                }
                return Err(format!("USN journal read failed ({e}); re-indexing"));
            }
        }
    }
}

/// Where the journal loop reads changes from: `NtfsAccess` (tests put a script in its place).
trait ChangeSource {
    fn usn_read(&mut self, start: i64, journal_id: u64, wait_ms: u32) -> Result<usn::ReadResult, u32>;
    fn usn_cancel(&mut self);
}

impl ChangeSource for access::NtfsAccess {
    fn usn_read(&mut self, start: i64, journal_id: u64, wait_ms: u32) -> Result<usn::ReadResult, u32> {
        access::NtfsAccess::usn_read(self, start, journal_id, wait_ms)
    }
    fn usn_cancel(&mut self) {
        access::NtfsAccess::usn_cancel(self)
    }
}

/// How long the volume thread waits, once a change has arrived, for the ones that follow it
/// before applying them together.
///
/// Changes rarely come alone: saving one file is several journal records over some tens of
/// ms (created, written, renamed over the old one, closed), and a program at work touches
/// file after file. Every batch applied costs a write lock on the whole index, a commit (a
/// pass over the sorted list whenever something was deleted or renamed) and a refresh of the
/// window's results. Applied as they arrive, a steady 300 changes a second were 300 of those
/// a second; gathered for a tenth of a second they are 10, for the same changes.
const USN_GATHER: Duration = Duration::from_millis(100);

/// A journal read that returns this many records has more waiting behind it (a burst, or a
/// backlog after a start): no waiting then, the batch fills by itself.
const USN_BUSY: usize = 200;

/// A batch of changes: record number -> union of the reasons of its journal records, and the
/// journal position after them. `first` (ending at `next`) is what a waiting read returned;
/// after `wait` (see `USN_GATHER`), whatever else has arrived joins it, up to 100,000 records.
fn gather_changes(src: &mut dyn ChangeSource, journal_id: u64, first: &[usn::UsnRecord], next: i64, wait: Duration, stop: &dyn Fn() -> bool) -> (HashMap<u32, u32>, i64) {
    let mut changed: HashMap<u32, u32> = HashMap::new();
    let mut add = |recs: &[usn::UsnRecord]| {
        for r in recs {
            *changed.entry((r.frn & 0x0000_FFFF_FFFF_FFFF) as u32).or_insert(0) |= r.reason;
        }
        changed.len()
    };
    let mut n = add(first);
    let mut cur = next;
    if first.len() < USN_BUSY && !wait.is_zero() && !stop() {
        std::thread::sleep(wait);
    }
    while n < 100_000 && !stop() {
        match src.usn_read(cur, journal_id, 0) {
            Ok(usn::ReadResult::Records(n2, more)) if !more.is_empty() => {
                n = add(&more);
                cur = n2;
            }
            Ok(usn::ReadResult::Records(n2, _)) => {
                cur = n2.max(cur);
                break;
            }
            _ => {
                src.usn_cancel();
                break;
            }
        }
    }
    (changed, cur)
}

/// Why a parent directory record could not be mapped to an index entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Miss {
    /// Outside the indexed tree: excluded, NTFS metadata, or no longer in use.
    Outside,
    /// Couldn't be determined (read error, unsupported record layout): keep what we have.
    Unknown,
}

pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;

/// Current state of each changed record of a batch (None: not in use).
type Fetched = hashbrown::HashMap<u32, Option<ntfs::FullRecord>>;

/// Buffers of `NtfsApply::apply_state`, kept from one record to the next: it runs for every
/// changed record, and allocating them each time was half its cost.
#[derive(Default)]
struct ApplyScratch {
    /// (parent entry, index of the name in the record) of each name the record should have.
    want: Vec<(u32, usize)>,
    used: Vec<bool>,
    ids: Vec<u32>,
    keep: Vec<u32>,
    leftover: Vec<u32>,
}

struct NtfsApply<'a> {
    frn: crate::db::RecTable,
    links: crate::db::Links,
    fetched: Fetched,
    outcome: hashbrown::HashMap<u32, Miss>,
    /// Records of excluded folders -> their excluded path.
    excluded: &'a mut HashMap<u32, String>,
    /// Excluded paths whose folder record isn't known (not indexed, or doesn't exist).
    pending_excl: &'a mut Vec<String>,
    /// Folders left out by name/attribute rules.
    filtered: &'a mut HashSet<u32>,
    excl: &'a exclude::Excluder,
    /// USN reasons per changed record (to tell new folders from folders entering the tree).
    reasons: &'a HashMap<u32, u32>,
    root: u32,
    /// A directory was removed while children may still be attached: run an orphan sweep.
    orphans_possible: bool,
    /// An existing folder entered the indexed tree; its contents aren't in the index.
    need_rescan: bool,
    scratch: ApplyScratch,
    ids_tmp: Vec<u32>,
}

struct ApplyOutcome {
    need_rescan: bool,
}

impl<'a> NtfsApply<'a> {
    fn new(
        fetched: Fetched,
        reasons: &'a HashMap<u32, u32>,
        excluded: &'a mut HashMap<u32, String>,
        pending_excl: &'a mut Vec<String>,
        filtered: &'a mut HashSet<u32>,
        excl: &'a exclude::Excluder,
    ) -> NtfsApply<'a> {
        NtfsApply {
            frn: Default::default(),
            links: Default::default(),
            fetched,
            outcome: Default::default(),
            excluded,
            pending_excl,
            filtered,
            excl,
            reasons,
            root: NONE,
            orphans_possible: false,
            need_rescan: false,
            scratch: Default::default(),
            ids_tmp: Vec::new(),
        }
    }

    /// The live entries of a record into `out`. Returns whether the record has an entry in
    /// the hard link table (live or not).
    fn ids_of(&self, db: &Db, rec: u32, out: &mut Vec<u32>) -> bool {
        out.clear();
        if let Some(&id) = self.frn.get(rec as usize) {
            if id != NONE && db.is_live(id) {
                out.push(id);
            }
        }
        let more = self.links.get(rec);
        out.extend(more.iter().copied().filter(|&i| db.is_live(i)));
        !more.is_empty()
    }

    fn ensure_dir(&mut self, db: &mut Db, rec: u32, depth: u32) -> Result<u32, Miss> {
        if rec == ntfs::ROOT_RECORD {
            return Ok(self.root);
        }
        if rec < 16 {
            return Err(Miss::Outside);
        }
        // An excluded folder is outside, unless this batch changed its record (deleted and
        // reused, renamed): `apply` decides then.
        if (self.excluded.contains_key(&rec) || self.filtered.contains(&rec)) && !self.fetched.contains_key(&rec) {
            return Err(Miss::Outside);
        }
        if depth > 64 {
            return Err(Miss::Unknown);
        }
        if let Some(&id) = self.frn.get(rec as usize) {
            if id != NONE && db.is_live(id) && db.is_dir(id) {
                return Ok(id);
            }
        }
        match self.fetched.get(&rec) {
            Some(Some(fr)) if fr.is_dir => {
                self.apply(db, rec, depth + 1);
                if let Some(&id) = self.frn.get(rec as usize) {
                    if id != NONE && db.is_live(id) && db.is_dir(id) {
                        return Ok(id);
                    }
                }
                Err(self.outcome.get(&rec).copied().unwrap_or(Miss::Unknown))
            }
            Some(Some(_)) => Err(Miss::Outside), // parent is no longer a directory
            Some(None) => Err(Miss::Outside),    // parent record not in use any more
            None => Err(self.outcome.get(&rec).copied().unwrap_or(Miss::Unknown)),
        }
    }

    fn remove_all(&mut self, db: &mut Db, rec: u32, still_in_use: bool) {
        let mut ids = std::mem::take(&mut self.ids_tmp);
        let linked = self.ids_of(db, rec, &mut ids);
        for &id in &ids {
            // A directory leaving the tree (moved into an excluded folder, record reused) or
            // still holding sized children leaves orphans behind that must be swept.
            if db.is_dir(id) && (still_in_use || db.size(id) > 0) {
                self.orphans_possible = true;
            }
            db.delete(id);
        }
        self.ids_tmp = ids;
        if let Some(x) = self.frn.get_mut(rec as usize) {
            *x = NONE;
        }
        if linked {
            self.links.remove(rec);
        }
    }

    /// Apply the records of `recs` in order, until all are done or `pause(records done)` says
    /// to stop, and commit. Returns how many were applied; None if the volume is gone. With
    /// the last record, orphans are swept and `next_usn` is stored as the journal position.
    ///
    /// The index is consistent after every part (the caller may let readers in between two):
    /// entries are whole, the sorted list is committed, the record tables are in the volume.
    /// A record's parent is applied with it even when it comes later in the batch; what a part
    /// can leave for the next is what two journal batches could always leave: the files of a
    /// deleted folder, deleted a moment after it.
    fn apply_part(&mut self, db: &mut Db, vol_id: u32, recs: &[u32], next_usn: Option<i64>, pause: &dyn Fn(usize) -> bool) -> Option<usize> {
        let vi = db.volumes.iter().position(|v| v.id == vol_id)?;
        self.frn = std::mem::take(&mut db.volumes[vi].frn);
        self.links = std::mem::take(&mut db.volumes[vi].links);
        self.root = db.volumes[vi].root;
        let mut done = 0;
        while done < recs.len() {
            let r = recs[done];
            if r >= 16 {
                self.apply(db, r, 0);
            }
            done += 1;
            if done < recs.len() && pause(done) {
                break;
            }
        }
        db.volumes[vi].frn = std::mem::take(&mut self.frn);
        db.volumes[vi].links = std::mem::take(&mut self.links);
        if done == recs.len() {
            if self.orphans_possible {
                db.delete_orphans();
            }
            if let Some(usn) = next_usn {
                db.volumes[vi].next_usn = usn;
            }
        }
        db.commit();
        Some(done)
    }

    fn apply(&mut self, db: &mut Db, rec: u32, depth: u32) {
        let Some(state) = self.fetched.remove(&rec) else { return };
        // This call's buffers: a parent applied from within (see `ensure_dir`) starts its own.
        let mut s = std::mem::take(&mut self.scratch);
        self.apply_state(db, rec, depth, state, &mut s);
        self.scratch = s;
    }

    fn apply_state(&mut self, db: &mut Db, rec: u32, depth: u32, state: Option<ntfs::FullRecord>, s: &mut ApplyScratch) {
        if let Some(path) = self.excluded.get(&rec) {
            // Still the excluded folder? Once deleted, its record is soon reused for another
            // file or folder, which must not stay hidden; and the path is excluded again
            // whenever a folder appears there.
            let np = crate::util::normalize_folder_path(path);
            let last = np.rsplit('\\').next().unwrap_or("");
            let same = matches!(&state, Some(fr) if fr.is_dir && (fr.names.is_empty() || fr.names.iter().any(|(_, _, n)| eq_fold(n.as_bytes(), last.as_bytes()))));
            if same {
                self.remove_all(db, rec, true);
                self.outcome.insert(rec, Miss::Outside);
                return;
            }
            if let Some(path) = self.excluded.remove(&rec) {
                self.pending_excl.push(path);
            }
        }
        let fr = match state {
            None => {
                self.remove_all(db, rec, false);
                self.outcome.insert(rec, Miss::Outside);
                return;
            }
            Some(fr) => fr,
        };
        if fr.names.is_empty() {
            // In use but no readable names (e.g. names in an unsupported attribute layout):
            // keep the current entries rather than dropping a live file.
            self.outcome.insert(rec, Miss::Unknown);
            return;
        }
        if fr.is_dir && self.excl.has_entry_rules() {
            if fr.names.iter().all(|(_, _, n)| self.excl.excludes(n, fr.flags)) {
                self.filtered.insert(rec);
                self.remove_all(db, rec, true);
                self.outcome.insert(rec, Miss::Outside);
                return;
            }
            self.filtered.remove(&rec);
        }
        s.want.clear();
        let mut unknown = false;
        for (i, (prec, _pseq, name)) in fr.names.iter().enumerate() {
            if !fr.is_dir && self.excl.has_entry_rules() && self.excl.excludes(name, fr.flags) {
                continue;
            }
            match self.ensure_dir(db, *prec, depth) {
                Ok(pid) => {
                    if !s.want.iter().any(|&(p, j)| p == pid && fr.names[j].2 == *name) {
                        s.want.push((pid, i));
                    }
                }
                Err(Miss::Unknown) => unknown = true,
                Err(Miss::Outside) => {}
            }
        }
        if s.want.is_empty() {
            if unknown {
                self.outcome.insert(rec, Miss::Unknown);
            } else {
                // Every name now lives outside the indexed tree (moved to an excluded folder…).
                self.remove_all(db, rec, true);
                self.outcome.insert(rec, Miss::Outside);
            }
            return;
        }
        if fr.is_dir && !self.pending_excl.is_empty() {
            // A folder at an excluded path (seen for the first time since the index was built
            // without it, created there, or renamed or moved there): exclude its record from
            // now on instead of indexing it.
            let mut full = String::new();
            let hit = s.want.iter().find_map(|&(p, j)| {
                db.path_into(p, &mut full);
                full.push('\\');
                full.push_str(&fr.names[j].2);
                self.pending_excl.iter().position(|x| eq_fold(crate::util::normalize_folder_path(x).as_bytes(), full.as_bytes()))
            });
            if let Some(i) = hit {
                let path = self.pending_excl.swap_remove(i);
                self.excluded.insert(rec, path);
                self.remove_all(db, rec, true);
                self.outcome.insert(rec, Miss::Outside);
                return;
            }
        }
        s.keep.clear();
        s.leftover.clear();
        s.used.clear();
        s.used.resize(s.want.len(), false);
        let linked = self.ids_of(db, rec, &mut s.ids);
        for &id in &s.ids {
            if db.is_dir(id) != fr.is_dir {
                // File <-> directory change (record reused): replace the entry outright so
                // folder-size accounting doesn't drift.
                if db.is_dir(id) {
                    self.orphans_possible = true;
                }
                db.delete(id);
                continue;
            }
            let pos = (0..s.want.len()).find(|&i| {
                let (p, j) = s.want[i];
                !s.used[i] && db.parent(id) == p && db.name_bytes(id) == fr.names[j].2.as_bytes()
            });
            match pos {
                Some(i) => {
                    s.used[i] = true;
                    s.keep.push(id);
                }
                None => s.leftover.push(id),
            }
        }
        for (i, &(p, j)) in s.want.iter().enumerate() {
            if s.used[i] {
                continue;
            }
            let n = &fr.names[j].2;
            if let Some(id) = s.leftover.pop() {
                db.set_parent(id, p);
                db.rename(id, n);
                s.keep.push(id);
            } else {
                let id = db.add(p, n, fr.size, fr.flags, fr.mtime);
                if id != NONE {
                    s.keep.push(id);
                    // A folder that wasn't just created (unhidden, renamed or moved in from an
                    // excluded folder) brings contents the journal won't report.
                    if fr.is_dir && !self.reasons.get(&rec).is_some_and(|r| r & USN_REASON_FILE_CREATE != 0) {
                        self.need_rescan = true;
                    }
                }
            }
        }
        for &id in &s.leftover {
            if db.is_dir(id) {
                self.orphans_possible = true;
            }
            db.delete(id);
        }
        for &id in &s.keep {
            db.set_meta(id, fr.size, fr.flags, fr.mtime);
            db.set_extra_times(id, fr.ctime, fr.atime);
        }
        if self.frn.len() <= rec as usize {
            self.frn.resize(rec as usize + 1, NONE);
        }
        self.frn[rec as usize] = s.keep.first().copied().unwrap_or(NONE);
        // (Nearly every record has one name and no entry in the hard link table.)
        if linked || s.keep.len() > 1 {
            self.links.set(rec, s.keep.get(1..).unwrap_or(&[]));
        }
    }
}

/// Reads the current state of MFT records (None: not in use); records that couldn't be read
/// are left out.
type RecordStates<'a> = dyn Fn(&[u32]) -> Vec<(u32, Option<ntfs::FullRecord>)> + 'a;

/// While a search waits for the index, a batch of changes is applied in parts of at least this
/// long, with the search let in between two parts.
const APPLY_PART: Duration = Duration::from_millis(2);

/// Apply a batch of changed MFT records, and store `next_usn` (the journal position after
/// them) with them.
#[allow(clippy::too_many_arguments)]
fn apply_ntfs_changes(
    shared: &Shared,
    vol_id: u32,
    read: &RecordStates,
    recs: &[u32],
    reasons: &HashMap<u32, u32>,
    next_usn: Option<i64>,
    excluded: &mut HashMap<u32, String>,
    pending_excl: &mut Vec<String>,
    filtered: &mut HashSet<u32>,
    excl: &exclude::Excluder,
) -> ApplyOutcome {
    let none = || ApplyOutcome { need_rescan: false };
    // Read current record states without holding the index lock; pull in unknown parents.
    let mut fetched = Fetched::with_capacity(recs.len());
    let mut need: Vec<u32> = recs.iter().copied().filter(|&r| r >= 16).collect();
    let mut rounds = 0;
    while !need.is_empty() && rounds < 64 {
        rounds += 1;
        for (r, x) in read(&need) {
            fetched.insert(r, x);
        }
        let db = shared.db.read();
        let Some(v) = db.volume(vol_id) else { return none() };
        let mut next = Vec::new();
        for &r in &need {
            if let Some(Some(fr)) = fetched.get(&r) {
                for (p, _, _) in &fr.names {
                    let p = *p;
                    if p < 16 || excluded.contains_key(&p) || filtered.contains(&p) || fetched.contains_key(&p) {
                        continue;
                    }
                    let known = v.frn.get(p as usize).is_some_and(|&id| id != NONE && db.is_live(id));
                    if !known {
                        next.push(p);
                    }
                }
            }
        }
        next.sort_unstable();
        next.dedup();
        need = next;
    }
    let mut ctx = NtfsApply::new(fetched, reasons, excluded, pending_excl, filtered, excl);
    let mut rest = recs;
    let mut db = shared.db.write();
    loop {
        // A burst is 100,000 records and tens of ms of work. Searches, and the painting of the
        // result list (which gives up after 25 ms), shouldn't wait that long: once one waits
        // and this part has had its time, the rest is left for after it.
        let since = Instant::now();
        let pause = |done: usize| done.is_multiple_of(256) && shared.readers_waiting() && since.elapsed() >= APPLY_PART;
        let Some(done) = ctx.apply_part(&mut db, vol_id, rest, next_usn, &pause) else { break };
        rest = &rest[done..];
        if rest.is_empty() {
            break;
        }
        // The part is committed and the record tables are back in the volume, so whatever
        // happens to the index meanwhile (a compaction renumbers every entry) covers them.
        parking_lot::RwLockWriteGuard::bump(&mut db);
    }
    ApplyOutcome { need_rescan: ctx.need_rescan }
}

/// Apply a batch of changed records (`reasons`: record -> USN reasons) whose current states
/// come from `read`, with no exclusions: what a volume thread does with a journal batch, for
/// benchmarks. Returns whether the MFT must be read again.
#[doc(hidden)]
pub fn apply_batch(shared: &Shared, vol_id: u32, reasons: &HashMap<u32, u32>, read: &RecordStates) -> bool {
    let mut recs: Vec<u32> = reasons.keys().copied().collect();
    recs.sort_unstable();
    let excl = exclude::Excluder::default();
    apply_ntfs_changes(shared, vol_id, read, &recs, reasons, None, &mut HashMap::new(), &mut Vec::new(), &mut HashSet::new(), &excl).need_rescan
}

/// Apply the fetched states of a batch of changed records to the index, in one go.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn apply_fetched(
    db: &mut Db,
    vol_id: u32,
    recs: &[u32],
    fetched: Fetched,
    reasons: &HashMap<u32, u32>,
    excluded: &mut HashMap<u32, String>,
    pending_excl: &mut Vec<String>,
    filtered: &mut HashSet<u32>,
    excl: &exclude::Excluder,
) -> ApplyOutcome {
    let mut ctx = NtfsApply::new(fetched, reasons, excluded, pending_excl, filtered, excl);
    ctx.apply_part(db, vol_id, recs, None, &|_| false);
    ApplyOutcome { need_rescan: ctx.need_rescan }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    /// While a long read (writing the index file) holds the index and an indexer waits to
    /// change it, searches still get in; without a long read they queue behind the indexer.
    #[test]
    fn searches_pass_a_waiting_indexer_during_a_save() {
        let shared = Shared::new(std::env::temp_dir(), Config::default(), Db::new());
        let save = shared.db.read();
        let long = shared.long_read();
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let _w = shared.db.write();
            });
            // Wait until the writer waits (then a plain reader is turned away).
            let start = Instant::now();
            while shared.db.try_read().is_some() && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!writer.is_finished());
            assert!(shared.db.try_read().is_none(), "a plain reader queues behind the waiting writer");
            let t = Instant::now();
            let reader = s.spawn(|| shared.read_db().len());
            let _ = reader.join().unwrap();
            assert!(t.elapsed() < Duration::from_secs(2));
            assert!(shared.try_read_db().is_some());
            assert!(shared.try_read_db_for(Duration::from_millis(10)).is_some());
            drop(long);
            drop(save);
            writer.join().unwrap();
        });
        assert_eq!(shared.long_reads.load(Ordering::Relaxed), 0);
    }

    /// A reader held up by a change to the index is counted as waiting, and gets in when the
    /// writer yields (as the NTFS journal apply does between two parts of a batch).
    #[test]
    fn waiting_readers_are_counted_and_let_in() {
        let shared = Shared::new(std::env::temp_dir(), Config::default(), Db::new());
        assert!(shared.read_db().is_empty() && !shared.readers_waiting(), "no waiting without a writer");
        let mut w = shared.db.write();
        // Giving up after a while is waiting too, but only that long.
        assert!(shared.try_read_db_for(Duration::from_millis(20)).is_none());
        assert!(!shared.readers_waiting());
        std::thread::scope(|s| {
            let reader = s.spawn(|| shared.read_db().len());
            let start = Instant::now();
            while !shared.readers_waiting() && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(shared.readers_waiting());
            w.add_volume(VolKind::Folder, r"C:\x");
            // (The reader may be counted a moment before it actually waits on the lock.)
            while !reader.is_finished() {
                parking_lot::RwLockWriteGuard::bump(&mut w);
                std::thread::yield_now();
            }
            assert_eq!(reader.join().unwrap(), 1);
        });
        assert!(!shared.readers_waiting());
        assert_eq!(w.len(), 1);
    }
}

#[cfg(test)]
mod ntfs_tests {
    use super::*;
    use crate::db::f;

    fn rec(dir: bool, names: &[(u32, &str)]) -> Option<ntfs::FullRecord> {
        let names = names.iter().map(|(p, n)| (*p, 1, n.to_string())).collect();
        Some(ntfs::FullRecord { seq: 1, is_dir: dir, size: 10, mtime: 0, ctime: 0, atime: 0, flags: if dir { f::DIR } else { 0 }, names })
    }

    /// An NTFS volume "C:" with entries (record, parent record, name, is_dir).
    fn volume(entries: &[(u32, u32, &str, bool)]) -> (Db, u32) {
        let mut db = Db::new();
        let vid = db.add_volume(VolKind::Ntfs, "C:");
        let mut frn = vec![NONE; 64];
        frn[ntfs::ROOT_RECORD as usize] = db.volume(vid).unwrap().root;
        for &(r, p, name, dir) in entries {
            frn[r as usize] = db.add(frn[p as usize], name, 10, if dir { f::DIR } else { 0 }, 0);
        }
        db.volume_mut(vid).unwrap().frn = frn.into();
        db.commit();
        (db, vid)
    }

    struct Excl {
        excluded: HashMap<u32, String>,
        pending: Vec<String>,
    }

    /// Apply one journal batch: `changed` records (those in `created` were created), with
    /// `states` holding their current state and that of parents fetched along. Returns
    /// whether the MFT must be re-read.
    fn batch(db: &mut Db, vid: u32, x: &mut Excl, changed: &[u32], created: &[u32], states: Vec<(u32, Option<ntfs::FullRecord>)>) -> bool {
        let reasons: HashMap<u32, u32> = changed.iter().map(|&r| (r, if created.contains(&r) { USN_REASON_FILE_CREATE } else { 0x1000 })).collect();
        let excl = exclude::Excluder::default();
        apply_fetched(db, vid, changed, states.into_iter().collect(), &reasons, &mut x.excluded, &mut x.pending, &mut HashSet::new(), &excl).need_rescan
    }

    #[test]
    fn excluded_folder_seen_in_journal_stays_out_without_rescan() {
        // The build left C:\Temp (record 30) out, so its record isn't known yet.
        let (mut db, vid) = volume(&[(20, 5, "Users", true)]);
        let mut x = Excl { excluded: HashMap::new(), pending: vec![r"C:\Temp".into()] };
        // A file is created in it; its unknown parent folder is fetched along.
        let rescan = batch(&mut db, vid, &mut x, &[40], &[40], vec![(40, rec(false, &[(30, "a.tmp")])), (30, rec(true, &[(5, "Temp")]))]);
        assert!(!rescan, "a change inside an excluded folder must not re-read the MFT");
        assert_eq!(x.excluded.get(&30).map(|s| s.as_str()), Some(r"C:\Temp"));
        assert!(x.pending.is_empty());
        assert_eq!(db.resolve_path(r"C:\Temp"), None);
        // Later changes in it are left out right away.
        assert!(!batch(&mut db, vid, &mut x, &[41], &[41], vec![(41, rec(false, &[(30, "b.tmp")]))]));
        assert_eq!(db.live(), 2);
    }

    #[test]
    fn reused_record_of_excluded_folder_is_indexed() {
        let (mut db, vid) = volume(&[(20, 5, "Users", true)]);
        let mut x = Excl { excluded: HashMap::from([(30, r"C:\Temp".to_string())]), pending: Vec::new() };
        batch(&mut db, vid, &mut x, &[30], &[], vec![(30, None)]); // C:\Temp deleted
        assert!(x.excluded.is_empty());
        assert_eq!(x.pending, [r"C:\Temp"]);
        // NTFS hands its record to the next new file.
        batch(&mut db, vid, &mut x, &[30], &[30], vec![(30, rec(false, &[(20, "new.txt")]))]);
        assert!(db.resolve_path(r"C:\Users\new.txt").is_some());
        // A folder created at the excluded path again is excluded again.
        assert!(!batch(&mut db, vid, &mut x, &[31], &[31], vec![(31, rec(true, &[(5, "Temp")]))]));
        assert_eq!(db.resolve_path(r"C:\Temp"), None);
        assert!(x.excluded.contains_key(&31));
    }

    #[test]
    fn folder_renamed_to_excluded_path_leaves_index() {
        let (mut db, vid) = volume(&[(50, 5, "foo", true), (51, 50, "x", false)]);
        let mut x = Excl { excluded: HashMap::new(), pending: vec![r"C:\temp\".into()] };
        batch(&mut db, vid, &mut x, &[50], &[], vec![(50, rec(true, &[(5, "Temp")]))]);
        assert_eq!(db.live(), 1, "the folder and its contents are excluded");
        assert!(x.excluded.contains_key(&50));
        // Renamed away again: indexed, and its contents (not in the journal) need a re-read.
        assert!(batch(&mut db, vid, &mut x, &[50], &[], vec![(50, rec(true, &[(5, "bar")]))]));
        assert!(db.resolve_path(r"C:\bar").is_some());
        assert_eq!(x.pending, [r"C:\temp\"]);
    }

    #[test]
    fn a_batch_applied_in_parts_gives_the_same_index() {
        // One batch: a file moved into a folder created later in the batch, a folder deleted
        // before its file, a new file with two names, a file written to.
        let changed = [21u32, 22, 23, 24, 30, 31, 32];
        let created = [30u32, 31, 32];
        let run = |in_parts: bool| {
            let (mut db, vid) = volume(&[(20, 5, "Users", true), (21, 20, "old.txt", false), (22, 20, "gone", true), (23, 22, "x.bin", false), (24, 20, "log", false)]);
            let mut written = rec(false, &[(20, "log")]);
            written.as_mut().unwrap().size = 500;
            let fetched: Fetched = [
                (21, rec(false, &[(31, "moved.txt")])),
                (22, None),
                (23, None),
                (24, written),
                (30, rec(false, &[(31, "new.txt")])),
                (31, rec(true, &[(20, "newdir")])),
                (32, rec(false, &[(31, "b"), (20, "b-link")])),
            ]
            .into_iter()
            .collect();
            let reasons: HashMap<u32, u32> = changed.iter().map(|&r| (r, if created.contains(&r) { USN_REASON_FILE_CREATE } else { 0x1000 })).collect();
            let (mut excluded, mut pending, mut filtered) = (HashMap::new(), Vec::new(), HashSet::new());
            let excl = exclude::Excluder::default();
            let mut ctx = NtfsApply::new(fetched, &reasons, &mut excluded, &mut pending, &mut filtered, &excl);
            let mut rest = &changed[..];
            let mut parts = 0;
            while !rest.is_empty() {
                assert_eq!(db.volume(vid).unwrap().next_usn, 0, "the journal position moves with the last part only");
                // A part per record, and between two parts the worst that can happen to the
                // index while readers are let in: a compaction, which renumbers every entry.
                let done = ctx.apply_part(&mut db, vid, rest, Some(77), &|_| in_parts).unwrap();
                rest = &rest[done..];
                parts += 1;
                if in_parts {
                    assert!(db.by_name.windows(2).all(|w| db.cmp_ids(w[0], w[1]) == std::cmp::Ordering::Less), "committed after every part");
                    db.compact();
                }
            }
            assert_eq!(parts, if in_parts { changed.len() } else { 1 });
            assert!(!ctx.need_rescan);
            let v = db.volume(vid).unwrap();
            assert_eq!(v.next_usn, 77);
            let mut entries: Vec<(String, u64)> = db.by_name.iter().map(|&i| (db.path(i), db.size(i))).collect();
            entries.sort();
            // Which entry each record leads to.
            let of_record: Vec<Vec<String>> = (16..40u32)
                .map(|r| {
                    let mut names: Vec<String> = std::iter::once(&v.frn[r as usize]).chain(v.links.get(r)).filter(|&&i| i != NONE).map(|&i| db.path(i)).collect();
                    names.sort();
                    names
                })
                .collect();
            (entries, of_record)
        };
        let (entries, of_record) = run(false);
        let paths: Vec<&str> = entries.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(paths, ["C:", r"C:\Users", r"C:\Users\b-link", r"C:\Users\log", r"C:\Users\newdir", r"C:\Users\newdir\b", r"C:\Users\newdir\moved.txt", r"C:\Users\newdir\new.txt"]);
        assert_eq!(entries[0].1, 500 + 4 * 10, "folder sizes follow");
        assert_eq!(of_record[32 - 16], [r"C:\Users\b-link", r"C:\Users\newdir\b"]);
        assert_eq!(run(true), (entries, of_record));
    }

    /// A journal that hands out prepared reads, then says there is nothing more.
    struct Script {
        reads: std::collections::VecDeque<Result<usn::ReadResult, u32>>,
        asked: Vec<(i64, u32)>,
        cancelled: u32,
    }

    impl ChangeSource for Script {
        fn usn_read(&mut self, start: i64, _journal_id: u64, wait_ms: u32) -> Result<usn::ReadResult, u32> {
            self.asked.push((start, wait_ms));
            self.reads.pop_front().unwrap_or(Ok(usn::ReadResult::Records(start, Vec::new())))
        }
        fn usn_cancel(&mut self) {
            self.cancelled += 1;
        }
    }

    fn change(rec: u32, reason: u32) -> usn::UsnRecord {
        // (The high 16 bits of a file reference are the record's sequence number.)
        usn::UsnRecord { frn: (9u64 << 48) | rec as u64, reason }
    }

    #[test]
    fn changes_are_gathered_into_one_batch() {
        let script = |reads: Vec<Result<usn::ReadResult, u32>>| Script { reads: reads.into(), asked: Vec::new(), cancelled: 0 };
        let records = |next: i64, recs: Vec<usn::UsnRecord>| Ok(usn::ReadResult::Records(next, recs));
        // A file is created; while the thread waits a moment, it is written and closed and
        // another one appears: all of it is one batch, each record once with all its reasons.
        let mut src = script(vec![records(200, vec![change(40, 0x2), change(41, 0x100)]), records(300, vec![change(40, 0x8000_0000)])]);
        let t = Instant::now();
        let (changed, cur) = gather_changes(&mut src, 7, &[change(40, 0x100)], 100, Duration::from_millis(30), &|| false);
        assert!(t.elapsed() >= Duration::from_millis(30), "waited for what follows");
        assert_eq!(changed, HashMap::from([(40, 0x8000_0102), (41, 0x100)]));
        assert_eq!(cur, 300);
        // Every further read continues where the last ended, without waiting.
        assert_eq!(src.asked, [(100, 0), (200, 0), (300, 0)]);
        assert_eq!(src.cancelled, 0);
        // A read that fails ends the batch with what there is (and gives the request up).
        let mut src = script(vec![records(200, vec![change(41, 1)]), Err(5), records(900, vec![change(42, 1)])]);
        let (changed, cur) = gather_changes(&mut src, 7, &[change(40, 1)], 100, Duration::ZERO, &|| false);
        assert_eq!((changed.len(), cur, src.cancelled), (2, 200, 1));
        // A full read means more is waiting already: no pause, and the batch ends at 100,000
        // records even if the journal never runs dry.
        let full: Vec<usn::UsnRecord> = (0..USN_BUSY as u32).map(|i| change(1000 + i, 1)).collect();
        let endless = (1..200i64).map(|k| records(100 + k, (0..1000u32).map(|i| change(k as u32 * 1000 + i + 5000, 1)).collect())).collect();
        let mut src = script(endless);
        let t = Instant::now();
        let (changed, cur) = gather_changes(&mut src, 7, &full, 100, Duration::from_secs(30), &|| false);
        assert!(t.elapsed() < Duration::from_secs(10));
        assert!((100_000..101_000).contains(&changed.len()), "{}", changed.len());
        assert_eq!(cur, 100 + src.asked.len() as i64);
        // Nothing is read once the task is told to stop.
        let mut src = script(vec![records(200, vec![change(41, 1)])]);
        let (changed, cur) = gather_changes(&mut src, 7, &[change(40, 1)], 100, Duration::from_secs(30), &|| true);
        assert_eq!((changed.len(), cur, src.asked.len()), (1, 100, 0));
    }

    #[test]
    fn resume_needs_unpurged_journal() {
        let j = usn::Journal { id: 7, first_usn: 5000, next_usn: 9000, lowest_valid: 0 };
        assert!(journal_resumable(&j, 7, 5000));
        assert!(journal_resumable(&j, 7, 9000));
        // The journal wrapped while the app was closed: records 4000..5000 are gone.
        assert!(!journal_resumable(&j, 7, 4000));
        assert!(!journal_resumable(&j, 8, 6000)); // another journal instance
        assert!(!journal_resumable(&j, 7, 9001));
    }
}

// ------------------------------------------------------------------ folder volumes

/// Is the daily rescan at `at` (minutes after local midnight) due? `last_scan_unix` is the
/// wall-clock time of the last full scan and `now` = (unix seconds, local minutes after
/// midnight). Wall-clock based, so a scan missed while the PC slept runs on wake-up.
fn daily_due(at: Option<u16>, last_scan_unix: u64, now: Option<(u64, u16)>) -> bool {
    let (Some(at), Some((now_unix, now_min))) = (at, now) else { return false };
    // Minutes since the most recent occurrence of `at` (today, or yesterday if not yet today).
    let ago = if now_min >= at { (now_min - at) as u64 } else { now_min as u64 + 1440 - at as u64 };
    let occurrence = now_unix.saturating_sub(ago * 60 + 59);
    last_scan_unix < occurrence
}

fn local_minutes_now() -> Option<(u64, u16)> {
    let now = crate::util::now_unix();
    let t = crate::util::unix_to_local(now as u32)?;
    Some((now, t.wHour * 60 + t.wMinute))
}

/// What kind of folder scan is needed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Want {
    /// Catch up after a gap without live monitoring (startup, notification overflow, watcher
    /// restart): a quick scan when enabled.
    CatchUp,
    /// List everything (nightly/periodic rescans, "Rescan now").
    Full,
    /// The volume was never indexed completely: start or resume the first scan.
    Initial,
}

/// Combine a pending request with a new one (the more thorough wins).
fn want(pending: Option<Want>, new: Want) -> Option<Want> {
    Some(pending.map_or(new, |p| p.max(new)))
}

#[allow(clippy::too_many_arguments)]
fn folder_task(shared: &Shared, path: &str, monitor: bool, rescan_minutes: u32, rescan_at: Option<u16>, network: bool, stop: &(dyn Fn() -> bool + Sync), rescan: &AtomicBool) {
    let key = path.to_string();
    // Listing buffers start at 64 KB and grow to this for big folders (fewer round trips).
    let max_buf = if network { 1 << 20 } else { 256 << 10 };
    // Settings that can change at runtime are re-read for every scan / event batch.
    let threads_now = || {
        let c = shared.config.read();
        (if network { c.network_threads } else { c.local_threads }) as usize
    };
    let exclude_now = || exclude::Excluder::from_config(&shared.config.read());
    let rescan_on_start = shared.config.read().rescan_folders_on_start;
    let (vol_id, mut need) = {
        let mut db = shared.db.write();
        let found = db.volume_by_path(path).map(|v| (v.id, v.kind, v.complete));
        match found {
            Some((id, kind, complete)) => {
                if kind != VolKind::Folder {
                    // e.g. an NTFS volume indexed earlier while elevated: keep entries, rescan as folder
                    if let Some(v) = db.volume_mut(id) {
                        v.kind = VolKind::Folder;
                        v.frn = Default::default();
                        v.links.clear();
                        v.complete = false;
                    }
                    db.invalidate_children(); // the child table only covers folder volumes
                    (id, Some(Want::Initial))
                } else if !complete {
                    (id, Some(Want::Initial))
                } else {
                    (id, if rescan_on_start { Some(Want::CatchUp) } else { None })
                }
            }
            None => (db.add_volume(VolKind::Folder, path), Some(Want::Initial)),
        }
    };
    let root_of = || {
        let db = shared.db.read();
        db.volume(vol_id).map(|v| (v.root, db.epoch, v.complete, v.last_scan))
    };
    // ReadDirectoryChangesW unsupported (some NAS / WebDAV): fall back to periodic rescans.
    let unsupported = |e: u32| matches!(e, 1 | 50 | 87 | 120);
    let mut monitor_ok = monitor;
    let interval = |monitor_ok: bool| -> Option<Duration> {
        if rescan_minutes > 0 {
            Some(Duration::from_secs(rescan_minutes as u64 * 60))
        } else if monitor && !monitor_ok {
            Some(Duration::from_secs(3600))
        } else {
            None
        }
    };
    let mut last_scan = Instant::now();
    // The last full (or first) scan: periodic rescans count from it, not from quick checks
    // (else a share that overflows more often than the period would never get one).
    let mut last_full = Instant::now();
    // Wall-clock time of the last complete full scan (persisted in the index) for daily rescans.
    let mut last_scan_wall = shared.db.read().volume(vol_id).map(|v| v.last_scan).unwrap_or(0);
    if last_scan_wall == 0 {
        last_scan_wall = crate::util::now_unix();
    }
    let mut retry = Duration::from_secs(15);
    let mut watcher: Option<watch::WatchSet> = None;
    let mut watch_retry_at = Instant::now();
    let mut watch_delay = Duration::from_secs(10);
    let mut overflow_rescan_at: Option<Instant> = None;
    let mut initial_retry_at: Option<Instant> = None;
    // Top-level folders whose own watch lost changes: when each was last checked, and checks
    // postponed because the folder was checked moments ago (churn during that check).
    let mut folder_checked: HashMap<String, Instant> = HashMap::new();
    let mut folder_delayed: Vec<(String, Instant)> = Vec::new();
    let mut misses = Misses::default();
    if !monitor {
        shared.health.watching(&key, "not followed: live monitoring is off for this folder");
    }
    loop {
        if stop() {
            return;
        }
        // Arm the watcher *before* scanning, so changes made while the scan runs are kept.
        if monitor_ok && watcher.is_none() && Instant::now() >= watch_retry_at {
            match watch::WatchSet::open(path, network, &key, shared.list_compat(path)) {
                Ok(w) => {
                    if w.split_count() > 0 {
                        log_info!("{key}: watching {} top-level folders separately", w.split_count());
                    }
                    shared.health.watching(
                        &key,
                        match w.split_count() {
                            0 => "live".to_string(),
                            n => format!("live, {n} top-level folders watched separately"),
                        },
                    );
                    watcher = Some(w);
                    watch_delay = Duration::from_secs(10);
                }
                Err(e) if unsupported(e) => {
                    monitor_ok = false;
                    let mins = interval(false).map(|d| d.as_secs() / 60).unwrap_or(60);
                    log_warn!("{key}: change notifications are not supported (error {e}); rescanning every {mins} min instead");
                    shared.health.watching(&key, format!("the server doesn't report changes (error {e}); a full rescan every {mins} min instead"));
                }
                Err(e) => {
                    shared.health.watching(&key, format!("can't be watched yet (error {e}); trying again in {} s", watch_delay.as_secs()));
                    watch_retry_at = Instant::now() + watch_delay;
                    watch_delay = (watch_delay * 2).min(Duration::from_secs(600));
                    log_warn!("{key}: cannot watch for changes yet (error {e})");
                }
            }
        }
        if rescan.swap(false, Ordering::Relaxed) {
            need = want(need, Want::Full);
        }
        if let Some(w) = need.take() {
            overflow_rescan_at = None;
            folder_delayed.clear(); // covered by this scan
            let Some((root, epoch, complete, since)) = root_of() else { return };
            let mode = if !complete {
                walk::ScanMode::Resume
            } else {
                match w {
                    Want::CatchUp if shared.config.read().quick_rescans && since > 0 => walk::ScanMode::Quick { since },
                    _ => walk::ScanMode::Full,
                }
            };
            let t0 = Instant::now();
            let t0_wall = crate::util::now_unix();
            shared.set_status(&key, if matches!(mode, walk::ScanMode::Quick { .. }) { format!("Checking {key} for changes…") } else { format!("Indexing {key}…") });
            let ex = exclude_now();
            let params = walk::ScanParams { threads: threads_now(), max_buf, mode, adaptive: network, exclude: &ex, status_key: &key };
            let r = walk::scan_tree(shared, root, epoch, path, &params, stop);
            if let Some(e) = r.root_error {
                if let Some(v) = shared.db.write().volume_mut(vol_id) {
                    v.online = false;
                }
                watcher = None; // the root is gone; re-create the watch once it's back
                log_warn!("{key}: unreachable (error {e}); keeping previous index, retry in {}s", retry.as_secs());
                shared.set_status(&key, format!("{key}: offline (error {e})"));
                shared.health.problem(&key, Some(format!("can't be read: {} Trying again in {} s.", std::io::Error::from_raw_os_error(e as i32), retry.as_secs())));
                sleep_until(stop, retry);
                retry = (retry * 2).min(Duration::from_secs(600));
                need = want(need, w);
                continue;
            }
            if r.completed {
                let full_kind = !matches!(mode, walk::ScanMode::Quick { .. });
                let finished = r.failed == 0;
                {
                    let mut db = shared.db.write();
                    if let Some(v) = db.volume_mut(vol_id) {
                        v.online = true;
                        // A first scan with folders still unreadable stays incomplete (it
                        // resumes later); rescans of a complete volume keep it complete.
                        if full_kind && (finished || v.complete) {
                            v.complete = true;
                            // The scan's *start*: quick scans re-read folders changed after it.
                            v.last_scan = t0_wall;
                        }
                    }
                }
                if full_kind {
                    last_scan_wall = t0_wall;
                }
                let kind = match mode {
                    walk::ScanMode::Full => "full scan",
                    walk::ScanMode::Quick { .. } => "quick check",
                    walk::ScanMode::Resume => "first scan",
                };
                let mut extra = String::new();
                if r.skipped > 0 {
                    extra.push_str(&format!(", {} folders unchanged or already done", thousands(r.skipped)));
                }
                if r.failed > 0 {
                    extra.push_str(&format!(", {} folders unreadable", thousands(r.failed)));
                }
                if params.adaptive {
                    extra.push_str(&format!(", up to {} parallel requests", r.peak_parallel));
                }
                log_info!(
                    "{key}: {kind}: {} entries, {} folders read in {:.2}s ({} errors, {} removed{extra})",
                    thousands(r.entries),
                    thousands(r.dirs),
                    t0.elapsed().as_secs_f64(),
                    r.errors,
                    r.removed
                );
                shared.health.scanned(
                    &key,
                    format!(
                        "{kind} in {}: {} entries, {} folders read ({} errors, {} removed{extra})",
                        health::duration_text(t0.elapsed().as_secs_f64()),
                        thousands(r.entries),
                        thousands(r.dirs),
                        r.errors,
                        r.removed
                    ),
                );
                if mode == walk::ScanMode::Resume && !finished {
                    log_warn!("{key}: {} folders couldn't be read; the first scan continues with them in 10 minutes", r.failed);
                    initial_retry_at = Some(Instant::now() + Duration::from_secs(600));
                }
                shared.notify();
            }
            last_scan = Instant::now();
            if !matches!(mode, walk::ScanMode::Quick { .. }) {
                last_full = last_scan;
            }
            retry = Duration::from_secs(15);
        }
        let due = |last: Instant, wall: u64, ok: bool| interval(ok).is_some_and(|d| last.elapsed() >= d) || daily_due(rescan_at, wall, local_minutes_now());
        let Some(wt) = watcher.as_mut() else {
            // No live monitoring: wait for a periodic rescan, a request, or a watcher retry.
            while !stop()
                && !due(last_full, last_scan_wall, monitor_ok)
                && !rescan.load(Ordering::Relaxed)
                && !initial_retry_at.is_some_and(|t| Instant::now() >= t)
                && !(monitor_ok && Instant::now() >= watch_retry_at)
            {
                std::thread::sleep(Duration::from_millis(300));
            }
            if due(last_full, last_scan_wall, monitor_ok) {
                need = want(need, Want::Full);
            }
            if initial_retry_at.is_some_and(|t| Instant::now() >= t) {
                initial_retry_at = None;
                need = want(need, Want::Initial);
            }
            if monitor_ok && watcher.is_none() {
                // Changes made while nobody was watching: catch up once the watch is back.
                need = want(need, Want::CatchUp);
            }
            continue;
        };
        let mut drop_watcher = false;
        loop {
            if stop() {
                return;
            }
            if rescan.load(Ordering::Relaxed) || due(last_full, last_scan_wall, monitor_ok) {
                need = want(need, Want::Full);
                break;
            }
            if overflow_rescan_at.is_some_and(|t| Instant::now() >= t) {
                need = want(need, Want::CatchUp);
                break;
            }
            if initial_retry_at.is_some_and(|t| Instant::now() >= t) {
                initial_retry_at = None;
                need = want(need, Want::Initial);
                break;
            }
            let mut overflow = false;
            let mut failure: Option<u32> = None;
            let mut lost_folders: Vec<String> = Vec::new();
            let mut root_listing: Option<Vec<String>> = None;
            let mut other = |m: watch::SetMsg, overflow: &mut bool, failure: &mut Option<u32>| match m {
                watch::SetMsg::Events(_) => {}
                watch::SetMsg::LostFolder(f) => lost_folders.push(f),
                watch::SetMsg::RootListing(names) => root_listing = Some(names),
                watch::SetMsg::LostAll => *overflow = true,
                watch::SetMsg::Failed(e) => *failure = Some(e),
            };
            match wt.recv(Duration::from_millis(400)) {
                None => {}
                Some(watch::SetMsg::Events(mut ev)) => {
                    // Batch bursts (the reader keeps collecting meanwhile).
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_millis(150) && ev.len() < 100_000 {
                        match wt.recv(Duration::from_millis(40)) {
                            Some(watch::SetMsg::Events(more)) => ev.extend(more),
                            Some(m) => {
                                other(m, &mut overflow, &mut failure);
                                break;
                            }
                            None => break,
                        }
                    }
                    apply_events_and_rescan(shared, vol_id, path, ev, threads_now(), max_buf, network, stop, &key, &mut misses);
                }
                Some(m) => other(m, &mut overflow, &mut failure),
            }
            if let Some(names) = root_listing {
                // The share's own entries (its folders are watched separately): compare them
                // with the index and apply the differences.
                log_info!("{key}: change buffer overflow for the share's top level; re-reading it");
                let ev = top_level_diff(shared, vol_id, names);
                apply_events_and_rescan(shared, vol_id, path, ev, threads_now(), max_buf, network, stop, &key, &mut misses);
            }
            for f in lost_folders {
                // Right after that folder (or everything) was checked, this is usually churn
                // from during the check: postpone a little instead of checking in a loop (a
                // folder's check is cheap, so not for long).
                let recent = last_scan.elapsed() < Duration::from_secs(30) || folder_checked.get(&f).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
                if recent {
                    if !folder_delayed.iter().any(|(n, _)| *n == f) {
                        log_info!("{key}\\{f}: change buffer overflow right after a check; checking it again in 30 seconds");
                        folder_delayed.push((f, Instant::now() + Duration::from_secs(30)));
                    }
                } else {
                    log_info!("{key}\\{f}: change buffer overflow; checking that folder");
                    catch_up_folder(shared, vol_id, path, &f, threads_now(), max_buf, network, stop, &key);
                    folder_checked.insert(f, Instant::now());
                }
            }
            let now = Instant::now();
            if folder_delayed.iter().any(|(_, t)| now >= *t) {
                let due: Vec<String> = folder_delayed.iter().filter(|(_, t)| now >= *t).map(|(f, _)| f.clone()).collect();
                folder_delayed.retain(|(_, t)| now < *t);
                for f in due {
                    catch_up_folder(shared, vol_id, path, &f, threads_now(), max_buf, network, stop, &key);
                    folder_checked.insert(f, Instant::now());
                }
            }
            if let Some(e) = failure {
                drop_watcher = true;
                if unsupported(e) {
                    need = want(need, Want::CatchUp); // changes may have been missed
                    monitor_ok = false;
                    log_warn!("{key}: change notifications are not supported (error {e}); falling back to periodic rescans");
                    let mins = interval(false).map(|d| d.as_secs() / 60).unwrap_or(60);
                    shared.health.watching(&key, format!("the server doesn't report changes (error {e}); a full rescan every {mins} min instead"));
                } else {
                    shared.health.watching(&key, format!("stopped (error {e}); watching again in {} s, then catching up", watch_delay.as_secs()));
                    // The catch-up runs once the watch is back (see the wait without a watcher
                    // above): one check covers the changes until then. Checking right away too
                    // would mean two passes over every folder of the share.
                    watch_retry_at = Instant::now() + watch_delay;
                    watch_delay = (watch_delay * 2).min(Duration::from_secs(600));
                    log_warn!("{key}: change monitoring stopped (error {e}); will catch up");
                }
                break;
            }
            if overflow {
                // Too many changes for the notification buffer. Right after a scan this is
                // usually churn that happened during the scan; don't loop on rescans.
                if last_scan.elapsed() < Duration::from_secs(120) {
                    if overflow_rescan_at.is_none() {
                        log_info!("{key}: change buffer overflow right after a scan; catching up in 5 minutes");
                        overflow_rescan_at = Some(Instant::now() + Duration::from_secs(300));
                    }
                } else {
                    log_info!("{key}: change buffer overflow; catching up");
                    need = want(need, Want::CatchUp);
                    break;
                }
            }
        }
        if drop_watcher {
            watcher = None;
        }
    }
}

/// Check one top-level folder of a folder volume again after its watch lost changes: a quick
/// check (only folders whose time changed are re-read) when enabled, else a full listing.
#[allow(clippy::too_many_arguments)]
fn catch_up_folder(shared: &Shared, vol_id: u32, root_path: &str, folder: &str, threads: usize, max_buf: usize, network: bool, stop: &(dyn Fn() -> bool + Sync), key: &str) {
    let quick = shared.config.read().quick_rescans;
    let found = {
        let mut db = shared.db.write();
        let epoch = db.epoch;
        db.volume(vol_id).map(|v| (v.root, v.complete, v.last_scan)).and_then(|(root, complete, since)| db.find_child(root, folder).filter(|&id| db.is_dir(id)).map(|id| (id, epoch, complete, since)))
    };
    // Not in the index (excluded, unreadable, or gone): nothing to catch up on.
    let Some((top, epoch, complete, since)) = found else { return };
    let mode = if complete && quick && since > 0 { walk::ScanMode::Quick { since } } else { walk::ScanMode::Full };
    let full = format!("{root_path}\\{folder}");
    shared.set_status(key, format!("Checking {full} for changes…"));
    let exclude = exclude::Excluder::from_config(&shared.config.read());
    let params = walk::ScanParams { threads, max_buf, mode, adaptive: network, exclude: &exclude, status_key: key };
    let t0 = Instant::now();
    let r = walk::scan_tree(shared, top, epoch, &full, &params, stop);
    if r.completed {
        log_info!(
            "{full}: {}: {} folders read, {} unchanged, in {:.2}s ({} removed)",
            if matches!(mode, walk::ScanMode::Quick { .. }) { "quick check" } else { "full scan" },
            thousands(r.dirs),
            thousands(r.skipped),
            t0.elapsed().as_secs_f64(),
            r.removed
        );
    }
    shared.clear_status(key);
    shared.notify();
}

/// Events that bring the top level of a folder volume in line with `names` (its listing):
/// every listed entry is refreshed (new folders get scanned) and indexed entries that aren't
/// listed any more are removed.
fn top_level_diff(shared: &Shared, vol_id: u32, names: Vec<String>) -> Vec<watch::Event> {
    let listed: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let mut ev: Vec<watch::Event> = Vec::with_capacity(names.len());
    {
        let db = shared.db.read();
        if let Some(root) = db.volume(vol_id).map(|v| v.root) {
            for id in 0..db.len() as u32 {
                if db.parent(id) == root && id != root && db.is_live(id) && !listed.contains(&db.name(id).to_lowercase()) {
                    ev.push(watch::Event::Removed(db.name(id).to_string()));
                }
            }
        }
    }
    ev.extend(names.into_iter().map(watch::Event::Modified));
    ev
}

fn split_rel(rel: &str) -> (&str, &str) {
    match rel.rfind('\\') {
        Some(p) => (&rel[..p], &rel[p + 1..]),
        None => ("", rel),
    }
}

/// Paths (lower-cased, relative to the root) of recent change notifications that no longer
/// existed when they were applied: deleted meanwhile, or a folder above them was renamed. In
/// the second case the entry now lives under the folder's new name, so when an indexed folder
/// above a miss is renamed, it is listed again.
#[derive(Default)]
struct Misses(Vec<(String, Instant)>);

impl Misses {
    /// The rename's own notification can arrive a few batches later (bursts, slow stats).
    const KEEP: Duration = Duration::from_secs(30);
    const MAX: usize = 10_000;

    fn prune(&mut self) {
        self.0.retain(|(_, t)| t.elapsed() < Self::KEEP);
    }

    fn add(&mut self, rel: &str) {
        if self.0.len() >= Self::MAX {
            self.0.drain(..Self::MAX / 2);
        }
        self.0.push((rel.to_lowercase(), Instant::now()));
    }

    /// Forget the misses at or below `rel`; true if there were any.
    fn take(&mut self, rel: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let r = rel.to_lowercase();
        let n = self.0.len();
        self.0.retain(|(m, _)| !(m.starts_with(&r) && (m.len() == r.len() || m.as_bytes()[r.len()] == b'\\')));
        self.0.len() != n
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_events_and_rescan(
    shared: &Shared,
    vol_id: u32,
    root_path: &str,
    events: Vec<watch::Event>,
    threads: usize,
    max_buf: usize,
    network: bool,
    stop: &(dyn Fn() -> bool + Sync),
    key: &str,
    misses: &mut Misses,
) {
    let exclude = exclude::Excluder::from_config(&shared.config.read());
    // Stats are one round trip each on a share: as many in flight as a scan may use. On a
    // local disk there is no latency to hide and more than a few threads only get in each
    // other's way (20,000 stats: 0.27 s on one thread, 0.09 s on four, 0.14 s on 8 or 16,
    // which also take half as much CPU time again).
    let stat_threads = if network { threads.max(16) } else { threads.min(4) };
    let (rescans, epoch) = apply_folder_events(shared, vol_id, root_path, &events, &exclude, stat_threads, misses);
    // As many requests in flight as the share allows (a folder moved in can be big); workers
    // start only as a scan finds work, so the many small rescans stay cheap.
    let params = walk::ScanParams { threads, max_buf, mode: walk::ScanMode::Full, adaptive: false, exclude: &exclude, status_key: key };
    if !rescans.is_empty() && !stop() {
        // One scan for all of them (a burst can bring thousands of new folders). `epoch` lets
        // it detect that a compaction renumbered the ids meanwhile.
        walk::scan_trees(shared, &rescans, epoch, &params, stop);
    }
    shared.notify();
}

/// Apply change notifications. Returns subtrees that need a (re)scan, plus the index epoch
/// those ids belong to (the final commit may compact and renumber them).
fn apply_folder_events(shared: &Shared, vol_id: u32, root_path: &str, events: &[watch::Event], exclude: &exclude::Excluder, stat_threads: usize, misses: &mut Misses) -> (Vec<(u32, String)>, u64) {
    misses.prune();
    let (mut rescans, epoch, missing) = apply_folder_events_once(shared, vol_id, root_path, events, exclude, stat_threads, misses);
    if !missing.is_empty() {
        // Folders above changed entries that aren't in the index (their own notification went
        // missing, or they are excluded, e.g. hidden): handle them as new folders, which scans
        // them or leaves them out. Rescanning the nearest indexed folder instead could mean
        // rescanning the whole share after every change inside one excluded folder. (Ids from
        // this second pass may belong to a newer epoch than `epoch`; scan_tree then resolves
        // them by path.)
        let ev: Vec<watch::Event> = missing.into_iter().map(watch::Event::Added).collect();
        rescans.extend(apply_folder_events_once(shared, vol_id, root_path, &ev, exclude, stat_threads, misses).0);
    }
    rescans.sort();
    rescans.dedup();
    // Drop rescans contained in another rescan.
    let all = rescans.clone();
    rescans.retain(|(_, p)| !all.iter().any(|(_, q)| q != p && within(p, q)));
    (rescans, epoch)
}

/// One pass of `apply_folder_events`; also returns the folders (relative paths) missing from
/// the index above changed entries.
fn apply_folder_events_once(
    shared: &Shared,
    vol_id: u32,
    root_path: &str,
    events: &[watch::Event],
    exclude: &exclude::Excluder,
    stat_threads: usize,
    misses: &mut Misses,
) -> (Vec<(u32, String)>, u64, Vec<String>) {
    use watch::Event;
    let full = |rel: &str| format!("{root_path}\\{rel}");
    let excluded = |rel: &str| !exclude.is_empty() && exclude.excludes_rel(root_path, rel);
    // The entry itself, once its attributes are known (hidden/system, name patterns).
    let entry_excluded = |rel: &str, st: &walk::RawEntry| exclude.has_entry_rules() && exclude.excludes(split_rel(rel).1, crate::db::flags_from_attrs(st.attrs));
    // Stat everything first (network round trips, in parallel) without holding the lock.
    let mut rels: Vec<&str> = Vec::new();
    let mut wanted: HashSet<&str> = HashSet::new();
    for ev in events {
        let rel = match ev {
            Event::Added(r) | Event::Modified(r) => r.as_str(),
            Event::Renamed(_, n) => n.as_str(),
            Event::Removed(_) => continue,
        };
        if !excluded(rel) && wanted.insert(rel) {
            rels.push(rel);
        }
    }
    let paths: Vec<String> = rels.iter().map(|r| full(r)).collect();
    let stats: HashMap<&str, Option<walk::RawEntry>> = rels.into_iter().zip(walk::stat_many(&paths, stat_threads)).collect();
    let mut rescans: Vec<(u32, String)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut renamed: Vec<u32> = Vec::new();
    let mut db = shared.db.write();
    let epoch = db.epoch;
    let Some(root) = db.volume(vol_id).map(|v| v.root) else { return (rescans, epoch, missing) };
    // A folder was deleted: its contents must go too (deleted files orphan nothing, and
    // looking for orphans goes through the whole index).
    let mut dir_gone = false;
    // The first folder of `rel` (relative path) that isn't an indexed folder.
    let mut note_missing = |db: &mut Db, rel: &str| {
        let mut cur = root;
        let mut end = 0;
        for comp in rel.split('\\') {
            let start = end;
            end = start + comp.len() + 1;
            if comp.is_empty() {
                continue;
            }
            match db.find_child(cur, comp) {
                Some(id) if db.is_dir(id) => cur = id,
                _ => {
                    let m = rel[..start + comp.len()].trim_start_matches('\\');
                    if !missing.iter().any(|x| x == m) {
                        missing.push(m.to_string());
                    }
                    return;
                }
            }
        }
    };
    for ev in events {
        match ev {
            Event::Removed(rel) => {
                if let Some(id) = db.resolve_under(root, rel) {
                    if id != root {
                        db.delete(id);
                        dir_gone |= db.is_dir(id);
                    }
                }
            }
            Event::Added(rel) | Event::Modified(rel) => {
                if excluded(rel) {
                    continue;
                }
                let Some(Some(st)) = stats.get(rel.as_str()) else {
                    misses.add(rel); // gone already (see `Misses`)
                    continue;
                };
                if entry_excluded(rel, st) {
                    // e.g. a file that became hidden: drop it if it was indexed
                    if let Some(id) = db.resolve_under(root, rel) {
                        if id != root {
                            db.delete(id);
                            dir_gone |= db.is_dir(id);
                        }
                    }
                    continue;
                }
                let (pdir, name) = split_rel(rel);
                match db.resolve_under(root, pdir) {
                    Some(pid) if db.is_dir(pid) => {
                        let e = walk::Entry { name, ..st.as_entry() };
                        let existed = db.find_child(pid, name).is_some();
                        let (id, replaced_dir) = walk::upsert(&mut db, pid, &e);
                        dir_gone |= replaced_dir;
                        let is_dir = walk::descend_into(st.attrs, st.tag);
                        if id != NONE && is_dir && (matches!(ev, Event::Added(_)) || !existed) {
                            rescans.push((id, full(rel)));
                        }
                    }
                    _ => note_missing(&mut db, pdir),
                }
            }
            Event::Renamed(old, new) => {
                let (pdir, name) = split_rel(new);
                let src = db.resolve_under(root, old).filter(|&id| id != root);
                let dst_parent = db.resolve_under(root, pdir).filter(|&p| db.is_dir(p));
                let new_excluded = excluded(new) || matches!(stats.get(new.as_str()), Some(Some(st)) if entry_excluded(new, st));
                if new_excluded {
                    if let Some(id) = src {
                        db.delete(id);
                        dir_gone |= db.is_dir(id);
                    }
                    continue;
                }
                if matches!(stats.get(new.as_str()), Some(None)) {
                    misses.add(new);
                }
                match (src, dst_parent) {
                    (Some(id), Some(pid)) => {
                        if let Some(existing) = db.find_child(pid, name) {
                            if existing != id {
                                db.delete(existing); // replaced target
                                dir_gone |= db.is_dir(existing);
                            }
                        }
                        db.move_child(id, pid, name);
                        if let Some(Some(st)) = stats.get(new.as_str()) {
                            let fl = crate::db::flags_from_attrs(st.attrs);
                            // A folder keeps the time recorded when it was listed (see
                            // walk::upsert): quick checks compare it with its current time.
                            let mtime = if fl & crate::db::f::DIR != 0 && db.is_dir(id) { db.mtime(id) } else { st.mtime };
                            db.set_meta(id, st.size, fl, mtime);
                            db.set_extra_times(id, st.ctime, st.atime);
                        }
                        // Changes inside the folder notified before the rename couldn't be
                        // applied (their paths were gone by then): list it again.
                        if db.is_dir(id) && misses.take(old) {
                            renamed.push(id);
                        }
                    }
                    (src, Some(pid)) => {
                        if let Some(id) = src {
                            db.delete(id);
                            dir_gone |= db.is_dir(id);
                        }
                        if let Some(Some(st)) = stats.get(new.as_str()) {
                            let e = walk::Entry { name, ..st.as_entry() };
                            let (id, replaced_dir) = walk::upsert(&mut db, pid, &e);
                            dir_gone |= replaced_dir;
                            if id != NONE && walk::descend_into(st.attrs, st.tag) {
                                rescans.push((id, full(new)));
                            }
                        }
                    }
                    (src, None) => {
                        if let Some(id) = src {
                            db.delete(id);
                            dir_gone |= db.is_dir(id);
                        }
                        note_missing(&mut db, pdir);
                    }
                }
            }
        }
    }
    if dir_gone {
        db.delete_orphans();
    }
    // Where those folders are now (a later event may have renamed or moved them again).
    for id in renamed {
        if db.is_live(id) {
            rescans.push((id, db.path(id)));
        }
    }
    db.commit();
    (rescans, epoch, missing)
}

#[cfg(test)]
mod folder_tests {
    use super::*;
    use watch::Event;

    struct Fx {
        base: PathBuf,
        path: String,
        shared: Arc<Shared>,
        vol: u32,
        misses: Mutex<Misses>,
    }

    impl Fx {
        fn new(name: &str, cfg: Config) -> Fx {
            let base = std::env::temp_dir().join(format!("any_events_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            let path = crate::util::normalize_folder_path(&base.display().to_string());
            let shared = Shared::new(std::env::temp_dir(), cfg, Db::new());
            let vol = shared.db.write().add_volume(VolKind::Folder, &path);
            Fx { base, path, shared, vol, misses: Mutex::new(Misses::default()) }
        }

        fn scan(&self, mode: walk::ScanMode) -> walk::ScanResult {
            let ex = exclude::Excluder::from_config(&self.shared.config.read());
            let (root, epoch) = {
                let db = self.shared.db.read();
                (db.volume(self.vol).unwrap().root, db.epoch)
            };
            let p = walk::ScanParams { threads: 4, max_buf: 64 << 10, mode, adaptive: false, exclude: &ex, status_key: "t" };
            let r = walk::scan_tree(&self.shared, root, epoch, &self.path, &p, &|| false);
            assert!(r.completed && r.root_error.is_none(), "{r:?}");
            r
        }

        fn apply(&self, ev: Vec<Event>) {
            apply_events_and_rescan(&self.shared, self.vol, &self.path, ev, 4, 64 << 10, false, &|| false, "t", &mut self.misses.lock());
        }

        /// Paths of the live entries, relative to the root, sorted.
        fn entries(&self) -> Vec<String> {
            let db = self.shared.db.read();
            let pre = format!("{}\\", self.path);
            let mut v: Vec<String> = db.by_name.iter().filter(|&&i| db.flags(i) & crate::db::f::ROOT == 0).map(|&i| db.path(i).strip_prefix(&pre).unwrap_or("?").to_string()).collect();
            v.sort();
            v
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn set_hidden(p: &std::path::Path) {
        use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN};
        let w = crate::util::wide(&p.display().to_string());
        assert!(unsafe { SetFileAttributesW(w.as_ptr(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_DIRECTORY) } != 0);
    }

    #[test]
    fn changes_inside_a_hidden_excluded_folder_rescan_nothing() {
        let fx = Fx::new("hidden", Config { exclude_hidden: true, ..Default::default() });
        std::fs::create_dir_all(fx.base.join("big").join("deep")).unwrap();
        std::fs::create_dir_all(fx.base.join("H")).unwrap();
        set_hidden(&fx.base.join("H"));
        fx.scan(walk::ScanMode::Full);
        assert_eq!(fx.entries(), vec!["big", "big\\deep"]);
        // Every change inside the excluded folder used to rescan its nearest indexed parent:
        // here the whole volume.
        std::fs::write(fx.base.join("H").join("x.txt"), b"x").unwrap();
        let ex = exclude::Excluder::from_config(&fx.shared.config.read());
        let ev = [Event::Added("H\\x.txt".into())];
        let (rescans, _) = apply_folder_events(&fx.shared, fx.vol, &fx.path, &ev, &ex, 16, &mut Misses::default());
        assert!(rescans.is_empty(), "{rescans:?}");
        assert_eq!(fx.entries(), vec!["big", "big\\deep"]);
        // A folder that isn't indexed because its own notification went missing is still found.
        std::fs::create_dir_all(fx.base.join("big").join("new").join("sub")).unwrap();
        std::fs::write(fx.base.join("big").join("new").join("sub").join("y.txt"), b"y").unwrap();
        fx.apply(vec![Event::Added("big\\new\\sub\\y.txt".into())]);
        assert_eq!(fx.entries(), vec!["big", "big\\deep", "big\\new", "big\\new\\sub", "big\\new\\sub\\y.txt"]);
    }

    #[test]
    fn files_added_just_before_their_folder_is_renamed_are_kept() {
        let fx = Fx::new("renamed", Config::default());
        std::fs::create_dir_all(fx.base.join("tmp").join("sub")).unwrap();
        std::fs::write(fx.base.join("tmp").join("f1.txt"), b"1").unwrap();
        fx.scan(walk::ScanMode::Full);
        // Written into a folder that is renamed before the notifications are applied (e.g. a
        // tool that fills a temporary folder, then renames it into place).
        std::fs::write(fx.base.join("tmp").join("f2.txt"), b"2").unwrap();
        std::fs::rename(fx.base.join("tmp"), fx.base.join("final")).unwrap();
        fx.apply(vec![Event::Added("tmp\\f2.txt".into()), Event::Modified("tmp\\f2.txt".into()), Event::Renamed("tmp".into(), "final".into())]);
        assert_eq!(fx.entries(), vec!["final", "final\\f1.txt", "final\\f2.txt", "final\\sub"]);
        // The rename's notification arriving in a later batch than the change.
        std::fs::write(fx.base.join("final").join("sub").join("f3.txt"), b"3").unwrap();
        std::fs::rename(fx.base.join("final"), fx.base.join("final2")).unwrap();
        fx.apply(vec![Event::Added("final\\sub\\f3.txt".into())]);
        fx.apply(vec![Event::Renamed("final".into(), "final2".into())]);
        assert_eq!(fx.entries(), vec!["final2", "final2\\f1.txt", "final2\\f2.txt", "final2\\sub", "final2\\sub\\f3.txt"]);
        // Renamed twice in one batch: listed where it ended up.
        std::fs::write(fx.base.join("final2").join("f4.txt"), b"4").unwrap();
        std::fs::rename(fx.base.join("final2"), fx.base.join("mid")).unwrap();
        std::fs::rename(fx.base.join("mid"), fx.base.join("last")).unwrap();
        fx.apply(vec![Event::Added("final2\\f4.txt".into()), Event::Renamed("final2".into(), "mid".into()), Event::Renamed("mid".into(), "last".into())]);
        assert_eq!(fx.entries(), vec!["last", "last\\f1.txt", "last\\f2.txt", "last\\f4.txt", "last\\sub", "last\\sub\\f3.txt"]);
    }

    #[test]
    fn renamed_folder_keeps_the_time_it_was_listed_at() {
        let fx = Fx::new("renamed_time", Config::default());
        std::fs::create_dir_all(fx.base.join("d")).unwrap();
        fx.scan(walk::ScanMode::Full);
        std::thread::sleep(Duration::from_millis(2100));
        // A change in the folder whose notification is lost, then the folder is renamed.
        std::fs::write(fx.base.join("d").join("lost.txt"), b"1").unwrap();
        std::fs::rename(fx.base.join("d"), fx.base.join("e")).unwrap();
        fx.apply(vec![Event::Renamed("d".into(), "e".into())]);
        assert_eq!(fx.entries(), vec!["e"]);
        // A quick check must still see that the folder changed since it was listed.
        fx.scan(walk::ScanMode::Quick { since: u64::MAX / 4 });
        assert_eq!(fx.entries(), vec!["e", "e\\lost.txt"]);
    }

    /// (user + kernel) CPU seconds used so far by the process, or by the calling thread.
    fn cpu_seconds(thread: bool) -> f64 {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadTimes};
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        unsafe {
            if thread {
                GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u);
            } else {
                GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
            }
        }
        let t = |f: FILETIME| (((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64) as f64 / 1e7;
        t(k) + t(u)
    }

    /// A benchmark, not a test: a burst of changes in a watched folder (like unpacking an
    /// archive into it, then deleting it again), applied by the real folder task.
    ///   cargo test --release --lib bench_watch_burst -- --ignored --nocapture
    /// ANY_BENCH_INDEX=<index.db>: start with that index loaded (the cost of small changes in
    /// a big index); ANY_BENCH_DIRS / ANY_BENCH_FILES: folders and files per folder created
    /// (default 2000 x 50). Reports how long the index takes to catch up, the indexer's CPU
    /// time, and how long a search would have waited for the index meanwhile.
    #[test]
    #[ignore = "benchmark: run with --ignored --nocapture"]
    fn bench_watch_burst() {
        let num = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let (n_dirs, n_files) = (num("ANY_BENCH_DIRS", 2000), num("ANY_BENCH_FILES", 50));
        let db = match std::env::var("ANY_BENCH_INDEX") {
            Ok(p) => crate::db::persist::load(std::path::Path::new(&p)).expect("load ANY_BENCH_INDEX"),
            Err(_) => Db::new(),
        };
        let base = std::env::temp_dir().join(format!("any_bench_burst_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // Something to start with: 100 folders of 20 files.
        for d in 0..100 {
            let p = base.join("old").join(format!("d{d:03}"));
            std::fs::create_dir_all(&p).unwrap();
            for f in 0..20 {
                std::fs::write(p.join(format!("file{f:02}.txt")), b"x").unwrap();
            }
        }
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let shared = Shared::new(std::env::temp_dir(), Config { index_ntfs: false, ..Default::default() }, db);
        let live0 = shared.db.read().live();
        let stop = AtomicBool::new(false);
        let rescan = AtomicBool::new(false);
        let stopf = || stop.load(Ordering::Relaxed);
        // How long a reader (a search) waits for the index, sampled every 2 ms.
        let probing = AtomicBool::new(false);
        let waits: Mutex<Vec<f64>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| folder_task(&shared, &path, true, 0, None, false, &stopf, &rescan));
            s.spawn(|| {
                while !stopf() {
                    if probing.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        drop(shared.read_db());
                        waits.lock().push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            let wait_for = |what: &str, want: usize, limit: u64| -> f64 {
                let t = Instant::now();
                let mut stable = 0;
                while t.elapsed() < Duration::from_secs(limit) {
                    let live = shared.read_db().live();
                    if live == want && shared.status_text().is_empty() {
                        stable += 1;
                        if stable >= 25 {
                            return t.elapsed().as_secs_f64() - 0.5;
                        }
                    } else {
                        stable = 0;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                panic!("{what}: the index did not catch up: {} entries, expected {want}", shared.read_db().live());
            };
            let first = 1 + 1 + 100 + 2000;
            wait_for("first scan", live0 + first, 120);
            // Idle: nothing changes for 5 seconds.
            let c0 = cpu_seconds(false);
            std::thread::sleep(Duration::from_secs(5));
            println!("idle: {:.1} ms of CPU per second (watcher, folder task and this benchmark's 2 threads)", (cpu_seconds(false) - c0) * 1000.0 / 5.0);
            let report = |what: &str, t0: Instant, burst: f64, c0: f64, writers: f64| {
                let mut w = std::mem::take(&mut *waits.lock());
                w.sort_by(|a, b| a.total_cmp(b));
                let pct = |p: f64| w.get(((w.len() as f64 * p) as usize).min(w.len().saturating_sub(1))).copied().unwrap_or(0.0);
                println!(
                    "{what}: changes made in {burst:.2}s, index caught up {:.2}s after the first change; indexer CPU {:.2}s; a search waited for the index: median {:.2} ms, 99% {:.1} ms, longest {:.1} ms ({} samples, {} over 20 ms)",
                    t0.elapsed().as_secs_f64(),
                    cpu_seconds(false) - c0 - writers,
                    pct(0.5),
                    pct(0.99),
                    w.last().copied().unwrap_or(0.0),
                    w.len(),
                    w.iter().filter(|&&x| x > 20.0).count()
                );
            };
            // Burst 1: create n_dirs folders (in 20 groups) of n_files files, 4 writers.
            let (c0, t0) = (cpu_seconds(false), Instant::now());
            probing.store(true, Ordering::Relaxed);
            let writers: f64 = std::thread::scope(|ws| {
                let hs: Vec<_> = (0..4usize)
                    .map(|wi| {
                        let base = &base;
                        ws.spawn(move || {
                            for d in (wi..n_dirs).step_by(4) {
                                let p = base.join("burst").join(format!("g{:02}", d % 20)).join(format!("dir{d:05}"));
                                std::fs::create_dir_all(&p).unwrap();
                                for f in 0..n_files {
                                    std::fs::write(p.join(format!("file{f:03}.dat")), b"0123456789abcdef").unwrap();
                                }
                            }
                            cpu_seconds(true)
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).sum()
            });
            let burst = t0.elapsed().as_secs_f64();
            let created = 1 + 20.min(n_dirs) + n_dirs + n_dirs * n_files;
            let extra = wait_for("burst", live0 + first + created, 600);
            let _ = extra;
            probing.store(false, Ordering::Relaxed);
            // `wait_for` only returns after the count has been right for half a second.
            report(&format!("create {n_dirs} folders x {n_files} files"), t0 - Duration::from_millis(0), burst, c0 + 0.0, writers);
            // The index must now match the folder exactly.
            {
                let db = shared.read_db();
                let pre = format!("{path}\\");
                let mut have: Vec<String> = db.by_name.iter().map(|&i| db.path(i)).filter(|p| p.starts_with(&pre)).collect();
                have.sort();
                let mut want: Vec<String> = Vec::new();
                let mut stack = vec![base.clone()];
                while let Some(d) = stack.pop() {
                    for e in std::fs::read_dir(&d).unwrap() {
                        let e = e.unwrap();
                        want.push(crate::util::normalize_folder_path(&e.path().display().to_string()));
                        if e.file_type().unwrap().is_dir() {
                            stack.push(e.path());
                        }
                    }
                }
                want.sort();
                assert_eq!(have.len(), want.len());
                assert!(have == want, "the index does not match the folder after the burst");
                let size: u64 = (2000 + n_dirs * n_files * 16) as u64;
                assert_eq!(db.size(db.volume_by_path(&path).unwrap().root), size, "folder sizes after the burst");
            }
            // Burst 2: delete it all again.
            let (c0, t0) = (cpu_seconds(false), Instant::now());
            probing.store(true, Ordering::Relaxed);
            let w0 = cpu_seconds(true);
            std::fs::remove_dir_all(base.join("burst")).unwrap();
            let writers = cpu_seconds(true) - w0;
            let burst = t0.elapsed().as_secs_f64();
            wait_for("delete", live0 + first, 600);
            probing.store(false, Ordering::Relaxed);
            report("delete them again", t0, burst, c0, writers);
            assert_eq!(shared.read_db().size(shared.read_db().volume_by_path(&path).unwrap().root), 2000);
            stop.store(true, Ordering::Relaxed);
        });
        let _ = std::fs::remove_dir_all(&base);
    }
}
