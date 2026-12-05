//! Modal dialogs built from in-memory DLGTEMPLATEs (no resource compiler needed).

use crate::config::{Config, FolderCfg};
use crate::util::{from_wide, normalize_folder_path, wide};
use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BROWSEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const C_BUTTON: u16 = 0x0080;
const C_EDIT: u16 = 0x0081;
const C_STATIC: u16 = 0x0082;
const C_LISTBOX: u16 = 0x0083;

const BS_PUSH: u32 = 0;
const BS_DEF: u32 = 1;
const BS_CHECK: u32 = 3;
const BS_GROUP: u32 = 7;
const ES_AUTOH: u32 = 0x80;
const ES_PASS: u32 = 0x20;
const ES_MULTI: u32 = 0x4 | 0x1000 | 0x40; // MULTILINE | WANTRETURN | AUTOVSCROLL
const ES_NUM: u32 = 0x2000;
const ES_READONLY: u32 = 0x800;
const LB_STYLE: u32 = 0x1 | 0x100; // NOTIFY | NOINTEGRALHEIGHT
const TAB: u32 = 0x0001_0000; // WS_TABSTOP
const BORDER: u32 = 0x0080_0000;
const VSCROLL: u32 = 0x0020_0000;
const EX_CLIENTEDGE: u32 = 0x200;

pub const IDOK_: u16 = 1;
pub const IDCANCEL_: u16 = 2;

pub struct Tpl {
    w: Vec<u16>,
}

impl Tpl {
    pub fn new(title: &str, cx: i16, cy: i16) -> Tpl {
        let mut t = Tpl { w: Vec::new() };
        let style: u32 = 0x40 | 0x80 | 0x800 | 0x8000_0000 | 0x00C0_0000 | 0x0008_0000; // SETFONT|MODALFRAME|CENTER|POPUP|CAPTION|SYSMENU
        t.dword(style);
        t.dword(0);
        t.word(0); // cdit
        t.word(0);
        t.word(0);
        t.word(cx as u16);
        t.word(cy as u16);
        t.word(0); // menu
        t.word(0); // class
        t.str(title);
        t.word(9);
        t.str("Segoe UI");
        t
    }
    fn word(&mut self, v: u16) {
        self.w.push(v);
    }
    fn dword(&mut self, v: u32) {
        self.w.push(v as u16);
        self.w.push((v >> 16) as u16);
    }
    fn str(&mut self, s: &str) {
        self.w.extend(s.encode_utf16());
        self.w.push(0);
    }
    fn item(&mut self, class: u16, text: &str, id: u16, r: (i16, i16, i16, i16), style: u32, ex: u32) {
        if self.w.len() % 2 == 1 {
            self.w.push(0);
        }
        self.dword(style | 0x4000_0000 | 0x1000_0000); // CHILD | VISIBLE
        self.dword(ex);
        self.word(r.0 as u16);
        self.word(r.1 as u16);
        self.word(r.2 as u16);
        self.word(r.3 as u16);
        self.word(id);
        self.word(0xFFFF);
        self.word(class);
        self.str(text);
        self.word(0);
        self.w[4] += 1;
    }
    pub fn label(&mut self, text: &str, r: (i16, i16, i16, i16)) {
        self.item(C_STATIC, text, 0xFFFF, r, 0, 0);
    }
    pub fn label_id(&mut self, text: &str, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_STATIC, text, id, r, 0, 0);
    }
    pub fn button(&mut self, text: &str, id: u16, r: (i16, i16, i16, i16), default: bool) {
        self.item(C_BUTTON, text, id, r, if default { BS_DEF } else { BS_PUSH } | TAB, 0);
    }
    pub fn check(&mut self, text: &str, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_BUTTON, text, id, r, BS_CHECK | TAB, 0);
    }
    pub fn group(&mut self, text: &str, r: (i16, i16, i16, i16)) {
        self.item(C_BUTTON, text, 0xFFFF, r, BS_GROUP, 0);
    }
    pub fn edit(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_EDIT, "", id, r, ES_AUTOH | TAB | BORDER, EX_CLIENTEDGE);
    }
    pub fn edit_num(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_EDIT, "", id, r, ES_AUTOH | ES_NUM | TAB | BORDER, EX_CLIENTEDGE);
    }
    pub fn password(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_EDIT, "", id, r, ES_AUTOH | ES_PASS | TAB | BORDER, EX_CLIENTEDGE);
    }
    pub fn multiline(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_EDIT, "", id, r, ES_MULTI | TAB | BORDER | VSCROLL, EX_CLIENTEDGE);
    }
    /// Read-only text with line wrapping and a scroll bar (the text can be selected and copied).
    pub fn readonly_text(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_EDIT, "", id, r, ES_MULTI | ES_READONLY | TAB | BORDER | VSCROLL, EX_CLIENTEDGE);
    }
    pub fn listbox(&mut self, id: u16, r: (i16, i16, i16, i16)) {
        self.item(C_LISTBOX, "", id, r, LB_STYLE | TAB | BORDER | VSCROLL, EX_CLIENTEDGE);
    }
    fn build(&self) -> Vec<u32> {
        let mut out = vec![0u32; self.w.len().div_ceil(2) + 1];
        unsafe { std::ptr::copy_nonoverlapping(self.w.as_ptr(), out.as_mut_ptr() as *mut u16, self.w.len()) };
        out
    }
}

pub trait Dlg {
    fn init(&mut self, h: HWND);
    /// Return Some(code) to close the dialog with that result.
    fn command(&mut self, h: HWND, id: u16, code: u16) -> Option<isize>;
}

struct Holder<'a> {
    d: &'a mut dyn Dlg,
}

