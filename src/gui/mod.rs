//! Native Win32 user interface. The result list is a virtual ListView (LVS_OWNERDATA), so
//! showing 50 million results costs nothing: only visible rows are ever formatted.
//! Searching happens on a worker thread; every keystroke cancels the previous search.

// HWND & friends are opaque handles typed as raw pointers; we never dereference them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod dialogs;
pub mod icon;
pub mod shell;
pub mod shellmenu;

use crate::app::App;
use crate::db::f;
use crate::search::{search, Options, Results, SortKey};
use crate::util::{format_bytes, format_local_time, format_size_kb, is_elevated, thousands, wide};
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "AnythingMainWnd";
/// The main window's class, and the WM_COMMAND id that exits the program (File → Exit): the
/// installer uses them to close running copies before replacing their files.
pub const MAIN_CLASS: &str = CLASS;
pub const EXIT_COMMAND: u16 = M_EXIT;
const WM_APP_RESULTS: u32 = WM_APP + 1;
const WM_APP_DBCHANGED: u32 = WM_APP + 2;
const WM_APP_TRAY: u32 = WM_APP + 3;
pub const WM_APP_SHOW: u32 = WM_APP + 4;
/// An update check finished (result in UPDATE_RESULT).
const WM_APP_UPDATE: u32 = WM_APP + 5;
/// An update download finished (result in UPDATE_RESULT).
const WM_APP_UPDATE_READY: u32 = WM_APP + 6;
/// Time for the daily automatic update check.
const WM_APP_UPDATE_AUTO: u32 = WM_APP + 7;

const ID_EDIT: usize = 1001;
const ID_LIST: usize = 1002;
const TIMER_STATUS: usize = 1;
const TIMER_REFRESH: usize = 2;

const M_EXPORT: u16 = 2001;
const M_EXIT: u16 = 2002;
const M_COPY_PATH: u16 = 2010;
const M_COPY_NAME: u16 = 2011;
const M_SELECT_ALL: u16 = 2013;
const M_FOCUS_SEARCH: u16 = 2014;
const M_CASE: u16 = 2020;
const M_WW: u16 = 2021;
const M_PATH: u16 = 2022;
const M_REGEX: u16 = 2023;
const M_FILTER: u16 = 2030;
const M_SORT: u16 = 2050; // +0..6
const M_ASC: u16 = 2043;
const M_DESC: u16 = 2044;
const M_REFRESH: u16 = 2045;
const M_ICONS: u16 = 2046;
/// Show/hide column i of COLS.
const M_COL_BASE: u16 = 2600;
const M_FOLDERS: u16 = 2060;
const M_RESCAN: u16 = 2061;
const M_SAVE: u16 = 2062;
const M_ELEVATE: u16 = 2063;
const M_HTTP: u16 = 2070;
const M_OPTIONS: u16 = 2071;
const M_DATADIR: u16 = 2072;
const M_HELP: u16 = 2080;
const M_ABOUT: u16 = 2081;
const M_UPDATE: u16 = 2082;
const M_ESCAPE: u16 = 2090;
const C_OPEN: u16 = 2100;
const C_REVEAL: u16 = 2101;
const C_COPY_PATH: u16 = 2102;
const C_COPY_NAME: u16 = 2103;
const C_PROPS: u16 = 2104;
const C_SEARCH_IN: u16 = 2105;
const C_COPY_DIR: u16 = 2106;
const C_RENAME: u16 = 2107;
const C_DELETE: u16 = 2108;
const M_BM_ADD: u16 = 2040;
const M_BM_ORGANIZE: u16 = 2041;
const M_HIST_CLEAR: u16 = 2042;
const M_SERVICE: u16 = 2064;
const M_HEALTH: u16 = 2065;
/// Bookmarks are M_BM_BASE + index, recent searches M_HIST_BASE + index.
const M_BM_BASE: u16 = 2300;
const M_HIST_BASE: u16 = 2500;
const MAX_MENU_ITEMS: u16 = 150;
const T_SHOW: u16 = 2200;
const T_EXIT: u16 = 2201;

const SORTS: [(SortKey, &str); 7] = [
    (SortKey::Name, "&Name"),
    (SortKey::Path, "&Path"),
    (SortKey::Size, "&Size"),
    (SortKey::DateModified, "&Date Modified"),
    (SortKey::DateCreated, "Date &Created"),
    (SortKey::DateAccessed, "Date Acc&essed"),
    (SortKey::Extension, "E&xtension"),
];

/// The result list's columns: title, right-aligned, sort key. Their widths live in
/// `Config::columns` in this order (a width <= 0 means hidden).
const COLS: [(&str, bool, SortKey); 6] = [
    ("Name", false, SortKey::Name),
    ("Path", false, SortKey::Path),
    ("Size", true, SortKey::Size),
    ("Date Modified", false, SortKey::DateModified),
    ("Date Created", false, SortKey::DateCreated),
    ("Date Accessed", false, SortKey::DateAccessed),
];
const COL_CREATED: usize = 4;
const COL_ACCESSED: usize = 5;

const FILTERS: [(&str, &str); 9] = [
    ("&Everything", ""),
    ("&Folders", "folder:"),
    ("F&iles", "file:"),
    // The same extension lists as the search macros (audio:, zip:, …).
    ("&Audio", "audio:"),
    ("&Compressed", "zip:"),
    ("&Document", "doc:"),
    ("E&xecutable", "exe:"),
    ("&Picture", "pic:"),
    ("&Video", "video:"),
];

struct Req {
    seq: u64,
    query: String,
    opts: Options,
    sort: SortKey,
    asc: bool,
}

struct Gui {
    app: Arc<App>,
    hwnd: Cell<HWND>,
    edit: Cell<HWND>,
    list: Cell<HWND>,
    status: Cell<HWND>,
    font: Cell<HFONT>,
    big_font: Cell<HFONT>,
    dpi: Cell<u32>,
    results: RefCell<Arc<Results>>,
    seq: Cell<u64>,
    user_seq: Cell<u64>,
    /// `seq` of the results on screen (a smaller value than `seq`: a search is running).
    shown_seq: Cell<u64>,
    /// When Enter was pressed in the search box while its search was still running: the first
    /// result is opened when it arrives.
    open_when_shown: Cell<Option<std::time::Instant>>,
    latest: Arc<AtomicU64>,
    slot: Arc<Mutex<Option<(u64, Results)>>>,
    tx: crossbeam_channel::Sender<Req>,
    sort: Cell<SortKey>,
    asc: Cell<bool>,
    case: Cell<bool>,
    ww: Cell<bool>,
    path: Cell<bool>,
    regex: Cell<bool>,
    filter: Cell<usize>,
    cell_texts: RefCell<CellTexts>,
    str_buf: RefCell<String>,
    icons: RefCell<Option<shell::IconCache>>,
    menu: Cell<HMENU>,
    tray: Cell<bool>,
    icon_small: Cell<HICON>,
    refresh_pending: Cell<bool>,
    /// The index changed while nobody could see the results.
    held: HeldRefresh,
    /// The index was locked when a row was last drawn: don't wait for it again until the
    /// repaint timer (a paint asks for every visible cell separately).
    db_busy: Cell<bool>,
    /// Entries in the index, as last seen by the status bar.
    live: Cell<usize>,
    db_flag: Arc<AtomicBool>,
    hotkey: Cell<bool>,
    taskbar_created: Cell<u32>,
    bm_menu: Cell<HMENU>,
    hist_menu: Cell<HMENU>,
    /// COLS index of each list view column, in insertion order (= the column's iSubItem).
    cols: RefCell<Vec<usize>>,
    cols_menu: Cell<HMENU>,
    /// Set right before we start in-place renaming (so a slow click doesn't start it).
    renaming: Cell<bool>,
    /// The file being renamed in place, captured when editing starts: rows can move while
    /// the user types (live refreshes), so the row number isn't enough at the end.
    rename_path: RefCell<Option<String>>,
}

/// The texts handed to the list view for its cells (LVN_GETDISPINFO). The control may go on
/// using a text during the next two such notifications (so its documentation says), so
/// three buffers take turns; a single one was overwritten by the very next cell.
#[derive(Default)]
struct CellTexts {
    bufs: [Vec<u16>; 3],
    turn: usize,
}

impl CellTexts {
    /// Keep `s` (as NUL-terminated UTF-16) and return where it is: valid and unchanged
    /// until the third call after this one.
    fn put(&mut self, s: &str) -> *mut u16 {
        self.turn = (self.turn + 1) % self.bufs.len();
        let buf = &mut self.bufs[self.turn];
        buf.clear();
        buf.extend(s.encode_utf16());
        buf.push(0);
        buf.as_mut_ptr()
    }
}

/// Live refreshes held back while nobody can see the results (the window hidden in the tray
/// or minimized). Every change of the index used to run the search again, visible or not:
/// with a search typed in that is 35-50 ms of CPU across all cores each time, up to three
/// times a second on a busy disk. One refresh when the window is back serves the user as well.
#[derive(Default)]
struct HeldRefresh(Cell<bool>);

impl HeldRefresh {
    /// A refresh is wanted (the index changed, or the refresh timer fired). True: go ahead.
    /// False: nobody is looking; it is held until [`HeldRefresh::take`].
    fn allow(&self, visible: bool) -> bool {
        if !visible {
            self.0.set(true);
        }
        visible
    }

    /// The window is back: was a refresh held? (True once.)
    fn take(&self) -> bool {
        self.0.replace(false)
    }
}

thread_local! {
    static GUI: RefCell<Option<Rc<Gui>>> = const { RefCell::new(None) };
}

fn gui() -> Option<Rc<Gui>> {
    GUI.with(|g| g.borrow().clone())
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v as i64 * dpi as i64 / 96) as i32
}

unsafe fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    SendMessageW(h, msg, wp, lp)
}

pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut vk = 0u32;
    for part in s.split('+').map(|p| p.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "windows" => mods |= MOD_WIN,
            "space" => vk = 0x20,
            "tab" => vk = 0x09,
            "`" | "~" | "oem3" => vk = 0xC0,
            p if p.len() == 1 && p.as_bytes()[0].is_ascii_alphanumeric() => vk = p.as_bytes()[0].to_ascii_uppercase() as u32,
            p if p.starts_with('f') && p[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) => vk = 0x70 + p[1..].parse::<u32>().unwrap() - 1,
            _ => return None,
        }
    }
    // Letters, digits, Space and Tab need Ctrl, Alt or Win: alone or with just Shift the global
    // hotkey would take that key (a capital letter) away from every other program.
    if vk == 0 || (mods & !MOD_SHIFT == 0 && !(0x70..=0x87).contains(&vk)) {
        return None;
    }
    Some((mods, vk))
}

// ------------------------------------------------------------------ entry point

