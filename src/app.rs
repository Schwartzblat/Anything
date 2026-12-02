//! Application runtime shared by the GUI and headless (`any serve`) modes:
//! loads settings and the saved index, runs the indexer, the periodic saver and the HTTP server.

use crate::config::Config;
use crate::db::{persist, Db};
use crate::index::{Indexer, Shared};
use crate::{log_error, log_info, log_warn};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct App {
    pub shared: Arc<Shared>,
    pub indexer: Indexer,
    http: Mutex<Option<crate::http::Server>>,
    http_error: Mutex<Option<String>>,
    saver: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Size and time of the settings file as last read or written here (anything else means
    /// it was edited by hand meanwhile), and a changed stamp seen once but not acted on yet.
    ini_stamp: Mutex<(Option<IniStamp>, Option<IniStamp>)>,
}

type IniStamp = (u64, std::time::SystemTime);

/// How often the saver thread looks at the drives and at whether a save is due.
const SAVER_TICK: Duration = Duration::from_secs(15);

fn ini_stamp(data_dir: &std::path::Path) -> Option<IniStamp> {
    let m = std::fs::metadata(Config::path(data_dir)).ok()?;
    Some((m.len(), m.modified().ok()?))
}

pub fn load_index(path: &std::path::Path) -> Db {
    if !path.exists() {
        return Db::new();
    }
    let t0 = Instant::now();
    match persist::load(path) {
        Ok(db) => {
            log_info!("loaded index: {} entries in {:.0} ms", db.live(), t0.elapsed().as_secs_f64() * 1000.0);
            db
        }
        Err(e) => {
            log_warn!("index file unusable ({e}); rebuilding");
            let _ = std::fs::rename(path, path.with_extension("db.bad"));
            Db::new()
        }
    }
}

impl App {
    pub fn start(data_dir: PathBuf, index: bool) -> Arc<App> {
        let _ = std::fs::create_dir_all(&data_dir);
        crate::log::init(data_dir.join("Anything.log"), false);
        log_info!("starting Anything {} (elevated: {}) data dir {}", env!("CARGO_PKG_VERSION"), crate::util::is_elevated(), data_dir.display());
        let config = Config::load(&data_dir);
        if !Config::path(&data_dir).exists() {
            let _ = config.save(&data_dir);
        }
        let stamp = ini_stamp(&data_dir);
        let mut db = load_index(&data_dir.join("index.db"));
        // An index saved by an older version stores repeated names separately: share them.
        let unshared = db.unshared_name_bytes();
        if unshared > (4 << 20).max(db.names.len() / 10) {
            let t0 = Instant::now();
            let before = db.names.len();
            db.compact();
            log_info!("shared repeated names: name storage {:.1} MB -> {:.1} MB in {:.2}s", before as f64 / 1048576.0, db.names.len() as f64 / 1048576.0, t0.elapsed().as_secs_f64());
        }
        if db.set_time_columns(config.index_date_created, config.index_date_accessed) && !db.is_empty() {
            // The saved index has no dates for a column that is now on: index everything again
            // (NTFS volumes re-read the MFT in seconds; folders are rescanned).
            log_info!("date created/accessed columns enabled: re-indexing to collect them");
            for v in db.volumes.iter_mut() {
                v.complete = false;
            }
        }
        let shared = Shared::new(data_dir, config, db);
        let indexer = Indexer::new(shared.clone());
        let app = Arc::new(App { shared: shared.clone(), indexer, http: Mutex::new(None), http_error: Mutex::new(None), saver: Mutex::new(None), ini_stamp: Mutex::new((stamp, None)) });
        if index {
            app.indexer.reconcile();
        }
        // Periodic saver + drive arrival/removal check.
        {
            let sh = shared.clone();
            let weak = Arc::downgrade(&app);
            let h = std::thread::Builder::new()
                .name("saver".into())
                .spawn(move || {
                    let mut last = Instant::now();
                    let mut last_tick = Instant::now();
                    while !sh.stopping() {
                        // Asleep between looks; shutdown() wakes it. (It used to wake twice a
                        // second, all day, to see whether it should stop.)
                        let left = SAVER_TICK.saturating_sub(last_tick.elapsed());
                        if !left.is_zero() {
                            std::thread::park_timeout(left);
                            continue;
                        }
                        last_tick = Instant::now();
                        if index {
                            if let Some(app) = weak.upgrade() {
                                let cfg = sh.config.read().clone();
                                let want = crate::index::targets(&cfg, crate::index::ntfs_available());
                                let have = app.indexer.targets();
                                let same = want.len() == have.len() && want.iter().all(|w| have.contains(w));
                                if !same && !sh.stopping() {
                                    log_info!("drive or folder set changed; updating index targets");
                                    app.indexer.reconcile();
                                }
                            }
                        }
                        let mins = sh.config.read().save_interval_minutes.max(1) as u64;
                        // Saving is safe at any time (save_db commits first), including during
                        // long scans, so progress on huge shares is persisted too.
                        if last.elapsed() >= Duration::from_secs(mins * 60) && sh.dirty.load(Ordering::Relaxed) {
                            let _ = sh.save_db(false);
                            last = Instant::now();
                        }
                    }
                })
                .expect("spawn saver");
            *app.saver.lock() = Some(h);
        }
        app.restart_http();
        app
    }

    pub fn restart_http(&self) {
        let mut g = self.http.lock();
        if let Some(s) = g.take() {
            s.stop();
        }
        *self.http_error.lock() = None;
        if self.shared.config.read().http_enabled {
            match crate::http::Server::start(self.shared.clone()) {
                Ok(s) => {
                    log_info!("HTTP server listening on {}", s.addrs.join(", "));
                    *g = Some(s);
                }
                Err(e) => {
                    log_error!("HTTP server failed to start: {e}");
                    *self.http_error.lock() = Some(e.to_string());
                }
            }
        }
    }

    pub fn http_status(&self) -> String {
        if let Some(e) = self.http_error.lock().as_ref() {
            return format!("error: {e}");
        }
        match self.http.lock().as_ref() {
            Some(s) => s.addrs.iter().map(|a| format!("http://{a}/")).collect::<Vec<_>>().join(", "),
            None => "disabled".into(),
        }
    }

    /// Replace the configuration, persist it and apply what changed.
    pub fn apply_config(self: &Arc<Self>, new: Config) {
        self.apply(new, true, Vec::new());
    }

    /// `apply_config`, then rescan these folders (after their tasks were brought in line with
    /// the new settings).
    pub fn apply_config_and_rescan(self: &Arc<Self>, new: Config, rescan: Vec<String>) {
        self.apply(new, true, rescan);
    }

    fn save_config_file(&self, c: &Config) {
        let mut st = self.ini_stamp.lock();
        if let Err(e) = c.save(&self.shared.data_dir) {
            log_error!("saving settings failed: {e}");
        }
        st.0 = ini_stamp(&self.shared.data_dir);
    }

    /// The settings file, if it was edited by hand since it was last read or written here.
    /// With `settled`, only once it has looked the same for two checks in a row (an editor
    /// may still be writing it).
    fn edited_config(&self, settled: bool) -> Option<Config> {
        let now = ini_stamp(&self.shared.data_dir)?;
        {
            let mut st = self.ini_stamp.lock();
            if st.0 == Some(now) {
                st.1 = None;
                return None;
            }
            if settled && st.1 != Some(now) {
                st.1 = Some(now);
                return None;
            }
            st.1 = None;
        }
        let new = Config::try_load(&self.shared.data_dir).ok()?;
        self.ini_stamp.lock().0 = Some(now);
        Some(new)
    }

    /// The app tells users to add some settings to Anything.ini by hand. Such an edit
    /// made while running used to be ignored and then overwritten by the next save (at the
    /// latest at exit): pick it up and apply it. Call periodically; returns the previous
    /// settings when the file was reloaded.
    pub fn reload_config_if_edited(self: &Arc<Self>) -> Option<Config> {
        let new = self.edited_config(true)?;
        let old = self.shared.config.read().clone();
        if old != new {
            log_info!("settings file edited outside the program: applying it");
        }
        self.apply(new, false, Vec::new());
        Some(old)
    }

    /// Before a final save (at exit): take over a hand edit that wasn't picked up yet, so the
    /// save doesn't undo it.
    pub fn adopt_edited_config(&self) {
        if let Some(new) = self.edited_config(false) {
            *self.shared.config.write() = new;
        }
    }

    fn apply(self: &Arc<Self>, new: Config, save: bool, rescan: Vec<String>) {
        let old = self.shared.config.read().clone();
        if old == new {
            for p in &rescan {
                self.indexer.rescan(p);
            }
            return;
        }
        *self.shared.config.write() = new.clone();
        if save {
            self.save_config_file(&new);
        }
        let exclude_changed = old.exclude != new.exclude || old.exclude_files != new.exclude_files || old.exclude_hidden != new.exclude_hidden || old.exclude_system != new.exclude_system;
        let times_changed = old.index_date_created != new.index_date_created || old.index_date_accessed != new.index_date_accessed;
        let index_changed = old.folders != new.folders || old.index_ntfs != new.index_ntfs || old.index_removable != new.index_removable || exclude_changed;
        if times_changed || index_changed {
            // Not on the caller's (the window's) thread: this waits for the index's write lock,
            // which a save or a long search holds for seconds on a big index, and may ask the
            // service whether it runs (up to 2 s). Each step brings the index in line with the
            // settings current when it runs, so overlapping changes can't apply out of order.
            let app = self.clone();
            std::thread::spawn(move || {
                let mut need_rescan = exclude_changed;
                if times_changed {
                    let added = {
                        let (dc, da) = {
                            let c = app.shared.config.read();
                            (c.index_date_created, c.index_date_accessed)
                        };
                        let mut db = app.shared.db.write();
                        let added = db.set_time_columns(dc, da);
                        db.generation += 1;
                        added
                    };
                    app.shared.notify();
                    // A newly enabled date has no values yet: collect them.
                    need_rescan |= added;
                }
                if need_rescan {
                    app.indexer.rescan_all();
                }
                if index_changed {
                    app.indexer.reconcile();
                }
                for p in &rescan {
                    app.indexer.rescan(p);
                }
            });
        } else {
            for p in &rescan {
                self.indexer.rescan(p);
            }
        }
        let http_changed = old.http_enabled != new.http_enabled
            || old.http_bind != new.http_bind
            || old.http_port != new.http_port
            || old.http_username != new.http_username
            || old.http_password != new.http_password
            || old.http_allow_download != new.http_allow_download;
        if http_changed {
            self.restart_http();
        }
    }

    /// Save settings only (e.g. window placement) without reconciling anything.
    pub fn save_config_quiet(&self, new: Config) {
        *self.shared.config.write() = new.clone();
        self.save_config_file(&new);
    }

    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(s) = self.http.lock().take() {
            s.stop();
        }
        self.indexer.stop(Duration::from_secs(4));
        if let Some(h) = self.saver.lock().take() {
            h.thread().unpark();
            let _ = h.join();
        }
        {
            let mut db = self.shared.db.write();
            db.commit();
        }
        let _ = self.shared.save_db(false);
        log_info!("shut down");
    }
}