unsafe extern "system" fn dlg_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => {
            SetWindowLongPtrW(h, GWLP_USERDATA, lp);
            let holder = &mut *(lp as *mut Holder);
            holder.d.init(h);
            // TRUE makes the system focus the first control, over a focus `init` chose itself
            // (Add to Bookmarks selects the name to type over).
            let f = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus();
            if !f.is_null() && IsChild(h, f) != 0 {
                0
            } else {
                1
            }
        }
        WM_COMMAND => {
            let p = GetWindowLongPtrW(h, GWLP_USERDATA) as *mut Holder;
            if p.is_null() {
                return 0;
            }
            let id = (wp & 0xFFFF) as u16;
            let code = ((wp >> 16) & 0xFFFF) as u16;
            if let Some(r) = (*p).d.command(h, id, code) {
                EndDialog(h, r);
            }
            1
        }
        WM_CLOSE => {
            EndDialog(h, IDCANCEL_ as isize);
            1
        }
        _ => 0,
    }
}

pub fn run(owner: HWND, tpl: &Tpl, d: &mut dyn Dlg) -> isize {
    let buf = tpl.build();
    let mut holder = Holder { d };
    unsafe { DialogBoxIndirectParamW(GetModuleHandleW(std::ptr::null()), buf.as_ptr() as *const DLGTEMPLATE, owner, Some(dlg_proc), &mut holder as *mut Holder as isize) }
}

// ------------------------------------------------------------------ helpers

pub fn get_text(h: HWND, id: u16) -> String {
    let mut buf = vec![0u16; 32768];
    let n = unsafe { GetDlgItemTextW(h, id as i32, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n as usize])
}
pub fn set_text(h: HWND, id: u16, s: &str) {
    let w = wide(s);
    unsafe { SetDlgItemTextW(h, id as i32, w.as_ptr()) };
}
pub fn set_check(h: HWND, id: u16, on: bool) {
    unsafe {
        SendMessageW(GetDlgItem(h, id as i32), 0x00F1 /*BM_SETCHECK*/, on as usize, 0)
    };
}
pub fn is_checked(h: HWND, id: u16) -> bool {
    unsafe {
        SendMessageW(GetDlgItem(h, id as i32), 0x00F0 /*BM_GETCHECK*/, 0, 0) == 1
    }
}
fn lb_clear(h: HWND, id: u16) {
    unsafe { SendMessageW(GetDlgItem(h, id as i32), LB_RESETCONTENT, 0, 0) };
}
fn lb_add(h: HWND, id: u16, s: &str) {
    let w = wide(s);
    unsafe { SendMessageW(GetDlgItem(h, id as i32), LB_ADDSTRING, 0, w.as_ptr() as isize) };
}
fn lb_sel(h: HWND, id: u16) -> Option<usize> {
    let r = unsafe { SendMessageW(GetDlgItem(h, id as i32), LB_GETCURSEL, 0, 0) };
    if r < 0 {
        None
    } else {
        Some(r as usize)
    }
}
fn lb_set_sel(h: HWND, id: u16, i: Option<usize>) {
    unsafe { SendMessageW(GetDlgItem(h, id as i32), LB_SETCURSEL, i.unwrap_or(usize::MAX), 0) };
}
fn enable(h: HWND, id: u16, on: bool) {
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(GetDlgItem(h, id as i32), on as i32) };
}
pub fn message(owner: HWND, text: &str, title: &str, flags: u32) -> i32 {
    let t = wide(text);
    let c = wide(title);
    unsafe { MessageBoxW(owner, t.as_ptr(), c.as_ptr(), flags) }
}

pub fn browse_folder(owner: HWND, title: &str) -> Option<String> {
    let t = wide(title);
    let mut name = vec![0u16; 1024];
    let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
    bi.hwndOwner = owner;
    bi.pszDisplayName = name.as_mut_ptr();
    bi.lpszTitle = t.as_ptr();
    bi.ulFlags = 0x1 | 0x40 | 0x10; // RETURNONLYFSDIRS | NEWDIALOGSTYLE | EDITBOX
    unsafe {
        let pidl = SHBrowseForFolderW(&bi);
        if pidl.is_null() {
            return None;
        }
        let mut path = vec![0u16; 32768];
        let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr());
        CoTaskMemFree(pidl as *const _);
        if ok == 0 {
            return None;
        }
        let p = from_wide(&path);
        if p.is_empty() {
            None
        } else {
            Some(p)
        }
    }
}

// ------------------------------------------------------------------ Index health

/// What each indexed drive and folder is doing, and what went wrong lately.
pub struct HealthDlg {
    report: Box<dyn Fn() -> String>,
    shown: String,
}

const H_TEXT: u16 = 100;
const H_REFRESH: u16 = 101;
const H_COPY: u16 = 102;

impl HealthDlg {
    pub fn new(report: impl Fn() -> String + 'static) -> Self {
        HealthDlg { report: Box::new(report), shown: String::new() }
    }
    pub fn template() -> Tpl {
        let mut t = Tpl::new("Index Health", 440, 290);
        t.readonly_text(H_TEXT, (8, 8, 424, 254));
        t.button("&Refresh", H_REFRESH, (8, 268, 60, 15), false);
        t.button("&Copy", H_COPY, (72, 268, 60, 15), false);
        t.button("Close", IDCANCEL_, (372, 268, 60, 15), true);
        t
    }
    fn show(&mut self, h: HWND) {
        self.shown = (self.report)();
        set_text(h, H_TEXT, &self.shown.replace('\n', "\r\n"));
    }
}

impl Dlg for HealthDlg {
    fn init(&mut self, h: HWND) {
        self.show(h);
    }
    fn command(&mut self, h: HWND, id: u16, _code: u16) -> Option<isize> {
        match id {
            H_REFRESH => self.show(h),
            H_COPY => {
                super::shell::set_clipboard(h, &self.shown);
            }
            IDOK_ | IDCANCEL_ => return Some(0),
            _ => {}
        }
        None
    }
}

