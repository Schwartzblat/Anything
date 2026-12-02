//! Anything — GUI entry point.
#![windows_subsystem = "windows"]

use anything::config::{default_data_dir, Config};
use anything::util::{is_elevated, wide};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL};

fn message(text: &str, flags: u32) -> i32 {
    let (t, c) = (wide(text), wide("Anything"));
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) }
}

/// `--uninstall [--quiet]`: remove the program installed by Setup.
fn uninstall(quiet: bool) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_YESNO};
    if !is_elevated() {
        // Ask for administrator rights and let the elevated copy do it (no time limit: it asks
        // its questions itself).
        let args = if quiet { "--uninstall --quiet" } else { "--uninstall" };
        return match anything::gui::shell::run_elevated_wait_for(std::ptr::null_mut(), args, None) {
            Ok(code) => code as i32,
            Err(e) => {
                if !quiet {
                    message(&e, MB_ICONERROR);
                }
                1
            }
        };
    }
    if !quiet && message("Remove Anything from this computer?", MB_YESNO | MB_ICONQUESTION) != IDYES {
        return 1;
    }
    let remove_data = !quiet
        && message(
            "Also delete your Anything settings, bookmarks and indexes?

Choose No to keep them for a later installation.",
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES;
    match anything::install::uninstall(!quiet, remove_data) {
        Ok(()) => {
            if !quiet {
                message("Anything has been removed.", MB_ICONINFORMATION);
            }
            0
        }
        Err(e) => {
            if !quiet {
                message(
                    &format!(
                        "Removing Anything failed:

{e}"
                    ),
                    MB_ICONERROR,
                );
            }
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |f: &str| args.iter().any(|a| a.eq_ignore_ascii_case(f));
    // The roles below run with administrator rights (or as SYSTEM), possibly from a copy outside
    // Program Files: DLLs only from System32. (Not for the window: shell extensions in its
    // context menus may expect the usual search order.)
    if ["--service", "--service-console", "--uninstall-cleanup", "--uninstall", "--install-service", "--uninstall-service"].iter().any(|f| has(f)) {
        anything::util::system_dlls_only();
    }
    // Service roles (started by the service control manager / the installer, elevated).
    if has("--service") {
        std::process::exit(anything::service::run_dispatcher());
    }
    if has("--service-console") {
        let pipe = args.iter().position(|a| a == "--service-console").and_then(|i| args.get(i + 1)).cloned();
        std::process::exit(anything::service::run_console(pipe.as_deref().unwrap_or(anything::service::PIPE_NAME)));
    }
    // Removing the program ("Installed apps" runs this).
    if has("--uninstall-cleanup") {
        let i = args.iter().position(|a| a == "--uninstall-cleanup").unwrap_or(0);
        if let (Some(dir), Some(pid)) = (args.get(i + 1), args.get(i + 2).and_then(|p| p.parse().ok())) {
            anything::install::cleanup(std::path::Path::new(dir), pid);
        }
        std::process::exit(0);
    }
    if has("--uninstall") {
        std::process::exit(uninstall(has("--quiet")));
    }
    if has("--install-service") || has("--uninstall-service") {
        let install = has("--install-service");
        let r = if install { anything::service::install() } else { anything::service::uninstall() };
        if let Err(e) = r {
            if !has("--quiet") {
                let what = if install { "Installing" } else { "Removing" };
                let text = wide(&format!("{what} the Anything service failed:\n\n{e}"));
                let title = wide("Anything");
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR) };
            }
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    let data_dir = args.iter().position(|a| a == "--data-dir").and_then(|i| args.get(i + 1)).map(PathBuf::from).unwrap_or_else(default_data_dir);
    let _ = std::fs::create_dir_all(&data_dir);

    // Elevate first (before taking the single-instance lock) so the elevated copy can start.
    // Not needed when the Anything service reads the NTFS volumes for us.
    let cfg = Config::load(&data_dir);
    if cfg.elevate_on_start && cfg.index_ntfs && !is_elevated() && !has("--no-elevate") && !anything::service::usable() {
        let exe = wide(&anything::util::exe_path().display().to_string());
        let mut params: Vec<String> = args[1..].iter().map(|a| anything::util::quote_arg(a)).collect();
        params.push("--no-elevate".into());
        params.push("--wait-instance".into());
        let p = wide(&params.join(" "));
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), wide("runas").as_ptr(), exe.as_ptr(), p.as_ptr(), std::ptr::null(), SW_SHOWNORMAL) };
        if r as usize > 32 {
            return;
        }
        // UAC declined: continue without elevation (folder-walk indexing).
    }

    // Single instance per data folder: activate the running copy instead.
    let wait = has("--wait-instance");
    let profile = anything::gui::profile_id(&data_dir);
    let mutex_name = wide(&format!("Local\\Anything.Instance.{profile:x}"));
    let start = std::time::Instant::now();
    let _mutex = loop {
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if !exists {
            break anything::util::OwnedHandle(h);
        }
        drop(anything::util::OwnedHandle(h));
        if wait && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        let w = anything::gui::find_existing_window(profile);
        if !w.is_null() {
            unsafe { PostMessageW(w, anything::gui::WM_APP_SHOW, 0, 0) };
        }
        return;
    };

    unsafe {
        anything::util::dpi::set_process_aware();
        windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32);
    }
    // With file icons in the result list (off by default): the shell's first icon query
    // overlaps with loading the index (it would cost the window's thread 8-15 ms later).
    if anything::config::Config::load(&data_dir).show_icons {
        drop(anything::gui::shell::warm_up_icons());
    }
    let app = anything::app::App::start(data_dir, true);
    let code = anything::gui::run(app.clone(), has("-startup"));
    app.shutdown();
    std::process::exit(code);
}
