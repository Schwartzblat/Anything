//! Small helpers: wide strings, time conversion, formatting, case folding, process info.

use std::cmp::Ordering;

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime};

/// Encode a &str as a NUL-terminated UTF-16 buffer.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decode a (possibly NUL-terminated) UTF-16 buffer.
pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// Quote one argument for a Windows command line, by the rules programs parse it with
/// (CommandLineToArgvW, the C runtime, Rust): backslashes are literal except before a quote,
/// so `C:\dir\` must become `"C:\dir\\"`, not `"C:\dir\"` (which swallows the closing quote).
pub fn quote_arg(a: &str) -> String {
    let mut out = String::with_capacity(a.len() + 2);
    out.push('"');
    let mut slashes = 0;
    for c in a.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        out.extend(std::iter::repeat_n('\\', if c == '"' { slashes * 2 + 1 } else { slashes }));
        out.push(c);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// Convert a normal Windows path (`C:\x`, `\\server\share\x`) into an extended-length path
/// (`\\?\C:\x`, `\\?\UNC\server\share\x`) so very deep trees work. NUL terminated.
pub fn long_path_w(path: &str) -> Vec<u16> {
    let mut s = String::with_capacity(path.len() + 8);
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") {
        s.push_str(path);
    } else if let Some(rest) = path.strip_prefix(r"\\") {
        s.push_str(r"\\?\UNC\");
        s.push_str(rest);
    } else {
        s.push_str(r"\\?\");
        s.push_str(path);
    }
    // A bare drive ("C:") must become "C:\" to mean the root directory.
    if s.len() == 6 && s.ends_with(':') {
        s.push('\\');
    }
    wide(&s)
}

/// Normalize a user supplied folder path: forward slashes to backslashes, strip trailing
/// separators (but keep `\\server\share` intact), collapse duplicate separators.
pub fn normalize_folder_path(p: &str) -> String {
    normalize_path_exact(p.trim().trim_matches('"'))
}

/// Like `normalize_folder_path`, but keeps leading/trailing spaces (they are part of a name
/// at the end of a path that came from the index or a URL, not typing slips).
pub fn normalize_path_exact(p: &str) -> String {
    let p = p.replace('/', "\\");
    let unc = p.starts_with(r"\\");
    let mut out = String::with_capacity(p.len());
    if unc {
        out.push_str(r"\\");
    }
    let body = if unc { &p[2..] } else { &p[..] };
    let mut first = true;
    for comp in body.split('\\').filter(|c| !c.is_empty()) {
        if !first {
            out.push('\\');
        }
        out.push_str(comp);
        first = false;
    }
    // Upper-case drive letter for consistency.
    if out.len() >= 2 && out.as_bytes()[1] == b':' {
        let mut c = out.into_bytes();
        c[0] = c[0].to_ascii_uppercase();
        out = String::from_utf8(c).unwrap_or_default();
    }
    out
}

pub const FILETIME_UNIX_DIFF: u64 = 116_444_736_000_000_000;

/// FILETIME (100ns since 1601) -> unix seconds clamped into u32 (0 = unknown / before 1970).
#[inline]
pub fn filetime_to_unix(ft: u64) -> u32 {
    if ft <= FILETIME_UNIX_DIFF {
        0
    } else {
        ((ft - FILETIME_UNIX_DIFF) / 10_000_000).min(u32::MAX as u64) as u32
    }
}

#[inline]
pub fn unix_to_filetime(t: u32) -> u64 {
    t as u64 * 10_000_000 + FILETIME_UNIX_DIFF
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn ft(v: u64) -> FILETIME {
    FILETIME { dwLowDateTime: v as u32, dwHighDateTime: (v >> 32) as u32 }
}

fn zero_st() -> SYSTEMTIME {
    SYSTEMTIME { wYear: 0, wMonth: 0, wDayOfWeek: 0, wDay: 0, wHour: 0, wMinute: 0, wSecond: 0, wMilliseconds: 0 }
}

/// unix seconds -> local SYSTEMTIME
pub fn unix_to_local(t: u32) -> Option<SYSTEMTIME> {
    unsafe {
        let f = ft(unix_to_filetime(t));
        let mut utc = zero_st();
        if FileTimeToSystemTime(&f, &mut utc) == 0 {
            return None;
        }
        let mut local = zero_st();
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
        Some(local)
    }
}

/// Local calendar date/time -> unix seconds (i64, may be negative or > u32).
pub fn local_to_unix(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> Option<i64> {
    unsafe {
        let mut local = zero_st();
        local.wYear = y;
        local.wMonth = mo;
        local.wDay = d;
        local.wHour = h;
        local.wMinute = mi;
        local.wSecond = s;
        let mut utc = zero_st();
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
            return None;
        }
        let mut f = ft(0);
        if SystemTimeToFileTime(&utc, &mut f) == 0 {
            return None;
        }
        let v = ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        Some((v as i64 - FILETIME_UNIX_DIFF as i64) / 10_000_000)
    }
}

/// "YYYY-MM-DD HH:MM" in local time; empty for unknown.
pub fn format_local_time(t: u32) -> String {
    if t == 0 {
        return String::new();
    }
    match unix_to_local(t) {
        Some(s) => format!("{:04}-{:02}-{:02} {:02}:{:02}", s.wYear, s.wMonth, s.wDay, s.wHour, s.wMinute),
        None => String::new(),
    }
}

/// A text file's bytes as text: UTF-8 (with or without a byte order mark), UTF-16 with a byte
/// order mark (Notepad's "Unicode"), or else the ANSI code page (older editors). Reading the
/// last two as UTF-8 once replaced every setting of a hand-edited settings file with the
/// defaults.
pub fn decode_text(b: &[u8]) -> String {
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

/// 1234567 -> "1,234,567"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Everything-style size column: "1,234 KB" (rounded up).
pub fn format_size_kb(size: u64) -> String {
    let kb = size.div_ceil(1024);
    format!("{} KB", thousands(kb))
}

/// Human readable: "1.5 MB".
pub fn format_bytes(size: u64) -> String {
    const U: [&str; 6] = ["bytes", "KB", "MB", "GB", "TB", "PB"];
    if size < 1024 {
        return format!("{size} bytes");
    }
    let mut v = size as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

// ---------------------------------------------------------------------------------------------
// Case folding. All case-insensitive comparisons, hashing and matching go through these so
// ordering stays consistent: ASCII uses to_ascii_lowercase, everything else char::to_lowercase.
// ---------------------------------------------------------------------------------------------

#[inline]
pub fn fold_str_into(s: &str, out: &mut String) {
    out.clear();
    if s.is_ascii() {
        out.push_str(s);
        out.make_ascii_lowercase();
    } else {
        for c in s.chars() {
            if c.is_ascii() {
                out.push(c.to_ascii_lowercase());
            } else {
                out.extend(c.to_lowercase());
            }
        }
    }
}

pub fn fold_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    fold_str_into(s, &mut o);
    o
}

/// Case-insensitive ordering of two UTF-8 names (folded code point order).
#[inline]
pub fn cmp_fold(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n {
        let (x, y) = (a[i], b[i]);
        if x == y {
            i += 1;
            continue;
        }
        if x < 0x80 && y < 0x80 {
            let (lx, ly) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
            if lx != ly {
                return lx.cmp(&ly);
            }
            i += 1;
            continue;
        }
        // Non-ASCII difference: continue with full char folding from the start of this char.
        let mut s = i;
        while s > 0 && (a[s] & 0xC0) == 0x80 {
            s -= 1;
        }
        return cmp_fold_chars(&a[s..], &b[s..]);
    }
    a.len().cmp(&b.len())
}

#[cold]
fn cmp_fold_chars(a: &[u8], b: &[u8]) -> Ordering {
    let sa = String::from_utf8_lossy(a);
    let sb = String::from_utf8_lossy(b);
    let fa = sa.chars().flat_map(|c| {
        let mut l = c.to_lowercase();
        let first = l.next();
        first.into_iter().chain(l)
    });
    let fb = sb.chars().flat_map(|c| {
        let mut l = c.to_lowercase();
        let first = l.next();
        first.into_iter().chain(l)
    });
    fa.cmp(fb)
}

/// 64-bit prefix of the folded name (big endian) - consistent with `cmp_fold` for sorting.
#[inline]
pub fn fold_prefix_key(name: &[u8]) -> u64 {
    let mut key = [0u8; 8];
    if name.iter().take(8).all(|&b| b < 0x80) {
        for (k, &b) in key.iter_mut().zip(name.iter()) {
            *k = b.to_ascii_lowercase();
        }
        // If the name is longer than 8 bytes and byte 8.. is non-ASCII that's fine: key only
        // covers the first 8 folded bytes, which are exactly these.
    } else {
        let s = String::from_utf8_lossy(name);
        let f = fold_str(&s);
        for (k, &b) in key.iter_mut().zip(f.as_bytes().iter()) {
            *k = b;
        }
    }
    u64::from_be_bytes(key)
}

/// Hash of (parent, folded name) for the child lookup table.
#[inline]
pub fn hash_child(parent: u32, name: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h: u64 = (parent as u64).wrapping_mul(K) ^ 0x51_7cc1_b727_220a;
    if name.is_ascii() {
        for &b in name {
            h = (h ^ b.to_ascii_lowercase() as u64).wrapping_mul(K).rotate_left(23);
        }
    } else {
        let s = String::from_utf8_lossy(name);
        for c in s.chars() {
            for l in c.to_lowercase() {
                h = (h ^ l as u64).wrapping_mul(K).rotate_left(23);
            }
        }
    }
    h ^ (h >> 29)
}

/// Case-insensitive equality consistent with `hash_child`.
#[inline]
pub fn eq_fold(a: &[u8], b: &[u8]) -> bool {
    if a.len() == b.len() && a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    cmp_fold(a, b) == Ordering::Equal
}

// ---------------------------------------------------------------------------------------------
// Process / system helpers
// ---------------------------------------------------------------------------------------------

pub struct OwnedHandle(pub HANDLE);
impl OwnedHandle {
    pub fn is_valid(&self) -> bool {
        !self.0.is_null() && self.0 != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
    }
}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

/// The System32 folder, from Windows itself (not from environment variables, which the user
/// can set for elevated programs they start too).
pub fn system_dir() -> std::path::PathBuf {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return std::path::PathBuf::from(r"C:\Windows\System32");
    }
    std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n]))
}