// ------------------------------------------------------------------ Folders & shares

pub struct FoldersDlg {
    pub folders: Vec<FolderCfg>,
    pub rescan_now: Vec<String>,
    loading: bool,
}

const F_LIST: u16 = 100;
const F_ADD_BROWSE: u16 = 101;
const F_ADD_PATH: u16 = 102;
const F_REMOVE: u16 = 103;
const F_RESCAN: u16 = 104;
const F_PATH: u16 = 110;
const F_MONITOR: u16 = 111;
const F_INTERVAL: u16 = 112;
const F_DAILY: u16 = 113;

impl FoldersDlg {
    pub fn new(folders: Vec<FolderCfg>) -> Self {
        FoldersDlg { folders, rescan_now: Vec::new(), loading: false }
    }
    pub fn template() -> Tpl {
        let mut t = Tpl::new("Folders and Network Shares", 330, 256);
        t.label("Folders indexed in addition to local NTFS drives. Network shares (\\\\server\\share), mapped drives and non-NTFS drives are supported.", (8, 7, 314, 18));
        t.listbox(F_LIST, (8, 28, 248, 112));
        t.button("&Browse...", F_ADD_BROWSE, (262, 28, 60, 15), false);
        t.button("&Remove", F_REMOVE, (262, 47, 60, 15), false);
        t.button("Rescan &now", F_RESCAN, (262, 66, 60, 15), false);
        t.group("Selected folder", (8, 144, 314, 52));
        t.check("&Monitor changes live", F_MONITOR, (16, 158, 110, 12));
        t.label("Full rescan every (minutes, 0 = never):", (132, 160, 134, 10));
        t.edit_num(F_INTERVAL, (268, 157, 46, 13));
        t.label("Daily full rescan at (HH:MM):", (132, 178, 134, 10));
        t.edit(F_DAILY, (268, 175, 46, 13));
        t.label("Add a path or UNC share:", (8, 204, 120, 10));
        t.edit(F_PATH, (8, 215, 248, 14));
        t.button("&Add", F_ADD_PATH, (262, 214, 60, 15), false);
        t.button("OK", IDOK_, (206, 236, 56, 15), true);
        t.button("Cancel", IDCANCEL_, (266, 236, 56, 15), false);
        t
    }
    fn refresh(&mut self, h: HWND, sel: Option<usize>) {
        lb_clear(h, F_LIST);
        for f in &self.folders {
            let mut s = f.path.clone();
            let mut opts = Vec::new();
            if f.monitor {
                opts.push("live".to_string());
            }
            if f.rescan_minutes > 0 {
                opts.push(format!("rescan {} min", f.rescan_minutes));
            }
            if let Some(at) = f.rescan_at {
                opts.push(format!("daily {}", crate::config::format_hhmm(at)));
            }
            if crate::util::is_network_path(&f.path) {
                opts.push("network".into());
            }
            if !opts.is_empty() {
                s.push_str(&format!("    ({})", opts.join(", ")));
            }
            lb_add(h, F_LIST, &s);
        }
        lb_set_sel(h, F_LIST, sel.filter(|&i| i < self.folders.len()));
        self.sync_selected(h);
    }
    fn sync_selected(&mut self, h: HWND) {
        let sel = lb_sel(h, F_LIST);
        self.loading = true;
        match sel.and_then(|i| self.folders.get(i)) {
            Some(f) => {
                set_check(h, F_MONITOR, f.monitor);
                set_text(h, F_INTERVAL, &f.rescan_minutes.to_string());
                set_text(h, F_DAILY, &f.rescan_at.map(crate::config::format_hhmm).unwrap_or_default());
            }
            None => {
                set_check(h, F_MONITOR, false);
                set_text(h, F_INTERVAL, "");
                set_text(h, F_DAILY, "");
            }
        }
        self.loading = false;
        for id in [F_MONITOR, F_INTERVAL, F_DAILY, F_REMOVE, F_RESCAN] {
            enable(h, id, sel.is_some());
        }
    }
    fn add(&mut self, h: HWND, p: &str) {
        let p = normalize_folder_path(p);
        if p.is_empty() {
            return;
        }
        if p.len() < 2 || !(p.starts_with(r"\\") || p.as_bytes()[1] == b':') {
            message(h, "Please enter a full path such as D:\\Data or \\\\server\\share.", "Add folder", MB_ICONWARNING);
            return;
        }
        if crate::index::walk::is_bare_server(&p) {
            // A whole server: add each of its disk shares.
            match crate::index::walk::list_shares(&p) {
                Ok(shares) if !shares.is_empty() => {
                    let list = shares.join("\n");
                    if message(h, &format!("Add these {} shares of {p}?\n\n{list}", shares.len()), "Add server", MB_YESNO | MB_ICONQUESTION) == IDYES {
                        for s in shares {
                            if !self.folders.iter().any(|f| f.path.eq_ignore_ascii_case(&s)) {
                                self.folders.push(FolderCfg::new(s, true));
                            }
                        }
                        let n = self.folders.len();
                        self.refresh(h, Some(n - 1));
                    }
                }
                Ok(_) => {
                    message(h, &format!("{p} has no shared folders that can be indexed."), "Add server", MB_ICONINFORMATION);
                }
                Err(e) => {
                    message(h, &format!("Could not list the shares of {p} (error {e})."), "Add server", MB_ICONWARNING);
                }
            }
            return;
        }
        if self.folders.iter().any(|f| f.path.eq_ignore_ascii_case(&p)) {
            return;
        }
        if crate::index::walk::stat(&p).is_none()
            && message(h, &format!("{p} is not reachable right now.\n\nAdd it anyway? It will be indexed when it becomes available."), "Add folder", MB_YESNO | MB_ICONQUESTION) != IDYES
        {
            return;
        }
        let network = crate::util::is_network_path(&p);
        self.folders.push(FolderCfg::new(p, network));
        let n = self.folders.len();
        self.refresh(h, Some(n - 1));
    }
}

