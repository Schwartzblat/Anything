//! Anything-Setup.exe: installs or updates Anything. The program files are
//! inside this executable (embedded at build time from the folder in ANY_PAYLOAD_DIR, see
//! scripts\release.ps1), so what gets installed is exactly what this signed file carries.
//!
//!   Anything-Setup.exe                 asks, then installs or updates
//!   Anything-Setup.exe /S              silent, default options (or the current ones)
//!   Anything-Setup.exe --update        silent update keeping the current options
//!   options for /S: --no-service --no-autostart --no-start-menu --desktop --no-launch
//!   --expect-version V   refuse unless this setup is version V (the update check passes it)
//!   --allow-downgrade    /S and --update refuse to replace a newer installed version without it
#![windows_subsystem = "windows"]

use anything::gui::dialogs::{self, is_checked, set_check, Dlg, Tpl};
use anything::install::{self, Options, Payload, APP_NAME};
use anything::update::is_newer;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION};

static APP: &[u8] = include_bytes!(concat!(env!("ANY_PAYLOAD_DIR"), "\\Anything.exe"));
static CLI: &[u8] = include_bytes!(concat!(env!("ANY_PAYLOAD_DIR"), "\\any.exe"));
static README: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "\\README.md"));
static LICENSE: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "\\LICENSE"));
static NOTICES: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "\\THIRD-PARTY-NOTICES.txt"));
const VERSION: &str = env!("CARGO_PKG_VERSION");

const C_START_MENU: u16 = 101;
const C_DESKTOP: u16 = 102;
const C_AUTOSTART: u16 = 103;
const C_SERVICE: u16 = 104;
const C_LAUNCH: u16 = 105;

struct SetupDlg {
    opts: Options,
}

impl SetupDlg {
    fn template(update_from: Option<&str>) -> Tpl {
        let title = match update_from {
            Some(_) => format!("Update {APP_NAME}"),
            None => format!("Install {APP_NAME}"),
        };
        let mut t = Tpl::new(&title, 300, 182);
        let head = match update_from {
            Some(v) if v == VERSION => format!("{APP_NAME} {VERSION} is already installed. Setup will reinstall it."),
            Some(v) if is_newer(v, VERSION) => format!("Setup will replace version {v} with the older version {VERSION}."),
            Some(v) => format!("Setup will update {APP_NAME} from version {v} to {VERSION}."),
            None => format!("Setup will install {APP_NAME} {VERSION} for all users of this computer."),
        };
        t.label(&head, (10, 8, 280, 10));
        let dir = anything::service::install_dir();
        t.label(&format!("Folder: {}", dir.display()), (10, 22, 280, 10));
        t.check("Add to the &Start menu", C_START_MENU, (14, 42, 270, 12));
        t.check("Add a &desktop shortcut", C_DESKTOP, (14, 57, 270, 12));
        t.check("Start Anything when I &sign in", C_AUTOSTART, (14, 72, 270, 12));
        t.check("Install the background &service (NTFS drives indexed instantly", C_SERVICE, (14, 87, 280, 12));
        t.label("without administrator prompts; recommended)", (26, 99, 260, 10));
        t.check("Start Anything when setup &finishes", C_LAUNCH, (14, 116, 270, 12));
        t.label("Your settings and indexes are kept.", (10, 138, 280, 10));
        let ok = if update_from.is_some() { "&Update" } else { "&Install" };
        t.button(ok, dialogs::IDOK_, (178, 160, 54, 14), true);
        t.button("Cancel", dialogs::IDCANCEL_, (238, 160, 54, 14), false);
        t
    }
}