/// From now on, load DLLs named without a path only from System32: never from this program's
/// folder (Downloads, a temp folder…) or the current folder, where another program could have
/// put one. For processes with administrator rights that may run from such a folder.
pub fn system_dlls_only() {
    use windows_sys::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let tok = OwnedHandle(tok);
        let mut el = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(tok.0, TokenElevation, &mut el as *mut _ as *mut _, std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len);
        ok != 0 && el.TokenIsElevated != 0
    }
}

/// (working set, private bytes) of the current process.
pub fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut _, c.cb) != 0 {
            (c.WorkingSetSize as u64, c.PrivateUsage as u64)
        } else {
            (0, 0)
        }
    }
}

pub fn exe_path() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// Is this path a network path (UNC or a mapped network drive)?
pub fn is_network_path(p: &str) -> bool {
    if p.starts_with(r"\\") {
        return true;
    }
    let b = p.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        let root = wide(&format!("{}:\\", b[0] as char));
        let t = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) };
        return t == windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
    }
    false
}

/// Simple wildcard (`*`, `?`) match over bytes, case-insensitive for ASCII.
pub fn wild_match_ci(pat: &[u8], s: &[u8]) -> bool {
    let (mut p, mut i) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while i < s.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p].eq_ignore_ascii_case(&s[i])) {
            p += 1;
            i += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = p;
            mark = i;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fold_order() {
        assert_eq!(cmp_fold(b"abc", b"ABD"), Ordering::Less);
        assert_eq!(cmp_fold(b"ABC", b"abc"), Ordering::Equal);
        assert_eq!(cmp_fold(b"a", b"ab"), Ordering::Less);
        assert_eq!(cmp_fold("Éa".as_bytes(), "éb".as_bytes()), Ordering::Less);
        assert!(eq_fold("ÉCOLE".as_bytes(), "école".as_bytes()));
        assert_eq!(hash_child(1, b"ABC"), hash_child(1, b"abc"));
        assert_eq!(hash_child(1, "ÉCOLE".as_bytes()), hash_child(1, "école".as_bytes()));
    }
    #[test]
    fn prefix_consistent() {
        let names: Vec<&[u8]> = vec![b"Zeta", b"alpha", b"Alphabet", "été".as_bytes(), b"_x", b"1"];
        for a in &names {
            for b in &names {
                let ka = fold_prefix_key(a);
                let kb = fold_prefix_key(b);
                if ka != kb {
                    assert_eq!(ka.cmp(&kb), cmp_fold(a, b), "{:?} {:?}", a, b);
                }
            }
        }
    }
    #[test]
    fn paths() {
        assert_eq!(normalize_folder_path(r"\\srv\share\"), r"\\srv\share");
        assert_eq!(normalize_folder_path("d:/data//x/"), r"D:\data\x");
        assert_eq!(from_wide(&long_path_w(r"\\srv\s\a")), r"\\?\UNC\srv\s\a");
        assert_eq!(from_wide(&long_path_w("C:")), r"\\?\C:\");
        assert!(wild_match_ci(b"*.TXT", b"a.txt"));
        assert!(!wild_match_ci(b"*.txt", b"a.txt2"));
        assert!(wild_match_ci(b"a?c*", b"abcdef"));
    }
    #[test]
    fn quoted_args_parse_back() {
        use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
        let args = [r"C:\Data\", r"D:\BE Data\", r"\\srv\share\", "", r#"say "hi""#, r#"a\"b"#, r#"x\\"y\"#, r"--no-elevate", "ü é"];
        let line = std::iter::once("prog.exe".to_string()).chain(args.iter().map(|a| quote_arg(a))).collect::<Vec<_>>().join(" ");
        let w = wide(&line);
        let mut n = 0;
        let back: Vec<String> = unsafe {
            let p = CommandLineToArgvW(w.as_ptr(), &mut n);
            assert!(!p.is_null());
            let v = (1..n as usize)
                .map(|i| {
                    let s = *p.add(i);
                    let len = (0..).take_while(|&k| *s.add(k) != 0).count();
                    String::from_utf16_lossy(std::slice::from_raw_parts(s, len))
                })
                .collect();
            windows_sys::Win32::Foundation::LocalFree(p as *mut _);
            v
        };
        assert_eq!(back, args);
    }
}

/// DPI functions that are newer than the oldest supported Windows (Windows 10 1507 / Server
/// 2016), looked up at run time: calling them directly would stop the program from starting
/// there at all ("entry point not found").
pub mod dpi {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};

    unsafe fn proc_addr(dll: &str, name: &[u8]) -> Option<unsafe extern "system" fn() -> isize> {
        let w = super::wide(dll);
        let mut m = GetModuleHandleW(w.as_ptr());
        if m.is_null() {
            m = LoadLibraryW(w.as_ptr());
        }
        if m.is_null() {
            return None;
        }
        GetProcAddress(m, name.as_ptr())
    }

    /// Per-monitor DPI awareness (v2 where available, Windows 10 1703+).
    ///
    /// # Safety
    /// Call once, at startup, before any window is created.
    pub unsafe fn set_process_aware() {
        type SetCtx = unsafe extern "system" fn(isize) -> i32;
        type SetAwareness = unsafe extern "system" fn(i32) -> i32;
        if let Some(f) = proc_addr("user32.dll", b"SetProcessDpiAwarenessContext\0") {
            let f: SetCtx = std::mem::transmute(f);
            if f(-4) != 0 {
                return; // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            }
        }
        if let Some(f) = proc_addr("shcore.dll", b"SetProcessDpiAwareness\0") {
            let f: SetAwareness = std::mem::transmute(f);
            if f(2) >= 0 {
                return; // PROCESS_PER_MONITOR_DPI_AWARE
            }
        }
        windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
    }

    /// The DPI a window is shown at.
    ///
    /// # Safety
    /// `hwnd` must be a valid window handle.
    pub unsafe fn for_window(hwnd: HWND) -> u32 {
        type GetDpi = unsafe extern "system" fn(HWND) -> u32;
        if let Some(f) = proc_addr("user32.dll", b"GetDpiForWindow\0") {
            let f: GetDpi = std::mem::transmute(f);
            return f(hwnd);
        }
        use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSY};
        let dc = GetDC(hwnd);
        let d = GetDeviceCaps(dc, LOGPIXELSY as i32);
        ReleaseDC(hwnd, dc);
        d.max(96) as u32
    }

    /// The system's non-client metrics (fonts) scaled for `dpi`.
    ///
    /// # Safety
    /// `ncm.cbSize` must be set to the structure's size.
    pub unsafe fn nonclient_metrics(ncm: &mut NONCLIENTMETRICSW, dpi: u32) {
        type SpiForDpi = unsafe extern "system" fn(u32, u32, *mut core::ffi::c_void, u32, u32) -> i32;
        if let Some(f) = proc_addr("user32.dll", b"SystemParametersInfoForDpi\0") {
            let f: SpiForDpi = std::mem::transmute(f);
            if f(SPI_GETNONCLIENTMETRICS, ncm.cbSize, ncm as *mut _ as *mut _, 0, dpi) != 0 {
                return;
            }
        }
        windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW(SPI_GETNONCLIENTMETRICS, ncm.cbSize, ncm as *mut _ as *mut _, 0);
    }
}
