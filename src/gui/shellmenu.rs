//! Explorer integration for result rows, like Everything: the real Windows context menu
//! (Open with, Send to, 7-Zip, Git…, with our own commands added) and dragging files out to
//! Explorer or any other program.
//!
//! windows-sys has no COM interface wrappers, so the handful of vtables needed are declared
//! here by hand (their layouts are fixed by the Windows ABI).

use crate::util::wide;
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    ILFindLastID, SHBindToParent, SHGetDesktopFolder, SHParseDisplayName, CMF_CANRENAME, CMF_EXPLORE, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE, CMIC_MASK_SHIFT_DOWN,
    CMINVOKECOMMANDINFOEX, GCS_VERBW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_ISHELLFOLDER: GUID = GUID::from_u128(0x000214e6_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU: GUID = GUID::from_u128(0x000214e4_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU2: GUID = GUID::from_u128(0x000214f4_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU3: GUID = GUID::from_u128(0xbcfce0a0_ec17_11d0_8d10_00a0c90f2719);
const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);

const S_OK: HRESULT = 0;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const DRAGDROP_S_DROP: HRESULT = 0x0004_0100;
const DRAGDROP_S_CANCEL: HRESULT = 0x0004_0101;
const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = 0x0004_0102;
const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
const MK_LBUTTON: u32 = 1;
const MK_RBUTTON: u32 = 2;

/// Command ids handed to the shell menu (ours stay below this range).
const SHELL_FIRST: u32 = 0x7000;
const SHELL_LAST: u32 = 0x7FFF;

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IShellFolderVtbl {
    base: IUnknownVtbl,
    parse_display_name: usize,
    enum_objects: usize,
    bind_to_object: usize,
    bind_to_storage: usize,
    compare_ids: usize,
    create_view_object: usize,
    get_attributes_of: usize,
    get_ui_object_of: unsafe extern "system" fn(*mut c_void, HWND, u32, *const *const ITEMIDLIST, *const GUID, *mut u32, *mut *mut c_void) -> HRESULT,
    get_display_name_of: usize,
    set_name_of: usize,
}

#[repr(C)]
struct IContextMenuVtbl {
    base: IUnknownVtbl,
    query_context_menu: unsafe extern "system" fn(*mut c_void, HMENU, u32, u32, u32, u32) -> HRESULT,
    invoke_command: unsafe extern "system" fn(*mut c_void, *const CMINVOKECOMMANDINFOEX) -> HRESULT,
    get_command_string: unsafe extern "system" fn(*mut c_void, usize, u32, *mut u32, *mut u8, u32) -> HRESULT,
}

#[repr(C)]
struct IContextMenu2Vtbl {
    cm: IContextMenuVtbl,
    handle_menu_msg: unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM) -> HRESULT,
}

#[repr(C)]
struct IContextMenu3Vtbl {
    cm2: IContextMenu2Vtbl,
    handle_menu_msg2: unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM, *mut LRESULT) -> HRESULT,
}

/// An owned COM interface pointer (released on drop).
struct Com(*mut c_void);

impl Com {
    unsafe fn vtbl<T>(&self) -> &T {
        &**(self.0 as *const *const T)
    }
    unsafe fn query(&self, iid: &GUID) -> Option<Com> {
        let mut p = std::ptr::null_mut();
        let hr = (self.vtbl::<IUnknownVtbl>().query_interface)(self.0, iid, &mut p);
        (hr >= 0 && !p.is_null()).then_some(Com(p))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { (self.vtbl::<IUnknownVtbl>().release)(self.0) };
        }
    }
}

struct Pidls(Vec<*mut ITEMIDLIST>);
impl Drop for Pidls {
    fn drop(&mut self) {
        for &p in &self.0 {
            unsafe { CoTaskMemFree(p as *const c_void) };
        }
    }
}

fn shell_path(p: &str) -> String {
    if p.len() == 2 && p.ends_with(':') {
        format!("{p}\\")
    } else {
        p.to_string()
    }
}