pub fn run(app: Arc<App>, start_hidden: bool) -> i32 {
    unsafe {
        // OLE (not just COM) is needed for dragging files out of the list.
        windows_sys::Win32::System::Ole::OleInitialize(std::ptr::null());
        let hinst = GetModuleHandleW(std::ptr::null());
        let icc = INITCOMMONCONTROLSEX { dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES | ICC_STANDARD_CLASSES };
        InitCommonControlsEx(&icc);
        let icon_big = icon::make_icon(32);
        let icon_small = icon::make_icon(16);
        let class = wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon_big,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as usize as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&wc);

        // Search worker thread.
        let (tx, rx) = crossbeam_channel::unbounded::<Req>();
        let latest = Arc::new(AtomicU64::new(0));
        let slot: Arc<Mutex<Option<(u64, Results)>>> = Arc::new(Mutex::new(None));
        let cfg = app.shared.config.read().clone();
        let g = Rc::new(Gui {
            app: app.clone(),
            hwnd: Cell::new(std::ptr::null_mut()),
            edit: Cell::new(std::ptr::null_mut()),
            list: Cell::new(std::ptr::null_mut()),
            status: Cell::new(std::ptr::null_mut()),
            font: Cell::new(std::ptr::null_mut()),
            big_font: Cell::new(std::ptr::null_mut()),
            dpi: Cell::new(96),
            results: RefCell::new(Arc::new(Results::empty())),
            seq: Cell::new(0),
            user_seq: Cell::new(0),
            shown_seq: Cell::new(0),
            open_when_shown: Cell::new(None),
            latest: latest.clone(),
            slot: slot.clone(),
            tx,
            sort: Cell::new(SortKey::parse(&cfg.sort)),
            asc: Cell::new(cfg.ascending),
            case: Cell::new(cfg.match_case),
            ww: Cell::new(cfg.match_whole_word),
            path: Cell::new(cfg.match_path),
            regex: Cell::new(cfg.regex),
            filter: Cell::new(0),
            cell_texts: RefCell::new(CellTexts::default()),
            str_buf: RefCell::new(String::with_capacity(512)),
            icons: RefCell::new(None),
            menu: Cell::new(std::ptr::null_mut()),
            tray: Cell::new(false),
            icon_small: Cell::new(icon_small),
            refresh_pending: Cell::new(false),
            held: HeldRefresh::default(),
            db_busy: Cell::new(false),
            live: Cell::new(0),
            db_flag: Arc::new(AtomicBool::new(false)),
            hotkey: Cell::new(false),
            taskbar_created: Cell::new(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr())),
            bm_menu: Cell::new(std::ptr::null_mut()),
            hist_menu: Cell::new(std::ptr::null_mut()),
            cols: RefCell::new(Vec::new()),
            cols_menu: Cell::new(std::ptr::null_mut()),
            renaming: Cell::new(false),
            rename_path: RefCell::new(None),
        });
        GUI.with(|x| *x.borrow_mut() = Some(g.clone()));

        let title = wide(&format!("Anything{}", if is_elevated() { " (Administrator)" } else { "" }));
        let (x, y, w, h) = cfg.window.unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT, 1100, 700));
        let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, x, y, w, h, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null());
        if hwnd.is_null() {
            return 1;
        }
        if cfg.window.is_some() {
            // The rectangle was saved from GetWindowPlacement, which uses workspace coordinates
            // (shifted by a taskbar on the left or top edge): create the window there (on the
            // right monitor, at its DPI) and then let the counterpart, SetWindowPlacement, put it
            // exactly back. Otherwise such a taskbar moved the window by its size at every start.
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            wp.showCmd = SW_HIDE as u32; // shown below (or not, when starting hidden)
            wp.rcNormalPosition = RECT { left: x, top: y, right: x + w, bottom: y + h };
            SetWindowPlacement(hwnd, &wp);
            // Make sure a saved position is still on a monitor.
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut r);
            if MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_null() {
                SetWindowPos(hwnd, std::ptr::null_mut(), 100, 100, 1100, 700, SWP_NOZORDER);
            }
        }

        {
            let hw = hwnd as isize;
            let slot2 = slot.clone();
            let latest2 = latest.clone();
            let shared = app.shared.clone();
            std::thread::Builder::new()
                .name("search".into())
                .spawn(move || {
                    while let Ok(mut req) = rx.recv() {
                        while let Ok(r) = rx.try_recv() {
                            req = r;
                        }
                        let res = {
                            // A content: search reads files with the index held: say so, so
                            // other searches and the window don't queue behind it.
                            let _long = crate::search::reads_files(&req.query, &req.opts).then(|| shared.long_read());
                            let db = shared.read_db();
                            let cancel = || latest2.load(Ordering::Relaxed) != req.seq;
                            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| search(&db, &req.query, &req.opts, req.sort, req.asc, &cancel))) {
                                Ok(r) => r,
                                // Answer anyway: the window waits for the search it started.
                                Err(_) => Some(Results { errors: vec!["the search failed (internal error)".into()], epoch: db.epoch, generation: db.generation, ..Results::empty() }),
                            }
                        };
                        if let Some(r) = res {
                            *slot2.lock() = Some((req.seq, r));
                            PostMessageW(hw as HWND, WM_APP_RESULTS, 0, 0);
                        }
                    }
                })
                .expect("spawn search thread");
        }
        {
            // Automatic update checks: a minute after starting, then daily.
            let hw = hwnd as isize;
            std::thread::Builder::new()
                .name("update timer".into())
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    loop {
                        if PostMessageW(hw as HWND, WM_APP_UPDATE_AUTO, 0, 0) == 0 {
                            return; // the window is gone
                        }
                        std::thread::sleep(std::time::Duration::from_secs(24 * 3600));
                    }
                })
                .expect("spawn update timer");
        }
        {
            let hw = hwnd as isize;
            let flag = g.db_flag.clone();
            app.shared.add_listener(Arc::new(move || {
                if !flag.swap(true, Ordering::AcqRel) {
                    PostMessageW(hw as HWND, WM_APP_DBCHANGED, 0, 0);
                }
            }));
        }
        if !start_hidden {
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            SetForegroundWindow(hwnd);
        }
        let accel = build_accelerators();
        let list = GUI.with(|x| x.borrow().as_ref().map(|g| g.list.get())).unwrap_or(std::ptr::null_mut());
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            // While a name is being edited in place, its keys (Esc to cancel, F5, Ctrl+…) belong
            // to the edit box, not to the window's shortcuts.
            let editing = !list.is_null() && {
                let edit = send(list, LVM_GETEDITCONTROL, 0, 0) as HWND;
                !edit.is_null() && msg.hwnd == edit
            };
            if !editing && TranslateAcceleratorW(hwnd, accel, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        DestroyAcceleratorTable(accel);
        // Files put on the clipboard with the Explorer menu's Copy/Cut stay pasteable after we exit.
        windows_sys::Win32::System::Ole::OleFlushClipboard();
        GUI.with(|x| *x.borrow_mut() = None);
        msg.wParam as i32
    }
}

unsafe fn build_accelerators() -> HACCEL {
    let ctrl = FVIRTKEY | FCONTROL;
    let ctrl_shift = FVIRTKEY | FCONTROL | FSHIFT;
    let v = FVIRTKEY;
    let acc = [
        ACCEL { fVirt: ctrl, key: b'F' as u16, cmd: M_FOCUS_SEARCH },
        ACCEL { fVirt: ctrl, key: b'E' as u16, cmd: M_FOCUS_SEARCH },
        ACCEL { fVirt: ctrl, key: b'I' as u16, cmd: M_CASE },
        ACCEL { fVirt: ctrl, key: b'B' as u16, cmd: M_WW },
        ACCEL { fVirt: ctrl, key: b'U' as u16, cmd: M_PATH },
        ACCEL { fVirt: ctrl, key: b'R' as u16, cmd: M_REGEX },
        ACCEL { fVirt: ctrl, key: b'S' as u16, cmd: M_EXPORT },
        ACCEL { fVirt: ctrl, key: b'Q' as u16, cmd: M_EXIT },
        ACCEL { fVirt: ctrl, key: b'D' as u16, cmd: M_BM_ADD },
        ACCEL { fVirt: ctrl_shift, key: b'C' as u16, cmd: M_COPY_PATH },
        ACCEL { fVirt: v, key: VK_F5, cmd: M_REFRESH },
        ACCEL { fVirt: v, key: VK_F1, cmd: M_HELP },
        ACCEL { fVirt: v, key: VK_ESCAPE, cmd: M_ESCAPE },
    ];
    CreateAcceleratorTableW(acc.as_ptr(), acc.len() as i32)
}

// ------------------------------------------------------------------ window creation & layout

unsafe fn create_fonts(g: &Gui) {
    let dpi = g.dpi.get();
    let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
    ncm.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
    crate::util::dpi::nonclient_metrics(&mut ncm, dpi);
    let old = g.font.get();
    let old_big = g.big_font.get();
    let mut lf = ncm.lfMessageFont;
    g.font.set(CreateFontIndirectW(&lf));
    lf.lfHeight = (lf.lfHeight as f32 * 1.25) as i32;
    g.big_font.set(CreateFontIndirectW(&lf));
    if !old.is_null() {
        DeleteObject(old);
    }
    if !old_big.is_null() {
        DeleteObject(old_big);
    }
    for (h, font) in [(g.edit.get(), g.big_font.get()), (g.list.get(), g.font.get()), (g.status.get(), g.font.get())] {
        if !h.is_null() {
            send(h, WM_SETFONT, font as usize, 1);
        }
    }
}

unsafe fn font_height(font: HFONT, hwnd: HWND) -> i32 {
    let dc = GetDC(hwnd);
    let old = SelectObject(dc, font);
    let mut tm: TEXTMETRICW = std::mem::zeroed();
    GetTextMetricsW(dc, &mut tm);
    SelectObject(dc, old);
    ReleaseDC(hwnd, dc);
    tm.tmHeight
}

unsafe fn on_create(g: &Gui, hwnd: HWND) {
    g.hwnd.set(hwnd);
    SetPropW(hwnd, wide(PROFILE_PROP).as_ptr(), profile_id(&g.app.shared.data_dir) as HANDLE);
    g.dpi.set(crate::util::dpi::for_window(hwnd).max(96));
    let hinst = GetModuleHandleW(std::ptr::null());
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        wide("EDIT").as_ptr(),
        std::ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
        0,
        0,
        0,
        0,
        hwnd,
        ID_EDIT as HMENU,
        hinst,
        std::ptr::null(),
    );
    g.edit.set(edit);
    send(edit, EM_SETCUEBANNER, 1, wide("Search files and folders…").as_ptr() as isize);
    SetWindowSubclass(edit, Some(edit_proc), 1, 0);

    let list = CreateWindowExW(
        0,
        wide("SysListView32").as_ptr(),
        std::ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS | LVS_EDITLABELS,
        0,
        0,
        0,
        0,
        hwnd,
        ID_LIST as HMENU,
        hinst,
        std::ptr::null(),
    );
    g.list.set(list);
    SetWindowTheme(list, wide("Explorer").as_ptr(), std::ptr::null());
    let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP | LVS_EX_LABELTIP;
    send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
    // (without icons until told otherwise, in the layout it also has after they are switched off)
    send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, no_icons_list());
    set_list_icons(list, &g.icons, g.app.shared.config.read().show_icons);
    rebuild_columns(g);

    let status = CreateWindowExW(0, wide("msctls_statusbar32").as_ptr(), std::ptr::null(), WS_CHILD | WS_VISIBLE | SBARS_SIZEGRIP, 0, 0, 0, 0, hwnd, std::ptr::null_mut(), hinst, std::ptr::null());
    g.status.set(status);
    create_fonts(g);
    build_menu(g);
    update_tray(g);
    register_hotkey(g);
    update_sort_arrows(g);
    SetTimer(hwnd, TIMER_STATUS, 1000, None);
    update_status(g);
    SetFocus(edit);
    start_search(g, true);
}

unsafe fn layout(g: &Gui) {
    let hwnd = g.hwnd.get();
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut rc);
    let dpi = g.dpi.get();
    let status = g.status.get();
    send(status, WM_SIZE, 0, 0);
    let mut sr: RECT = std::mem::zeroed();
    GetWindowRect(status, &mut sr);
    let sh = sr.bottom - sr.top;
    let parts = [scale(220, dpi), -1];
    send(status, SB_SETPARTS, 2, parts.as_ptr() as isize);
    let m = scale(6, dpi);
    let eh = font_height(g.big_font.get(), hwnd) + scale(10, dpi);
    MoveWindow(g.edit.get(), m, m, (rc.right - 2 * m).max(10), eh, 1);
    let top = m + eh + m;
    MoveWindow(g.list.get(), 0, top, rc.right, (rc.bottom - top - sh).max(10), 1);
}

/// Give the result list its file icons, or take them away (the setting `show_icons`, off by
/// default). Without them the list asks the shell for nothing: the shell's icon list isn't
/// loaded, and no row waits for the icon of an extension it shows for the first time (about
/// 1 ms each, on this thread). Nothing happens if `icons` already is as asked.
unsafe fn set_list_icons(list: HWND, icons: &RefCell<Option<shell::IconCache>>, on: bool) {
    if on == icons.borrow().is_some() {
        return;
    }
    let cache = on.then(shell::IconCache::new);
    let image_list = cache.as_ref().map_or_else(no_icons_list, |c| c.image_list);
    // (stored before the list is told, and not borrowed while it is: it may ask for a row)
    *icons.borrow_mut() = cache;
    // Replacing an image list doesn't destroy it: the one with the icons is the system's,
    // which is why the list view has the style LVS_SHAREIMAGELISTS.
    send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, image_list);
    InvalidateRect(list, std::ptr::null(), 1);
}

/// The image list of a result list without icons: an empty one for icons of one pixel. A
/// list view whose image list is just taken away keeps the room of the icons it had (16
/// pixels before every name, and rows as high as an icon); with this one it gives the room
/// back. Made once and kept for as long as the program runs.
fn no_icons_list() -> isize {
    static LIST: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    *LIST.get_or_init(|| unsafe { ImageList_Create(1, 1, ILC_COLOR32, 0, 0) })
}