impl Dlg for FoldersDlg {
    fn init(&mut self, h: HWND) {
        self.refresh(h, if self.folders.is_empty() { None } else { Some(0) });
    }
    fn command(&mut self, h: HWND, id: u16, code: u16) -> Option<isize> {
        match id {
            F_LIST if code == 1 => self.sync_selected(h),
            F_ADD_BROWSE => {
                if let Some(p) = browse_folder(h, "Choose a folder or network share to index") {
                    self.add(h, &p);
                }
            }
            F_ADD_PATH => {
                let p = get_text(h, F_PATH);
                self.add(h, &p);
                set_text(h, F_PATH, "");
            }
            F_REMOVE => {
                if let Some(i) = lb_sel(h, F_LIST) {
                    if i < self.folders.len() {
                        self.folders.remove(i);
                        let n = self.folders.len();
                        self.refresh(h, if n == 0 { None } else { Some(i.min(n - 1)) });
                    }
                }
            }
            F_RESCAN => {
                if let Some(f) = lb_sel(h, F_LIST).and_then(|i| self.folders.get(i)) {
                    self.rescan_now.push(f.path.clone());
                    message(h, &format!("{} will be rescanned when you press OK.", f.path), "Rescan", MB_ICONINFORMATION);
                }
            }
            F_MONITOR if code == 0 && !self.loading => {
                if let Some(i) = lb_sel(h, F_LIST) {
                    if let Some(f) = self.folders.get_mut(i) {
                        f.monitor = is_checked(h, F_MONITOR);
                    }
                    self.refresh(h, Some(i));
                }
            }
            F_INTERVAL if code == 0x0300 && !self.loading => {
                if let Some(i) = lb_sel(h, F_LIST) {
                    let v: u32 = get_text(h, F_INTERVAL).trim().parse().unwrap_or(0);
                    if let Some(f) = self.folders.get_mut(i) {
                        f.rescan_minutes = v;
                    }
                }
            }
            F_DAILY if code == 0x0300 && !self.loading => {
                if let Some(i) = lb_sel(h, F_LIST) {
                    let t = get_text(h, F_DAILY);
                    let v = crate::config::parse_hhmm(&t);
                    if let Some(f) = self.folders.get_mut(i) {
                        if v.is_some() || t.trim().is_empty() {
                            f.rescan_at = v;
                        }
                    }
                }
            }
            IDOK_ => {
                let daily = get_text(h, F_DAILY);
                if lb_sel(h, F_LIST).is_some() && !daily.trim().is_empty() && crate::config::parse_hhmm(&daily).is_none() {
                    message(h, "Enter the daily rescan time as HH:MM (24-hour clock), e.g. 03:00, or leave it empty.", "Folders", MB_ICONWARNING);
                    return None;
                }
                let pending = get_text(h, F_PATH);
                if !pending.trim().is_empty() {
                    self.add(h, &pending);
                }
                return Some(1);
            }
            IDCANCEL_ => return Some(2),
            _ => {}
        }
        None
    }
}

// ------------------------------------------------------------------ HTTP server

pub struct HttpDlg {
    pub cfg: Config,
    pub status: String,
    pub data_dir: std::path::PathBuf,
}

const H_ENABLE: u16 = 200;
const H_BIND: u16 = 201;
const H_PORT: u16 = 202;
const H_USER: u16 = 203;
const H_PASS: u16 = 204;
const H_DL: u16 = 205;
const H_STATUS: u16 = 206;
const H_OPEN: u16 = 207;
const H_HOME: u16 = 208;
const H_HOME_BROWSE: u16 = 209;
const H_DEFPAGE: u16 = 210;
const H_DEFPAGE_BROWSE: u16 = 211;
const H_TITLE: u16 = 212;
const H_TEMPLATES: u16 = 213;
const H_OPEN_HOME: u16 = 214;
const H_ZIP: u16 = 215;

impl HttpDlg {
    pub fn template() -> Tpl {
        let mut t = Tpl::new("HTTP Server", 300, 336);
        t.check("&Enable HTTP server (search from any browser on your network)", H_ENABLE, (8, 8, 284, 12));
        t.label("&Listen on (IP addresses, comma separated; 0.0.0.0 = all):", (8, 28, 284, 10));
        t.edit(H_BIND, (8, 39, 200, 14));
        t.label("&Port:", (216, 28, 40, 10));
        t.edit_num(H_PORT, (216, 39, 76, 14));
        t.group("Authentication (leave empty for none)", (8, 60, 284, 50));
        t.label("&Username:", (16, 75, 50, 10));
        t.edit(H_USER, (70, 73, 214, 14));
        t.label("Pass&word:", (16, 92, 50, 10));
        t.password(H_PASS, (70, 90, 214, 14));
        t.check("Allow opening and &downloading files", H_DL, (8, 116, 284, 12));
        t.label("Folders as one .&zip, up to", (20, 135, 108, 10));
        t.edit_num(H_ZIP, (130, 132, 32, 14));
        t.label("GB (0 = never)", (166, 135, 100, 10));
        t.group("Web page", (8, 152, 284, 128));
        t.label("Page &title:", (16, 167, 60, 10));
        t.edit(H_TITLE, (80, 165, 204, 14));
        t.label("&Home folder (files here override the built-in page: main.css, header.html, logos…):", (16, 185, 268, 18));
        t.edit(H_HOME, (16, 204, 204, 14));
        t.button("Browse...", H_HOME_BROWSE, (224, 203, 60, 15), false);
        t.label("Default &page (a page in the home folder that replaces the built-in page):", (16, 224, 268, 10));
        t.edit(H_DEFPAGE, (16, 235, 204, 14));
        t.button("Browse...", H_DEFPAGE_BROWSE, (224, 234, 60, 15), false);
        t.button("&Create starter files", H_TEMPLATES, (16, 257, 96, 15), false);
        t.button("Open home &folder", H_OPEN_HOME, (116, 257, 84, 15), false);
        t.label_id("", H_STATUS, (8, 288, 284, 20));
        t.button("Open in &browser", H_OPEN, (8, 314, 76, 15), false);
        t.button("OK", IDOK_, (176, 314, 56, 15), true);
        t.button("Cancel", IDCANCEL_, (236, 314, 56, 15), false);
        t
    }

