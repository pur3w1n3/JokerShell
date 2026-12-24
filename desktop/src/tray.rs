//! Best-effort system tray (Windows only).
//!
//! On Windows a hidden Win32 message window runs on a dedicated thread and
//! registers a real `Shell_NotifyIconW` icon. Double-click shows the main
//! window; right-click opens a menu with "显示主窗口 / 退出 JokerShell".
//! Events are delivered to the Slint UI pump via atomic flags (no cross-thread
//! UI calls). On other platforms the tray is unavailable and close-policy
//! `tray` falls back to `ask` in `jsh_prefs::NativePreferences`.

use std::sync::atomic::{AtomicU32, Ordering};

const EVENT_SHOW: u32 = 1;
const EVENT_QUIT: u32 = 2;

static EVENTS: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Quit,
}

/// Compile-time platform support for the tray implementation.
pub fn is_supported() -> bool {
    cfg!(windows)
}

pub fn take_events() -> Vec<TrayEvent> {
    let bits = EVENTS.swap(0, Ordering::SeqCst);
    let mut out = Vec::new();
    if bits & EVENT_SHOW != 0 {
        out.push(TrayEvent::Show);
    }
    if bits & EVENT_QUIT != 0 {
        out.push(TrayEvent::Quit);
    }
    out
}

pub fn menu_command_to_event(cmd: u32) -> Option<TrayEvent> {
    match cmd {
        1 => Some(TrayEvent::Show),
        2 => Some(TrayEvent::Quit),
        _ => None,
    }
}

#[cfg(windows)]
mod platform {
    use super::{menu_command_to_event, EVENTS, EVENT_QUIT, EVENT_SHOW};
    use std::ffi::OsStr;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::{mpsc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, S_FALSE, S_OK, WPARAM,
    };
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, IsWindow, LoadIconW, LoadImageW, PostMessageW,
        PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
        TrackPopupMenu, TranslateMessage, UnregisterClassW, CS_DBLCLKS, IDI_APPLICATION,
        IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MF_STRING, MSG, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
    };

    static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
    static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
    static TRAY_SLOT: OnceLock<Mutex<Option<JoinHandle<()>>>> = OnceLock::new();

    fn slot() -> &'static Mutex<Option<JoinHandle<()>>> {
        TRAY_SLOT.get_or_init(|| Mutex::new(None))
    }

    fn wide(raw: &str) -> Vec<u16> {
        OsStr::new(raw).encode_wide().chain(Some(0)).collect()
    }

    fn tray_callback_msg() -> u32 {
        WM_APP + 1
    }

    unsafe fn add_icon(hwnd: HWND) -> bool {
        let mut data: NOTIFYICONDATAW = zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = tray_callback_msg();
        let hinst = GetModuleHandleW(ptr::null());
        let app_icon = LoadImageW(
            hinst,
            1usize as *const u16,
            IMAGE_ICON,
            16,
            16,
            LR_DEFAULTCOLOR | LR_SHARED,
        );
        data.hIcon = if !app_icon.is_null() {
            app_icon
        } else {
            LoadIconW(ptr::null_mut(), IDI_APPLICATION)
        };
        let tip: Vec<u16> = wide("JokerShell");
        let n = tip.len().min(data.szTip.len());
        data.szTip[..n].copy_from_slice(&tip[..n]);
        for attempt in 0..5 {
            if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                return true;
            }
            if attempt == 2 && !app_icon.is_null() {
                // 兜底：若自定义图标句柄被拒绝，回退系统图标再试一次。
                data.hIcon = LoadIconW(ptr::null_mut(), IDI_APPLICATION);
            }
            thread::sleep(Duration::from_millis(120));
        }
        false
    }

    unsafe fn remove_icon(hwnd: HWND) {
        let mut data: NOTIFYICONDATAW = zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let show_label = wide("显示主窗口");
        let quit_label = wide("退出 JokerShell");
        AppendMenuW(menu, MF_STRING, 1, show_label.as_ptr());
        AppendMenuW(menu, MF_STRING, 2, quit_label.as_ptr());
        let _ = SetForegroundWindow(hwnd);
        let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        if let Some(ev) = menu_command_to_event(cmd as u32) {
            match ev {
                super::TrayEvent::Show => {
                    EVENTS.fetch_or(EVENT_SHOW, Ordering::SeqCst);
                }
                super::TrayEvent::Quit => {
                    EVENTS.fetch_or(EVENT_QUIT, Ordering::SeqCst);
                }
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let callback = tray_callback_msg();
        if msg == callback {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONDBLCLK || event == WM_LBUTTONUP {
                EVENTS.fetch_or(EVENT_SHOW, Ordering::SeqCst);
            } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_context_menu(hwnd);
            }
            return 0;
        }
        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
        if taskbar_msg != 0 && msg == taskbar_msg {
            // Explorer restarted: re-register the tray icon.
            let _ = add_icon(hwnd);
            return 0;
        }
        match msg {
            WM_CLOSE => {
                remove_icon(hwnd);
                let _ = DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    // Windows session is ending: remove the tray icon before exit.
                    remove_icon(hwnd);
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn start_thread() -> Result<JoinHandle<()>, String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let handle = thread::Builder::new()
            .name("jokershell-tray".into())
            .spawn(move || unsafe {
                // Win10/Win11 下 Shell_NotifyIconW 内部通过 COM/RPC 与 explorer.exe 通信，
                // 必须在托盘线程先初始化 STA COM。
                let com_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
                let com_ok = com_hr == S_OK || com_hr == S_FALSE;
                struct ComGuard(bool);
                impl Drop for ComGuard {
                    fn drop(&mut self) {
                        if self.0 {
                            unsafe { CoUninitialize(); }
                        }
                    }
                }
                let _com = ComGuard(com_ok);
                let hinstance = GetModuleHandleW(ptr::null());
                let class_name = wide("JokerShellTrayWindow");
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    // CS_DBLCLKS is required for reliable double-click notifications.
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinstance,
                    hIcon: ptr::null_mut(),
                    hCursor: ptr::null_mut(),
                    hbrBackground: ptr::null_mut(),
                    lpszMenuName: ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                    hIconSm: ptr::null_mut(),
                };
                let atom = RegisterClassExW(&wc);
                if atom == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                    let _ = tx.send(Err(format!(
                        "RegisterClassExW 托盘窗口类失败 (err={})",
                        GetLastError()
                    )));
                    return;
                }
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
                    let _ = tx.send(Err("CreateWindowExW 托盘窗口失败".to_string()));
                    return;
                }
                HWND_RAW.store(hwnd as isize, Ordering::SeqCst);
                TASKBAR_CREATED_MSG.store(
                    RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                    Ordering::SeqCst,
                );
                if !add_icon(hwnd) {
                    let _ = DestroyWindow(hwnd);
                    let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
                    HWND_RAW.store(0, Ordering::SeqCst);
                    let _ = tx.send(Err("Shell_NotifyIconW 注册托盘图标失败".to_string()));
                    return;
                }
                let _ = tx.send(Ok(()));
                let mut msg: MSG = zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchResult::dispatch(&msg);
                }
                // Always release Win32 resources (including on GetMessage error or
                // unexpected loop exit): remove any remaining tray icon, destroy the
                // hidden window if it still exists, clear the published HWND and
                // unregister the window class so a later restart can re-register it.
                if IsWindow(hwnd) != 0 {
                    remove_icon(hwnd);
                    let _ = DestroyWindow(hwnd);
                }
                HWND_RAW.store(0, Ordering::SeqCst);
                TASKBAR_CREATED_MSG.store(0, Ordering::SeqCst);
                let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
            })
            .map_err(|e| format!("启动托盘线程失败：{e}"))?;
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(handle),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let hwnd = HWND_RAW.load(Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                }
                let _ = handle.join();
                Err("等待托盘初始化超时".to_string())
            }
        }
    }

    /// Small helper wrapper so the raw dispatch call is easy to unit-test/read.
    struct DispatchResult;
    impl DispatchResult {
        fn dispatch(msg: &MSG) {
            unsafe {
                DispatchMessageW(msg);
            }
        }
    }

    pub(super) fn ensure_started() -> bool {
        let mut guard = match slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(handle) = guard.as_ref() {
            if !handle.is_finished() {
                return true;
            }
        }
        // A previously started tray thread exited unexpectedly: reap it and restart.
        if let Some(handle) = guard.take() {
            let _ = handle.join();
        }
        match start_thread() {
            Ok(handle) => {
                *guard = Some(handle);
                true
            }
            Err(e) => {
                eprintln!("[tray] {e}");
                false
            }
        }
    }

    pub(super) fn shutdown() {
        let mut guard = match slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(handle) = guard.take() {
            let hwnd = HWND_RAW.load(Ordering::SeqCst);
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                }
            }
            let _ = handle.join();
        }
        EVENTS.store(0, Ordering::SeqCst);
    }

    pub(super) fn selftest_roundtrip() -> Result<(), String> {
        let guard = match slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if guard.is_some() {
            return Err("全局托盘已在运行".into());
        }
        let handle = start_thread()?;
        // Trigger a clean icon removal + message-loop exit.
        let hwnd = HWND_RAW.load(Ordering::SeqCst);
        if hwnd == 0 {
            let _ = handle.join();
            return Err("托盘窗口句柄为空".into());
        }
        unsafe {
            let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
        handle
            .join()
            .map_err(|_| "托盘子线程 join 失败".to_string())?;
        Ok(())
    }
}