unsafe fn build_menu(g: &Gui) {
    let bar = CreateMenu();
    let add = |m: HMENU, id: u16, text: &str| {
        AppendMenuW(m, MF_STRING, id as usize, wide(text).as_ptr());
    };
    let sep = |m: HMENU| {
        AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
    };
    let file = CreatePopupMenu();
    add(file, M_EXPORT, "&Export results...\tCtrl+S");
    sep(file);
    add(file, M_EXIT, "E&xit\tCtrl+Q");
    let edit = CreatePopupMenu();
    add(edit, M_COPY_PATH, "Copy &full path\tCtrl+Shift+C");
    add(edit, M_COPY_NAME, "Copy &name");
    add(edit, C_RENAME, "&Rename\tF2");
    add(edit, C_DELETE, "&Delete (Recycle Bin)\tDel");
    sep(edit);
    add(edit, M_SELECT_ALL, "Select &all");
    add(edit, M_FOCUS_SEARCH, "&Find\tCtrl+F");
    let srch = CreatePopupMenu();
    add(srch, M_CASE, "Match &case\tCtrl+I");
    add(srch, M_WW, "Match &whole word\tCtrl+B");
    add(srch, M_PATH, "Match &path\tCtrl+U");
    add(srch, M_REGEX, "Enable &regex\tCtrl+R");
    sep(srch);
    for (i, (name, _)) in FILTERS.iter().enumerate() {
        add(srch, M_FILTER + i as u16, name);
    }
    sep(srch);
    let hist = CreatePopupMenu();
    AppendMenuW(srch, MF_POPUP, hist as usize, wide("Recent &searches").as_ptr());
    g.hist_menu.set(hist);
    let bms = CreatePopupMenu();
    add(bms, M_BM_ADD, "&Add to bookmarks...\tCtrl+D");
    add(bms, M_BM_ORGANIZE, "&Organize bookmarks...");
    g.bm_menu.set(bms);
    let view = CreatePopupMenu();
    let cols_menu = CreatePopupMenu();
    fill_column_menu(g, cols_menu);
    AppendMenuW(view, MF_POPUP, cols_menu as usize, wide("&Columns").as_ptr());
    g.cols_menu.set(cols_menu);
    sep(view);
    for (i, (_, name)) in SORTS.iter().enumerate() {
        add(view, M_SORT + i as u16, &format!("Sort by {}", name));
    }
    sep(view);
    add(view, M_ASC, "&Ascending");
    add(view, M_DESC, "D&escending");
    sep(view);
    add(view, M_ICONS, "Show &icons");
    sep(view);
    add(view, M_REFRESH, "&Refresh\tF5");
    let index = CreatePopupMenu();
    add(index, M_FOLDERS, "&Folders and network shares...");
    add(index, M_HEALTH, "&Health...");
    add(index, M_RESCAN, "&Rescan everything");
    add(index, M_SAVE, "&Save index now");
    if !is_elevated() {
        sep(index);
        add(index, M_SERVICE, "Index NTFS drives &without administrator rights (service)...");
        add(index, M_ELEVATE, "Restart as &administrator (instant NTFS indexing)");
    }
    let tools = CreatePopupMenu();
    add(tools, M_HTTP, "&HTTP server...");
    add(tools, M_OPTIONS, "&Options...");
    sep(tools);
    add(tools, M_DATADIR, "Open &data folder");
    let help = CreatePopupMenu();
    add(help, M_HELP, "&Search syntax\tF1");
    add(help, M_UPDATE, "Check for &updates...");
    add(help, M_ABOUT, "&About Anything");
    for (m, name) in [(file, "&File"), (edit, "&Edit"), (srch, "&Search"), (bms, "&Bookmarks"), (view, "&View"), (index, "&Index"), (tools, "&Tools"), (help, "&Help")] {
        AppendMenuW(bar, MF_POPUP, m as usize, wide(name).as_ptr());
    }
    SetMenu(g.hwnd.get(), bar);
    g.menu.set(bar);
    update_menu_checks(g);
}

/// Menu text with '&' escaped and length bounded.
fn menu_label(s: &str) -> String {
    let mut t: String = s.chars().take(80).collect();
    if s.chars().count() > 80 {
        t.push('…');
    }
    t.replace('&', "&&")
}

/// Rebuild the Bookmarks / Recent searches popups when they open.
unsafe fn fill_dynamic_menu(g: &Gui, menu: HMENU) {
    if menu == g.cols_menu.get() {
        fill_column_menu(g, menu);
        return;
    }
    let cfg = g.app.shared.config.read().clone();
    if menu == g.bm_menu.get() {
        while GetMenuItemCount(menu) > 2 {
            DeleteMenu(menu, 2, MF_BYPOSITION);
        }
        if !cfg.bookmarks.is_empty() {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            for (i, b) in cfg.bookmarks.iter().take(MAX_MENU_ITEMS as usize).enumerate() {
                AppendMenuW(menu, MF_STRING, (M_BM_BASE + i as u16) as usize, wide(&menu_label(&b.name)).as_ptr());
            }
        }
    } else if menu == g.hist_menu.get() {
        while GetMenuItemCount(menu) > 0 {
            DeleteMenu(menu, 0, MF_BYPOSITION);
        }
        if cfg.history.is_empty() {
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide(if cfg.keep_history { "(no recent searches)" } else { "(search history is off: Tools → Options)" }).as_ptr());
        } else {
            for (i, h) in cfg.history.iter().take(MAX_MENU_ITEMS as usize).enumerate() {
                AppendMenuW(menu, MF_STRING, (M_HIST_BASE + i as u16) as usize, wide(&menu_label(h)).as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, M_HIST_CLEAR as usize, wide("&Clear search history").as_ptr());
        }
    }
}

/// Remember the current search (when a result is used, like Everything).
unsafe fn record_history(g: &Gui) {
    let text = edit_text(g);
    if text.trim().is_empty() {
        return;
    }
    let mut cfg = g.app.shared.config.read().clone();
    if !cfg.keep_history || cfg.history.first().map(|h| h.as_str()) == Some(text.trim()) {
        return;
    }
    cfg.push_history(&text);
    g.app.save_config_quiet(cfg);
}

unsafe fn set_search_text(g: &Gui, text: &str) {
    let t = wide(text);
    SetWindowTextW(g.edit.get(), t.as_ptr());
    send(g.edit.get(), EM_SETSEL, t.len() - 1, (t.len() - 1) as isize);
    SetFocus(g.edit.get());
}

unsafe fn apply_bookmark(g: &Gui, b: &crate::config::Bookmark) {
    g.case.set(b.case);
    g.ww.set(b.whole_word);
    g.path.set(b.path);
    g.regex.set(b.regex);
    g.filter.set((b.filter as usize).min(FILTERS.len() - 1));
    if !b.sort.is_empty() {
        g.sort.set(SortKey::parse(&b.sort));
        g.asc.set(b.ascending);
    }
    update_menu_checks(g);
    update_sort_arrows(g);
    set_search_text(g, &b.search); // EN_CHANGE starts the search
    start_search(g, true);
}

/// Is column `i` of COLS shown? Name always; the date created/accessed columns only while
/// those dates are indexed.
fn col_visible(cfg: &crate::config::Config, i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let w = cfg.columns.get(i).copied().unwrap_or(0);
    w > 0 && (i != COL_CREATED || cfg.index_date_created) && (i != COL_ACCESSED || cfg.index_date_accessed)
}

/// (Re)create the list view columns from the configuration.
unsafe fn rebuild_columns(g: &Gui) {
    let list = g.list.get();
    let header = send(list, LVM_GETHEADER, 0, 0) as HWND;
    while send(header, HDM_GETITEMCOUNT, 0, 0) > 0 {
        if send(list, LVM_DELETECOLUMN, 0, 0) == 0 {
            break;
        }
    }
    let cfg = g.app.shared.config.read().clone();
    let mut cols = Vec::new();
    for (i, (name, right, _)) in COLS.iter().enumerate() {
        if !col_visible(&cfg, i) {
            continue;
        }
        let text = wide(name);
        let mut c: LVCOLUMNW = std::mem::zeroed();
        c.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT | LVCF_SUBITEM;
        c.fmt = if *right { LVCFMT_RIGHT } else { LVCFMT_LEFT };
        c.cx = scale(cfg.columns.get(i).copied().unwrap_or(130).max(20), g.dpi.get());
        c.pszText = text.as_ptr() as *mut u16;
        c.iSubItem = cols.len() as i32;
        send(list, LVM_INSERTCOLUMNW, cols.len(), &c as *const _ as isize);
        cols.push(i);
    }
    *g.cols.borrow_mut() = cols;
    update_sort_arrows(g);
    InvalidateRect(list, std::ptr::null(), 0);
}

/// Remember the current widths of the visible columns in the configuration.
unsafe fn store_column_widths(g: &Gui, cfg: &mut crate::config::Config) {
    let dpi = g.dpi.get();
    for (pos, &i) in g.cols.borrow().iter().enumerate() {
        let w = (send(g.list.get(), LVM_GETCOLUMNWIDTH, pos, 0) as i32 * 96 / dpi as i32).max(20);
        if let Some(c) = cfg.columns.get_mut(i) {
            *c = w;
        }
    }
}

unsafe fn toggle_column(g: &Gui, i: usize) {
    if i == 0 || i >= COLS.len() {
        return;
    }
    let mut cfg = g.app.shared.config.read().clone();
    store_column_widths(g, &mut cfg);
    if cfg.columns.len() < COLS.len() {
        cfg.columns.resize(COLS.len(), 130);
    }
    let w = cfg.columns[i];
    cfg.columns[i] = if w != 0 { -w } else { 130 }; // flip shown <-> hidden, keeping the width
    g.app.save_config_quiet(cfg);
    rebuild_columns(g);
    update_menu_checks(g);
}

/// Show/hide columns (right-click on the column headers, or View → Columns).
unsafe fn column_menu(g: &Gui, x: i32, y: i32) {
    let m = CreatePopupMenu();
    fill_column_menu(g, m);
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, g.hwnd.get(), std::ptr::null());
    DestroyMenu(m);
    if cmd != 0 {
        on_command(g, cmd as u16);
    }
}

unsafe fn fill_column_menu(g: &Gui, m: HMENU) {
    while GetMenuItemCount(m) > 0 {
        DeleteMenu(m, 0, MF_BYPOSITION);
    }
    let cfg = g.app.shared.config.read().clone();
    for (i, (name, _, _)) in COLS.iter().enumerate().skip(1) {
        let indexed = (i != COL_CREATED || cfg.index_date_created) && (i != COL_ACCESSED || cfg.index_date_accessed);
        let mut flags = MF_STRING;
        let text = if indexed {
            if col_visible(&cfg, i) {
                flags |= MF_CHECKED;
            }
            name.to_string()
        } else {
            flags |= MF_GRAYED;
            format!("{name} (not indexed: Tools → Options)")
        };
        AppendMenuW(m, flags, (M_COL_BASE + i as u16) as usize, wide(&text).as_ptr());
    }
}

unsafe fn update_menu_checks(g: &Gui) {
    let m = g.menu.get();
    let chk = |id: u16, on: bool| {
        CheckMenuItem(m, id as u32, MF_BYCOMMAND | if on { MF_CHECKED } else { MF_UNCHECKED });
    };
    chk(M_CASE, g.case.get());
    chk(M_WW, g.ww.get());
    chk(M_PATH, g.path.get());
    chk(M_REGEX, g.regex.get());
    chk(M_ICONS, g.icons.borrow().is_some());
    CheckMenuRadioItem(m, M_FILTER as u32, M_FILTER as u32 + FILTERS.len() as u32 - 1, M_FILTER as u32 + g.filter.get() as u32, MF_BYCOMMAND);
    let si = SORTS.iter().position(|s| s.0 == g.sort.get()).unwrap_or(0) as u32;
    CheckMenuRadioItem(m, M_SORT as u32, M_SORT as u32 + SORTS.len() as u32 - 1, M_SORT as u32 + si, MF_BYCOMMAND);
    CheckMenuRadioItem(m, M_ASC as u32, M_DESC as u32, if g.asc.get() { M_ASC } else { M_DESC } as u32, MF_BYCOMMAND);
}

unsafe fn update_sort_arrows(g: &Gui) {
    let header = send(g.list.get(), LVM_GETHEADER, 0, 0) as HWND;
    let want = match g.sort.get() {
        SortKey::Extension => SortKey::Name,
        k => k,
    };
    let cols = g.cols.borrow().clone();
    let col = cols.iter().position(|&i| COLS[i].2 == want).unwrap_or(usize::MAX);
    for i in 0..cols.len() {
        let mut it: HDITEMW = std::mem::zeroed();
        it.mask = HDI_FORMAT;
        send(header, HDM_GETITEMW, i, &mut it as *mut _ as isize);
        it.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
        if i == col {
            it.fmt |= if g.asc.get() { HDF_SORTUP } else { HDF_SORTDOWN };
        }
        send(header, HDM_SETITEMW, i, &it as *const _ as isize);
    }
}

unsafe fn update_tray(g: &Gui) {
    let want = g.app.shared.config.read().show_tray_icon;
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = g.hwnd.get();
    nid.uID = 1;
    if want {
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = g.icon_small.get();
        let tip = wide("Anything");
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        if Shell_NotifyIconW(if g.tray.get() { NIM_MODIFY } else { NIM_ADD }, &nid) != 0 {
            g.tray.set(true);
        }
    } else if g.tray.get() {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        g.tray.set(false);
    }
}