static CTRL_HANDLER: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

unsafe extern "system" fn ctrl_handler(_ctrl: u32) -> windows_sys::Win32::Foundation::BOOL {
    if let Some(f) = CTRL_HANDLER.get() {
        f();
    }
    1
}

/// Run `f` on Ctrl+C / Ctrl+Break / console close.
pub fn on_ctrl_c(f: impl Fn() + Send + Sync + 'static) {
    let _ = CTRL_HANDLER.set(Box::new(f));
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand edit of the settings file while running is applied, and later saves keep it.
    #[test]
    fn hand_edits_survive() {
        let dir = std::env::temp_dir().join(format!("any_app_ini_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ini = Config::path(&dir);
        std::fs::write(&ini, "[general]\r\nindex_ntfs=0\r\n[http]\r\nhosts=a\r\n").unwrap();
        let app = App::start(dir.clone(), false);
        assert_eq!(app.shared.config.read().http_hosts, "a");
        assert!(app.reload_config_if_edited().is_none());
        std::fs::write(&ini, "[general]\r\nindex_ntfs=0\r\n[http]\r\nhosts=nas.local\r\n").unwrap();
        // Applied once the file has stopped changing (second look).
        assert!(app.reload_config_if_edited().is_none());
        let old = app.reload_config_if_edited().expect("reloaded");
        assert_eq!(old.http_hosts, "a");
        assert_eq!(app.shared.config.read().http_hosts, "nas.local");
        assert!(app.reload_config_if_edited().is_none());
        // The app's own saves (history, window placement at exit) keep the edit.
        let mut c = app.shared.config.read().clone();
        c.push_history("report");
        app.save_config_quiet(c);
        assert!(app.reload_config_if_edited().is_none());
        assert_eq!(Config::load(&dir).http_hosts, "nas.local");
        // An edit right before exit is taken over by the final save.
        std::fs::write(&ini, "[general]\r\nindex_ntfs=0\r\n[http]\r\nhosts=files.example\r\n").unwrap();
        app.adopt_edited_config();
        let mut c = app.shared.config.read().clone();
        c.window = Some((1, 2, 3, 4));
        app.save_config_quiet(c);
        let l = Config::load(&dir);
        assert_eq!((l.http_hosts.as_str(), l.window), ("files.example", Some((1, 2, 3, 4))));
        app.shutdown();
        crate::log::init(dir.join("missing").join("log"), false); // let go of the log file
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The saver thread sleeps 15 s at a time: shutting down wakes it instead of waiting.
    #[test]
    fn shutdown_wakes_the_saver() {
        let dir = std::env::temp_dir().join(format!("any_app_saver_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(Config::path(&dir), "[general]\r\nindex_ntfs=0\r\n").unwrap();
        let app = App::start(dir.clone(), false);
        std::thread::sleep(Duration::from_millis(200)); // asleep by now
        let t0 = Instant::now();
        app.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(5), "shutdown took {:?}", t0.elapsed());
        crate::log::init(dir.join("missing").join("log"), false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Applying index settings doesn't wait for the index lock on the caller's thread (the
    /// window's), e.g. while a save holds it; the change still takes effect afterwards.
    #[test]
    fn apply_config_does_not_block() {
        let dir = std::env::temp_dir().join(format!("any_app_apply_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let folder = dir.join("indexed");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(Config::path(&dir), "[general]\r\nindex_ntfs=0\r\n").unwrap();
        let app = App::start(dir.clone(), false);
        let mut c = app.shared.config.read().clone();
        c.folders.push(crate::config::FolderCfg::new(folder.display().to_string(), false));
        c.index_date_accessed = !c.index_date_accessed;
        let t = {
            let _save = app.shared.db.read(); // like save_db writing a big index
            let t0 = Instant::now();
            app.apply_config(c);
            t0.elapsed()
        };
        assert!(t < Duration::from_millis(500), "apply_config waited {t:?}");
        let t0 = Instant::now();
        while app.indexer.targets().is_empty() && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(app.indexer.targets().len(), 1);
        assert_eq!(app.shared.db.read().has_atime, app.shared.config.read().index_date_accessed);
        app.shutdown();
        crate::log::init(dir.join("missing").join("log"), false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