#[cfg(windows)]
pub fn ensure_started() -> bool {
    platform::ensure_started()
}

#[cfg(not(windows))]
pub fn ensure_started() -> bool {
    false
}

#[cfg(windows)]
pub fn shutdown() {
    platform::shutdown();
}

#[cfg(not(windows))]
pub fn shutdown() {}

#[cfg(windows)]
pub fn selftest_roundtrip() -> Result<(), String> {
    platform::selftest_roundtrip()
}

#[cfg(not(windows))]
pub fn selftest_roundtrip() -> Result<(), String> {
    Err("当前平台未实现系统托盘".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_bitmask_orders_show_before_quit_and_clears() {
        EVENTS.store(0, Ordering::SeqCst);
        assert!(take_events().is_empty());
        EVENTS.fetch_or(EVENT_QUIT, Ordering::SeqCst);
        EVENTS.fetch_or(EVENT_SHOW, Ordering::SeqCst);
        assert_eq!(take_events(), vec![TrayEvent::Show, TrayEvent::Quit]);
        assert!(take_events().is_empty());
    }

    #[test]
    fn tray_support_is_windows_only() {
        assert_eq!(is_supported(), cfg!(windows));
    }

    #[test]
    fn menu_commands_map_to_events() {
        assert_eq!(menu_command_to_event(1), Some(TrayEvent::Show));
        assert_eq!(menu_command_to_event(2), Some(TrayEvent::Quit));
        assert_eq!(menu_command_to_event(0), None);
        assert_eq!(menu_command_to_event(99), None);
    }
}