impl Dlg for SetupDlg {
    fn init(&mut self, h: HWND) {
        set_check(h, C_START_MENU, self.opts.start_menu);
        set_check(h, C_DESKTOP, self.opts.desktop);
        set_check(h, C_AUTOSTART, self.opts.autostart);
        set_check(h, C_SERVICE, self.opts.service);
        set_check(h, C_LAUNCH, self.opts.launch);
    }
    fn command(&mut self, h: HWND, id: u16, _code: u16) -> Option<isize> {
        match id {
            dialogs::IDOK_ => {
                self.opts = Options {
                    start_menu: is_checked(h, C_START_MENU),
                    desktop: is_checked(h, C_DESKTOP),
                    autostart: is_checked(h, C_AUTOSTART),
                    service: is_checked(h, C_SERVICE),
                    launch: is_checked(h, C_LAUNCH),
                };
                Some(1)
            }
            dialogs::IDCANCEL_ => Some(0),
            _ => None,
        }
    }
}

fn main() {
    // Setup is often started from Downloads or the temp folder, where other programs can put
    // files: never load a DLL from there (with administrator rights). Static imports are
    // covered by /DEPENDENTLOADFLAG (build.rs).
    anything::util::system_dlls_only();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a.eq_ignore_ascii_case(f));
    let silent = has("/S") || has("--silent") || has("--update");
    let fail = |e: &str| -> ! {
        // Shown for updates too: a failed update must not go unnoticed.
        if !has("/S") && !has("--silent") {
            dialogs::message(std::ptr::null_mut(), &format!("Setup failed:\n\n{e}"), APP_NAME, MB_ICONERROR);
        }
        std::process::exit(1)
    };
    // The update check passes the version it was promised: a description pointing to some
    // other (older) signed setup must not install it.
    if let Some(v) = args.iter().position(|a| a.eq_ignore_ascii_case("--expect-version")).and_then(|i| args.get(i + 1)) {
        if v.trim_start_matches(['v', 'V']) != VERSION {
            fail(&format!("This is setup for version {VERSION}, but version {v} was announced. Nothing was changed."));
        }
    }
    let current = install::installed().map(|i| i.version);
    if let Some(cur) = current.as_deref() {
        if silent && is_newer(cur, VERSION) && !has("--allow-downgrade") {
            fail(&format!("{APP_NAME} {cur} is installed, which is newer than this setup ({VERSION}). Nothing was changed (--allow-downgrade installs the older version anyway)."));
        }
    }
    if !anything::util::is_elevated() {
        // Ask for administrator rights once and let the elevated copy do the work (however long
        // its dialog stays open: a time limit would report a failure while it still runs).
        let params = args.iter().map(|a| anything::util::quote_arg(a)).collect::<Vec<_>>().join(" ");
        let code = match anything::gui::shell::run_elevated_wait_for(std::ptr::null_mut(), &params, None) {
            Ok(c) => c as i32,
            Err(e) => {
                if !silent {
                    dialogs::message(std::ptr::null_mut(), &e, APP_NAME, MB_ICONERROR);
                }
                1
            }
        };
        std::process::exit(code);
    }
    unsafe {
        windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32);
        anything::util::dpi::set_process_aware();
    }
    let mut opts = Options::detect();
    if silent && !has("--update") {
        opts.service &= !has("--no-service");
        opts.autostart &= !has("--no-autostart");
        opts.start_menu &= !has("--no-start-menu");
        opts.desktop |= has("--desktop");
        opts.launch &= !has("--no-launch");
    }
    if !silent {
        let mut d = SetupDlg { opts: opts.clone() };
        if dialogs::run(std::ptr::null_mut(), &SetupDlg::template(current.as_deref()), &mut d) != 1 {
            std::process::exit(1);
        }
        opts = d.opts;
    }
    let files: [(&str, &[u8]); 5] = [(install::EXE_NAME, APP), (install::CLI_NAME, CLI), ("README.md", README), ("LICENSE.txt", LICENSE), ("THIRD-PARTY-NOTICES.txt", NOTICES)];
    let payload = Payload { files: &files, version: VERSION };
    match install::install(&payload, &opts, !silent) {
        Ok(()) => {
            if !silent && !opts.launch {
                let what = if current.is_some() { "updated" } else { "installed" };
                dialogs::message(std::ptr::null_mut(), &format!("{APP_NAME} {VERSION} has been {what}."), APP_NAME, MB_ICONINFORMATION);
            }
            std::process::exit(0);
        }
        Err(e) => fail(&e),
    }
}