/// Get a UI object (IContextMenu, IDataObject) for a set of paths. Items in one folder go
/// through that folder (the most compatible way); items from several folders through the
/// desktop folder with absolute item ids, as Explorer's own search results do.
unsafe fn ui_object(hwnd: HWND, paths: &[String], iid: &GUID) -> Option<Com> {
    let mut pidls = Pidls(Vec::with_capacity(paths.len()));
    for p in paths {
        let w = wide(&shell_path(p));
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(w.as_ptr(), std::ptr::null_mut(), &mut pidl, 0, std::ptr::null_mut()) >= 0 && !pidl.is_null() {
            pidls.0.push(pidl);
        }
    }
    if pidls.0.is_empty() {
        return None;
    }
    let parent = |p: &str| p.rsplit_once('\\').map(|x| x.0.to_lowercase());
    let same_folder = paths.len() == pidls.0.len() && paths.iter().all(|p| parent(p) == parent(&paths[0])) && parent(&paths[0]).is_some();
    let mut out = std::ptr::null_mut();
    if same_folder {
        let mut folder = std::ptr::null_mut();
        let mut last = std::ptr::null_mut();
        if SHBindToParent(pidls.0[0], &IID_ISHELLFOLDER, &mut folder, &mut last) < 0 || folder.is_null() {
            return None;
        }
        let folder = Com(folder);
        let children: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|&p| ILFindLastID(p) as *const ITEMIDLIST).collect();
        let hr = (folder.vtbl::<IShellFolderVtbl>().get_ui_object_of)(folder.0, hwnd, children.len() as u32, children.as_ptr(), iid, std::ptr::null_mut(), &mut out);
        if hr < 0 {
            return None;
        }
    } else {
        let mut desk = std::ptr::null_mut();
        if SHGetDesktopFolder(&mut desk) < 0 || desk.is_null() {
            return None;
        }
        let desk = Com(desk);
        let abs: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|&p| p as *const ITEMIDLIST).collect();
        let hr = (desk.vtbl::<IShellFolderVtbl>().get_ui_object_of)(desk.0, hwnd, abs.len() as u32, abs.as_ptr(), iid, std::ptr::null_mut(), &mut out);
        if hr < 0 {
            return None;
        }
    }
    (!out.is_null()).then_some(Com(out))
}

thread_local! {
    /// The shell menu being shown: its IContextMenu2/3 get owner-drawn submenu messages.
    static ACTIVE: Cell<(*mut c_void, *mut c_void)> = const { Cell::new((std::ptr::null_mut(), std::ptr::null_mut())) };
}

/// Forward menu messages to the active shell menu ("Send to", "Open with" are built lazily).
/// Returns Some(result) when handled.
///
/// # Safety
/// Call from the GUI thread's window procedure with the message's own parameters.
pub unsafe fn handle_menu_msg(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        return None;
    }
    let (cm2, cm3) = ACTIVE.with(|a| a.get());
    if !cm3.is_null() {
        let v = &**(cm3 as *const *const IContextMenu3Vtbl);
        let mut r: LRESULT = 0;
        if (v.handle_menu_msg2)(cm3, msg, wp, lp, &mut r) >= 0 {
            return Some(r);
        }
    } else if !cm2.is_null() {
        let v = &**(cm2 as *const *const IContextMenu2Vtbl);
        if (v.handle_menu_msg)(cm2, msg, wp, lp) >= 0 {
            return Some(if msg == WM_INITMENUPOPUP { 0 } else { 1 });
        }
    }
    None
}

/// What the user picked in [`show`].
pub enum Pick {
    Nothing,
    /// One of our own items.
    Own(u16),
    /// The shell's "Rename" (handled by the caller: in-place editing in the list).
    Rename,
    /// The shell's "Open" while running as administrator (the caller opens the files the way
    /// a double-click does, without passing administrator rights on).
    Open,
    /// A shell command ran.
    Shell,
}

