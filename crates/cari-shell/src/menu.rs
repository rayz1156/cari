//! Explorer's context menu for files.

use std::cell::RefCell;
use std::io;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows::Win32::UI::Shell::{
    CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE,
    CMIC_MASK_SHIFT_DOWN, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, DefSubclassProc,
    IContextMenu, IContextMenu2, IContextMenu3, RemoveWindowSubclass, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetMenuItemCount, HMENU, SW_SHOWNORMAL, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
};
use windows::core::{Interface, PCSTR, PCWSTR};

use crate::{FolderItems, Ole};

/// The menu command ids the shell may use.
const FIRST_ID: u32 = 1;
const LAST_ID: u32 = 0x7FFF;
/// `CMIC_MASK_UNICODE`: `lpVerbW` and the other wide fields are set.
const CMIC_MASK_UNICODE: u32 = 0x4000;
/// Our subclass of the owner window while the menu is up.
const SUBCLASS_ID: usize = 0xCA21;

thread_local! {
    /// The menu being shown, for the owner window's subclass to pass
    /// owner-drawn submenu messages ("Send to", "Open with") to.
    static SHOWN: RefCell<Option<(Option<IContextMenu2>, Option<IContextMenu3>)>> =
        const { RefCell::new(None) };
}

/// Shows Explorer's context menu for `paths` at screen point (x, y) and
/// runs the command picked; returns once the menu is closed. `hwnd` is the
/// window on this thread that owns the menu. The paths should share one
/// folder: when they do not, the menu is for the first path's folder's
/// items only. Shift shows the extended verbs, as in Explorer.
pub fn show_context_menu(
    hwnd: isize,
    paths: &[String],
    screen_x: i32,
    screen_y: i32,
) -> io::Result<()> {
    let owner = HWND(hwnd as *mut _);
    if owner.is_invalid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no owner window",
        ));
    }
    let _ole = Ole::init()?;
    let items = FolderItems::of(paths)?;
    // SAFETY: the children are valid IDs relative to `folder`.
    let cm: IContextMenu = unsafe { items.folder.GetUIObjectOf(owner, &items.children, None) }?;
    let menu = Menu::new()?;
    let mut flags = CMF_NORMAL;
    let shift = key_down(VK_SHIFT.0);
    if shift {
        flags |= CMF_EXTENDEDVERBS;
    }
    // SAFETY: `menu` is ours; the shell adds its items to it.
    unsafe { cm.QueryContextMenu(menu.0, 0, FIRST_ID, LAST_ID, flags) }.ok()?;

    SHOWN.with(|s| *s.borrow_mut() = Some((cm.cast().ok(), cm.cast().ok())));
    // SAFETY: removed again below, on this thread, before `cm` goes.
    let subclassed =
        unsafe { SetWindowSubclass(owner, Some(forward_menu_messages), SUBCLASS_ID, 0) }.as_bool();
    // SAFETY: `menu` and `owner` are valid; TPM_RETURNCMD returns the id
    // picked (0 for none) instead of posting WM_COMMAND.
    let picked = unsafe {
        TrackPopupMenuEx(
            menu.0,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            screen_x,
            screen_y,
            owner,
            None,
        )
    }
    .0 as u32;
    if subclassed {
        // SAFETY: installed above with the same proc and id.
        let _ = unsafe { RemoveWindowSubclass(owner, Some(forward_menu_messages), SUBCLASS_ID) };
    }
    SHOWN.with(|s| *s.borrow_mut() = None);
    if picked < FIRST_ID {
        return Ok(());
    }

    let offset = (picked - FIRST_ID) as usize;
    let mut mask = CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE;
    if shift {
        mask |= CMIC_MASK_SHIFT_DOWN;
    }
    if key_down(VK_CONTROL.0) {
        mask |= CMIC_MASK_CONTROL_DOWN;
    }
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: mask,
        hwnd: owner,
        // MAKEINTRESOURCE(offset): the verb as a menu offset.
        lpVerb: PCSTR(offset as *const u8),
        lpVerbW: PCWSTR(offset as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: POINT {
            x: screen_x,
            y: screen_y,
        },
        ..Default::default()
    };
    // SAFETY: CMINVOKECOMMANDINFOEX starts with CMINVOKECOMMANDINFO and
    // its cbSize says which it is.
    unsafe {
        cm.InvokeCommand(&info as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO)
    }?;
    Ok(())
}

/// How many items the context menu for `paths` has, without showing it
/// (for the tests).
pub fn context_menu_item_count(paths: &[String]) -> io::Result<usize> {
    let _ole = Ole::init()?;
    let items = FolderItems::of(paths)?;
    // SAFETY: as in show_context_menu, with no owner window.
    let cm: IContextMenu = unsafe {
        items
            .folder
            .GetUIObjectOf(HWND::default(), &items.children, None)
    }?;
    let menu = Menu::new()?;
    // SAFETY: `menu` is ours.
    unsafe { cm.QueryContextMenu(menu.0, 0, FIRST_ID, LAST_ID, CMF_NORMAL) }.ok()?;
    // SAFETY: as above.
    let n = unsafe { GetMenuItemCount(Some(menu.0)) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

fn key_down(vk: u16) -> bool {
    // SAFETY: no pointers.
    (unsafe { GetKeyState(i32::from(vk)) }) < 0
}

/// The owner window's subclass while the menu is up: owner-drawn submenu
/// messages go to the shell's menu, the rest on as usual.
unsafe extern "system" fn forward_menu_messages(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if matches!(
        msg,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
    ) {
        let handled = SHOWN.with(|s| {
            let s = s.try_borrow().ok()?;
            let (cm2, cm3) = s.as_ref()?;
            if let Some(cm3) = cm3 {
                let mut result = LRESULT(0);
                // SAFETY: a menu message for the shell's own menu.
                unsafe { cm3.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)) }.ok()?;
                return Some(result);
            }
            if msg != WM_MENUCHAR
                && let Some(cm2) = cm2
            {
                // SAFETY: as above.
                unsafe { cm2.HandleMenuMsg(msg, wparam, lparam) }.ok()?;
                let done = if msg == WM_INITMENUPOPUP { 0 } else { 1 };
                return Some(LRESULT(done));
            }
            None
        });
        if let Some(r) = handled {
            return r;
        }
    }
    // SAFETY: the next window procedure in the chain.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// A popup menu, destroyed on drop.
struct Menu(HMENU);

impl Menu {
    fn new() -> io::Result<Menu> {
        // SAFETY: no arguments; destroyed in Drop.
        Ok(Menu(unsafe { CreatePopupMenu() }?))
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: ours.
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_menu_builds_items() {
        let dir = std::env::temp_dir().join(format!("cari-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("menu test.txt");
        std::fs::write(&file, b"x").unwrap();
        let second = dir.join("second.txt");
        std::fs::write(&second, b"y").unwrap();
        let one = vec![file.to_string_lossy().into_owned()];
        let n = context_menu_item_count(&one).unwrap();
        let both = vec![one[0].clone(), second.to_string_lossy().into_owned()];
        let m = context_menu_item_count(&both).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(n > 0, "items for one file");
        assert!(m > 0, "items for two files");
        assert!(context_menu_item_count(&[]).is_err());
        assert!(context_menu_item_count(&[r"C:\no\such\cari-file.txt".to_string()]).is_err());
    }
}
