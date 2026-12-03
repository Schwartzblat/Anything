//! What each indexed drive and folder is doing, and what went wrong with it lately, for
//! *Index → Health* and `/agent/health`. These used to show only in the log.

use super::Shared;
use crate::db::{f, Db, VolKind, NONE};
use crate::util::{format_local_time, now_unix, thousands};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

/// The most recent unreadable folders kept per volume.
const KEEP_ERRORS: usize = 20;

/// Events from the indexing tasks, per volume (by lower-case path).
#[derive(Default)]
pub struct Health {
    vols: Mutex<HashMap<String, VolHealth>>,
}

#[derive(Default)]
struct VolHealth {
    /// How changes are followed.
    watch: Option<String>,
    /// Why the volume can't be indexed right now, and since when.
    problem: Option<(u64, String)>,
    /// The last scan that finished: when, and what it did.
    scan: Option<(u64, String)>,
    /// Recent folders that couldn't be read: (when, path, error).
    errors: VecDeque<(u64, String, u32)>,
    /// Folders that couldn't be read since the program started.
    error_count: u64,
}

impl Health {
    fn with(&self, vol: &str, f: impl FnOnce(&mut VolHealth)) {
        f(self.vols.lock().entry(vol.to_lowercase()).or_default())
    }

    /// How changes on `vol` are followed now.
    pub fn watching(&self, vol: &str, how: impl Into<String>) {
        let how = how.into();
        self.with(vol, |h| h.watch = Some(how));
    }

    /// `vol` can't be indexed right now (offline, unreadable), or (None) it can again.
    pub fn problem(&self, vol: &str, what: Option<String>) {
        self.with(vol, |h| match what {
            // The time it started, not of the latest retry.
            Some(w) => h.problem = Some((h.problem.as_ref().map_or_else(now_unix, |p| p.0), w)),
            None => h.problem = None,
        });
    }

    /// A scan of `vol` finished; `what` says what it did.
    pub fn scanned(&self, vol: &str, what: String) {
        self.with(vol, |h| {
            h.scan = Some((now_unix(), what));
            h.problem = None;
        });
    }

    /// A folder of `vol` couldn't be read (and won't be retried by this scan).
    pub fn folder_error(&self, vol: &str, path: &str, e: u32) {
        self.with(vol, |h| {
            h.error_count += 1;
            h.errors.retain(|x| x.1 != path);
            if h.errors.len() == KEEP_ERRORS {
                h.errors.pop_front();
            }
            h.errors.push_back((now_unix(), path.to_string(), e));
        });
    }
}

/// "4.2 s", "3 min", "2 h 5 min".
pub fn duration_text(secs: f64) -> String {
    let m = (secs / 60.0).round() as u64;
    if secs < 100.0 {
        format!("{secs:.1} s")
    } else if m < 60 {
        format!("{m} min")
    } else {
        format!("{} h {} min", m / 60, m % 60)
    }
}

/// Live entries per volume root (one pass over the index; a folder's volume is looked up once).
fn entries_per_root(db: &Db) -> HashMap<u32, u64> {
    let n = db.len();
    let mut root_of = vec![NONE; n];
    let mut chain = Vec::new();
    let mut counts = HashMap::new();
    for id in 0..n as u32 {
        if !db.is_live(id) {
            continue;
        }
        let mut cur = id;
        let root = loop {
            if root_of[cur as usize] != NONE {
                break root_of[cur as usize];
            }
            if db.flags(cur) & f::ROOT != 0 {
                break cur;
            }
            chain.push(cur);
            let p = db.parent(cur);
            if p == NONE || chain.len() > n {
                break NONE; // detached (or a cycle in corrupt data)
            }
            cur = p;
        };
        for c in chain.drain(..) {
            root_of[c as usize] = root;
        }
        if root != NONE && root != id {
            *counts.entry(root).or_insert(0) += 1;
        }
    }
    counts
}

