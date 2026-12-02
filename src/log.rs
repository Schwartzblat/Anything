//! Tiny file logger (no external deps). Rotates at 2 MB.

use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

struct Logger {
    file: Option<File>,
    path: PathBuf,
    written: u64,
    echo: bool,
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

pub fn init(path: PathBuf, echo_stderr: bool) {
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    let written = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
    *LOGGER.lock() = Some(Logger { file, path, written, echo: echo_stderr });
}

pub fn write(level: &str, msg: std::fmt::Arguments) {
    let line = format!("{} [{}] {}\r\n", timestamp(), level, msg);
    let mut g = LOGGER.lock();
    if let Some(l) = g.as_mut() {
        if l.echo {
            eprint!("{line}");
        }
        if l.written > 2 * 1024 * 1024 {
            let old = l.path.with_extension("log.old");
            l.file = None;
            let _ = std::fs::rename(&l.path, &old);
            l.file = OpenOptions::new().create(true).append(true).open(&l.path).ok();
            l.written = 0;
        }
        if let Some(f) = l.file.as_mut() {
            let _ = f.write_all(line.as_bytes());
            l.written += line.len() as u64;
        }
    } else if cfg!(debug_assertions) {
        eprint!("{line}");
    }
}

fn timestamp() -> String {
    let t = crate::util::now_unix() as u32;
    match crate::util::unix_to_local(t) {
        Some(s) => format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", s.wYear, s.wMonth, s.wDay, s.wHour, s.wMinute, s.wSecond),
        None => t.to_string(),
    }
}

#[macro_export]
macro_rules! log_info { ($($a:tt)*) => { $crate::log::write("INFO", format_args!($($a)*)) } }
#[macro_export]
macro_rules! log_warn { ($($a:tt)*) => { $crate::log::write("WARN", format_args!($($a)*)) } }
#[macro_export]
macro_rules! log_error { ($($a:tt)*) => { $crate::log::write("ERROR", format_args!($($a)*)) } }