    /// The home folder currently entered (or the default one when the field is empty).
    fn home_dir(&self, h: HWND) -> std::path::PathBuf {
        let typed = get_text(h, H_HOME).trim().to_string();
        if typed.is_empty() {
            crate::http::home::default_home_dir(&self.data_dir)
        } else {
            std::path::PathBuf::from(normalize_folder_path(&typed))
        }
    }
}

impl Dlg for HttpDlg {
    fn init(&mut self, h: HWND) {
        set_check(h, H_ENABLE, self.cfg.http_enabled);
        set_text(h, H_BIND, &self.cfg.http_bind);
        set_text(h, H_PORT, &self.cfg.http_port.to_string());
        set_text(h, H_USER, &self.cfg.http_username);
        set_text(h, H_PASS, &self.cfg.http_password);
        set_check(h, H_DL, self.cfg.http_allow_download);
        set_text(h, H_ZIP, &self.cfg.http_zip_max_gb.to_string());
        set_text(h, H_TITLE, &self.cfg.http_title);
        set_text(h, H_HOME, &self.cfg.http_home);
        set_text(h, H_DEFPAGE, &self.cfg.http_default_page);
        // Grey hint in the empty field: the folder used when none is set (as in Everything).
        let def = crate::http::home::default_home_dir(&self.data_dir);
        let cue = wide(&format!("(default) {}", def.display()));
        unsafe {
            SendMessageW(GetDlgItem(h, H_HOME as i32), 0x1501 /* EM_SETCUEBANNER */, 1, cue.as_ptr() as isize)
        };
        set_text(h, H_STATUS, &format!("Status: {}", self.status));
    }
    fn command(&mut self, h: HWND, id: u16, _code: u16) -> Option<isize> {
        match id {
            H_OPEN => {
                let port = get_text(h, H_PORT).trim().parse::<u16>().unwrap_or(self.cfg.http_port);
                super::shell::open_url(h, &format!("http://localhost:{port}/"));
            }
            H_HOME_BROWSE => {
                if let Some(p) = browse_folder(h, "Choose the HTTP server home folder") {
                    set_text(h, H_HOME, &p);
                }
            }
            H_DEFPAGE_BROWSE => {
                let dir = self.home_dir(h);
                if let Some(f) = pick_file(h, &dir, "Choose the default page (inside the home folder)") {
                    match f.strip_prefix(&dir) {
                        Ok(rel) => set_text(h, H_DEFPAGE, &rel.display().to_string().replace('\\', "/")),
                        Err(_) => {
                            message(h, "The default page must be inside the home folder.", "HTTP Server", MB_ICONWARNING);
                        }
                    }
                }
            }
            H_TEMPLATES => {
                let dir = self.home_dir(h);
                match crate::http::home::write_templates(&dir) {
                    Ok(created) => {
                        let what = if created.is_empty() { "All starter files already exist.".to_string() } else { format!("Created: {}", created.join(", ")) };
                        message(
                            h,
                            &format!(
                                "{what}\n\nFolder: {}\n\nEdit main.css (styles), header.html / footer.html, or put a logo or favicon.ico there. Changes show up when you refresh the browser.\n\nTo replace the whole page, edit default-page-template.html and choose it as the Default page.",
                                dir.display()
                            ),
                            "HTTP Server",
                            MB_ICONINFORMATION,
                        );
                    }
                    Err(e) => {
                        message(h, &format!("Could not create files in {}: {e}", dir.display()), "HTTP Server", MB_ICONERROR);
                    }
                }
            }
            H_OPEN_HOME => {
                let dir = self.home_dir(h);
                if !dir.is_dir() {
                    message(h, "The home folder doesn't exist yet. Use \"Create starter files\" to create it.", "HTTP Server", MB_ICONINFORMATION);
                } else {
                    super::shell::open(h, &dir.display().to_string());
                }
            }
            IDOK_ => {
                let port: u16 = match get_text(h, H_PORT).trim().parse() {
                    Ok(p) if p > 0 => p,
                    _ => {
                        message(h, "Please enter a port between 1 and 65535.", "HTTP Server", MB_ICONWARNING);
                        return None;
                    }
                };
                let Ok(zip_max_gb) = get_text(h, H_ZIP).trim().parse::<u32>() else {
                    message(h, "Please enter the largest folder download in GB (0 = folders can't be downloaded).", "HTTP Server", MB_ICONWARNING);
                    return None;
                };
                let home = get_text(h, H_HOME).trim().to_string();
                if !home.is_empty() && !std::path::Path::new(&normalize_folder_path(&home)).is_dir() {
                    message(h, "The home folder doesn't exist.", "HTTP Server", MB_ICONWARNING);
                    return None;
                }
                let bind = get_text(h, H_BIND).trim().to_string();
                self.cfg.http_enabled = is_checked(h, H_ENABLE);
                self.cfg.http_bind = if bind.is_empty() { "0.0.0.0".into() } else { bind };
                self.cfg.http_port = port;
                self.cfg.http_username = get_text(h, H_USER);
                self.cfg.http_password = get_text(h, H_PASS);
                self.cfg.http_allow_download = is_checked(h, H_DL);
                self.cfg.http_zip_max_gb = zip_max_gb;
                self.cfg.http_title = get_text(h, H_TITLE).trim().to_string();
                self.cfg.http_home = if home.is_empty() { String::new() } else { normalize_folder_path(&home) };
                self.cfg.http_default_page = get_text(h, H_DEFPAGE).trim().to_string();
                let public = self.cfg.http_bind.split(',').any(|b| {
                    let b = b.trim();
                    b != "127.0.0.1" && b != "::1" && b != "localhost"
                });
                if self.cfg.http_enabled
                    && public
                    && self.cfg.http_password.is_empty()
                    && message(
                        h,
                        "The server will be reachable from other computers without a password, and everyone on the network will be able to search your file names (and open/download files if allowed).\n\nContinue?",
                        "HTTP Server",
                        MB_YESNO | MB_ICONWARNING,
                    ) != IDYES
                {
                    return None;
                }
                return Some(1);
            }
            IDCANCEL_ => return Some(2),
            _ => {}
        }
        None
    }
}