unsafe fn remove_tray(g: &Gui) {
    if g.tray.get() {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = g.hwnd.get();
        nid.uID = 1;
        Shell_NotifyIconW(NIM_DELETE, &nid);
        g.tray.set(false);
    }
}

unsafe fn register_hotkey(g: &Gui) {
    if g.hotkey.get() {
        UnregisterHotKey(g.hwnd.get(), 1);
        g.hotkey.set(false);
    }
    let hk = g.app.shared.config.read().hotkey.clone();
    if let Some((mods, vk)) = parse_hotkey(&hk) {
        if RegisterHotKey(g.hwnd.get(), 1, mods | MOD_NOREPEAT, vk) != 0 {
            g.hotkey.set(true);
        } else {
            crate::log_warn!("could not register hotkey {hk} (in use by another program?)");
        }
    }
}

unsafe fn show_window(g: &Gui) {
    let h = g.hwnd.get();
    if IsIconic(h) != 0 {
        ShowWindow(h, SW_RESTORE);
    } else {
        ShowWindow(h, SW_SHOW);
    }
    SetForegroundWindow(h);
    SetFocus(g.edit.get());
    send(g.edit.get(), EM_SETSEL, 0, -1);
}

// ------------------------------------------------------------------ searching

unsafe fn edit_text(g: &Gui) -> String {
    let h = g.edit.get();
    let n = GetWindowTextLengthW(h);
    let mut buf = vec![0u16; n as usize + 1];
    GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
    crate::util::from_wide(&buf)
}

unsafe fn start_search(g: &Gui, user: bool) {
    let query = edit_text(g);
    // Apart from the text: with Regex on, the text is one regular expression.
    let filter = Some(FILTERS[g.filter.get()].1).filter(|f| !f.is_empty()).map(str::to_string);
    let seq = g.seq.get() + 1;
    g.seq.set(seq);
    if user {
        g.user_seq.set(seq);
        g.open_when_shown.set(None);
    }
    g.latest.store(seq, Ordering::Relaxed);
    let _ = g.tx.send(Req {
        seq,
        query,
        opts: Options { case: g.case.get(), whole_word: g.ww.get(), path: g.path.get(), regex: g.regex.get(), allow_content: true, within: None, deep: false, filter },
        sort: g.sort.get(),
        asc: g.asc.get(),
    });
}

/// Can the user see the results? Not while the window is hidden in the tray or minimized.
unsafe fn results_visible(hwnd: HWND) -> bool {
    IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0
}

/// Have the refresh timer fire in `ms` (unless it is already on its way).
unsafe fn arm_refresh(g: &Gui, ms: u32) {
    if !g.refresh_pending.get() {
        g.refresh_pending.set(true);
        SetTimer(g.hwnd.get(), TIMER_REFRESH, ms, None);
    }
}

/// The window is on screen again (or about to be): if the index changed while nobody could
/// see the results, refresh them now.
unsafe fn catch_up(g: &Gui) {
    if g.held.take() {
        // From here on the indexer announces changes again (see WM_APP_DBCHANGED).
        g.db_flag.store(false, Ordering::Release);
        arm_refresh(g, 10);
    }
}

