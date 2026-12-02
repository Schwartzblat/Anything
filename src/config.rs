//! Settings, stored as a simple INI file (`Anything.ini`) in the data directory.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct FolderCfg {
    pub path: String,
    /// Watch for changes (ReadDirectoryChangesW).
    pub monitor: bool,
    /// Periodic full rescan interval in minutes (0 = never).
    pub rescan_minutes: u32,
    /// Daily full rescan at this local time (minutes after midnight), like Everything's
    /// "Update daily at". None = no daily rescan.
    pub rescan_at: Option<u16>,
}

impl FolderCfg {
    pub fn new(path: String, network: bool) -> FolderCfg {
        // Network shares: watched live, plus a nightly rescan as a safety net (much cheaper
        // than an hourly full rescan of a huge share). Local folders: watched live only.
        FolderCfg { path, monitor: true, rescan_minutes: 0, rescan_at: if network { Some(3 * 60) } else { None } }
    }
}

/// A saved search (Everything's bookmarks): the search text plus the search options.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Bookmark {
    pub name: String,
    pub search: String,
    pub case: bool,
    pub whole_word: bool,
    pub path: bool,
    pub regex: bool,
    /// Index into the GUI's filter list (0 = Everything).
    pub filter: u32,
    /// Sort key name ("" = keep the current sort) and direction.
    pub sort: String,
    pub ascending: bool,
}

pub fn parse_hhmm(s: &str) -> Option<u16> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u16, u16) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub fn format_hhmm(v: u16) -> String {
    format!("{:02}:{:02}", v / 60, v % 60)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    // indexing
    pub index_ntfs: bool,
    pub index_removable: bool,
    pub elevate_on_start: bool,
    pub rescan_folders_on_start: bool,
    pub save_interval_minutes: u32,
    /// Address of the update description (latest.json) published with each release. Empty in
    /// the file = the address built into official releases ([`BUILT_IN_UPDATE_URL`]).
    pub update_url: String,
    /// Check for updates at startup and daily (only when `update_url` is set).
    pub check_updates: bool,
    /// Most parallel requests per network share (auto-tuned up to this).
    pub network_threads: u32,
    pub local_threads: u32,
    /// Catch up after gaps (startup, change-buffer overflow) by re-reading only folders whose
    /// modification time changed, instead of a full rescan.
    pub quick_rescans: bool,
    /// Index the date created / date accessed of every entry (4 bytes per entry each).
    pub index_date_created: bool,
    pub index_date_accessed: bool,
    pub folders: Vec<FolderCfg>,
    /// Excluded folders: full paths (`C:\Windows\WinSxS`) or folder names with wildcards
    /// (`node_modules`, `.git`), which exclude every folder with that name.
    pub exclude: Vec<String>,
    /// Excluded file names, `;`-separated wildcards (`*.tmp;~$*`).
    pub exclude_files: String,
    pub exclude_hidden: bool,
    pub exclude_system: bool,
    pub bookmarks: Vec<Bookmark>,
    /// Recent searches, newest first.
    pub history: Vec<String>,
    pub keep_history: bool,
    // ui
    pub close_to_tray: bool,
    pub show_tray_icon: bool,
    /// Show each file's icon in the result list (View > Show icons). Off by default: the list
    /// then asks the shell for nothing. With icons, the shell's icon list is loaded at start
    /// (8-15 ms) and the first row of every extension not seen before waits about 1 ms for
    /// its icon, on the window's thread.
    pub show_icons: bool,
    pub window: Option<(i32, i32, i32, i32)>,
    /// Column widths: Name, Path, Size, Date Modified, Date Created, Date Accessed.
    /// A width <= 0 = hidden (its absolute value is the width to restore).
    pub columns: Vec<i32>,
    pub hotkey: String,
    // search
    pub match_case: bool,
    pub match_whole_word: bool,
    pub match_path: bool,
    pub regex: bool,
    pub sort: String,
    pub ascending: bool,
    // http
    pub http_enabled: bool,
    pub http_bind: String,
    pub http_port: u16,
    pub http_username: String,
    pub http_password: String,
    pub http_allow_download: bool,
    pub http_page_size: u32,
    /// Extra host names the web page may be reached by (comma-separated; "*" = any). IP
    /// addresses, localhost and this computer's own names always work.
    pub http_hosts: String,
    /// Folder whose files override/extend the web page (empty = <data dir>\HTTP Server if present).
    pub http_home: String,
    /// Page in the home folder served at "/" instead of the built-in page (empty = built-in).
    pub http_default_page: String,
    /// Title shown in the browser tab and page header.
    pub http_title: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            index_ntfs: true,
            index_removable: false,
            elevate_on_start: true,
            rescan_folders_on_start: true,
            save_interval_minutes: 10,
            update_url: BUILT_IN_UPDATE_URL.into(),
            check_updates: true,
            network_threads: 64,
            local_threads: 8,
            quick_rescans: true,
            index_date_created: true,
            // Windows rarely records access times on large drives and file servers usually
            // don't either, so this column is off unless wanted (saves 4 bytes per entry).
            index_date_accessed: false,
            folders: Vec::new(),
            exclude: Vec::new(),
            exclude_files: String::new(),
            exclude_hidden: false,
            exclude_system: false,
            bookmarks: Vec::new(),
            history: Vec::new(),
            keep_history: true,
            close_to_tray: true,
            show_tray_icon: true,
            show_icons: false,
            window: None,
            columns: vec![260, 340, 90, 130, 130, 130],
            hotkey: String::new(),
            match_case: false,
            match_whole_word: false,
            match_path: false,
            regex: false,
            sort: "name".into(),
            ascending: true,
            http_enabled: false,
            http_bind: "0.0.0.0".into(),
            http_port: 8080,
            http_username: String::new(),
            http_password: String::new(),
            http_allow_download: true,
            http_page_size: 100,
            http_hosts: String::new(),
            http_home: String::new(),
            http_default_page: String::new(),
            http_title: "Anything".into(),
        }
    }
}