/// Show the Explorer context menu for `paths` at screen position (x, y), with `own` items
/// (id 0 = separator) appended. Shell commands are executed here.
///
/// # Safety
/// Call from the GUI thread (STA, OLE initialized) with a valid owner window.
pub unsafe fn show(hwnd: HWND, paths: &[String], x: i32, y: i32, own: &[(u16, &str)]) -> Pick {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return Pick::Nothing;
    }
    let cm = ui_object(hwnd, paths, &IID_ICONTEXTMENU);
    let mut shell_items = false;
    if let Some(cm) = &cm {
        let mut flags = CMF_NORMAL | CMF_EXPLORE | CMF_CANRENAME;
        if GetKeyState(VK_SHIFT as i32) < 0 {
            flags |= CMF_EXTENDEDVERBS;
        }
        let hr = (cm.vtbl::<IContextMenuVtbl>().query_context_menu)(cm.0, menu, 0, SHELL_FIRST, SHELL_LAST, flags);
        shell_items = hr >= 0 && GetMenuItemCount(menu) > 0;
    }
    if !own.is_empty() {
        if shell_items {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
        for &(id, text) in own {
            if id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                AppendMenuW(menu, MF_STRING, id as usize, wide(text).as_ptr());
            }
        }
        if !shell_items {
            SetMenuDefaultItem(menu, own[0].0 as u32, 0);
        }
    }
    let cm2 = cm.as_ref().and_then(|c| c.query(&IID_ICONTEXTMENU2));
    let cm3 = cm.as_ref().and_then(|c| c.query(&IID_ICONTEXTMENU3));
    ACTIVE.with(|a| a.set((cm2.as_ref().map_or(std::ptr::null_mut(), |c| c.0), cm3.as_ref().map_or(std::ptr::null_mut(), |c| c.0))));
    let cmd = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, hwnd, std::ptr::null()) as u32;
    ACTIVE.with(|a| a.set((std::ptr::null_mut(), std::ptr::null_mut())));
    let pick = if cmd == 0 {
        Pick::Nothing
    } else if (SHELL_FIRST..=SHELL_LAST).contains(&cmd) {
        match &cm {
            Some(cm) => invoke(hwnd, cm, cmd - SHELL_FIRST, x, y),
            None => Pick::Nothing,
        }
    } else {
        Pick::Own(cmd as u16)
    };
    drop(cm3);
    drop(cm2);
    drop(cm);
    DestroyMenu(menu);
    pick
}

unsafe fn invoke(hwnd: HWND, cm: &Com, offset: u32, x: i32, y: i32) -> Pick {
    let v = cm.vtbl::<IContextMenuVtbl>();
    // "rename" only works inside an Explorer view: do it in our list instead. (A generous
    // buffer: some handlers ignore the size they are given.)
    let mut verb = [0u16; 512];
    if (v.get_command_string)(cm.0, offset as usize, GCS_VERBW, std::ptr::null_mut(), verb.as_mut_ptr() as *mut u8, 260) >= 0 {
        let s = crate::util::from_wide(&verb);
        if s.eq_ignore_ascii_case("rename") {
            return Pick::Rename;
        }
        if s.eq_ignore_ascii_case("open") && crate::util::is_elevated() {
            return Pick::Open;
        }
    }
    let mut ci: CMINVOKECOMMANDINFOEX = std::mem::zeroed();
    ci.cbSize = std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32;
    ci.fMask = CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE;
    if GetKeyState(VK_CONTROL as i32) < 0 {
        ci.fMask |= CMIC_MASK_CONTROL_DOWN;
    }
    if GetKeyState(VK_SHIFT as i32) < 0 {
        ci.fMask |= CMIC_MASK_SHIFT_DOWN;
    }
    ci.hwnd = hwnd;
    ci.lpVerb = offset as usize as *const u8;
    ci.lpVerbW = offset as usize as *const u16;
    ci.nShow = SW_SHOWNORMAL;
    ci.ptInvoke = POINT { x, y };
    (v.invoke_command)(cm.0, &ci);
    Pick::Shell
}