unsafe fn selected_rows(g: &Gui, limit: usize) -> Vec<usize> {
    let list = g.list.get();
    let mut out = Vec::new();
    let mut i: isize = -1;
    loop {
        i = send(list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
        if i < 0 || out.len() >= limit {
            break;
        }
        out.push(i as usize);
    }
    out
}

unsafe fn focused_row(g: &Gui) -> Option<usize> {
    let i = send(g.list.get(), LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
    if i < 0 {
        None
    } else {
        Some(i as usize)
    }
}

unsafe fn set_row_state(list: HWND, row: isize, state: u32, mask: u32) {
    let mut it: LVITEMW = std::mem::zeroed();
    it.stateMask = mask;
    it.state = state;
    send(list, LVM_SETITEMSTATE, row as usize, &it as *const _ as isize);
}

unsafe fn on_results(g: &Gui) {
    // Not while a name is being edited in place: replacing the rows would end the edit or
    // move another file under it. Picked up when the edit ends.
    if !(send(g.list.get(), LVM_GETEDITCONTROL, 0, 0) as HWND).is_null() {
        return;
    }
    let Some((seq, res)) = g.slot.lock().take() else { return };
    if seq != g.seq.get() {
        return; // stale
    }
    let list = g.list.get();
    // A search typed since the rows on screen starts at the top, even if a refresh replaced
    // it while it ran; otherwise this is a live refresh of the search on screen.
    let user = g.user_seq.get() > g.shown_seq.get();
    g.shown_seq.set(seq);
    let n = res.ids.len();
    if user {
        set_row_state(list, -1, 0, LVIS_SELECTED | LVIS_FOCUSED);
        *g.results.borrow_mut() = Arc::new(res);
        send(list, LVM_SETITEMCOUNT, n, 0);
        if n > 0 {
            send(list, LVM_ENSUREVISIBLE, 0, 0);
        }
        InvalidateRect(list, std::ptr::null(), 0);
    } else {
        // Live refresh: keep the scroll position and the selection (by identity).
        let old = g.results.borrow().clone();
        // Everything selected (Ctrl+A) stays everything: following millions of rows by id would
        // cost too much here, and keeping only the first ones silently shrank the selection
        // (copy and delete then acted on part of it).
        let all = !old.ids.is_empty() && send(list, LVM_GETSELECTEDCOUNT, 0, 0) as usize >= old.ids.len();
        let mut sel: Vec<u32> = if all { Vec::new() } else { selected_rows(g, 100_000).into_iter().filter_map(|r| old.ids.get(r).copied()).collect() };
        sel.sort_unstable();
        let focus = focused_row(g).and_then(|r| old.ids.get(r).copied());
        let same_epoch = old.epoch == res.epoch;
        *g.results.borrow_mut() = Arc::new(res);
        send(list, LVM_SETITEMCOUNT, n, (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as isize);
        if !same_epoch {
            // Compaction renumbered the ids, so the old selection can't be found again. Left
            // alone it would stay on the same row numbers, now other files, which Enter,
            // Delete or F2 would then act on.
            set_row_state(list, -1, 0, LVIS_SELECTED | LVIS_FOCUSED);
        } else if all || !sel.is_empty() || focus.is_some() {
            set_row_state(list, -1, if all { LVIS_SELECTED } else { 0 }, LVIS_SELECTED | LVIS_FOCUSED);
            let r = g.results.borrow().clone();
            let mut want = sel.clone();
            want.extend(focus);
            want.sort_unstable();
            want.dedup();
            for (i, id) in rows_of(&r.ids, &want) {
                let mut st = 0;
                let mut mask = 0;
                if sel.binary_search(&id).is_ok() {
                    st |= LVIS_SELECTED;
                    mask |= LVIS_SELECTED;
                }
                if Some(id) == focus {
                    st |= LVIS_FOCUSED;
                    mask |= LVIS_FOCUSED;
                }
                set_row_state(list, i as isize, st, mask);
            }
        }
        InvalidateRect(list, std::ptr::null(), 0);
    }
    update_status(g);
    // Enter was pressed while this search ran. Not if that was a while ago: a slow content
    // search finishing much later shouldn't suddenly open a file.
    if g.open_when_shown.take().is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
        open_from_search(g);
    }
}

/// The rows of `ids` that hold one of `want` (sorted, without duplicates), as (row, id). Runs
/// on the window's thread at every live refresh, over up to every entry of the index, so it
/// stops once all were found and avoids a SipHash per row (30+ ms for 10M rows; now 2-3 ms
/// for a few ids, 14 ms for 2000).
fn rows_of(ids: &[u32], want: &[u32]) -> Vec<(usize, u32)> {
    let mut out = Vec::with_capacity(want.len());
    let (Some(&lo), Some(&hi)) = (want.first(), want.last()) else { return out };
    let set: Option<hashbrown::HashSet<u32>> = (want.len() > 64).then(|| want.iter().copied().collect());
    for (i, &id) in ids.iter().enumerate() {
        if id < lo || id > hi {
            continue;
        }
        let hit = match &set {
            Some(s) => s.contains(&id),
            None => want.binary_search(&id).is_ok(),
        };
        if hit {
            out.push((i, id));
            if out.len() == want.len() {
                break; // result ids are unique
            }
        }
    }
    out
}

/// Enter in the search box: open the selected results, or else the first one.
unsafe fn open_from_search(g: &Gui) {
    if selected_rows(g, 1).is_empty() && !g.results.borrow().ids.is_empty() {
        set_row_state(g.list.get(), 0, LVIS_SELECTED | LVIS_FOCUSED, LVIS_SELECTED | LVIS_FOCUSED);
    }
    open_selected(g);
}

unsafe fn set_status_text(g: &Gui, part: usize, s: &str) {
    let w = wide(s);
    send(g.status.get(), SB_SETTEXTW, part, w.as_ptr() as isize);
}

unsafe fn update_status(g: &Gui) {
    let r = g.results.borrow().clone();
    let left =
        if let Some(e) = r.errors.first() { format!("{} objects — {}", thousands(r.ids.len() as u64), e) } else { format!("{} objects  ({:.1} ms)", thousands(r.ids.len() as u64), r.elapsed_ms) };
    set_status_text(g, 0, &left);
    let st = g.app.shared.status_text();
    let right = if !st.is_empty() {
        st
    } else {
        // The index is often locked for a moment (saves, bulk changes): show the last count then,
        // not "0 items indexed".
        if let Some(d) = g.app.shared.try_read_db() {
            g.live.set(d.live());
        }
        let mut s = format!("{} items indexed", thousands(g.live.get() as u64));
        let http = g.app.http_status();
        if http != "disabled" {
            s.push_str(&format!("   ·   HTTP: {http}"));
        }
        if !is_elevated() && !crate::service::usable_cached() && g.app.shared.config.read().index_ntfs {
            s.push_str("   ·   For instant NTFS indexing: Index → Index NTFS drives without administrator rights");
        }
        s
    };
    set_status_text(g, 1, &right);
}

// ------------------------------------------------------------------ list view

unsafe fn on_getdispinfo(g: &Gui, di: &mut NMLVDISPINFOW) {
    let item = &mut di.item;
    let res = g.results.borrow().clone();
    let Some(&id) = res.ids.get(item.iItem as usize) else { return };
    // Wait for a busy index (bulk update, save, compaction) at most once per paint: waiting
    // for each of the few hundred visible cells froze the window for seconds.
    let lock = if g.db_busy.get() { g.app.shared.try_read_db() } else { g.app.shared.try_read_db_for(Duration::from_millis(25)) };
    let Some(db) = lock else {
        g.db_busy.set(true);
        // Repaint shortly.
        SetTimer(g.hwnd.get(), TIMER_REFRESH + 10, 100, None);
        return;
    };
    g.db_busy.set(false);
    if res.epoch != db.epoch || (id as usize) >= db.len() {
        return;
    }
    let fl = db.flags(id);
    if item.mask & LVIF_TEXT != 0 {
        let mut s = g.str_buf.borrow_mut();
        s.clear();
        let col = g.cols.borrow().get(item.iSubItem as usize).copied().unwrap_or(usize::MAX);
        match col {
            0 => s.push_str(db.name(id)),
            1 => db.parent_path_into(id, &mut s),
            2 => {
                // Files always show a size; folders show their accumulated size once known.
                if fl & f::DIR == 0 || db.size(id) > 0 {
                    s.push_str(&format_size_kb(db.size(id)));
                }
            }
            3 => s.push_str(&format_local_time(db.mtime(id))),
            COL_CREATED => s.push_str(&format_local_time(db.ctime(id))),
            COL_ACCESSED => s.push_str(&format_local_time(db.atime(id))),
            _ => {}
        }
        item.pszText = g.cell_texts.borrow_mut().put(&s);
    }
    if item.mask & LVIF_IMAGE != 0 && item.iSubItem == 0 {
        if let Some(ic) = g.icons.borrow_mut().as_mut() {
            item.iImage = ic.icon(db.name(id), fl & f::DIR != 0, fl & f::ROOT != 0);
        }
    }
}

/// Full paths of the selected rows (or the focused row).
unsafe fn selected_paths(g: &Gui, limit: usize) -> Vec<String> {
    let res = g.results.borrow().clone();
    let mut rows = selected_rows(g, limit);
    if rows.is_empty() {
        if let Some(f) = focused_row(g) {
            rows.push(f);
        }
    }
    let Some(db) = db_read(g) else { return Vec::new() };
    if res.epoch != db.epoch {
        return Vec::new();
    }
    rows.iter().filter_map(|&r| res.ids.get(r)).filter(|&&id| db.is_live(id)).map(|&id| db.path(id)).collect()
}

unsafe fn open_selected(g: &Gui) {
    let paths = selected_paths(g, 32);
    if refuse_ambiguous(g, &paths, "open") {
        return;
    }
    if !paths.is_empty() {
        record_history(g);
    }
    if paths.len() > 8 && dialogs::message(g.hwnd.get(), &format!("Open {} items?", paths.len()), "Anything", MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
    }
    for p in paths {
        shell::open(g.hwnd.get(), &p);
    }
}

unsafe fn copy_selected(g: &Gui, what: u16) {
    let res = g.results.borrow().clone();
    let rows = selected_rows(g, 1_000_000);
    let Some(db) = db_read(g) else { return };
    if res.epoch != db.epoch {
        return;
    }
    let mut out = String::new();
    let mut buf = String::new();
    for (i, &r) in rows.iter().enumerate() {
        let Some(&id) = res.ids.get(r) else { continue };
        if i > 0 {
            out.push_str("\r\n");
        }
        match what {
            C_COPY_NAME => out.push_str(db.name(id)),
            C_COPY_DIR => {
                db.parent_path_into(id, &mut buf);
                out.push_str(&buf);
            }
            _ => {
                db.path_into(id, &mut buf);
                out.push_str(&buf);
            }
        }
    }
    drop(db);
    if !out.is_empty() {
        shell::set_clipboard(g.hwnd.get(), &out);
        record_history(g);
    }
}

/// Win32 (and so Explorer and most programs) silently drops a trailing dot or space from a
/// name, so a file named "report." or "report " (made by Linux, WSL or a Mac on a share) would
/// be acted on as "report", a different file.
fn win32_ambiguous(path: &str) -> bool {
    let body = path.strip_prefix(r"\\").unwrap_or(path);
    body.split('\\').skip(1).any(|c| c.ends_with('.') || c.ends_with(' '))
}

/// Refuse a shell operation on such names (with a message). True = refused.
unsafe fn refuse_ambiguous(g: &Gui, paths: &[String], what: &str) -> bool {
    let Some(p) = paths.iter().find(|p| win32_ambiguous(p)) else { return false };
    let name = p.rsplit('\\').next().unwrap_or(p);
    let msg = format!(
        "Windows can't {what} \"{name}\" safely: a name ending in a dot or a space would be taken for another file.\n\n{p}\n\nRename it on the system that created it, or from a command prompt using a \\\\?\\ path."
    );
    dialogs::message(g.hwnd.get(), &msg, "Anything", MB_ICONWARNING);
    true
}

unsafe fn context_menu(g: &Gui, x: i32, y: i32) {
    let paths = selected_paths(g, 10_000);
    if paths.is_empty() || refuse_ambiguous(g, &paths, "show the menu for") {
        return;
    }
    let one_dir = paths.len() == 1 && {
        let res = g.results.borrow().clone();
        match (selected_rows(g, 1).first().and_then(|&r| res.ids.get(r)), db_read(g)) {
            (Some(&id), Some(db)) => res.epoch == db.epoch && db.is_live(id) && db.is_dir(id),
            _ => false,
        }
    };
    // Explorer's menu (Open, Open with, Send to, Cut/Copy, Delete, Properties…) plus ours.
    let mut own: Vec<(u16, &str)> = vec![(C_REVEAL, "Open &path (show in Explorer)")];
    if one_dir {
        own.push((C_SEARCH_IN, "Search in this fol&der"));
    }
    own.push((0, ""));
    own.push((C_COPY_PATH, "Copy &full path"));
    own.push((C_COPY_NAME, "Copy na&me"));
    own.push((C_COPY_DIR, "Copy parent folder pat&h"));
    match shellmenu::show(g.hwnd.get(), &paths, x, y, &own) {
        shellmenu::Pick::Own(id) => on_command(g, id),
        shellmenu::Pick::Rename => begin_rename(g),
        // "Open" while we run as administrator: open the way a double-click does (without
        // passing administrator rights on to the program that opens the file).
        shellmenu::Pick::Open => open_selected(g),
        shellmenu::Pick::Shell => record_history(g),
        shellmenu::Pick::Nothing => {}
    }
}

/// Start in-place renaming of the focused row (F2, or "Rename" in the context menu).
unsafe fn begin_rename(g: &Gui) {
    let row = focused_row(g).or_else(|| selected_rows(g, 1).first().copied());
    if let Some(r) = row {
        if let Some(p) = path_of_row(g, r) {
            if refuse_ambiguous(g, &[p], "rename") {
                return;
            }
        }
        g.renaming.set(true);
        SetFocus(g.list.get());
        if send(g.list.get(), LVM_EDITLABELW, r, 0) == 0 {
            g.renaming.set(false); // didn't start: don't let a later slow click start it
        }
    }
}

unsafe fn path_of_row(g: &Gui, row: usize) -> Option<String> {
    let res = g.results.borrow().clone();
    let id = *res.ids.get(row)?;
    let db = db_read(g)?;
    (res.epoch == db.epoch && db.is_live(id)).then(|| db.path(id))
}

unsafe fn finish_rename(g: &Gui, di: &NMLVDISPINFOW) {
    if di.item.pszText.is_null() {
        return; // cancelled
    }
    let mut n = 0;
    while n < 32768 && *di.item.pszText.add(n) != 0 {
        n += 1;
    }
    let new_name = String::from_utf16_lossy(std::slice::from_raw_parts(di.item.pszText, n));
    let Some(path) = g.rename_path.borrow_mut().take() else { return };
    if path.rsplit('\\').next() == Some(new_name.as_str()) {
        return;
    }
    if let Err(e) = shell::rename(g.hwnd.get(), &path, &new_name) {
        dialogs::message(g.hwnd.get(), &e, "Rename", MB_ICONWARNING);
    }
    // The index picks the change up from the file system (USN journal / change notifications).
}

unsafe fn delete_selected(g: &Gui, permanent: bool) {
    let paths = selected_paths(g, 100_000);
    if !paths.is_empty() && !refuse_ambiguous(g, &paths, "delete") {
        shell::delete(g.hwnd.get(), &paths, permanent);
    }
}

// ------------------------------------------------------------------ commands

/// The settings file was edited by hand and reloaded: follow what the window shows.
unsafe fn config_reloaded(g: &Gui, old: &crate::config::Config) {
    let new = g.app.shared.config.read().clone();
    if new.hotkey != old.hotkey {
        register_hotkey(g);
    }
    if new.show_tray_icon != old.show_tray_icon {
        update_tray(g);
    }
    if new.show_icons != old.show_icons {
        set_list_icons(g.list.get(), &g.icons, new.show_icons);
        update_menu_checks(g);
    }
    if new.columns != old.columns || new.index_date_created != old.index_date_created || new.index_date_accessed != old.index_date_accessed {
        rebuild_columns(g);
    }
}

unsafe fn save_ui_config(g: &Gui) {
    // A hand edit of the settings file not picked up yet would be undone by this save.
    g.app.adopt_edited_config();
    let mut cfg = g.app.shared.config.read().clone();
    cfg.match_case = g.case.get();
    cfg.match_whole_word = g.ww.get();
    cfg.match_path = g.path.get();
    cfg.regex = g.regex.get();
    cfg.sort = g.sort.get().as_str().to_string();
    cfg.ascending = g.asc.get();
    let hwnd = g.hwnd.get();
    let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
    wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
    if GetWindowPlacement(hwnd, &mut wp) != 0 {
        let r = wp.rcNormalPosition;
        cfg.window = Some((r.left, r.top, r.right - r.left, r.bottom - r.top));
    }
    store_column_widths(g, &mut cfg);
    g.app.save_config_quiet(cfg);
}

// ------------------------------------------------------------------ updates

enum UpdateResult {
    Checked { interactive: bool, r: Result<crate::update::Manifest, String> },
    Downloaded(Result<(crate::update::Manifest, std::path::PathBuf), String>),
}

static UPDATE_RESULT: parking_lot::Mutex<Option<UpdateResult>> = parking_lot::Mutex::new(None);
static UPDATE_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Help → Check for updates (`interactive`), or the automatic daily check (quiet unless a
/// newer version exists, and then only a hint in the status bar).
unsafe fn check_for_updates(g: &Gui, interactive: bool) {
    let (url, auto) = {
        let c = g.app.shared.config.read();
        (c.update_url.trim().to_string(), c.check_updates)
    };
    if url.is_empty() {
        if interactive {
            dialogs::message(
                g.hwnd.get(),
                "No update address is set.\n\nAdd the address of the latest.json published with each release as update_url= in the [general] section of Anything.ini (Tools → Open data folder).",
                "Check for updates",
                MB_ICONINFORMATION,
            );
        }
        return;
    }
    if !interactive && !auto {
        return;
    }
    if UPDATE_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let hw = g.hwnd.get() as isize;
    std::thread::spawn(move || {
        let r = crate::update::fetch_manifest(&url);
        *UPDATE_RESULT.lock() = Some(UpdateResult::Checked { interactive, r });
        UPDATE_BUSY.store(false, Ordering::Release);
        PostMessageW(hw as HWND, WM_APP_UPDATE, 0, 0);
    });
}

unsafe fn on_update_checked(g: &Gui) {
    let Some(UpdateResult::Checked { interactive, r }) = UPDATE_RESULT.lock().take() else { return };
    let hwnd = g.hwnd.get();
    let current = env!("CARGO_PKG_VERSION");
    let m = match r {
        Ok(m) => m,
        Err(e) => {
            if interactive {
                dialogs::message(hwnd, &format!("Checking for updates failed:\n\n{e}"), "Check for updates", MB_ICONWARNING);
            }
            return;
        }
    };
    if !crate::update::is_newer(&m.version, current) {
        if interactive {
            dialogs::message(hwnd, &format!("You have the latest version ({current})."), "Check for updates", MB_ICONINFORMATION);
        }
        return;
    }
    if !interactive {
        g.app.shared.set_status("update", format!("Anything {} is available: Help → Check for updates", m.version));
        return;
    }
    let notes = if m.notes.is_empty() { String::new() } else { format!("\n\n{}", m.notes) };
    let text = format!(
        "Anything {} is available (you have {current}).{notes}\n\nDownload and install it now? Setup asks for administrator rights, installs it in Program Files and starts Anything again.",
        m.version
    );
    if dialogs::message(hwnd, &text, "Check for updates", MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
    }
    if UPDATE_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let hw = hwnd as isize;
    let shared = g.app.shared.clone();
    std::thread::spawn(move || {
        let dest = std::env::temp_dir().join(format!("Anything-Setup-{}.exe", m.version.replace(['\\', '/', ':'], "_")));
        let progress = |done: u64, total: u64| {
            let pct = (done * 100).checked_div(total).map(|p| format!(" {p}%")).unwrap_or_default();
            shared.set_status("update", format!("Downloading Anything {}…{pct}", m.version));
        };
        let r = crate::update::download(&m, &dest, &progress).and_then(|_| {
            crate::update::check_signature(&dest).inspect_err(|_| {
                let _ = std::fs::remove_file(&dest);
            })
        });
        shared.clear_status("update");
        *UPDATE_RESULT.lock() = Some(UpdateResult::Downloaded(r.map(|_| (m, dest))));
        UPDATE_BUSY.store(false, Ordering::Release);
        PostMessageW(hw as HWND, WM_APP_UPDATE_READY, 0, 0);
    });
}

unsafe fn on_update_downloaded(g: &Gui) {
    let Some(UpdateResult::Downloaded(r)) = UPDATE_RESULT.lock().take() else { return };
    let hwnd = g.hwnd.get();
    match r {
        Err(e) => {
            dialogs::message(hwnd, &format!("The update could not be installed:\n\n{e}"), "Check for updates", MB_ICONWARNING);
        }
        Ok((m, path)) => {
            // Setup closes this window itself once it has administrator rights (if the prompt
            // is declined, everything stays as it is). It refuses to run unless it is the
            // version that was announced (newer than this one: checked above).
            save_ui_config(g);
            let args = format!("--update --expect-version {}", crate::util::quote_arg(&m.version));
            if !shell::shell_exec_args(hwnd, &path.display().to_string(), &args) {
                dialogs::message(hwnd, &format!("Could not start {}.", path.display()), "Check for updates", MB_ICONWARNING);
            }
        }
    }
}

fn autostart_key() -> Vec<u16> {
    wide(r"Software\Microsoft\Windows\CurrentVersion\Run")
}

fn autostart_enabled() -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut k: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, autostart_key().as_ptr(), 0, KEY_READ, &mut k) != 0 {
            return false;
        }
        let ok = RegQueryValueExW(k, wide("Anything").as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) == 0;
        RegCloseKey(k);
        ok
    }
}

