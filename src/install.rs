//! Installing, updating and removing Anything: used by `Anything-Setup.exe`
//! (which carries the program files inside it) and by `Anything.exe --uninstall`
//! (what "Installed apps" / "Programs and Features" runs).
//!
//! The program goes to `%ProgramFiles%\Anything`, which only administrators can
//! change; that is also where the service runs from. Settings and indexes stay per user in
//! `%LOCALAPPDATA%\Anything` and are only removed if the user asks.

use crate::util::{from_wide, is_elevated, wide, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows_sys::Win32::System::Registry::*;

pub const APP_NAME: &str = "Anything";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Anything";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Anything";
const SHORTCUT: &str = "Anything.lnk";
/// The program and the command-line tool, as installed.
pub const EXE_NAME: &str = "Anything.exe";
pub const CLI_NAME: &str = "any.exe";

/// What the installer sets up.
#[derive(Clone, Debug)]
pub struct Options {
    pub start_menu: bool,
    pub desktop: bool,
    /// Start when the signed-in user signs in (that user's Run key).
    pub autostart: bool,
    /// The background service (NTFS indexing without administrator rights).
    pub service: bool,
    /// Start the program (as the signed-in user, not elevated) when done.
    pub launch: bool,
}

impl Options {
    /// Defaults for a new installation, or what an existing one has (for updates).
    pub fn detect() -> Options {
        if installed().is_none() {
            return Options { start_menu: true, desktop: false, autostart: true, service: true, launch: true };
        }
        Options {
            start_menu: shortcut_path(false).is_some_and(|p| p.exists()),
            desktop: shortcut_path(true).is_some_and(|p| p.exists()),
            autostart: desktop_user_run_value().is_some(),
            service: crate::service::is_installed(),
            launch: true,
        }
    }
}

/// An installation made by Setup.
pub struct Installed {
    pub version: String,
    pub dir: PathBuf,
}

pub fn installed() -> Option<Installed> {
    let version = reg_get_str(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "DisplayVersion")?;
    let dir = reg_get_str(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "InstallLocation")?;
    Some(Installed { version, dir: PathBuf::from(dir) })
}

/// The files Setup carries: (file name, contents).
pub struct Payload<'a> {
    pub files: &'a [(&'a str, &'a [u8])],
    pub version: &'a str,
}

