//! Low-level keyboard hook for Listary-style Find-As-You-Type in Windows File Explorer and native Open / Save dialogs.
//!
//! Caches whether the foreground window is a supported Explorer window or `#32770` file dialog on `EVENT_SYSTEM_FOREGROUND`,
//! so the keyboard hook never enumerates child windows or opens process handles. Only intercepts plain letters/digits when
//! focus is directly on the file list (no caret, no open menu, no edit box).

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RWIN, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GUI_INMENUMODE, GUI_POPUPMENUMODE, GUITHREADINFO,
    GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetParent, GetWindowRect, GetWindowThreadProcessId, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_INJECTED, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_QUIT, WM_RBUTTONDOWN,
};

use crate::look::target::class_of;

type Handler = Box<dyn Fn(char, isize) + Send>;
static ON_CHAR: Mutex<Option<Handler>> = Mutex::new(None);
/// Cached foreground window if it is an Explorer window or non-elevated `#32770` dialog (0 otherwise).
/// Low bits aren't needed; `TARGET_IS_DIALOG` distinguishes `#32770` (must live inside `SHELLDLL_DefView`) from Explorer.
static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static TARGET_IS_DIALOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets the callback invoked off the hook thread when a type-to-search character is captured.
pub fn set_handler(f: impl Fn(char, isize) + Send + 'static) {
    *ON_CHAR.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(f));
}

thread_local! {
    static TX: RefCell<Option<std::sync::mpsc::Sender<(char, isize)>>> = const { RefCell::new(None) };
}

fn is_list_class(class: &str) -> bool {
    matches!(class, "DirectUIHWND" | "SysListView32" | "SHELLDLL_DefView")
}

/// Checks whether `hwnd` is a supported Explorer or `#32770` window.
/// Note: intentionally does NOT call `is_switchable_dialog` here because Windows fires `EVENT_SYSTEM_FOREGROUND`
/// before `#32770` creates its child controls (`SHELLDLL_DefView`, address bar, name box). Instead we verify
/// the focused control belongs to `SHELLDLL_DefView` when the user actually types a key.
fn classify_target(hwnd: HWND) -> Option<bool> {
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    let class = class_of(hwnd);
    if matches!(class.as_str(), "CabinetWClass" | "ExploreWClass") {
        if crate::cliphist::paste::target_is_higher_integrity(hwnd.0 as isize) {
            return None;
        }
        return Some(false);
    }
    if class == "#32770" {
        if crate::cliphist::paste::target_is_higher_integrity(hwnd.0 as isize) {
            return None;
        }
        return Some(true);
    }
    None
}

fn refresh_target(hwnd: HWND) {
    match classify_target(hwnd) {
        Some(is_dialog) => {
            TARGET_IS_DIALOG.store(is_dialog, Ordering::Release);
            TARGET_HWND.store(hwnd.0 as isize, Ordering::Release);
        }
        None => {
            TARGET_IS_DIALOG.store(false, Ordering::Release);
            TARGET_HWND.store(0, Ordering::Release);
        }
    }
}

fn inside_shell_view(mut h: HWND) -> bool {
    for _ in 0..5 {
        if h.is_invalid() {
            return false;
        }
        if class_of(h) == "SHELLDLL_DefView" {
            return true;
        }
        let Ok(parent) = (unsafe { GetParent(h) }) else {
            return false;
        };
        h = parent;
    }
    false
}

fn is_list_focused(hwnd: HWND, is_dialog: bool) -> bool {
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if tid == 0 {
        return false;
    }
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    if unsafe { GetGUIThreadInfo(tid, &mut info) }.is_err() {
        return false;
    }
    if (info.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0)) != 0 || info.hwndFocus.is_invalid() {
        return false;
    }
    if !info.hwndCaret.is_invalid() && info.hwndCaret == info.hwndFocus {
        return false;
    }
    if !is_list_class(&class_of(info.hwndFocus)) {
        return false;
    }
    // For `#32770` dialogs, confirm the focused list sits inside `SHELLDLL_DefView` so non-file dialogs are untouched.
    !is_dialog || inside_shell_view(info.hwndFocus)
}