fn set_autostart(on: bool) {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut k: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, autostart_key().as_ptr(), 0, KEY_SET_VALUE, &mut k) != 0 {
            return;
        }
        let name = wide("Anything");
        if on {
            let v = wide(&format!("\"{}\" -startup", crate::util::exe_path().display()));
            RegSetValueExW(k, name.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32);
        } else {
            RegDeleteValueW(k, name.as_ptr());
        }
        RegCloseKey(k);
    }
}

unsafe fn export_results(g: &Gui) {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut file = vec![0u16; 1024];
    let init = wide("results.txt");
    file[..init.len()].copy_from_slice(&init);
    let filter: Vec<u16> = "Text file - full paths (*.txt)\0*.txt\0CSV (*.csv)\0*.csv\0\0".encode_utf16().collect();
    let def_ext = wide("txt");
    let mut ofn: OPENFILENAMEW = std::mem::zeroed();
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = g.hwnd.get();
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrDefExt = def_ext.as_ptr();
    ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
    if GetSaveFileNameW(&mut ofn) == 0 {
        return;
    }
    let path = crate::util::from_wide(&file);
    let csv = path.to_ascii_lowercase().ends_with(".csv");
    let res = g.results.borrow().clone();
    let shared = g.app.shared.clone();
    std::thread::spawn(move || {
        shared.set_status("export", format!("Exporting {} results…", thousands(res.ids.len() as u64)));
        let r = write_export(&shared, &res, &path, csv);
        shared.clear_status("export");
        if let Err(e) = r {
            // There's no other sign of it: the file is just missing or cut short.
            crate::log_error!("exporting results to {path} failed: {e}");
            shared.set_status("export", format!("Export to {path} failed: {e}"));
            std::thread::sleep(Duration::from_secs(20));
            shared.clear_status("export");
        }
    });
}

/// Write results to a text (full paths) or CSV file. The index is read in batches and never
/// locked while writing: one read lock over a whole export of millions of rows (to a slow
/// disk or share) held up the indexer and, as the lock is fair, every search and the window
/// queued behind it.
fn write_export(shared: &crate::index::Shared, res: &Results, path: &str, csv: bool) -> std::io::Result<()> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut w = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(path)?);
    let (dc, da) = {
        let db = shared.read_db();
        (db.has_ctime, db.has_atime)
    };
    if csv {
        let mut h = String::from("\u{FEFF}Name,Path,Size,Date Modified");
        if dc {
            h.push_str(",Date Created");
        }
        if da {
            h.push_str(",Date Accessed");
        }
        h.push_str("\r\n");
        w.write_all(h.as_bytes())?;
    }
    let mut out = String::new();
    let mut buf = String::new();
    for part in res.ids.chunks(16384) {
        out.clear();
        {
            let db = shared.read_db();
            if res.epoch != db.epoch {
                return Err(std::io::Error::other("the index was reorganized meanwhile; export again"));
            }
            for &id in part {
                if !db.is_live(id) {
                    continue;
                }
                if csv {
                    db.parent_path_into(id, &mut buf);
                    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                    let size = if db.is_dir(id) { String::new() } else { db.size(id).to_string() };
                    let _ = write!(out, "{},{},{},{}", q(db.name(id)), q(&buf), size, format_local_time(db.mtime(id)));
                    if dc {
                        let _ = write!(out, ",{}", format_local_time(db.ctime(id)));
                    }
                    if da {
                        let _ = write!(out, ",{}", format_local_time(db.atime(id)));
                    }
                } else {
                    db.path_into(id, &mut buf);
                    out.push_str(&buf);
                }
                out.push_str("\r\n");
            }
        }
        w.write_all(out.as_bytes())?;
    }
    w.flush()
}

const HELP_TEXT: &str = "Search syntax\n\n\
foo bar\t\tboth words (AND)\n\
foo | bar\t\teither word (OR)\n\
!foo\t\tnot containing foo\n\
<a | b> c\t\tgrouping\n\
\"a b\"\t\texact phrase (spaces)\n\
*.mp3   a?c\twildcards (match the whole name)\n\
dir\\name\t\ta term with \\ matches the full path\n\n\
Modifiers:  case:  nocase:  path:  ww:  regex:  file:  folder:  wfn:\n\n\
Functions:\n\
ext:jpg;png\t\textension list\n\
size:>10mb  size:1kb..1mb  size:empty|tiny|small|medium|large|huge|gigantic\n\
dm:today  dm:yesterday  dm:thisweek  dm:2024  dm:2024-05..2024-06  dm:last3days\n\
dc:  da:\t\tdate created / date accessed (same values as dm:)\n\
parent:C:\\path\tdirect children of a folder\n\
attrib:H  attrib:RS  attrib:!H\tattributes (R H S D A C E L O T)\n\
len:>100   depth:<3   startwith:abc   endwith:xyz   root:   empty:\n\
child:readme\tfolders containing a matching file or folder\n\
childcount:>100  childfilecount:0  childfoldercount:<3\n\
content:text\tfiles containing the text (slow: combine with other terms)\n\n\
Macros:  audio:  video:  pic:  doc:  zip:  exe:   (e.g. pic:holiday)\n\
Whole results:  dupe: (same name)   sizedupe: (same size)   count:100\n\n\
Keys: Enter = open, Ctrl+Shift+C = copy path, F2 = rename, Del = Recycle Bin (Shift+Del = delete),\n\
Ctrl+D = bookmark, Ctrl+F = find, Esc = clear/hide, F5 = refresh. Drag results to Explorer or any program.";

unsafe fn on_command(g: &Gui, id: u16) {
    let hwnd = g.hwnd.get();
    match id {
        M_EXIT | T_EXIT => {
            DestroyWindow(hwnd);
        }
        M_EXPORT => export_results(g),
        M_COPY_PATH | C_COPY_PATH => copy_selected(g, C_COPY_PATH),
        M_COPY_NAME | C_COPY_NAME => copy_selected(g, C_COPY_NAME),
        C_COPY_DIR => copy_selected(g, C_COPY_DIR),
        M_SELECT_ALL => {
            set_row_state(g.list.get(), -1, LVIS_SELECTED, LVIS_SELECTED);
            SetFocus(g.list.get());
        }
        M_FOCUS_SEARCH => {
            show_window(g);
        }
        M_ESCAPE => {
            if GetWindowTextLengthW(g.edit.get()) > 0 {
                SetWindowTextW(g.edit.get(), wide("").as_ptr());
                SetFocus(g.edit.get());
            } else if g.tray.get() {
                ShowWindow(hwnd, SW_HIDE);
            } else {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
        M_CASE | M_WW | M_PATH | M_REGEX => {
            let c = match id {
                M_CASE => &g.case,
                M_WW => &g.ww,
                M_PATH => &g.path,
                _ => &g.regex,
            };
            c.set(!c.get());
            update_menu_checks(g);
            start_search(g, true);
        }
        x if (M_FILTER..M_FILTER + FILTERS.len() as u16).contains(&x) => {
            g.filter.set((x - M_FILTER) as usize);
            update_menu_checks(g);
            start_search(g, true);
        }
        x if (M_COL_BASE..M_COL_BASE + COLS.len() as u16).contains(&x) => toggle_column(g, (x - M_COL_BASE) as usize),
        x if (M_SORT..M_SORT + SORTS.len() as u16).contains(&x) => {
            g.sort.set(SORTS[(x - M_SORT) as usize].0);
            update_menu_checks(g);
            update_sort_arrows(g);
            start_search(g, true);
        }
        M_ASC | M_DESC => {
            g.asc.set(id == M_ASC);
            update_menu_checks(g);
            update_sort_arrows(g);
            start_search(g, true);
        }
        M_REFRESH => start_search(g, false),
        M_ICONS => {
            let on = g.icons.borrow().is_none();
            set_list_icons(g.list.get(), &g.icons, on);
            update_menu_checks(g);
            // A hand edit of the settings file not picked up yet would be undone by this save.
            g.app.adopt_edited_config();
            let mut cfg = g.app.shared.config.read().clone();
            cfg.show_icons = on;
            g.app.save_config_quiet(cfg);
        }
        M_FOLDERS => {
            let cfg = g.app.shared.config.read().clone();
            let mut d = dialogs::FoldersDlg::new(cfg.folders.clone());
            if dialogs::run(hwnd, &dialogs::FoldersDlg::template(), &mut d) == 1 {
                let mut new = cfg.clone();
                new.folders = d.folders.clone();
                g.app.apply_config_and_rescan(new, d.rescan_now.clone());
                update_status(g);
            }
        }
        M_HEALTH => {
            let shared = g.app.shared.clone();
            let mut d = dialogs::HealthDlg::new(move || crate::index::health::report(&shared));
            dialogs::run(hwnd, &dialogs::HealthDlg::template(), &mut d);
        }
        M_RESCAN => {
            if dialogs::message(hwnd, "Rebuild the whole index now? Searching keeps working on the current index meanwhile.", "Anything", MB_YESNO | MB_ICONQUESTION) == IDYES {
                g.app.indexer.rescan_all();
            }
        }
        M_SAVE => {
            let shared = g.app.shared.clone();
            std::thread::spawn(move || {
                let _ = shared.save_db(true);
            });
        }
        M_BM_ADD => {
            let text = edit_text(g);
            let name = if text.trim().is_empty() { "Everything".to_string() } else { text.trim().chars().take(60).collect() };
            let bm = crate::config::Bookmark {
                name,
                search: text,
                case: g.case.get(),
                whole_word: g.ww.get(),
                path: g.path.get(),
                regex: g.regex.get(),
                filter: g.filter.get() as u32,
                sort: g.sort.get().as_str().to_string(),
                ascending: g.asc.get(),
            };
            let mut d = dialogs::BookmarksDlg { bookmarks: g.app.shared.config.read().bookmarks.clone(), new_bm: Some(bm), loading: false };
            if dialogs::run(hwnd, &dialogs::BookmarksDlg::template(true), &mut d) == 1 {
                let mut cfg = g.app.shared.config.read().clone();
                cfg.bookmarks = d.bookmarks;
                g.app.save_config_quiet(cfg);
            }
        }
        M_BM_ORGANIZE => {
            let mut d = dialogs::BookmarksDlg { bookmarks: g.app.shared.config.read().bookmarks.clone(), new_bm: None, loading: false };
            if dialogs::run(hwnd, &dialogs::BookmarksDlg::template(false), &mut d) == 1 {
                let mut cfg = g.app.shared.config.read().clone();
                cfg.bookmarks = d.bookmarks;
                g.app.save_config_quiet(cfg);
            }
        }
        x if (M_BM_BASE..M_BM_BASE + MAX_MENU_ITEMS).contains(&x) => {
            let b = g.app.shared.config.read().bookmarks.get((x - M_BM_BASE) as usize).cloned();
            if let Some(b) = b {
                apply_bookmark(g, &b);
            }
        }
        x if (M_HIST_BASE..M_HIST_BASE + MAX_MENU_ITEMS).contains(&x) => {
            let h = g.app.shared.config.read().history.get((x - M_HIST_BASE) as usize).cloned();
            if let Some(h) = h {
                set_search_text(g, &h);
            }
        }
        M_HIST_CLEAR => {
            let mut cfg = g.app.shared.config.read().clone();
            cfg.history.clear();
            g.app.save_config_quiet(cfg);
        }
        C_RENAME => begin_rename(g),
        C_DELETE => delete_selected(g, GetKeyState(VK_SHIFT as i32) < 0),
        M_SERVICE => on_command(g, M_OPTIONS),
        M_ELEVATE => {
            let exe = wide(&crate::util::exe_path().display().to_string());
            let params = wide("--no-elevate --wait-instance");
            let verb = wide("runas");
            save_ui_config(g);
            let r = ShellExecuteW(hwnd, verb.as_ptr(), exe.as_ptr(), params.as_ptr(), std::ptr::null(), SW_SHOWNORMAL);
            if r as usize > 32 {
                DestroyWindow(hwnd);
            }
        }
        M_HTTP => {
            let mut d = dialogs::HttpDlg { cfg: g.app.shared.config.read().clone(), status: g.app.http_status(), data_dir: g.app.shared.data_dir.clone() };
            if dialogs::run(hwnd, &dialogs::HttpDlg::template(), &mut d) == 1 {
                g.app.apply_config(d.cfg.clone());
                update_status(g);
                let st = g.app.http_status();
                if d.cfg.http_enabled && st.starts_with("error") {
                    dialogs::message(hwnd, &format!("The HTTP server could not start: {st}"), "HTTP Server", MB_ICONERROR);
                }
            }
        }
        M_OPTIONS => {
            let mut cur = g.app.shared.config.read().clone();
            store_column_widths(g, &mut cur);
            let mut d = dialogs::OptionsDlg::new(cur, autostart_enabled());
            let was = d.autostart;
            let ok = dialogs::run(hwnd, &dialogs::OptionsDlg::template(), &mut d) == 1;
            if ok {
                if d.autostart != was {
                    set_autostart(d.autostart);
                }
                let old = g.app.shared.config.read().clone();
                g.app.apply_config(d.cfg.clone());
                if d.cfg.hotkey != old.hotkey || !g.hotkey.get() {
                    register_hotkey(g);
                    if !d.cfg.hotkey.is_empty() && !g.hotkey.get() {
                        dialogs::message(hwnd, &format!("The hotkey {} could not be registered: another program probably uses it.", d.cfg.hotkey), "Options", MB_ICONWARNING);
                    }
                }
                update_tray(g);
                // The date created/accessed columns follow whether those dates are indexed. Only
                // then: rebuilding the columns loses their order and the scroll position, and the
                // search may be a slow content: one.
                if (d.cfg.index_date_created, d.cfg.index_date_accessed) != (old.index_date_created, old.index_date_accessed) {
                    rebuild_columns(g);
                    start_search(g, false);
                }
                update_menu_checks(g);
            }
            if d.service_changed {
                // NTFS drives switch between the service (MFT) and folder walking.
                crate::service::forget_cached_state();
                let app = g.app.clone();
                std::thread::spawn(move || app.indexer.reconcile());
            }
            update_status(g);
        }
        M_DATADIR => {
            shell::open(hwnd, &g.app.shared.data_dir.display().to_string());
        }
        M_HELP => {
            dialogs::message(hwnd, HELP_TEXT, "Search syntax", MB_ICONINFORMATION);
        }
        M_UPDATE => check_for_updates(g, true),
        M_ABOUT => {
            let (ws, private) = crate::util::process_memory();
            let (live, idx) = match db_read(g) {
                Some(db) => (db.live(), db.mem_stats().total_bytes),
                None => (0, 0),
            };
            let ntfs = if is_elevated() {
                "direct (running as administrator)"
            } else if crate::service::usable_cached() {
                "through the Anything service"
            } else {
                "folder walking (install the service for instant indexing)"
            };
            let text = format!(
                "Anything {}\n\nA fast, low-memory file search engine for Windows.\nNTFS MFT + USN journal indexing, folder & SMB share indexing, built-in HTTP server.\n\nIndexed items: {}\nIndex memory: {}\nProcess memory: {} working set, {} private\nRunning as administrator: {}\nNTFS access: {}\nData folder: {}",
                env!("CARGO_PKG_VERSION"),
                thousands(live as u64),
                format_bytes(idx as u64),
                format_bytes(ws),
                format_bytes(private),
                if is_elevated() { "yes" } else { "no" },
                ntfs,
                g.app.shared.data_dir.display()
            );
            dialogs::message(hwnd, &text, "About Anything", MB_ICONINFORMATION);
        }
        C_OPEN => open_selected(g),
        C_REVEAL => {
            for p in selected_paths(g, 16) {
                shell::reveal(hwnd, &p);
            }
        }
        C_PROPS => {
            if let Some(p) = selected_paths(g, 1).first() {
                shell::properties(hwnd, p);
            }
        }
        C_SEARCH_IN => {
            if let Some(p) = selected_paths(g, 1).first() {
                let t = wide(&format!("\"{}\\\" ", p));
                SetWindowTextW(g.edit.get(), t.as_ptr());
                SetFocus(g.edit.get());
                send(g.edit.get(), EM_SETSEL, t.len() - 1, (t.len() - 1) as isize);
            }
        }
        T_SHOW => show_window(g),
        _ => {}
    }
}

// ------------------------------------------------------------------ window procedures

unsafe extern "system" fn edit_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, data: usize) -> LRESULT {
    match std::panic::catch_unwind(|| edit_proc_inner(h, msg, wp, lp, id, data)) {
        Ok(r) => r,
        Err(_) => DefSubclassProc(h, msg, wp, lp),
    }
}

unsafe fn edit_proc_inner(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if let Some(g) = gui() {
        match msg {
            WM_KEYDOWN => {
                let vk = wp as u16;
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                if vk == VK_DOWN || vk == VK_NEXT {
                    let list = g.list.get();
                    if !g.results.borrow().ids.is_empty() {
                        SetFocus(list);
                        if focused_row(&g).is_none() {
                            set_row_state(list, 0, LVIS_SELECTED | LVIS_FOCUSED, LVIS_SELECTED | LVIS_FOCUSED);
                        }
                    }
                    return 0;
                }
                if vk == VK_RETURN {
                    if g.seq.get() != g.shown_seq.get() {
                        // The rows are still the previous search's (typed fast, big index):
                        // opening now would open a result of that one.
                        g.open_when_shown.set(Some(std::time::Instant::now()));
                    } else {
                        open_from_search(&g);
                    }
                    return 0;
                }
                if ctrl && vk == b'A' as u16 {
                    send(h, EM_SETSEL, 0, -1);
                    return 0;
                }
            }
            // Enter / Ctrl+A / Ctrl+Backspace: suppress the beep
            WM_CHAR if wp == 13 || wp == 1 || wp == 127 => return 0,
            _ => {}
        }
    }
    DefSubclassProc(h, msg, wp, lp)
}

/// Read the index from the GUI thread without risking a long freeze.
fn db_read(g: &Gui) -> Option<parking_lot::RwLockReadGuard<'_, crate::db::Db>> {
    g.app.shared.db.try_read_for(Duration::from_millis(1500))
}