/// Install or update. Must run elevated. `interactive`: running copies may be asked to close
/// and errors are worded for a person; otherwise copies that don't close are ended.
pub fn install(p: &Payload, opts: &Options, interactive: bool) -> Result<(), String> {
    if !is_elevated() {
        return Err("Installing requires administrator rights.".into());
    }
    let dir = crate::service::install_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    // 1. Nothing may run from the folder while its files are replaced.
    let was_running = close_running(&dir, interactive)?;
    let service_was_running = crate::service::running_pid().is_some();
    crate::service::stop_if_installed();
    let exe = dir.join(EXE_NAME);
    let r = (|| -> Result<(), String> {
        // 2. Files: written next to the old ones, then swapped in.
        for (name, data) in p.files {
            replace_file(&dir.join(name), data)?;
        }
        // 3. Shortcuts.
        for desktop in [false, true] {
            if let Some(lnk) = shortcut_path(desktop) {
                let want = if desktop { opts.desktop } else { opts.start_menu };
                if want {
                    create_shortcut(&lnk, &exe, "Search file names instantly")?;
                } else {
                    let _ = std::fs::remove_file(&lnk);
                }
            }
        }
        // 4. The entry in "Installed apps".
        write_uninstall_entry(&dir, &exe, p)?;
        // 5. Start at sign-in, for the signed-in user (not the administrator account that may
        // have approved the prompt).
        set_desktop_user_autostart(opts.autostart.then(|| format!("\"{}\" -startup", exe.display())).as_deref());
        // 6. The service.
        if opts.service {
            crate::service::register(&exe)?;
        } else if crate::service::is_installed() {
            crate::service::uninstall()?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        // Don't leave what was stopped above stopped (until the next restart) after a failed
        // update: the service and the app run again, from whichever files are in place.
        if service_was_running {
            crate::service::start_if_installed();
        }
        if was_running {
            launch_as_desktop_user(&exe, "");
        }
        return Err(e);
    }
    // 7. Start the program again (or for the first time).
    if opts.launch || was_running {
        launch_as_desktop_user(&exe, "");
    }
    Ok(())
}

/// Remove the installation. Must run elevated. `remove_data`: also delete the signed-in
/// user's settings and indexes. The program folder itself is deleted by a copy of this
/// program running from the temp folder once this process has exited (see `cleanup`).
pub fn uninstall(interactive: bool, remove_data: bool) -> Result<(), String> {
    if !is_elevated() {
        return Err("Removing Anything requires administrator rights.".into());
    }
    let dir = installed().map(|i| i.dir).unwrap_or_else(crate::service::install_dir);
    close_running(&dir, interactive)?;
    if crate::service::is_installed() {
        crate::service::uninstall()?;
    }
    for desktop in [false, true] {
        if let Some(lnk) = shortcut_path(desktop) {
            let _ = std::fs::remove_file(&lnk);
        }
    }
    set_desktop_user_autostart(None);
    if remove_data {
        if let Some(d) = desktop_user_data_dir() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    reg_delete_tree(HKEY_LOCAL_MACHINE, UNINSTALL_KEY);
    // The folder: removed by a copy of us in the temp folder after we exit (a running program
    // can't delete itself).
    let me = crate::util::exe_path();
    if me.starts_with(&dir) {
        // The copy runs with administrator rights, so it must not run from a folder the user
        // (or a program of theirs) can put files in: Windows loads DLLs from a program's folder.
        let tmp_dir = private_temp_dir().map_err(|e| format!("Cannot prepare the clean-up: {e}"))?;
        let tmp = tmp_dir.join(EXE_NAME);
        std::fs::copy(&me, &tmp).map_err(|e| format!("Cannot prepare the clean-up: {e}"))?;
        let args = format!("--uninstall-cleanup {} {}", crate::util::quote_arg(&dir.display().to_string()), std::process::id());
        spawn_hidden(&tmp, &args);
    } else {
        remove_dir_retrying(&dir);
    }
    Ok(())
}

/// Start of the names of the folders made by [`private_temp_dir`].
const CLEANUP_PREFIX: &str = "Anything-uninstall-";

/// A new, empty folder in the Windows temp folder that only SYSTEM and administrators can
/// change (users may create folders there, but not rename or delete anyone else's). Must run
/// elevated.
fn private_temp_dir() -> Result<PathBuf, String> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(format!("no Windows folder: {}", std::io::Error::last_os_error()));
    }
    let base = PathBuf::from(String::from_utf16_lossy(&buf[..n])).join("Temp");
    // Owned by Administrators (not by whoever approved the prompt, whose own programs could
    // otherwise change the permissions); full control for SYSTEM and Administrators only,
    // passed on to the files inside.
    let sddl = wide("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    let mut psd: *mut core::ffi::c_void = std::ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut psd, std::ptr::null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: psd, bInheritHandle: 0 };
    let mut out = Err("no free folder name".to_string());
    for attempt in 0..32u32 {
        // Not guessable in advance: a folder someone made beforehand under the same name is
        // never used (creating it fails), the next name is tried.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let p = base.join(format!("{CLEANUP_PREFIX}{:x}-{:x}-{attempt}", std::process::id(), t));
        if unsafe { CreateDirectoryW(wide(&p.display().to_string()).as_ptr(), &sa) } != 0 {
            out = Ok(p);
            break;
        }
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            out = Err(format!("cannot create {}: {}", p.display(), std::io::Error::last_os_error()));
            break;
        }
    }
    unsafe { LocalFree(psd) };
    out
}

/// `--uninstall-cleanup <dir> <pid>`: wait for the uninstaller to exit, delete the program
/// folder, then this temporary copy and its folder.
pub fn cleanup(dir: &Path, pid: u32) {
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            // The uninstaller may still show its last message for a while.
            WaitForSingleObject(h, 30 * 60 * 1000);
            CloseHandle(h);
        }
    }
    // Only ever a folder that looks like ours (this runs with administrator rights).
    if dir.join(EXE_NAME).exists() || dir.file_name().is_some_and(|n| n == APP_NAME) {
        remove_dir_retrying(dir);
    }
    let me = crate::util::exe_path();
    let comspec = crate::util::system_dir().join("cmd.exe");
    let cmd = match me.parent() {
        Some(own) if own.file_name().is_some_and(|n| n.to_string_lossy().starts_with(CLEANUP_PREFIX)) => format!("/c ping -n 3 127.0.0.1 >nul & rd /s /q \"{}\"", own.display()),
        _ => format!("/c ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"", me.display()),
    };
    spawn_hidden(&comspec, &cmd);
}