fn key_to_char(vk: u32, shift: bool, numlock: bool) -> Option<char> {
    match vk {
        0x41..=0x5A => {
            let base = (vk as u8 - 0x41) + if shift { b'A' } else { b'a' };
            Some(base as char)
        }
        0x30..=0x39 if !shift => Some((b'0' + (vk as u8 - 0x30)) as char),
        // Numpad digits (0-9) only while Num Lock is on so arrows/Home/End/PgUp/PgDn still work when it is off.
        0x60..=0x69 if numlock => Some((b'0' + (vk as u8 - 0x60)) as char),
        _ => None,
    }
}

fn non_shift_modifiers_down(info: &KBDLLHOOKSTRUCT) -> bool {
    let down = |vk: u16| unsafe { GetAsyncKeyState(vk as i32) } < 0;
    (info.flags.0 & LLKHF_ALTDOWN.0) != 0 || down(VK_CONTROL.0) || down(VK_MENU.0) || down(VK_LWIN.0) || down(VK_RWIN.0)
}

unsafe extern "system" fn foreground_proc(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    refresh_target(hwnd);
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_KEYDOWN {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if (info.flags.0 & LLKHF_INJECTED.0) == 0 && !non_shift_modifiers_down(info) {
            let fg = unsafe { GetForegroundWindow() };
            let mut target = TARGET_HWND.load(Ordering::Acquire);
            if fg.0 as isize != target {
                refresh_target(fg);
                target = TARGET_HWND.load(Ordering::Acquire);
            }
            if target != 0 {
                let is_dialog = TARGET_IS_DIALOG.load(Ordering::Acquire);
                let shift = unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } < 0;
                let numlock = unsafe { GetKeyState(VK_NUMLOCK.0 as i32) } & 1 != 0;
                if let Some(ch) = key_to_char(info.vkCode, shift, numlock) {
                    let hwnd = HWND(target as *mut _);
                    if fg == hwnd && is_list_focused(hwnd, is_dialog) {
                        let sent = TX.with(|t| t.borrow().as_ref().is_some_and(|tx| tx.send((ch, target)).is_ok()));
                        if sent {
                            return LRESULT(1);
                        }
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct Watch {
    thread_id: u32,
    hook_thread: Option<JoinHandle<()>>,
    dispatch_thread: Option<JoinHandle<()>>,
}

impl Watch {
    fn start() -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<(char, isize)>();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
        let dispatch_thread = std::thread::Builder::new()
            .name("rf-type-search-cb".into())
            .spawn(move || {
                while let Ok((ch, hwnd)) = rx.recv() {
                    if let Some(f) = ON_CHAR.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                        f(ch, hwnd);
                    }
                }
            })
            .ok()?;
        let hook_thread = std::thread::Builder::new()
            .name("rf-type-search".into())
            .spawn(move || {
                refresh_target(unsafe { GetForegroundWindow() });
                TX.with(|slot| *slot.borrow_mut() = Some(tx));
                let tid = unsafe { GetCurrentThreadId() };
                let _ = tid_tx.send(tid);
                let kb: Result<HHOOK, _> = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) };
                let Ok(kb) = kb else {
                    TX.with(|slot| *slot.borrow_mut() = None);
                    return;
                };
                let fg = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(foreground_proc), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                unsafe {
                    if !fg.is_invalid() {
                        let _ = UnhookWinEvent(fg);
                    }
                    let _ = UnhookWindowsHookEx(kb);
                }
                TX.with(|slot| *slot.borrow_mut() = None);
            })
            .ok()?;
        let thread_id = tid_rx.recv().ok()?;
        Some(Self { thread_id, hook_thread: Some(hook_thread), dispatch_thread: Some(dispatch_thread) })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        TARGET_HWND.store(0, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.hook_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.dispatch_thread.take() {
            let _ = t.join();
        }
    }
}

/// Enables or disables the global Explorer / Open-Save dialog type-to-search hook.
pub fn set(enabled: bool) -> bool {
    static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
    let mut w = WATCH.lock().unwrap_or_else(|p| p.into_inner());
    if !enabled {
        *w = None;
        return true;
    }
    if w.is_some() {
        return true;
    }
    *w = Watch::start();
    w.is_some()
}

// ---------------------------------------------------------------- click-outside watcher for HyperSearch

static POPUP_HWND: AtomicIsize = AtomicIsize::new(0);
static ON_OUTSIDE_CLICK: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);
thread_local! {
    static CLICK_TX: RefCell<Option<std::sync::mpsc::Sender<()>>> = const { RefCell::new(None) };
}

fn point_outside_rect(x: i32, y: i32, left: i32, top: i32, right: i32, bottom: i32) -> bool {
    x < left || x >= right || y < top || y >= bottom
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wparam.0 as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
        let hwnd = POPUP_HWND.load(Ordering::Acquire);
        if hwnd != 0 {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let mut r = RECT::default();
            if unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut r) }.is_ok()
                && point_outside_rect(info.pt.x, info.pt.y, r.left, r.top, r.right, r.bottom)
            {
                CLICK_TX.with(|slot| {
                    if let Some(tx) = slot.borrow().as_ref() {
                        let _ = tx.send(());
                    }
                });
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct OutsideClickWatch {
    thread_id: u32,
    hook_thread: Option<JoinHandle<()>>,
    dispatch_thread: Option<JoinHandle<()>>,
}

impl OutsideClickWatch {
    fn start(hwnd: isize) -> Option<Self> {
        POPUP_HWND.store(hwnd, Ordering::Release);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
        let dispatch_thread = std::thread::Builder::new()
            .name("rf-qs-click-cb".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    if let Some(f) = ON_OUTSIDE_CLICK.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                        f();
                    }
                }
            })
            .ok()?;
        let hook_thread = std::thread::Builder::new()
            .name("rf-qs-click".into())
            .spawn(move || {
                CLICK_TX.with(|slot| *slot.borrow_mut() = Some(tx));
                let _ = tid_tx.send(unsafe { GetCurrentThreadId() });
                let Ok(hook) = (unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) }) else {
                    CLICK_TX.with(|slot| *slot.borrow_mut() = None);
                    return;
                };
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
                CLICK_TX.with(|slot| *slot.borrow_mut() = None);
            })
            .ok()?;
        let thread_id = tid_rx.recv().ok()?;
        Some(Self { thread_id, hook_thread: Some(hook_thread), dispatch_thread: Some(dispatch_thread) })
    }
}