/// A panic must never unwind out of a window procedure (that aborts the process): log it and
/// fall back to default handling.
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match std::panic::catch_unwind(|| wnd_proc_inner(hwnd, msg, wp, lp)) {
        Ok(r) => r,
        Err(e) => {
            let m = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            crate::log_error!("UI handler panicked (message {msg:#x}): {m}");
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

unsafe fn wnd_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(g) = gui() else { return DefWindowProcW(hwnd, msg, wp, lp) };
    // Owner-drawn submenus of the Explorer context menu ("Send to", "Open with"…).
    if let Some(r) = shellmenu::handle_menu_msg(msg, wp, lp) {
        return r;
    }
    match msg {
        WM_INITMENUPOPUP => {
            fill_dynamic_menu(&g, wp as HMENU);
            0
        }
        // Right-click on the column headers: choose the columns. (Right-clicks on rows arrive
        // as NM_RCLICK and are handled there.)
        WM_CONTEXTMENU => {
            let header = send(g.list.get(), LVM_GETHEADER, 0, 0) as HWND;
            if wp as HWND == header {
                let (mut x, mut y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
                if x == -1 && y == -1 {
                    let mut pt: POINT = std::mem::zeroed();
                    GetCursorPos(&mut pt);
                    (x, y) = (pt.x, pt.y);
                }
                column_menu(&g, x, y);
            }
            0
        }
        WM_CREATE => {
            on_create(&g, hwnd);
            0
        }
        WM_SIZE => {
            if !g.list.get().is_null() {
                layout(&g);
            }
            if wp != SIZE_MINIMIZED as usize {
                catch_up(&g); // restored from minimized
            }
            0
        }
        WM_SHOWWINDOW => {
            if wp != 0 {
                catch_up(&g); // back from the tray
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lp as *mut MINMAXINFO);
            mmi.ptMinTrackSize.x = scale(420, g.dpi.get());
            mmi.ptMinTrackSize.y = scale(260, g.dpi.get());
            0
        }
        WM_SETFOCUS => {
            SetFocus(g.edit.get());
            0
        }
        WM_DPICHANGED => {
            let old = g.dpi.get();
            let new = ((wp >> 16) & 0xFFFF) as u32;
            g.dpi.set(new.max(96));
            create_fonts(&g);
            for i in 0..g.cols.borrow().len() {
                let w = send(g.list.get(), LVM_GETCOLUMNWIDTH, i, 0) as i32;
                send(g.list.get(), LVM_SETCOLUMNWIDTH, i, (w as i64 * new as i64 / old.max(1) as i64) as isize);
            }
            let r = &*(lp as *const RECT);
            SetWindowPos(hwnd, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            layout(&g);
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as u16;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            if id as usize == ID_EDIT && code == EN_CHANGE {
                start_search(&g, true);
                return 0;
            }
            if lp == 0 {
                on_command(&g, id);
            }
            0
        }
        WM_NOTIFY => {
            let hdr = &*(lp as *const NMHDR);
            if hdr.hwndFrom == g.list.get() {
                match hdr.code {
                    LVN_GETDISPINFOW => on_getdispinfo(&g, &mut *(lp as *mut NMLVDISPINFOW)),
                    LVN_BEGINDRAG | LVN_BEGINRDRAG => {
                        let paths = selected_paths(&g, 100_000);
                        if !paths.is_empty() && !refuse_ambiguous(&g, &paths, "drag") {
                            record_history(&g);
                            shellmenu::drag(hwnd, &paths, hdr.code == LVN_BEGINRDRAG);
                        }
                    }
                    // Only rename when asked to (F2 / menu), not on a slow second click.
                    LVN_BEGINLABELEDITW => {
                        if !g.renaming.replace(false) {
                            return 1;
                        }
                        let row = (*(lp as *const NMLVDISPINFOW)).item.iItem.max(0) as usize;
                        let p = path_of_row(&g, row);
                        let ok = p.is_some();
                        *g.rename_path.borrow_mut() = p;
                        return if ok { 0 } else { 1 };
                    }
                    LVN_ENDLABELEDITW => {
                        finish_rename(&g, &*(lp as *const NMLVDISPINFOW));
                        g.rename_path.borrow_mut().take();
                        // Results that arrived while editing.
                        PostMessageW(hwnd, WM_APP_RESULTS, 0, 0);
                        return 0; // the list shows the index, which updates from the file system
                    }
                    NM_DBLCLK | NM_RETURN => open_selected(&g),
                    NM_RCLICK => {
                        let mut pt: POINT = std::mem::zeroed();
                        GetCursorPos(&mut pt);
                        context_menu(&g, pt.x, pt.y);
                    }
                    LVN_COLUMNCLICK => {
                        let nm = &*(lp as *const NMLISTVIEW);
                        let ci = g.cols.borrow().get(nm.iSubItem.max(0) as usize).copied().unwrap_or(0);
                        let key = COLS[ci].2;
                        if g.sort.get() == key {
                            g.asc.set(!g.asc.get());
                        } else {
                            g.sort.set(key);
                            // Names and paths A→Z; sizes and dates largest/newest first.
                            g.asc.set(matches!(key, SortKey::Name | SortKey::Path));
                        }
                        update_menu_checks(&g);
                        update_sort_arrows(&g);
                        start_search(&g, true);
                    }
                    LVN_KEYDOWN => {
                        let nm = lp as *const NMLVKEYDOWN;
                        let vk = std::ptr::addr_of!((*nm).wVKey).read_unaligned();
                        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                        if ctrl && vk == b'C' as u16 {
                            copy_selected(&g, C_COPY_PATH);
                        } else if ctrl && vk == b'A' as u16 {
                            set_row_state(g.list.get(), -1, LVIS_SELECTED, LVIS_SELECTED);
                        } else if vk == VK_F2 {
                            begin_rename(&g);
                        } else if vk == VK_DELETE {
                            delete_selected(&g, GetKeyState(VK_SHIFT as i32) < 0);
                        } else if vk == VK_BACK {
                            SetFocus(g.edit.get());
                        } else if vk == VK_APPS {
                            if let Some(r) = focused_row(&g) {
                                let mut rc: RECT = std::mem::zeroed();
                                rc.left = LVIR_BOUNDS as i32;
                                send(g.list.get(), LVM_GETITEMRECT, r, &mut rc as *mut _ as isize);
                                let mut pt = POINT { x: rc.left + 20, y: rc.bottom };
                                ClientToScreen(g.list.get(), &mut pt);
                                context_menu(&g, pt.x, pt.y);
                            }
                        }
                    }
                    _ => {}
                }
            }
            0
        }
        WM_APP_RESULTS => {
            on_results(&g);
            0
        }
        WM_APP_UPDATE => {
            on_update_checked(&g);
            0
        }
        WM_APP_UPDATE_READY => {
            on_update_downloaded(&g);
            0
        }
        WM_APP_UPDATE_AUTO => {
            check_for_updates(&g, false);
            0
        }
        WM_APP_DBCHANGED => {
            // Hidden or minimized: no refresh, and `db_flag` stays set, so the indexer doesn't
            // announce further changes either, until `catch_up`.
            if g.held.allow(results_visible(hwnd)) {
                g.db_flag.store(false, Ordering::Release);
                arm_refresh(&g, 350);
            }
            0
        }
        WM_TIMER => {
            match wp {
                TIMER_STATUS => {
                    if let Some(old) = g.app.reload_config_if_edited() {
                        config_reloaded(&g, &old);
                    }
                    update_status(&g);
                    // (should the window have come back by a way that didn't say so)
                    if results_visible(hwnd) {
                        catch_up(&g);
                    }
                }
                TIMER_REFRESH => {
                    KillTimer(hwnd, TIMER_REFRESH);
                    g.refresh_pending.set(false);
                    if !g.held.allow(results_visible(hwnd)) {
                        return 0; // hidden or minimized meanwhile: when the window is back
                    }
                    // A search is still running: let it finish instead of restarting it. On a big
                    // index changes can arrive faster than a search takes, and restarting cancels
                    // it, so no results showed up at all. Checked again once it has answered.
                    let running = g.seq.get() != g.shown_seq.get();
                    let cur = if running { None } else { g.app.shared.try_read_db().map(|d| (d.generation, d.epoch)) };
                    let r = g.results.borrow().clone();
                    match cur {
                        // Content searches read files: don't repeat them on every change, only
                        // after a compaction (their ids are void then and the rows blank).
                        Some((gen, epoch)) if gen != r.generation && (!r.expensive || epoch != r.epoch) => start_search(&g, false),
                        Some(_) => {}
                        None => {
                            g.refresh_pending.set(true);
                            SetTimer(hwnd, TIMER_REFRESH, 200, None);
                        }
                    }
                }
                x if x == TIMER_REFRESH + 10 => {
                    KillTimer(hwnd, x);
                    g.db_busy.set(false);
                    InvalidateRect(g.list.get(), std::ptr::null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            if IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd && IsIconic(hwnd) == 0 {
                if g.tray.get() {
                    ShowWindow(hwnd, SW_HIDE);
                } else {
                    ShowWindow(hwnd, SW_MINIMIZE);
                }
            } else {
                show_window(&g);
            }
            0
        }
        WM_APP_SHOW => {
            show_window(&g);
            0
        }
        WM_APP_TRAY => {
            match (lp & 0xFFFF) as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    if IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd {
                        ShowWindow(hwnd, SW_HIDE);
                    } else {
                        show_window(&g);
                    }
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    let m = CreatePopupMenu();
                    AppendMenuW(m, MF_STRING, T_SHOW as usize, wide("&Show Anything").as_ptr());
                    // Not while one of our dialogs is open (it disabled the window): two settings
                    // dialogs at once each hold a copy of the settings, and the one closed last
                    // would undo the other's changes.
                    let busy = if IsWindowEnabled(hwnd) == 0 { MF_GRAYED } else { 0 };
                    AppendMenuW(m, MF_STRING | busy, M_OPTIONS as usize, wide("&Options...").as_ptr());
                    AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(m, MF_STRING, T_EXIT as usize, wide("E&xit").as_ptr());
                    SetMenuDefaultItem(m, T_SHOW as u32, 0);
                    let mut pt: POINT = std::mem::zeroed();
                    GetCursorPos(&mut pt);
                    SetForegroundWindow(hwnd);
                    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
                    PostMessageW(hwnd, WM_NULL, 0, 0);
                    DestroyMenu(m);
                    if cmd != 0 {
                        on_command(&g, cmd as u16);
                    }
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            if g.app.shared.config.read().close_to_tray && g.tray.get() {
                save_ui_config(&g);
                ShowWindow(hwnd, SW_HIDE);
            } else {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wp != 0 {
                save_ui_config(&g);
                remove_tray(&g);
                g.app.shutdown();
                // Exit for real: this also comes from the Restart Manager (an installer that
                // needs files we hold) without the session ending, and staying alive left a
                // window on a stopped index that a following WM_CLOSE merely hid to the tray.
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            RemovePropW(hwnd, wide(PROFILE_PROP).as_ptr());
            save_ui_config(&g);
            remove_tray(&g);
            if g.hotkey.get() {
                UnregisterHotKey(hwnd, 1);
            }
            KillTimer(hwnd, TIMER_STATUS);
            PostQuitMessage(0);
            0
        }
        m if m == g.taskbar_created.get() && m != 0 => {
            g.tray.set(false);
            update_tray(&g);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Find a running instance's window (to activate it instead of starting a second copy).
const PROFILE_PROP: &str = "Anything.Profile";

/// Identifies a configuration (data folder). Like Everything's `-instance`, each data folder is
/// its own single instance: copies with different folders run side by side.
pub fn profile_id(data_dir: &std::path::Path) -> usize {
    let s = data_dir.display().to_string().to_lowercase();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) | 1
}

/// Find the main window of a running instance using the same data folder.
pub fn find_existing_window(profile: usize) -> HWND {
    struct Find {
        profile: usize,
        found: HWND,
        class: Vec<u16>,
        prop: Vec<u16>,
    }
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp as *mut Find);
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32) as usize;
        if cls[..n] == f.class[..f.class.len() - 1] && GetPropW(h, f.prop.as_ptr()) as usize == f.profile {
            f.found = h;
            return 0;
        }
        1
    }
    let mut f = Find { profile, found: std::ptr::null_mut(), class: wide(CLASS), prop: wide(PROFILE_PROP) };
    unsafe { EnumWindows(Some(cb), &mut f as *mut Find as isize) };
    f.found
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_windows_would_misread() {
        assert!(super::win32_ambiguous(r"C:\data\report."));
        assert!(super::win32_ambiguous(r"C:\data\report "));
        assert!(super::win32_ambiguous(r"\nas\share\dir.\file.txt"));
        assert!(!super::win32_ambiguous(r"C:\data\report.txt"));
        assert!(!super::win32_ambiguous(r"\nas\share\a b\c"));
        assert!(!super::win32_ambiguous(r"C:\"));
    }

    /// A refresh wanted while the window can't be seen is done once, when it is back.
    #[test]
    fn refreshes_wait_for_a_visible_window() {
        let held = super::HeldRefresh::default();
        assert!(held.allow(true), "visible: refresh right away");
        assert!(!held.take(), "nothing was held");
        assert!(!held.allow(false) && !held.allow(false), "hidden: not now");
        assert!(held.take(), "back on screen: one refresh for all the changes");
        assert!(!held.take());
        assert!(held.allow(true));
    }

    /// A cell's text stays as it is while the next two cells are fetched.
    #[test]
    fn cell_texts_outlive_two_more_cells() {
        let read = |p: *mut u16| unsafe {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
        };
        let mut t = super::CellTexts::default();
        let a = t.put("first.txt");
        let b = t.put(&"a much longer text ".repeat(200));
        let c = t.put("");
        assert_eq!((read(a).as_str(), read(b).len(), read(c).as_str()), ("first.txt", 19 * 200, ""));
        let d = t.put("fourth");
        assert_eq!((read(b).len(), read(c).as_str(), read(d).as_str()), (19 * 200, "", "fourth"));
    }

    /// The result list with and without file icons: the image list comes and goes, a row's
    /// text moves into the icon's place and back, and the system's image list is still there
    /// after it was taken from the list.
    #[test]
    fn list_icons_can_be_switched() {
        use std::cell::RefCell;
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        use windows_sys::Win32::UI::Controls::*;
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            // A list like the result list, under a message-only window: it is never on screen.
            let list = CreateWindowExW(
                0,
                super::wide("SysListView32").as_ptr(),
                std::ptr::null(),
                WS_CHILD | LVS_REPORT | LVS_OWNERDATA | LVS_SHAREIMAGELISTS,
                0,
                0,
                400,
                300,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!list.is_null(), "list view");
            let mut col: LVCOLUMNW = std::mem::zeroed();
            col.mask = LVCF_WIDTH;
            col.cx = 300;
            super::send(list, LVM_INSERTCOLUMNW, 0, &col as *const _ as isize);
            super::send(list, LVM_SETITEMCOUNT, 5, 0);
            let label_left = || {
                let mut r: RECT = std::mem::zeroed();
                r.left = LVIR_LABEL as i32;
                assert!(super::send(list, LVM_GETITEMRECT, 0, &mut r as *mut _ as isize) != 0);
                r.left
            };
            let image_list = || super::send(list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0);
            let never = label_left();
            // (as when the window is made: the list has no icons yet, and is told so)
            let icons: RefCell<Option<super::shell::IconCache>> = RefCell::new(None);
            super::send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, super::no_icons_list());
            let empty = super::no_icons_list();
            assert!(empty != 0 && ImageList_GetImageCount(empty) == 0);
            let plain = label_left();
            assert!(plain <= never + 1, "no room kept for icons: {plain} against {never} in a list that never had any");
            super::set_list_icons(list, &icons, true);
            let system_list = image_list();
            assert!(icons.borrow().is_some() && system_list != 0);
            assert!(label_left() >= plain + 8, "the text makes room for the icon");
            super::set_list_icons(list, &icons, true);
            assert_eq!(image_list(), system_list, "asked for what it has: nothing changes");
            super::set_list_icons(list, &icons, false);
            assert!(icons.borrow().is_none() && image_list() == empty);
            assert_eq!(label_left(), plain, "and takes the room back");
            assert!(ImageList_GetImageCount(system_list) > 0, "the system's image list is not destroyed");
            super::set_list_icons(list, &icons, true);
            assert_eq!(image_list(), system_list);
            DestroyWindow(list);
            assert!(ImageList_GetImageCount(system_list) > 0, "nor with the list view");
        }
    }

    #[test]
    fn hotkeys() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
        assert_eq!(super::parse_hotkey("Ctrl+Alt+F"), Some((MOD_CONTROL | MOD_ALT, b'F' as u32)));
        assert_eq!(super::parse_hotkey("Ctrl+Shift+e"), Some((MOD_CONTROL | MOD_SHIFT, b'E' as u32)));
        assert_eq!(super::parse_hotkey("F8"), Some((0, 0x77)));
        assert_eq!(super::parse_hotkey("Shift+F8"), Some((MOD_SHIFT, 0x77)));
        assert_eq!(super::parse_hotkey("Alt+Space"), Some((MOD_ALT, 0x20)));
        // Would swallow ordinary typing system-wide.
        assert_eq!(super::parse_hotkey("A"), None);
        assert_eq!(super::parse_hotkey("Shift+A"), None);
        assert_eq!(super::parse_hotkey("Shift+Space"), None);
        assert_eq!(super::parse_hotkey("Ctrl+"), None);
    }

    #[test]
    fn selection_rows_by_id() {
        let ids: Vec<u32> = vec![50, 7, 9, 1000, 3, 42];
        assert_eq!(super::rows_of(&ids, &[3, 7, 42]), vec![(1, 7), (4, 3), (5, 42)]);
        assert_eq!(super::rows_of(&ids, &[4, 8, 2000]), vec![]);
        assert_eq!(super::rows_of(&ids, &[]), vec![]);
        // Many wanted ids (hash set path), some missing.
        let big: Vec<u32> = (0..100_000).map(|i| i * 3).collect();
        let want: Vec<u32> = (0..200u32).map(|i| i * 7).collect();
        let got = super::rows_of(&big, &want);
        let expect: Vec<(usize, u32)> = big.iter().enumerate().filter(|(_, id)| want.contains(id)).map(|(i, &id)| (i, id)).collect();
        assert_eq!(got, expect);
    }

    #[test]
    fn export_in_batches() {
        use crate::db::{Db, VolKind};
        let dir = std::env::temp_dir().join(format!("any_export_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"D:\data");
        let root = db.volume(v).unwrap().root;
        db.add_child(root, "say \"hi\".txt", 2048, 0, 0);
        for i in 0..20_000 {
            db.add_child(root, &format!("f{i:05}.bin"), i, 0, 0);
        }
        db.commit();
        let shared = crate::index::Shared::new(dir.clone(), crate::config::Config::default(), db);
        let res = {
            let db = shared.db.read();
            crate::search::search(&db, "", &crate::search::Options::default(), crate::search::SortKey::Name, true, &|| false).unwrap()
        };
        let txt = dir.join("r.txt");
        super::write_export(&shared, &res, txt.to_str().unwrap(), false).unwrap();
        let t = std::fs::read_to_string(&txt).unwrap();
        assert_eq!(t.lines().count(), res.ids.len());
        assert!(t.contains("D:\\data\\f19999.bin\r\n"));
        let csv = dir.join("r.csv");
        super::write_export(&shared, &res, csv.to_str().unwrap(), true).unwrap();
        let c = std::fs::read_to_string(&csv).unwrap();
        assert!(c.starts_with("\u{FEFF}Name,Path,Size,Date Modified"));
        assert!(c.contains("\"say \"\"hi\"\".txt\",\"D:\\data\",2048,"));
        assert_eq!(c.lines().count(), res.ids.len() + 1);
        // Ids from before a compaction can't be written any more: an error, not a silent gap.
        shared.db.write().compact();
        assert!(super::write_export(&shared, &res, txt.to_str().unwrap(), false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