const MAX_HISTORY: usize = 50;

fn b(v: &str) -> bool {
    matches!(v.trim(), "1" | "true" | "yes" | "on")
}

/// Values are single-line and stored verbatim (so hand-written paths like C:\Data just work).
fn esc(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn unesc(s: &str) -> String {
    s.to_string()
}

/// The settings file as text. Usually UTF-8 (with or without a byte order mark), but it is
/// edited by hand too: Notepad's "Unicode" is UTF-16, and older editors save in the ANSI code
/// page. Reading those as UTF-8 failed and silently replaced every setting with the defaults.
fn decode_text(b: &[u8]) -> String {
    let utf16 = |r: &[u8], be: bool| {
        let u: Vec<u16> = r.as_chunks::<2>().0.iter().map(|&c| if be { u16::from_be_bytes(c) } else { u16::from_le_bytes(c) }).collect();
        String::from_utf16_lossy(&u)
    };
    if let Some(r) = b.strip_prefix(b"\xEF\xBB\xBF") {
        String::from_utf8_lossy(r).into_owned()
    } else if let Some(r) = b.strip_prefix(b"\xFF\xFE") {
        utf16(r, false)
    } else if let Some(r) = b.strip_prefix(b"\xFE\xFF") {
        utf16(r, true)
    } else {
        match std::str::from_utf8(b) {
            Ok(s) => s.to_string(),
            Err(_) => ansi_to_string(b),
        }
    }
}

fn ansi_to_string(b: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
    let Ok(len) = i32::try_from(b.len()) else { return String::from_utf8_lossy(b).into_owned() };
    unsafe {
        let n = MultiByteToWideChar(CP_ACP, 0, b.as_ptr(), len, std::ptr::null_mut(), 0);
        if n <= 0 {
            return String::from_utf8_lossy(b).into_owned();
        }
        let mut w = vec![0u16; n as usize];
        let n = MultiByteToWideChar(CP_ACP, 0, b.as_ptr(), len, w.as_mut_ptr(), n);
        String::from_utf16_lossy(&w[..n.max(0) as usize])
    }
}

impl Config {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("Anything.ini")
    }

    /// Read the settings file (defaults when there is none). `Err` only when it exists but
    /// can't be read.
    pub fn try_load(data_dir: &Path) -> std::io::Result<Config> {
        match std::fs::read(Self::path(data_dir)) {
            Ok(bytes) => Ok(Config::parse(&decode_text(&bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    pub fn load(data_dir: &Path) -> Config {
        // An editor or a virus scanner may hold the file for a moment: falling back to the
        // defaults would save them over the user's settings later, so try again first.
        let mut err = None;
        for i in 0..5 {
            match Self::try_load(data_dir) {
                Ok(c) => return c,
                Err(e) => err = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(100 * (i + 1)));
        }
        crate::log_warn!("settings file can't be read ({}); using the defaults", err.map(|e| e.to_string()).unwrap_or_default());
        Config::default()
    }

    pub fn parse(text: &str) -> Config {
        let mut c = Config::default();
        let mut section = String::new();
        let mut folders = Vec::new();
        let mut exclude = Vec::new();
        let mut bookmarks = Vec::new();
        let mut history = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].to_ascii_lowercase();
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let k = k.trim().to_ascii_lowercase();
            let v = unesc(v.trim());
            match (section.as_str(), k.as_str()) {
                ("general", "index_ntfs") => c.index_ntfs = b(&v),
                ("general", "index_removable") => c.index_removable = b(&v),
                ("general", "elevate_on_start") => c.elevate_on_start = b(&v),
                ("general", "rescan_folders_on_start") => c.rescan_folders_on_start = b(&v),
                ("general", "save_interval_minutes") => c.save_interval_minutes = v.parse().unwrap_or(10),
                ("general", "network_threads") => c.network_threads = v.parse().unwrap_or(64).clamp(1, 128),
                ("general", "quick_rescans") => c.quick_rescans = b(&v),
                ("general", "update_url") => {
                    if !v.trim().is_empty() {
                        c.update_url = v;
                    }
                }
                ("general", "check_updates") => c.check_updates = b(&v),
                ("general", "local_threads") => c.local_threads = v.parse().unwrap_or(8).clamp(1, 64),
                ("general", "index_date_created") => c.index_date_created = b(&v),
                ("general", "index_date_accessed") => c.index_date_accessed = b(&v),
                ("general", "close_to_tray") => c.close_to_tray = b(&v),
                ("general", "show_tray_icon") => c.show_tray_icon = b(&v),
                ("general", "show_icons") => c.show_icons = b(&v),
                ("general", "hotkey") => c.hotkey = v,
                ("folders", "folder") => {
                    let mut parts = v.split('|');
                    let path = crate::util::normalize_folder_path(parts.next().unwrap_or(""));
                    if path.is_empty() {
                        continue;
                    }
                    let monitor = parts.next().map(b).unwrap_or(true);
                    let rescan = parts.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
                    let at = parts.next().and_then(parse_hhmm);
                    folders.push(FolderCfg { path, monitor, rescan_minutes: rescan, rescan_at: at });
                }
                ("exclude", "path") | ("exclude", "folder") => {
                    let p = crate::util::normalize_folder_path(&v);
                    if !p.is_empty() {
                        exclude.push(p);
                    }
                }
                ("exclude", "files") => c.exclude_files = v,
                ("exclude", "hidden") => c.exclude_hidden = b(&v),
                ("exclude", "system") => c.exclude_system = b(&v),
                ("bookmarks", "bookmark") => {
                    let f: Vec<&str> = v.split('\t').collect();
                    if f.len() >= 2 && !f[0].trim().is_empty() {
                        let flags = f.get(2).copied().unwrap_or("");
                        bookmarks.push(Bookmark {
                            name: f[0].trim().to_string(),
                            search: f[1].to_string(),
                            case: flags.contains('c'),
                            whole_word: flags.contains('w'),
                            path: flags.contains('p'),
                            regex: flags.contains('r'),
                            ascending: !flags.contains('d'),
                            filter: f.get(3).and_then(|x| x.trim().parse().ok()).unwrap_or(0),
                            sort: f.get(4).map(|x| x.trim().to_string()).unwrap_or_default(),
                        });
                    }
                }
                ("history", "keep") => c.keep_history = b(&v),
                ("history", "search") => {
                    if history.len() < MAX_HISTORY {
                        history.push(v);
                    }
                }
                ("window", "rect") => {
                    let n: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if n.len() == 4 {
                        c.window = Some((n[0], n[1], n[2], n[3]));
                    }
                }
                ("window", "columns") => {
                    let mut n: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    // Older versions saved 4 columns; the date created/accessed ones are new.
                    if n.len() == 4 {
                        n.extend([130, 130]);
                    }
                    if n.len() == 6 {
                        c.columns = n;
                    }
                }
                ("search", "match_case") => c.match_case = b(&v),
                ("search", "match_whole_word") => c.match_whole_word = b(&v),
                ("search", "match_path") => c.match_path = b(&v),
                ("search", "regex") => c.regex = b(&v),
                ("search", "sort") => c.sort = v,
                ("search", "ascending") => c.ascending = b(&v),
                ("http", "enabled") => c.http_enabled = b(&v),
                ("http", "bind") => c.http_bind = v,
                ("http", "port") => c.http_port = v.parse().unwrap_or(8080),
                ("http", "username") => c.http_username = v,
                ("http", "password") => c.http_password = v,
                ("http", "allow_download") => c.http_allow_download = b(&v),
                ("http", "page_size") => c.http_page_size = v.parse().unwrap_or(100).clamp(10, 10000),
                ("http", "hosts") => c.http_hosts = v,
                ("http", "home") => c.http_home = v,
                ("http", "default_page") => c.http_default_page = v,
                ("http", "title") => c.http_title = v,
                _ => {}
            }
        }
        c.folders = folders;
        c.exclude = exclude;
        c.bookmarks = bookmarks;
        c.history = history;
        c
    }

    /// Remember a search (newest first, no duplicates, bounded).
    pub fn push_history(&mut self, q: &str) {
        let q = q.trim();
        if q.is_empty() || !self.keep_history {
            return;
        }
        self.history.retain(|h| h != q);
        self.history.insert(0, q.to_string());
        self.history.truncate(MAX_HISTORY);
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let o = |v: bool| if v { "1" } else { "0" };
        let mut s = String::new();
        s.push_str("; Anything settings\r\n[general]\r\n");
        s.push_str(&format!("index_ntfs={}\r\n", o(self.index_ntfs)));
        s.push_str(&format!("index_removable={}\r\n", o(self.index_removable)));
        s.push_str(&format!("elevate_on_start={}\r\n", o(self.elevate_on_start)));
        s.push_str(&format!("rescan_folders_on_start={}\r\n", o(self.rescan_folders_on_start)));
        s.push_str(&format!("save_interval_minutes={}\r\n", self.save_interval_minutes));
        s.push_str(&format!("network_threads={}\r\n", self.network_threads));
        s.push_str(&format!("quick_rescans={}\r\n", o(self.quick_rescans)));
        s.push_str("; where to look for new versions (the latest.json published with each release; empty = never)\r\n");
        // The built-in address isn't written out: a later release may move it.
        let url = if self.update_url == BUILT_IN_UPDATE_URL { "" } else { self.update_url.as_str() };
        s.push_str(&format!("update_url={}\r\n", esc(url)));
        s.push_str(&format!("check_updates={}\r\n", o(self.check_updates)));
        s.push_str(&format!("local_threads={}\r\n", self.local_threads));
        s.push_str(&format!("index_date_created={}\r\n", o(self.index_date_created)));
        s.push_str(&format!("index_date_accessed={}\r\n", o(self.index_date_accessed)));
        s.push_str(&format!("close_to_tray={}\r\n", o(self.close_to_tray)));
        s.push_str(&format!("show_tray_icon={}\r\n", o(self.show_tray_icon)));
        s.push_str("; file icons in the result list (View > Show icons)\r\n");
        s.push_str(&format!("show_icons={}\r\n", o(self.show_icons)));
        s.push_str(&format!("hotkey={}\r\n", esc(&self.hotkey)));
        s.push_str("\r\n[folders]\r\n; folder=<path>|<monitor 0/1>|<rescan every N minutes, 0 = never>|<daily rescan time HH:MM, empty = none>\r\n");
        for f in &self.folders {
            let at = f.rescan_at.map(format_hhmm).unwrap_or_default();
            s.push_str(&format!("folder={}|{}|{}|{}\r\n", esc(&f.path), o(f.monitor), f.rescan_minutes, at));
        }
        s.push_str("\r\n[exclude]\r\n; path=<full folder path, or a folder name with wildcards such as node_modules>\r\n");
        for e in &self.exclude {
            s.push_str(&format!("path={}\r\n", esc(e)));
        }
        s.push_str("; files=<file name wildcards separated by ;>   hidden/system=<0/1>\r\n");
        s.push_str(&format!("files={}\r\n", esc(&self.exclude_files)));
        s.push_str(&format!("hidden={}\r\n", o(self.exclude_hidden)));
        s.push_str(&format!("system={}\r\n", o(self.exclude_system)));
        s.push_str("\r\n[bookmarks]\r\n; bookmark=<name><TAB><search><TAB><flags: c=case w=whole word p=path r=regex d=descending><TAB><filter><TAB><sort>\r\n");
        for bm in &self.bookmarks {
            let mut fl = String::new();
            for (on, c) in [(bm.case, 'c'), (bm.whole_word, 'w'), (bm.path, 'p'), (bm.regex, 'r'), (!bm.ascending, 'd')] {
                if on {
                    fl.push(c);
                }
            }
            let clean = |x: &str| esc(x).replace('\t', " ");
            s.push_str(&format!("bookmark={}\t{}\t{}\t{}\t{}\r\n", clean(&bm.name), clean(&bm.search), fl, bm.filter, clean(&bm.sort)));
        }
        s.push_str("\r\n[history]\r\n");
        s.push_str(&format!("keep={}\r\n", o(self.keep_history)));
        for h in &self.history {
            s.push_str(&format!("search={}\r\n", esc(h)));
        }
        s.push_str("\r\n[search]\r\n");
        s.push_str(&format!("match_case={}\r\n", o(self.match_case)));
        s.push_str(&format!("match_whole_word={}\r\n", o(self.match_whole_word)));
        s.push_str(&format!("match_path={}\r\n", o(self.match_path)));
        s.push_str(&format!("regex={}\r\n", o(self.regex)));
        s.push_str(&format!("sort={}\r\n", self.sort));
        s.push_str(&format!("ascending={}\r\n", o(self.ascending)));
        s.push_str("\r\n[http]\r\n");
        s.push_str(&format!("enabled={}\r\n", o(self.http_enabled)));
        s.push_str(&format!("bind={}\r\n", esc(&self.http_bind)));
        s.push_str(&format!("port={}\r\n", self.http_port));
        s.push_str(&format!("username={}\r\n", esc(&self.http_username)));
        s.push_str(&format!("password={}\r\n", esc(&self.http_password)));
        s.push_str(&format!("allow_download={}\r\n", o(self.http_allow_download)));
        s.push_str(&format!("page_size={}\r\n", self.http_page_size));
        s.push_str("; other names the page is reached by (comma-separated, * = any); IP addresses and this computer's names always work\r\n");
        s.push_str(&format!("hosts={}\r\n", esc(&self.http_hosts)));
        s.push_str("; web page customization: home folder (empty = <data folder>\\HTTP Server), default page, title\r\n");
        s.push_str(&format!("home={}\r\n", esc(&self.http_home)));
        s.push_str(&format!("default_page={}\r\n", esc(&self.http_default_page)));
        s.push_str(&format!("title={}\r\n", esc(&self.http_title)));
        s.push_str("\r\n[window]\r\n");
        if let Some((x, y, w, h)) = self.window {
            s.push_str(&format!("rect={x},{y},{w},{h}\r\n"));
        }
        let cols: Vec<String> = self.columns.iter().map(|c| c.to_string()).collect();
        s.push_str(&format!("columns={}\r\n", cols.join(",")));
        let tmp = Self::path(data_dir).with_extension("ini.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(&tmp, Self::path(data_dir))
    }
}

/// Where settings and the index live: next to the exe if a `portable.txt` file exists there,
/// otherwise %LOCALAPPDATA%\Anything.
pub fn default_data_dir() -> PathBuf {
    let exe = crate::util::exe_path();
    if let Some(dir) = exe.parent() {
        if dir.join("portable.txt").exists() {
            adopt_old_data(dir, dir);
            return dir.to_path_buf();
        }
    }
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join("Anything");
    adopt_old_data(&base.join(OLD_NAME), &dir);
    dir
}

/// Where official releases look for updates: set when the release is built (the release
/// workflow passes ANY_UPDATE_URL); empty in builds of your own.
pub const BUILT_IN_UPDATE_URL: &str = match option_env!("ANY_UPDATE_URL") {
    Some(u) => u,
    None => "",
};

/// What the program was called before 0.1 was released ("Better Everything").
const OLD_NAME: &str = "BetterEverything";

/// The first time: copy (never move: the old copy may still be running) the settings and index
/// of a build from before the rename, so nothing has to be set up or indexed again.
fn adopt_old_data(old: &Path, new: &Path) {
    let old_ini = old.join(format!("{OLD_NAME}.ini"));
    if Config::path(new).exists() || !old_ini.exists() {
        return;
    }
    if std::fs::create_dir_all(new).is_err() {
        return;
    }
    if new.join("index.db").exists() || std::fs::copy(old.join("index.db"), new.join("index.db")).is_ok() || !old.join("index.db").exists() {
        let _ = std::fs::copy(&old_ini, Config::path(new));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adopts_data_from_before_the_rename() {
        let base = std::env::temp_dir().join(format!("any_adopt_{}", std::process::id()));
        let (old, new) = (base.join("old"), base.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("BetterEverything.ini"), "[general]\r\nregex=1\r\n").unwrap();
        std::fs::write(old.join("index.db"), b"db").unwrap();
        adopt_old_data(&old, &new);
        assert_eq!(std::fs::read_to_string(Config::path(&new)).unwrap(), "[general]\r\nregex=1\r\n");
        assert_eq!(std::fs::read(new.join("index.db")).unwrap(), b"db");
        // Copied, not moved; and only the first time.
        assert!(old.join("BetterEverything.ini").exists() && old.join("index.db").exists());
        std::fs::write(old.join("index.db"), b"newer").unwrap();
        adopt_old_data(&old, &new);
        assert_eq!(std::fs::read(new.join("index.db")).unwrap(), b"db");
        // Portable: the old settings file next to the new one.
        std::fs::remove_file(Config::path(&new)).unwrap();
        std::fs::write(new.join("BetterEverything.ini"), "[general]\r\n").unwrap();
        adopt_old_data(&new, &new);
        assert_eq!(std::fs::read_to_string(Config::path(&new)).unwrap(), "[general]\r\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("any_cfg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = Config::default();
        assert!(!c.show_icons, "file icons are off unless asked for");
        c.show_icons = true;
        c.folders.push(FolderCfg { path: r"\\srv\share\x".into(), monitor: false, rescan_minutes: 30, rescan_at: Some(3 * 60 + 5) });
        c.folders.push(FolderCfg::new(r"D:\Data".into(), false));
        c.exclude.push("node_modules".into());
        c.exclude_files = "*.tmp;~$*".into();
        c.exclude_hidden = true;
        c.bookmarks.push(Bookmark { name: "Big videos".into(), search: "video: size:>1gb".into(), whole_word: true, filter: 8, sort: "size".into(), ascending: false, ..Default::default() });
        c.bookmarks.push(Bookmark { name: "a|b".into(), search: "x | y".into(), ascending: true, ..Default::default() });
        c.push_history("first");
        c.push_history("second");
        c.push_history("first");
        assert_eq!(c.history, vec!["first".to_string(), "second".to_string()]);
        assert_eq!(parse_hhmm("3:05"), Some(185));
        assert_eq!(parse_hhmm("24:00"), None);
        c.exclude.push(r"C:\Windows\WinSxS".into());
        c.http_password = "p=a\\ss".into();
        c.window = Some((1, 2, 3, 4));
        c.index_date_accessed = false;
        c.columns = vec![200, 300, 80, 120, -120, 110];
        c.http_home = r"D:\web home".into();
        c.http_default_page = "index.html".into();
        c.http_title = "Files @ Home".into();
        c.save(&dir).unwrap();
        let l = Config::load(&dir);
        assert_eq!(l, c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The example in README.md means what it says when copied into the file.
    #[test]
    fn readme_example() {
        let readme = include_str!("../README.md");
        let start = readme.find("```ini\n").or_else(|| readme.find("```ini\r\n")).expect("ini example") + 7;
        let block = &readme[start..];
        let c = Config::parse(&block[..block.find("```").unwrap()]);
        assert!(c.index_ntfs && c.quick_rescans && c.check_updates && c.index_date_created && !c.index_date_accessed);
        assert_eq!((c.network_threads, c.update_url.as_str(), c.hotkey.as_str()), (64, BUILT_IN_UPDATE_URL, "Ctrl+Alt+F"));
        assert_eq!(c.exclude, vec![r"C:\Windows\WinSxS".to_string(), "node_modules".to_string()]);
        assert_eq!(c.exclude_files, "*.tmp;~$*");
        assert_eq!((c.http_bind.as_str(), c.http_hosts.as_str(), c.http_home.as_str(), c.http_default_page.as_str()), ("0.0.0.0", "", "", ""));
        assert_eq!(c.folders.len(), 2);
        assert_eq!(c.bookmarks.len(), 1);
    }

    /// Files edited by hand in other encodings keep their settings (they used to load as the
    /// defaults, which were then saved over them).
    #[test]
    fn hand_edited_encodings() {
        let dir = std::env::temp_dir().join(format!("any_cfg_enc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "[general]\r\nindex_ntfs=0\r\n[folders]\r\nfolder=D:\\מסמכים\\Café|1|0|\r\n";
        let check = |bytes: Vec<u8>| {
            std::fs::write(Config::path(&dir), bytes).unwrap();
            let c = Config::try_load(&dir).unwrap();
            assert!(!c.index_ntfs);
            assert_eq!(c.folders.len(), 1);
            c.folders[0].path.clone()
        };
        let mut utf8_bom = b"\xEF\xBB\xBF".to_vec();
        utf8_bom.extend_from_slice(text.as_bytes());
        assert_eq!(check(utf8_bom), "D:\\מסמכים\\Café");
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(text.encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert_eq!(check(utf16), "D:\\מסמכים\\Café");
        let mut utf16be = vec![0xFE, 0xFF];
        utf16be.extend(text.encode_utf16().flat_map(|u| u.to_be_bytes()));
        assert_eq!(check(utf16be), "D:\\מסמכים\\Café");
        // ANSI (not valid UTF-8): 0xE9 is a letter in every Windows code page ("é" in 1252).
        let ansi = b"[general]\r\nindex_ntfs=0\r\n[folders]\r\nfolder=D:\\Caf\xE9|1|0|\r\n".to_vec();
        let p = check(ansi);
        assert_eq!(p.chars().count(), "D:\\Café".chars().count());
        assert!(!p.contains('\u{FFFD}'));
        // No file at all: the defaults.
        assert!(Config::try_load(&dir.join("missing")).is_ok_and(|c| c == Config::default()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