fn remove_dir_retrying(dir: &Path) {
    for _ in 0..20 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // Whatever is still locked goes at the next restart.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            delete_at_reboot(&e.path());
        }
    }
    delete_at_reboot(dir);
}

fn delete_at_reboot(p: &Path) {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
    let w = wide(&p.display().to_string());
    unsafe { MoveFileExW(w.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

/// Write `data` to `path`, replacing the file even if a process still has it open (a running
/// program can be renamed, not overwritten: the old one moves aside and goes at restart).
fn replace_file(path: &Path, data: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, data).map_err(|e| format!("Cannot write {}: {e}", tmp.display()))?;
    let (src, dst) = (wide(&tmp.display().to_string()), wide(&path.display().to_string()));
    let mut aside: Option<PathBuf> = None;
    for attempt in 0..20 {
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_REPLACE_EXISTING) } != 0 {
            if let Some(old) = &aside {
                delete_at_reboot(old);
            }
            return Ok(());
        }
        if attempt == 5 && path.exists() {
            let old = path.with_extension(format!("old{}", std::process::id()));
            if std::fs::rename(path, &old).is_ok() {
                aside = Some(old);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let e = std::io::Error::last_os_error();
    // The new file never got in: put the old one back rather than leave none at all.
    if let Some(old) = &aside {
        let _ = std::fs::rename(old, path);
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!("Cannot replace {}: {e}", path.display()))
}

// ------------------------------------------------------------------ running copies

/// The executable of a process, lower case (None if it can't be queried).
fn process_image(pid: u32) -> Option<String> {
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let h = OwnedHandle(h);
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        (QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut n) != 0).then(|| String::from_utf16_lossy(&buf[..n as usize]).to_lowercase())
    }
}

/// Processes (other than this one) running an executable from `dir`. Also left out: the copy of
/// this program that started this one elevated and waits for it (the uninstaller started from
/// "Installed apps" without administrator rights), which would otherwise be "still running".
fn processes_in(dir: &Path) -> Vec<u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let me = std::process::id();
    let prefix = format!("{}\\", dir.display().to_string().trim_end_matches('\\')).to_lowercase();
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut parent = 0;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let snap = OwnedHandle(snap);
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.0, &mut e) != 0;
        while ok {
            if e.th32ProcessID == me {
                parent = e.th32ParentProcessID;
            } else if e.th32ProcessID != 0 {
                if let Some(path) = process_image(e.th32ProcessID).filter(|p| p.starts_with(&prefix)) {
                    found.push((e.th32ProcessID, path));
                }
            }
            ok = Process32NextW(snap.0, &mut e) != 0;
        }
    }
    let mine = process_image(me);
    found.into_iter().filter(|(pid, path)| !(*pid == parent && mine.as_ref() == Some(path))).map(|(pid, _)| pid).collect()
}