/// Standard "Open file" dialog starting in `dir`.
fn pick_file(owner: HWND, dir: &std::path::Path, title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW};
    let mut file = vec![0u16; 4096];
    let filter: Vec<u16> = "Web pages (*.html;*.htm)\0*.html;*.htm\0All files\0*.*\0\0".encode_utf16().collect();
    let initial = wide(&dir.display().to_string());
    let t = wide(title);
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrInitialDir = initial.as_ptr();
    ofn.lpstrTitle = t.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
        return None;
    }
    Some(std::path::PathBuf::from(from_wide(&file)))
}

// ------------------------------------------------------------------ Options

pub struct OptionsDlg {
    pub cfg: Config,
    pub autostart: bool,
    /// The service was installed or removed while the dialog was open.
    pub service_changed: bool,
}

const O_NTFS: u16 = 300;
const O_REMOVABLE: u16 = 301;
const O_ELEVATE: u16 = 302;
const O_RESCAN: u16 = 303;
const O_TRAY: u16 = 304;
const O_AUTOSTART: u16 = 305;
const O_HOTKEY: u16 = 306;
const O_SAVE: u16 = 307;
const O_NETTHREADS: u16 = 308;
const O_EXCLUDE: u16 = 309;
const O_HISTORY: u16 = 310;
const O_SVC_STATUS: u16 = 311;
const O_SVC_INSTALL: u16 = 312;
const O_SVC_REMOVE: u16 = 313;
const O_EX_HIDDEN: u16 = 314;
const O_EX_SYSTEM: u16 = 315;
const O_EX_FILES: u16 = 316;
const O_DATE_CREATED: u16 = 317;
const O_DATE_ACCESSED: u16 = 318;
const O_QUICK: u16 = 319;

impl OptionsDlg {
    pub fn new(cfg: Config, autostart: bool) -> OptionsDlg {
        OptionsDlg { cfg, autostart, service_changed: false }
    }

    pub fn template() -> Tpl {
        let mut t = Tpl::new("Options", 300, 398);
        t.check("Index local &NTFS drives (instant, via the master file table)", O_NTFS, (8, 8, 286, 12));
        t.check("Include &removable NTFS drives", O_REMOVABLE, (8, 22, 286, 12));
        t.check("Run as &administrator at startup when the service isn't installed", O_ELEVATE, (8, 36, 286, 12));
        t.check("Rescan &folders at startup", O_RESCAN, (8, 50, 140, 12));
        t.check("&Quick catch-up (changed folders only)", O_QUICK, (150, 50, 142, 12));
        t.check("&Close button keeps running in the notification area", O_TRAY, (8, 64, 286, 12));
        t.check("Start with &Windows", O_AUTOSTART, (8, 78, 286, 12));
        t.check("Remember search &history", O_HISTORY, (8, 92, 286, 12));
        t.check("Index date crea&ted", O_DATE_CREATED, (8, 106, 140, 12));
        t.check("Index date accessed", O_DATE_ACCESSED, (150, 106, 142, 12));
        t.label("Global &hotkey to show the window (e.g. Ctrl+Alt+F):", (8, 126, 190, 10));
        t.edit(O_HOTKEY, (200, 124, 92, 14));
        t.label("&Save the index every (minutes):", (8, 144, 190, 10));
        t.edit_num(O_SAVE, (200, 142, 92, 14));
        t.label("Most parallel requests per &network share (auto-tuned):", (8, 162, 190, 10));
        t.edit_num(O_NETTHREADS, (200, 160, 92, 14));
        t.group("Anything service: NTFS indexing without administrator rights", (8, 180, 284, 52));
        t.label_id("", O_SVC_STATUS, (16, 193, 268, 18));
        t.button("&Install service", O_SVC_INSTALL, (16, 212, 88, 15), false);
        t.button("Remo&ve service", O_SVC_REMOVE, (108, 212, 80, 15), false);
        t.group("Exclude from the index", (8, 238, 284, 136));
        t.check("Hidden files and fol&ders", O_EX_HIDDEN, (16, 252, 130, 12));
        t.check("S&ystem files and folders", O_EX_SYSTEM, (150, 252, 134, 12));
        t.label("Fold&ers: full paths, or folder names with wildcards (node_modules, .git), one per line:", (16, 268, 268, 18));
        t.multiline(O_EXCLUDE, (16, 287, 268, 50));
        t.label("Fi&les: wildcards separated by ; (for example *.tmp;~$*;Thumbs.db):", (16, 342, 268, 10));
        t.edit(O_EX_FILES, (16, 354, 268, 14));
        t.button("OK", IDOK_, (176, 380, 56, 15), true);
        t.button("Cancel", IDCANCEL_, (236, 380, 56, 15), false);
        t
    }

