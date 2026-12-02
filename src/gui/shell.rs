//! Shell integration: open, reveal in Explorer, properties, clipboard, system icons.

use crate::util::{is_elevated, wide};
use std::collections::HashMap;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Shell::{
    SHGetFileInfoW, ShellExecuteExW, ShellExecuteW, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn shell_exec(hwnd: HWND, verb: &str, file: &str, params: &str, dir: &str) -> bool {
    let v = wide(verb);
    let f = wide(file);
    let p = wide(params);
    let d = wide(dir);
    let r = unsafe {
        ShellExecuteW(
            hwnd,
            if verb.is_empty() { std::ptr::null() } else { v.as_ptr() },
            f.as_ptr(),
            if params.is_empty() { std::ptr::null() } else { p.as_ptr() },
            if dir.is_empty() { std::ptr::null() } else { d.as_ptr() },
            SW_SHOWNORMAL,
        )
    };
    r as usize > 32
}

/// Open a file/folder with its default handler. When elevated, ask Explorer to do it so
/// documents don't inherit administrator rights.
pub fn open(hwnd: HWND, path: &str) -> bool {
    if is_elevated() {
        return shell_exec(hwnd, "open", "explorer.exe", &format!("\"{path}\""), "");
    }
    let dir = path.rsplit_once('\\').map(|(d, _)| d).unwrap_or("");
    let dir = if dir.len() == 2 && dir.ends_with(':') { format!("{dir}\\") } else { dir.to_string() };
    shell_exec(hwnd, "", path, "", &dir)
}

/// Open the containing folder in Explorer with the item selected.
pub fn reveal(hwnd: HWND, path: &str) -> bool {
    shell_exec(hwnd, "open", "explorer.exe", &format!("/select,\"{path}\""), "")
}

pub fn properties(hwnd: HWND, path: &str) -> bool {
    let verb = wide("properties");
    let file = wide(path);
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_INVOKEIDLIST;
    sei.hwnd = hwnd;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.nShow = SW_SHOWNORMAL;
    unsafe { ShellExecuteExW(&mut sei) != 0 }
}

/// Start a program with arguments (normally, not elevated; it may ask for rights itself).
pub fn shell_exec_args(hwnd: HWND, file: &str, args: &str) -> bool {
    let dir = file.rsplit_once('\\').map(|(d, _)| d).unwrap_or("");
    shell_exec(hwnd, "open", file, args, dir)
}

pub fn open_url(hwnd: HWND, url: &str) -> bool {
    shell_exec(hwnd, "open", url, "", "")
}

/// Run this program elevated (UAC prompt) with `args` and wait for it to exit, keeping the
/// window responsive. Returns its exit code.
pub fn run_elevated_wait(owner: HWND, args: &str) -> Result<u32, String> {
    run_elevated_wait_for(owner, args, Some(std::time::Duration::from_secs(180)))
}

/// Like [`run_elevated_wait`], with `limit` (None: until it exits, for an elevated copy that
/// asks the user things itself, like Setup or the uninstaller).
pub fn run_elevated_wait_for(owner: HWND, args: &str, limit: Option<std::time::Duration>) -> Result<u32, String> {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, QS_ALLINPUT};
    let exe = wide(&crate::util::exe_path().display().to_string());
    let params = wide(args);
    let verb = wide("runas");
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.hwnd = owner;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = exe.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.nShow = SW_SHOWNORMAL;
    if unsafe { ShellExecuteExW(&mut sei) } == 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(1223) { "The administrator prompt was cancelled.".into() } else { format!("Could not start the elevated helper: {e}") });
    }
    if sei.hProcess.is_null() {
        return Err("Could not start the elevated helper.".into());
    }
    let h = crate::util::OwnedHandle(sei.hProcess);
    let end = limit.map(|l| std::time::Instant::now() + l);
    loop {
        let w = unsafe { MsgWaitForMultipleObjects(1, &h.0, 0, 100, QS_ALLINPUT) };
        if w == WAIT_OBJECT_0 {
            break;
        }
        if w == windows_sys::Win32::Foundation::WAIT_FAILED {
            return Err(format!("Waiting for the elevated helper failed: {}", std::io::Error::last_os_error()));
        }
        if w != WAIT_TIMEOUT {
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if msg.message == windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT {
                        // The app is closing: hand the quit on to the main loop.
                        windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage(msg.wParam as i32);
                        return Err("Anything is closing.".into());
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        if end.is_some_and(|e| std::time::Instant::now() > e) {
            return Err("The elevated helper did not finish in time.".into());
        }
    }
    let mut code = 1u32;
    unsafe { GetExitCodeProcess(h.0, &mut code) };
    Ok(code)
}

fn double_nul_list(paths: &[String]) -> Vec<u16> {
    let mut v = Vec::new();
    for p in paths {
        v.extend(p.encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

/// Delete files/folders: to the Recycle Bin, or permanently. Windows shows its own
/// confirmation and progress. Returns false if cancelled or failed.
pub fn delete(hwnd: HWND, paths: &[String], permanent: bool) -> bool {
    use windows_sys::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW};
    if paths.is_empty() {
        return false;
    }
    let from = double_nul_list(paths);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.hwnd = hwnd;
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = if permanent { 0 } else { (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as u16 };
    let r = unsafe { SHFileOperationW(&mut op) };
    r == 0 && op.fAnyOperationsAborted == 0
}

/// Rename in place (new name only, same folder), with undo support like Explorer.
pub fn rename(hwnd: HWND, path: &str, new_name: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FO_RENAME, SHFILEOPSTRUCTW};
    let new_name = new_name.trim();
    check_new_name(new_name)?;
    let dir = path.rsplit_once('\\').map(|(d, _)| d).ok_or("bad path")?;
    let target = format!("{dir}\\{new_name}");
    if target == path {
        return Ok(());
    }
    let from = double_nul_list(&[path.to_string()]);
    let to = double_nul_list(&[target]);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.hwnd = hwnd;
    op.wFunc = FO_RENAME;
    op.pFrom = from.as_ptr();
    op.pTo = to.as_ptr();
    op.fFlags = FOF_ALLOWUNDO as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    if r == 0 && op.fAnyOperationsAborted == 0 {
        Ok(())
    } else if op.fAnyOperationsAborted != 0 {
        Err("Cancelled.".into())
    } else {
        Err(format!("Renaming failed (error {r:#x})."))
    }
}

/// Is `new_name` acceptable as a file name? (Explains why not.)
pub fn check_new_name(new_name: &str) -> Result<(), String> {
    if new_name.is_empty() || new_name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) || new_name.chars().any(|c| (c as u32) < 32) {
        return Err("A file name can't be empty or contain any of these characters: \\ / : * ? \" < > |".into());
    }
    if new_name.ends_with('.') || new_name == ".." {
        return Err("A file name can't end with a dot.".into());
    }
    let stem = new_name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit() && stem.as_bytes()[3] != b'0');
    if reserved {
        return Err(format!("\"{new_name}\" is a reserved device name in Windows and can't be used for a file."));
    }
    Ok(())
}

pub fn set_clipboard(hwnd: HWND, text: &str) -> bool {
    let w = wide(text);
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let bytes = w.len() * 2;
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if h.is_null() {
            CloseClipboard();
            return false;
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            windows_sys::Win32::Foundation::GlobalFree(h);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        GlobalUnlock(h);
        let ok = !SetClipboardData(13 /* CF_UNICODETEXT */, h).is_null();
        if !ok {
            windows_sys::Win32::Foundation::GlobalFree(h); // still ours if the clipboard refused it
        }
        CloseClipboard();
        ok
    }
}

/// The first icon query in a process takes 8-15 ms (the shell sets up its icon list): start
/// it on a thread of its own, so it runs while the index loads and the window's thread finds
/// it done (`IconCache::new` then takes 0.15 ms). Changes nothing else: the same query,
/// earlier.
pub fn warm_up_icons() -> Option<std::thread::JoinHandle<()>> {
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    std::thread::Builder::new()
        .name("icons".into())
        .spawn(|| unsafe {
            // (the shell wants COM on a thread that asks it for icons)
            let com = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0;
            IconCache::query("folder", 0x10);
            if com {
                CoUninitialize();
            }
        })
        .ok()
}

/// Small system icons by extension (no disk access, so it's fast even for network paths).
pub struct IconCache {
    map: HashMap<String, i32>,
    folder: i32,
    pub image_list: isize,
}

impl IconCache {
    pub fn new() -> IconCache {
        let mut c = IconCache { map: HashMap::new(), folder: 0, image_list: 0 };
        let (il, folder) = Self::query("folder", 0x10);
        c.image_list = il;
        c.folder = folder;
        c
    }

    fn query(name: &str, attrs: u32) -> (isize, i32) {
        // One thread at a time. Of two threads that ask the shell for an icon at the same
        // moment, for the first time in the process, one gets no image list: whenever the
        // warm-up thread and the window's thread met here (a small index loads faster than
        // the warm-up takes), the result list had no icons at all.
        static ONE_AT_A_TIME: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock();
        let w = wide(name);
        let mut sfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
        let il = unsafe { SHGetFileInfoW(w.as_ptr(), attrs, &mut sfi, std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES) };
        (il as isize, sfi.iIcon)
    }

    pub fn icon(&mut self, name: &str, is_dir: bool, is_root: bool) -> i32 {
        if is_root && name.len() == 2 && name.ends_with(':') {
            let key = format!("<drive>{name}");
            if let Some(&i) = self.map.get(&key) {
                return i;
            }
            // Real lookup for drive icons (local, fast).
            let w = wide(&format!("{name}\\"));
            let mut sfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
            unsafe {
                SHGetFileInfoW(w.as_ptr(), 0, &mut sfi, std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON);
            }
            self.map.insert(key, sfi.iIcon);
            return sfi.iIcon;
        }
        if is_dir {
            return self.folder;
        }
        let ext = match name.rfind('.') {
            Some(p) => name[p..].to_lowercase(),
            None => String::new(),
        };
        if let Some(&i) = self.map.get(&ext) {
            return i;
        }
        if self.map.len() > 4096 {
            self.map.clear();
        }
        let probe = if ext.is_empty() { "file".to_string() } else { format!("file{ext}") };
        let (_, i) = Self::query(&probe, 0x80);
        self.map.insert(ext, i);
        i
    }
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    /// The window's thread may ask for its first icon while the warm-up thread still does (a
    /// small index is loaded before the warm-up is through): every thread gets the image list.
    #[test]
    fn icon_queries_at_the_same_time() {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let ask = || unsafe {
            CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            super::IconCache::new().image_list
        };
        let warm_up = super::warm_up_icons();
        let others: Vec<_> = (0..4).map(|_| std::thread::spawn(ask)).collect();
        let mine = ask();
        assert!(mine != 0, "no image list");
        for t in others {
            assert_eq!(t.join().unwrap(), mine);
        }
        warm_up.expect("warm-up thread").join().unwrap();
    }

    /// The warm-up is the same first query on another thread: icons are what they were.
    #[test]
    fn icons_with_warm_up() {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        super::warm_up_icons().expect("warm-up thread").join().unwrap();
        let mut c = super::IconCache::new();
        let txt = c.icon("a.txt", false, false);
        assert_eq!(c.icon("B.TXT", false, false), txt, "by extension, whatever its case");
        assert_eq!(super::IconCache::new().icon("c.txt", false, false), txt, "the same in a new cache");
        assert_eq!(c.icon("folder.txt", true, false), super::IconCache::new().icon("x", true, false), "folders by kind");
    }

    #[test]
    fn new_names() {
        for ok in ["a.txt", "report", "CONFIG.SYS", "com0", "my con.txt", "Résumé.pdf", "דוח.docx"] {
            assert!(super::check_new_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a/b", "a:b", "what?", "dot.", "..", "CON", "con.txt", "Nul", "COM1", "lpt9.log", "tab\there"] {
            assert!(super::check_new_name(bad).is_err(), "{bad}");
        }
    }
}