/// Ask every copy of the program running from `dir` to exit (like File → Exit), wait, and end
/// those that don't (after asking, when interactive). The service is stopped separately.
/// Returns whether any were running.
fn close_running(dir: &Path, interactive: bool) -> Result<bool, String> {
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE};
    let service_pid = crate::service::running_pid();
    let pids: Vec<u32> = processes_in(dir).into_iter().filter(|&p| Some(p) != service_pid).collect();
    if pids.is_empty() {
        return Ok(false);
    }
    post_exit(&pids);
    let wait_all = |secs: u64| {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let left: Vec<u32> = processes_in(dir).into_iter().filter(|&p| pids.contains(&p)).collect();
            if left.is_empty() || Instant::now() >= end {
                return left;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let left = wait_all(10);
    if left.is_empty() {
        return Ok(true);
    }
    if interactive {
        let r = crate::gui::dialogs::message(
            std::ptr::null_mut(),
            "Anything is still running (or another program from its folder is). End it so setup can continue?",
            APP_NAME,
            windows_sys::Win32::UI::WindowsAndMessaging::MB_OKCANCEL | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
        );
        if r != windows_sys::Win32::UI::WindowsAndMessaging::IDOK {
            return Err("Cancelled: Anything is still running.".into());
        }
    }
    for pid in left {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 5000);
                CloseHandle(h);
            }
        }
    }
    Ok(true)
}

/// Post File → Exit to the main windows of these processes.
fn post_exit(pids: &[u32]) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId, PostMessageW, WM_COMMAND};
    struct Ctx<'a> {
        pids: &'a [u32],
    }
    unsafe extern "system" fn each(h: HWND, lp: isize) -> i32 {
        let ctx = &*(lp as *const Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        if ctx.pids.contains(&pid) {
            let mut buf = [0u16; 128];
            let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
            if n > 0 && String::from_utf16_lossy(&buf[..n as usize]) == crate::gui::MAIN_CLASS {
                PostMessageW(h, WM_COMMAND, crate::gui::EXIT_COMMAND as usize, 0);
            }
        }
        1
    }
    let ctx = Ctx { pids };
    unsafe { EnumWindows(Some(each), &ctx as *const Ctx as isize) };
}

// ------------------------------------------------------------------ the signed-in user

/// A primary token of the user signed in at this desktop (the owner of Explorer's desktop
/// window), even when we run elevated under another administrator's account.
fn desktop_user_token() -> Option<OwnedHandle> {
    use windows_sys::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
    unsafe {
        let shell = GetShellWindow();
        if shell.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(shell, &mut pid);
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return None;
        }
        let p = OwnedHandle(p);
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(p.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut tok) == 0 {
            return None;
        }
        let tok = OwnedHandle(tok);
        let mut primary: HANDLE = std::ptr::null_mut();
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        if DuplicateTokenEx(tok.0, access, std::ptr::null(), SecurityImpersonation, TokenPrimary, &mut primary) == 0 {
            return None;
        }
        Some(OwnedHandle(primary))
    }
}

/// The signed-in user's SID as a string (S-1-5-21-…), for their registry hive.
fn desktop_user_sid() -> Option<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};
    let tok = desktop_user_token()?;
    unsafe {
        let mut buf = vec![0u8; 256];
        let mut n = 0u32;
        if GetTokenInformation(tok.0, TokenUser, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut n) == 0 {
            return None;
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s: windows_sys::core::PWSTR = std::ptr::null_mut();
        if ConvertSidToStringSidW(tu.User.Sid, &mut s) == 0 || s.is_null() {
            return None;
        }
        let mut len = 0;
        while *s.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
        windows_sys::Win32::Foundation::LocalFree(s as *mut _);
        Some(out)
    }
}