/// Diagnostic (`any shell-menu <path>…`): build the Explorer menu and the drag data object for
/// `paths` without showing anything, and return the menu item texts.
pub fn probe(paths: &[String]) -> Result<Vec<String>, String> {
    unsafe {
        windows_sys::Win32::System::Ole::OleInitialize(std::ptr::null());
        let hwnd = GetDesktopWindow();
        let cm = ui_object(hwnd, paths, &IID_ICONTEXTMENU).ok_or("no context menu for these paths")?;
        let menu = CreatePopupMenu();
        let hr = (cm.vtbl::<IContextMenuVtbl>().query_context_menu)(cm.0, menu, 0, SHELL_FIRST, SHELL_LAST, CMF_NORMAL | CMF_EXPLORE | CMF_CANRENAME);
        if hr < 0 {
            DestroyMenu(menu);
            return Err(format!("QueryContextMenu failed: {hr:#x}"));
        }
        let mut items = Vec::new();
        for i in 0..GetMenuItemCount(menu).max(0) {
            let mut buf = [0u16; 256];
            let n = GetMenuStringW(menu, i as u32, buf.as_mut_ptr(), buf.len() as i32, MF_BYPOSITION);
            let id = GetMenuItemID(menu, i);
            let mut text = String::from_utf16_lossy(&buf[..n.max(0) as usize]).replace('&', "");
            if text.is_empty() {
                text = "----".into();
            }
            // Ask the handler for the canonical verb too (open, properties, delete…).
            if id != u32::MAX && (SHELL_FIRST..=SHELL_LAST).contains(&id) {
                let mut verb = [0u16; 512];
                if (cm.vtbl::<IContextMenuVtbl>().get_command_string)(cm.0, (id - SHELL_FIRST) as usize, GCS_VERBW, std::ptr::null_mut(), verb.as_mut_ptr() as *mut u8, 260) >= 0 {
                    let v = crate::util::from_wide(&verb);
                    if !v.is_empty() {
                        text.push_str(&format!("   [{v}]"));
                    }
                }
            } else if id == u32::MAX {
                text.push_str("   (submenu)");
            }
            items.push(text);
        }
        DestroyMenu(menu);
        let has_cm3 = cm.query(&IID_ICONTEXTMENU3).is_some();
        drop(cm);
        let data = ui_object(hwnd, paths, &IID_IDATAOBJECT).is_some();
        items.push(format!("(IContextMenu3: {has_cm3}, drag data object: {data})"));
        Ok(items)
    }
}

// ------------------------------------------------------------------ drag & drop

#[repr(C)]
struct IDropSourceVtbl {
    base: IUnknownVtbl,
    query_continue_drag: unsafe extern "system" fn(*mut c_void, BOOL, u32) -> HRESULT,
    give_feedback: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
}

#[repr(C)]
struct DropSource {
    vtbl: *const IDropSourceVtbl,
    refs: AtomicU32,
    /// MK_LBUTTON or MK_RBUTTON: releasing it drops.
    button: u32,
}

static DROP_SOURCE_VTBL: IDropSourceVtbl = IDropSourceVtbl {
    base: IUnknownVtbl { query_interface: ds_query_interface, add_ref: ds_add_ref, release: ds_release },
    query_continue_drag: ds_query_continue_drag,
    give_feedback: ds_give_feedback,
};

unsafe extern "system" fn ds_query_interface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    let g = &*iid;
    let eq = |a: &GUID, b: &GUID| a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4;
    if eq(g, &IID_IUNKNOWN) || eq(g, &IID_IDROPSOURCE) {
        ds_add_ref(this);
        *out = this;
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn ds_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut DropSource)).refs.fetch_add(1, Ordering::SeqCst) + 1
}

unsafe extern "system" fn ds_release(this: *mut c_void) -> u32 {
    let n = (*(this as *mut DropSource)).refs.fetch_sub(1, Ordering::SeqCst) - 1;
    if n == 0 {
        drop(Box::from_raw(this as *mut DropSource));
    }
    n
}

unsafe extern "system" fn ds_query_continue_drag(this: *mut c_void, escape: BOOL, keys: u32) -> HRESULT {
    let button = (*(this as *mut DropSource)).button;
    if escape != 0 {
        DRAGDROP_S_CANCEL
    } else if keys & button == 0 {
        DRAGDROP_S_DROP
    } else {
        S_OK
    }
}

unsafe extern "system" fn ds_give_feedback(_this: *mut c_void, _effect: u32) -> HRESULT {
    DRAGDROP_S_USEDEFAULTCURSORS
}

/// Drag `paths` out of the window (copy/move/link, as the drop target decides). Blocks until
/// the drop finishes. `right` = started with the right mouse button.
///
/// # Safety
/// Call from the GUI thread after OleInitialize, while a mouse button is down.
pub unsafe fn drag(hwnd: HWND, paths: &[String], right: bool) {
    use windows_sys::Win32::System::Ole::{DoDragDrop, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    let Some(data) = ui_object(hwnd, paths, &IID_IDATAOBJECT) else { return };
    let src = Box::into_raw(Box::new(DropSource { vtbl: &DROP_SOURCE_VTBL, refs: AtomicU32::new(1), button: if right { MK_RBUTTON } else { MK_LBUTTON } }));
    let mut effect = 0u32;
    DoDragDrop(data.0, src as *mut c_void, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
    ds_release(src as *mut c_void);
    drop(data);
}