    fn refresh_service(&self, h: HWND) {
        use crate::service::{installed_is_outdated, state, State};
        let st = state();
        let (text, install_label, can_remove) = match st {
            State::NotInstalled => ("Not installed. Install it once (one administrator prompt) and NTFS drives are indexed instantly without running as administrator.", "&Install service", false),
            State::Running if installed_is_outdated() => ("Running, but it is an older build. Update it to match this version.", "&Update service", true),
            State::Running => ("Running. NTFS drives are indexed through the service; no administrator prompt is needed.", "Re&install service", true),
            State::Starting => ("Starting…", "Re&install service", true),
            State::Stopped => ("Installed but stopped. Reinstall to start it again.", "&Start service", true),
            State::Stopping => ("Stopping…", "Re&install service", true),
            State::Unknown => ("Status unknown.", "&Install service", true),
        };
        set_text(h, O_SVC_STATUS, text);
        set_text(h, O_SVC_INSTALL, install_label);
        enable(h, O_SVC_REMOVE, can_remove);
    }

    fn run_service_action(&mut self, h: HWND, install: bool) {
        let args = if install { "--install-service" } else { "--uninstall-service" };
        set_text(h, O_SVC_STATUS, if install { "Installing…" } else { "Removing…" });
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(h, 0) };
        let r = super::shell::run_elevated_wait(h, args);
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(h, 1) };
        crate::service::forget_cached_state();
        match r {
            Ok(0) => {
                self.service_changed = true;
                if install {
                    // Using the service makes elevation at startup unnecessary.
                    set_check(h, O_ELEVATE, false);
                }
            }
            Ok(_) => {} // the elevated helper reported the error itself
            Err(e) => {
                message(h, &e, "Anything service", MB_ICONWARNING);
            }
        }
        self.refresh_service(h);
    }
}

impl Dlg for OptionsDlg {
    fn init(&mut self, h: HWND) {
        set_check(h, O_NTFS, self.cfg.index_ntfs);
        set_check(h, O_REMOVABLE, self.cfg.index_removable);
        set_check(h, O_ELEVATE, self.cfg.elevate_on_start);
        set_check(h, O_RESCAN, self.cfg.rescan_folders_on_start);
        set_check(h, O_QUICK, self.cfg.quick_rescans);
        set_check(h, O_TRAY, self.cfg.close_to_tray);
        set_check(h, O_AUTOSTART, self.autostart);
        set_check(h, O_HISTORY, self.cfg.keep_history);
        set_check(h, O_DATE_CREATED, self.cfg.index_date_created);
        set_check(h, O_DATE_ACCESSED, self.cfg.index_date_accessed);
        set_text(h, O_HOTKEY, &self.cfg.hotkey);
        set_text(h, O_SAVE, &self.cfg.save_interval_minutes.to_string());
        set_text(h, O_NETTHREADS, &self.cfg.network_threads.to_string());
        set_text(h, O_EXCLUDE, &self.cfg.exclude.join("\r\n"));
        set_check(h, O_EX_HIDDEN, self.cfg.exclude_hidden);
        set_check(h, O_EX_SYSTEM, self.cfg.exclude_system);
        set_text(h, O_EX_FILES, &self.cfg.exclude_files);
        self.refresh_service(h);
    }
    fn command(&mut self, h: HWND, id: u16, _code: u16) -> Option<isize> {
        match id {
            O_SVC_INSTALL => self.run_service_action(h, true),
            O_SVC_REMOVE => {
                if message(
                    h,
                    "Remove the Anything service?\n\nNTFS drives will then need administrator rights again (or are indexed more slowly by walking folders).",
                    "Anything service",
                    MB_YESNO | MB_ICONQUESTION,
                ) == IDYES
                {
                    self.run_service_action(h, false);
                }
            }
            IDOK_ => {
                let hk = get_text(h, O_HOTKEY).trim().to_string();
                if !hk.is_empty() && super::parse_hotkey(&hk).is_none() {
                    message(h, "Hotkey not understood. Use something like Ctrl+Alt+F or Win+Shift+E.", "Options", MB_ICONWARNING);
                    return None;
                }
                self.cfg.index_ntfs = is_checked(h, O_NTFS);
                self.cfg.index_removable = is_checked(h, O_REMOVABLE);
                self.cfg.elevate_on_start = is_checked(h, O_ELEVATE);
                self.cfg.rescan_folders_on_start = is_checked(h, O_RESCAN);
                self.cfg.quick_rescans = is_checked(h, O_QUICK);
                self.cfg.close_to_tray = is_checked(h, O_TRAY);
                self.cfg.keep_history = is_checked(h, O_HISTORY);
                self.cfg.index_date_created = is_checked(h, O_DATE_CREATED);
                self.cfg.index_date_accessed = is_checked(h, O_DATE_ACCESSED);
                if !self.cfg.keep_history {
                    self.cfg.history.clear();
                }
                self.autostart = is_checked(h, O_AUTOSTART);
                self.cfg.hotkey = hk;
                self.cfg.save_interval_minutes = get_text(h, O_SAVE).trim().parse().unwrap_or(10).clamp(1, 1440);
                self.cfg.network_threads = get_text(h, O_NETTHREADS).trim().parse().unwrap_or(64).clamp(1, 128);
                self.cfg.exclude = get_text(h, O_EXCLUDE).lines().map(normalize_folder_path).filter(|s| !s.is_empty()).collect();
                self.cfg.exclude_hidden = is_checked(h, O_EX_HIDDEN);
                self.cfg.exclude_system = is_checked(h, O_EX_SYSTEM);
                self.cfg.exclude_files = get_text(h, O_EX_FILES).trim().to_string();
                return Some(1);
            }
            IDCANCEL_ => return Some(2),
            _ => {}
        }
        None
    }
}