/// The signed-in user's settings and index folder.
fn desktop_user_data_dir() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let tok = desktop_user_token();
    unsafe {
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        let t = tok.as_ref().map(|t| t.0).unwrap_or(std::ptr::null_mut());
        if SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT as u32, t, &mut p) < 0 || p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        windows_sys::Win32::System::Com::CoTaskMemFree(p as *const _);
        Some(PathBuf::from(s).join("Anything"))
    }
}

fn desktop_user_run_value() -> Option<String> {
    let sid = desktop_user_sid()?;
    reg_get_str(HKEY_USERS, &format!("{sid}\\{RUN_KEY}"), RUN_VALUE)
}

/// Set (Some(command)) or remove (None) the signed-in user's start-at-sign-in entry.
fn set_desktop_user_autostart(command: Option<&str>) {
    let Some(sid) = desktop_user_sid() else { return };
    let key = format!("{sid}\\{RUN_KEY}");
    match command {
        Some(c) => {
            let _ = reg_set_str(HKEY_USERS, &key, RUN_VALUE, c);
        }
        None => reg_delete_value(HKEY_USERS, &key, RUN_VALUE),
    }
}

/// Start a program as the signed-in user, not elevated (an elevated program can't take files
/// dragged from Explorer or see the user's mapped drives). Falls back to a normal start.
pub fn launch_as_desktop_user(exe: &Path, args: &str) -> bool {
    use windows_sys::Win32::System::Threading::{CreateProcessWithTokenW, PROCESS_INFORMATION, STARTUPINFOW};
    let mut cmd = wide(&format!("\"{}\" {args}", exe.display()));
    let dir = wide(&exe.parent().map(|d| d.display().to_string()).unwrap_or_default());
    if let Some(tok) = desktop_user_token() {
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            if CreateProcessWithTokenW(tok.0, 0, std::ptr::null(), cmd.as_mut_ptr(), 0, std::ptr::null(), dir.as_ptr(), &si, &mut pi) != 0 {
                CloseHandle(pi.hProcess);
                CloseHandle(pi.hThread);
                return true;
            }
        }
    }
    std::process::Command::new(exe).args(args.split_whitespace()).spawn().is_ok()
}

fn spawn_hidden(exe: &Path, args: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new(exe).raw_arg(args).creation_flags(CREATE_NO_WINDOW).spawn();
}

// ------------------------------------------------------------------ shortcuts

/// All users' Start menu (Programs) or desktop shortcut path.
fn shortcut_path(desktop: bool) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::{FOLDERID_CommonPrograms, FOLDERID_PublicDesktop, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        let id = if desktop { &FOLDERID_PublicDesktop } else { &FOLDERID_CommonPrograms };
        if SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut p) < 0 || p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        windows_sys::Win32::System::Com::CoTaskMemFree(p as *const _);
        Some(PathBuf::from(s).join(SHORTCUT))
    }
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut core::ffi::c_void, *const windows_sys::core::GUID, *mut *mut core::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
}

/// IShellLinkW, in vtable order (only the methods used are typed).
#[repr(C)]
struct IShellLinkWVtbl {
    base: IUnknownVtbl,
    get_path: usize,
    get_id_list: usize,
    set_id_list: usize,
    get_description: usize,
    set_description: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    get_working_directory: usize,
    set_working_directory: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    get_arguments: usize,
    set_arguments: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    get_hotkey: usize,
    set_hotkey: usize,
    get_show_cmd: usize,
    set_show_cmd: usize,
    get_icon_location: usize,
    set_icon_location: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32,
    set_relative_path: usize,
    resolve: usize,
    set_path: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
}

/// IPersistFile, in vtable order.
#[repr(C)]
struct IPersistFileVtbl {
    base: IUnknownVtbl,
    get_class_id: usize,
    is_dirty: usize,
    load: usize,
    save: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32,
}

struct Com(*mut core::ffi::c_void);
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { ((**(self.0 as *mut *const IUnknownVtbl)).release)(self.0) };
    }
}