impl Drop for OutsideClickWatch {
    fn drop(&mut self) {
        POPUP_HWND.store(0, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.hook_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.dispatch_thread.take() {
            let _ = t.join();
        }
    }
}

/// Registers the callback fired when the user clicks anywhere outside the open HyperSearch window.
pub fn set_outside_click_handler(f: impl Fn() + Send + 'static) {
    *ON_OUTSIDE_CLICK.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(f));
}

/// Starts or stops the temporary click-outside hook while HyperSearch is open (`None` stops it).
pub fn watch_outside_clicks(hwnd: Option<isize>) {
    static WATCH: Mutex<Option<OutsideClickWatch>> = Mutex::new(None);
    let mut w = WATCH.lock().unwrap_or_else(|p| p.into_inner());
    *w = None;
    if let Some(h) = hwnd.filter(|&h| h != 0) {
        *w = OutsideClickWatch::start(h);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_list_class, key_to_char, point_outside_rect};

    #[test]
    fn only_file_list_classes_trigger_type_to_search() {
        assert!(is_list_class("DirectUIHWND"));
        assert!(is_list_class("SysListView32"));
        assert!(is_list_class("SHELLDLL_DefView"));
        assert!(!is_list_class("Edit"));
        assert!(!is_list_class("ComboBox"));
        assert!(!is_list_class("SysTreeView32"));
        assert!(!is_list_class("Windows.UI.Core.CoreWindow"));
    }

    #[test]
    fn maps_letters_and_unshifted_digits_only() {
        assert_eq!(key_to_char(0x41, false, true), Some('a'));
        assert_eq!(key_to_char(0x5A, true, true), Some('Z'));
        assert_eq!(key_to_char(0x30, false, false), Some('0'));
        assert_eq!(key_to_char(0x39, false, false), Some('9'));
        assert_eq!(key_to_char(0x31, true, true), None);
        assert_eq!(key_to_char(0x60, false, true), Some('0'));
        assert_eq!(key_to_char(0x69, false, true), Some('9'));
        assert_eq!(key_to_char(0x60, false, false), None);
        assert_eq!(key_to_char(0x20, false, true), None);
    }

    #[test]
    fn detects_clicks_outside_hypersearch_window_rect() {
        assert!(!point_outside_rect(100, 100, 50, 50, 300, 200));
        assert!(point_outside_rect(49, 100, 50, 50, 300, 200));
        assert!(point_outside_rect(300, 100, 50, 50, 300, 200));
        assert!(point_outside_rect(100, 201, 50, 50, 300, 200));
    }
}