/// The health report, as text (shown in a window, copied, or sent to an agent).
pub fn report(shared: &Shared) -> String {
    let (total, vols) = {
        let db = shared.read_db();
        let counts = entries_per_root(&db);
        let vols: Vec<(String, VolKind, bool, bool, u64)> = db.volumes.iter().map(|v| (v.path.clone(), v.kind, v.complete, v.online, counts.get(&v.root).copied().unwrap_or(0))).collect();
        (vols.iter().map(|v| v.4).sum::<u64>(), vols)
    };
    let folders = shared.config.read().folders.clone();
    let mut out = String::new();
    let _ = writeln!(out, "Anything {}: index health at {}", env!("CARGO_PKG_VERSION"), format_local_time(now_unix() as u32));
    let _ = writeln!(out, "{} entries in {} drives and folders", thousands(total), vols.len());
    let status = shared.status_text();
    if !status.is_empty() {
        let _ = writeln!(out, "Now: {status}");
    }
    let health = shared.health.vols.lock();
    for (path, kind, complete, online, entries) in vols {
        let what = match kind {
            VolKind::Ntfs => "NTFS drive",
            _ if crate::util::is_network_path(&path) => "network share",
            _ => "folder",
        };
        let _ = writeln!(out, "\n{path}  ({what}, {} entries)", thousands(entries));
        let h = health.get(&path.to_lowercase());
        if let Some((since, p)) = h.and_then(|h| h.problem.as_ref()) {
            let _ = writeln!(out, "  PROBLEM since {}: {p}", format_local_time(*since as u32));
        }
        let state = match (online, complete) {
            (false, _) => "offline (the previous index is kept)",
            (true, false) => "the first scan has not finished",
            (true, true) => "indexed",
        };
        let _ = writeln!(out, "  State: {state}");
        if let Some((at, s)) = h.and_then(|h| h.scan.as_ref()) {
            let _ = writeln!(out, "  Last scan: {s}, finished {}", format_local_time(*at as u32));
        }
        if let Some(w) = h.and_then(|h| h.watch.as_ref()) {
            let _ = writeln!(out, "  Changes: {w}");
        }
        if let Some(fc) = folders.iter().find(|fc| fc.path.eq_ignore_ascii_case(&path)) {
            let mut when = Vec::new();
            if fc.rescan_minutes > 0 {
                when.push(format!("every {} min", fc.rescan_minutes));
            }
            if let Some(at) = fc.rescan_at {
                when.push(format!("daily at {:02}:{:02}", at / 60, at % 60));
            }
            if !when.is_empty() {
                let _ = writeln!(out, "  Full rescans: {}", when.join(", "));
            }
        }
        if let Some(c) = shared.list_compat_if_known(&path).and_then(|c| c.describe()) {
            let _ = writeln!(out, "  Server: {c}");
        }
        if let Some(h) = h.filter(|h| h.error_count > 0) {
            let _ = writeln!(out, "  Folders that couldn't be read: {} since the program started; the latest:", thousands(h.error_count));
            for (at, p, e) in h.errors.iter().rev() {
                let _ = writeln!(out, "    {}  {p}: {}", format_local_time(*at as u32), std::io::Error::from_raw_os_error(*e as i32));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::VolKind;

    #[test]
    fn report_shows_what_each_volume_went_through() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"\\nas\media");
        let root = db.volume(v).unwrap().root;
        let d = db.add_child(root, "a", 0, f::DIR, 0);
        db.add_child(d, "b.txt", 1, 0, 0);
        db.volume_mut(v).unwrap().complete = true;
        db.add_volume(VolKind::Folder, r"D:\data");
        db.commit();
        let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), db);
        shared.health.problem(r"\\nas\media", Some("unreachable: error 53".into()));
        shared.health.scanned(r"\\NAS\media", "full scan in 3.0 s: 2 entries".into());
        shared.health.watching(r"\\nas\media", "live");
        for i in 0..KEEP_ERRORS + 2 {
            shared.health.folder_error(r"\\nas\media", &format!(r"\\nas\media\f{i}"), 87);
        }
        let r = report(&shared);
        assert!(r.contains("2 entries in 2 drives and folders"), "{r}");
        assert!(r.contains("\\\\nas\\media  (network share, 2 entries)\n  State: indexed\n  Last scan: full scan in 3.0 s: 2 entries, finished"), "{r}");
        // A scan that finished clears the problem.
        assert!(!r.contains("PROBLEM"), "{r}");
        assert!(r.contains("  Changes: live\n"), "{r}");
        assert!(r.contains("couldn't be read: 22 since the program started"), "{r}");
        // The newest first, the oldest dropped.
        assert!(r.contains("f21: The parameter is incorrect.") && !r.contains(r"\f1:"), "{r}");
        assert!(r.contains("D:\\data  (folder, 0 entries)"), "{r}");
    }
}