fn create_shortcut(lnk: &Path, target: &Path, description: &str) -> Result<(), String> {
    use windows_sys::core::GUID;
    use windows_sys::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(&CLSID_SHELL_LINK, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_ISHELL_LINK_W, &mut p);
        if hr < 0 || p.is_null() {
            return Err(format!("Cannot create a shortcut (error {hr:#x})."));
        }
        let link = Com(p);
        let v = &**(link.0 as *mut *const IShellLinkWVtbl);
        let t = wide(&target.display().to_string());
        let d = wide(description);
        let wd = wide(&target.parent().map(|x| x.display().to_string()).unwrap_or_default());
        (v.set_path)(link.0, t.as_ptr());
        (v.set_description)(link.0, d.as_ptr());
        (v.set_working_directory)(link.0, wd.as_ptr());
        (v.set_arguments)(link.0, wide("").as_ptr());
        (v.set_icon_location)(link.0, t.as_ptr(), 0);
        let mut pf: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = (v.base.query_interface)(link.0, &IID_IPERSIST_FILE, &mut pf);
        if hr < 0 || pf.is_null() {
            return Err(format!("Cannot save the shortcut (error {hr:#x})."));
        }
        let pf = Com(pf);
        let path = wide(&lnk.display().to_string());
        let hr = ((**(pf.0 as *mut *const IPersistFileVtbl)).save)(pf.0, path.as_ptr(), 1);
        if hr < 0 {
            return Err(format!("Cannot save the shortcut {} (error {hr:#x}).", lnk.display()));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ registry

fn write_uninstall_entry(dir: &Path, exe: &Path, p: &Payload) -> Result<(), String> {
    let e = exe.display().to_string();
    let size_kb: u64 = p.files.iter().map(|(_, d)| d.len() as u64).sum::<u64>() / 1024;
    let k = UNINSTALL_KEY;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "DisplayName", APP_NAME)?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "DisplayVersion", p.version)?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "Publisher", APP_NAME)?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "InstallLocation", &dir.display().to_string())?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "DisplayIcon", &format!("{e},0"))?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "UninstallString", &format!("\"{e}\" --uninstall"))?;
    reg_set_str(HKEY_LOCAL_MACHINE, k, "QuietUninstallString", &format!("\"{e}\" --uninstall --quiet"))?;
    reg_set_dword(HKEY_LOCAL_MACHINE, k, "EstimatedSize", size_kb.min(u32::MAX as u64) as u32)?;
    reg_set_dword(HKEY_LOCAL_MACHINE, k, "NoModify", 1)?;
    reg_set_dword(HKEY_LOCAL_MACHINE, k, "NoRepair", 1)?;
    Ok(())
}

fn open_key(root: HKEY, path: &str, access: u32, create: bool) -> Option<HKEY> {
    let p = wide(path);
    let mut k: HKEY = std::ptr::null_mut();
    let r = unsafe {
        if create {
            RegCreateKeyExW(root, p.as_ptr(), 0, std::ptr::null(), 0, access | KEY_WOW64_64KEY, std::ptr::null(), &mut k, std::ptr::null_mut())
        } else {
            RegOpenKeyExW(root, p.as_ptr(), 0, access | KEY_WOW64_64KEY, &mut k)
        }
    };
    (r == 0).then_some(k)
}

fn reg_get_str(root: HKEY, path: &str, name: &str) -> Option<String> {
    let k = open_key(root, path, KEY_READ, false)?;
    let n = wide(name);
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let mut ty = 0u32;
    let r = unsafe { RegQueryValueExW(k, n.as_ptr(), std::ptr::null(), &mut ty, buf.as_mut_ptr() as *mut u8, &mut size) };
    unsafe { RegCloseKey(k) };
    if r != 0 || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
        return None;
    }
    buf.truncate(size as usize / 2);
    Some(from_wide(&buf))
}