// ------------------------------------------------------------------ Bookmarks

/// Add / rename / delete bookmarks.
pub struct BookmarksDlg {
    pub bookmarks: Vec<crate::config::Bookmark>,
    /// Pre-filled for "Add bookmark".
    pub new_bm: Option<crate::config::Bookmark>,
    /// Filling the edit boxes from the list: ignore their change notifications.
    pub loading: bool,
}

const B_LIST: u16 = 400;
const B_NAME: u16 = 401;
const B_SEARCH: u16 = 402;
const B_DELETE: u16 = 403;
const B_UP: u16 = 404;
const B_DOWN: u16 = 405;

impl BookmarksDlg {
    pub fn template(adding: bool) -> Tpl {
        let mut t = Tpl::new(if adding { "Add to Bookmarks" } else { "Organize Bookmarks" }, 300, 214);
        t.listbox(B_LIST, (8, 8, 222, 120));
        t.button("Move &up", B_UP, (236, 8, 56, 15), false);
        t.button("Move do&wn", B_DOWN, (236, 27, 56, 15), false);
        t.button("&Delete", B_DELETE, (236, 46, 56, 15), false);
        t.label("&Name:", (8, 136, 40, 10));
        t.edit(B_NAME, (52, 134, 240, 14));
        t.label("&Search:", (8, 156, 40, 10));
        t.edit(B_SEARCH, (52, 154, 240, 14));
        t.label("The search options (match case, whole word, path, regex, filter and sort) are saved with the bookmark.", (8, 174, 284, 18));
        t.button("OK", IDOK_, (176, 194, 56, 15), true);
        t.button("Cancel", IDCANCEL_, (236, 194, 56, 15), false);
        t
    }

    fn refresh(&mut self, h: HWND, sel: Option<usize>) {
        lb_clear(h, B_LIST);
        for b in &self.bookmarks {
            lb_add(h, B_LIST, &format!("{}    —    {}", b.name, b.search));
        }
        lb_set_sel(h, B_LIST, sel.filter(|&i| i < self.bookmarks.len()));
        self.sync(h);
    }

    fn sync(&mut self, h: HWND) {
        let sel = lb_sel(h, B_LIST);
        self.loading = true;
        if let Some(b) = sel.and_then(|i| self.bookmarks.get(i)) {
            set_text(h, B_NAME, &b.name);
            set_text(h, B_SEARCH, &b.search);
        }
        self.loading = false;
        for id in [B_DELETE, B_UP, B_DOWN, B_NAME, B_SEARCH] {
            enable(h, id, sel.is_some());
        }
    }

    fn store_edits(&mut self, h: HWND) {
        if let Some(i) = lb_sel(h, B_LIST) {
            if let Some(b) = self.bookmarks.get_mut(i) {
                let name = get_text(h, B_NAME).trim().to_string();
                if !name.is_empty() {
                    b.name = name;
                }
                b.search = get_text(h, B_SEARCH);
            }
        }
    }
}

impl Dlg for BookmarksDlg {
    fn init(&mut self, h: HWND) {
        if let Some(b) = self.new_bm.take() {
            self.bookmarks.push(b);
            let n = self.bookmarks.len();
            self.refresh(h, Some(n - 1));
            unsafe {
                let e = GetDlgItem(h, B_NAME as i32);
                windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(e);
                SendMessageW(e, 0x00B1 /*EM_SETSEL*/, 0, -1);
            }
        } else {
            self.refresh(h, if self.bookmarks.is_empty() { None } else { Some(0) });
        }
    }
    fn command(&mut self, h: HWND, id: u16, code: u16) -> Option<isize> {
        match id {
            B_LIST if code == 1 => self.sync(h),
            B_NAME | B_SEARCH if code == 0x0300 /*EN_CHANGE*/ && !self.loading => {
                self.store_edits(h);
                if let Some(i) = lb_sel(h, B_LIST) {
                    // Update the list text without losing the caret in the edit box.
                    if let Some(b) = self.bookmarks.get(i) {
                        let w = wide(&format!("{}    —    {}", b.name, b.search));
                        unsafe {
                            let lb = GetDlgItem(h, B_LIST as i32);
                            SendMessageW(lb, LB_DELETESTRING, i, 0);
                            SendMessageW(lb, LB_INSERTSTRING, i, w.as_ptr() as isize);
                            SendMessageW(lb, LB_SETCURSEL, i, 0);
                        }
                    }
                }
            }
            B_DELETE => {
                if let Some(i) = lb_sel(h, B_LIST) {
                    if i < self.bookmarks.len() {
                        self.bookmarks.remove(i);
                        let n = self.bookmarks.len();
                        self.refresh(h, if n == 0 { None } else { Some(i.min(n - 1)) });
                    }
                }
            }
            B_UP | B_DOWN => {
                if let Some(i) = lb_sel(h, B_LIST) {
                    let j = if id == B_UP { i.checked_sub(1) } else { Some(i + 1).filter(|&j| j < self.bookmarks.len()) };
                    if let Some(j) = j {
                        self.bookmarks.swap(i, j);
                        self.refresh(h, Some(j));
                    }
                }
            }
            IDOK_ => {
                self.store_edits(h);
                self.bookmarks.retain(|b| !b.name.trim().is_empty());
                return Some(1);
            }
            IDCANCEL_ => return Some(2),
            _ => {}
        }
        None
    }
}