fn reg_set_str(root: HKEY, path: &str, name: &str, value: &str) -> Result<(), String> {
    let k = open_key(root, path, KEY_SET_VALUE, true).ok_or_else(|| format!("Cannot write the registry key {path}."))?;
    let (n, v) = (wide(name), wide(value));
    let r = unsafe { RegSetValueExW(k, n.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32) };
    unsafe { RegCloseKey(k) };
    if r == 0 {
        Ok(())
    } else {
        Err(format!("Cannot write {name} in {path} (error {r})."))
    }
}

fn reg_set_dword(root: HKEY, path: &str, name: &str, value: u32) -> Result<(), String> {
    let k = open_key(root, path, KEY_SET_VALUE, true).ok_or_else(|| format!("Cannot write the registry key {path}."))?;
    let n = wide(name);
    let r = unsafe { RegSetValueExW(k, n.as_ptr(), 0, REG_DWORD, &value as *const u32 as *const u8, 4) };
    unsafe { RegCloseKey(k) };
    if r == 0 {
        Ok(())
    } else {
        Err(format!("Cannot write {name} in {path} (error {r})."))
    }
}

fn reg_delete_value(root: HKEY, path: &str, name: &str) {
    if let Some(k) = open_key(root, path, KEY_SET_VALUE, false) {
        unsafe {
            RegDeleteValueW(k, wide(name).as_ptr());
            RegCloseKey(k);
        }
    }
}

fn reg_delete_tree(root: HKEY, path: &str) {
    let p = wide(path);
    unsafe {
        // The values and subkeys, then the key itself.
        RegDeleteTreeW(root, p.as_ptr());
        RegDeleteKeyExW(root, p.as_ptr(), KEY_WOW64_64KEY, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_replace_keeps_the_old_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let dir = std::env::temp_dir().join(format!("any_replace_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.exe");
        std::fs::write(&path, b"old").unwrap();
        // The new file can't be moved into place (held open without delete sharing, as a
        // virus scanner might): the old one must still be there afterwards.
        let hold = std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(path.with_extension("new")).unwrap();
        assert!(replace_file(&path, b"new").is_err());
        drop(hold);
        let after = std::fs::read(&path);
        replace_file(&path, b"new").unwrap();
        let replaced = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after.ok().as_deref(), Some(&b"old"[..]));
        assert_eq!(replaced, b"new");
    }

    /// The other half of `running_copies_skip_the_waiting_parent`, run as its child processes
    /// (does nothing in a normal test run).
    #[test]
    fn probe() {
        match std::env::var("ANY_PROBE").as_deref() {
            Ok("list") => {
                let dir = PathBuf::from(process_image(std::process::id()).unwrap()).parent().unwrap().to_path_buf();
                println!("PIDS {:?}", processes_in(&dir));
            }
            Ok("sleep") => std::thread::sleep(Duration::from_secs(20)),
            _ => {}
        }
    }

    #[test]
    fn running_copies_skip_the_waiting_parent() {
        // Like the elevated uninstaller started by its non-elevated copy (which waits for it):
        // a copy of this test started by this process must find another process running from
        // the same folder, but not this one.
        let exe = std::env::current_exe().unwrap();
        let start =
            |what: &str| std::process::Command::new(&exe).args(["--exact", "install::tests::probe", "--nocapture"]).env("ANY_PROBE", what).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut sibling = start("sleep");
        std::thread::sleep(Duration::from_millis(300));
        let out = start("list").wait_with_output().unwrap();
        let _ = sibling.kill();
        let _ = sibling.wait();
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.starts_with("PIDS ")).unwrap_or_else(|| panic!("no result: {text}"));
        let pids: Vec<u32> = line[5..].trim_matches(['[', ']']).split(',').filter_map(|s| s.trim().parse().ok()).collect();
        assert!(pids.contains(&sibling.id()), "{line}");
        assert!(!pids.contains(&std::process::id()), "the waiting parent counted as running: {line}");
    }
}
