//! Windows：文件列表用 CF_HDROP，文本用 CF_UNICODETEXT。
//!
//! DROPFILES 结构（20 字节头 + UTF-16 双 NUL 结尾的文件列表）的编解码是纯函数，
//! 不接触系统剪贴板，单测覆盖；真实剪贴板往返测试也在此模块。

use crate::normalize_paths;

/// DROPFILES 固定头长度：`pFiles`(4) + `pt`(8) + `fNC`(4) + `fWide`(4)。
pub const DROPFILES_HEADER: usize = 20;

/// 构造 CF_HDROP 数据：DROPFILES 头 + UTF-16LE、双 NUL 结尾的文件列表。
pub fn build_hdrop(paths: &[String]) -> Vec<u8> {
    let mut data = vec![0u8; DROPFILES_HEADER];
    // pFiles：文件列表相对结构起点的偏移。
    data[0..4].copy_from_slice(&(DROPFILES_HEADER as u32).to_le_bytes());
    // fWide = TRUE（偏移 16）：文件列表是 UTF-16。
    data[16..20].copy_from_slice(&1u32.to_le_bytes());
    for path in paths {
        for unit in path.encode_utf16() {
            data.extend_from_slice(&unit.to_le_bytes());
        }
        data.extend_from_slice(&[0, 0]);
    }
    // 列表结束的额外 NUL。
    data.extend_from_slice(&[0, 0]);
    data
}

/// 解析 CF_HDROP 数据（与 [`build_hdrop`] 对称）。
/// 支持 UTF-16（标准）与旧 ANSI（fWide=0，尽力按 UTF-8 还原）两种形态；空数据返回空列表。
pub fn parse_hdrop(bytes: &[u8]) -> Vec<String> {
    if bytes.len() < DROPFILES_HEADER {
        return Vec::new();
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    let Some(body) = bytes.get(offset..) else {
        return Vec::new();
    };
    if wide {
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut out = Vec::new();
        let mut start = 0usize;
        for (i, unit) in units.iter().enumerate() {
            if *unit == 0 {
                if i > start {
                    out.push(String::from_utf16_lossy(&units[start..i]));
                }
                start = i + 1;
            }
        }
        out
    } else {
        body.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect()
    }
}

// ─── 系统剪贴板读写 ─────────────────────────────────────────────────────

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    GlobalFree, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_NOINTERFACE,
    HGLOBAL, S_FALSE, S_OK,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Ole::{
    DoDragDrop, OleInitialize, OleUninitialize, CF_HDROP, CF_UNICODETEXT, DROPEFFECT,
    DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, VK_LBUTTON,
};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHCreateDataObject};

/// 剪贴板可能被其它程序短暂占用：重试几次再报错。
fn open_clipboard_retry() -> Result<(), String> {
    for _ in 0..5 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!(
        "打开剪贴板失败: {}",
        std::io::Error::last_os_error()
    ))
}

/// 保证所有返回路径都关闭剪贴板（含错误分支）。
struct ClipboardGuard;
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

fn last_error(what: &str) -> String {
    format!("{what}失败: {}", std::io::Error::last_os_error())
}

/// 读取本机剪贴板中的文件列表（CF_HDROP）；没有文件时返回空列表。
pub fn read_files() -> Result<Vec<String>, String> {
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        if IsClipboardFormatAvailable(u32::from(CF_HDROP)) == 0 {
            return Ok(Vec::new());
        }
        let handle = GetClipboardData(u32::from(CF_HDROP));
        if handle.is_null() {
            return Ok(Vec::new());
        }
        // 直接用 DROPFILES 解析器读取（与单测同一份实现），而不是依赖 Shell API。
        let mem = handle as HGLOBAL;
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            return Ok(Vec::new());
        }
        let len = GlobalSize(mem);
        let files = if len == 0 {
            Vec::new()
        } else {
            let bytes = std::slice::from_raw_parts(ptr as *const u8, len);
            parse_hdrop(bytes)
        };
        let _ = GlobalUnlock(mem);
        Ok(files)
    }
}

/// 把文件列表写入本机剪贴板（CF_HDROP）。返回实际写入（去重/校验后）的文件数。
pub fn write_files(paths: &[String]) -> Result<usize, String> {
    let files = normalize_paths(paths.iter().cloned());
    if files.is_empty() {
        return Err("没有可写入剪贴板的文件路径（路径不存在或为空）".into());
    }
    let data = build_hdrop(&files);
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        if EmptyClipboard() == 0 {
            return Err(last_error("清空剪贴板"));
        }
        // CF_HDROP 要求 HGLOBAL(GMEM_MOVEABLE)；SetClipboardData 成功后所有权归系统。
        let mem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if mem.is_null() {
            return Err(last_error("分配剪贴板内存"));
        }
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            GlobalFree(mem);
            return Err(last_error("锁定剪贴板内存"));
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(mem);
        if SetClipboardData(u32::from(CF_HDROP), mem).is_null() {
            GlobalFree(mem);
            return Err(last_error("写入文件剪贴板"));
        }
        // 附带 Preferred DropEffect = COPY：资源管理器据此按“复制”而不是
        // “移动”处理粘贴（某些应用在缺省时会按剪切处理并删除源文件）。
        // 失败不影响文件列表本身，只是退回系统默认行为。
        set_preferred_drop_effect();
    }
    Ok(files.len())
}

/// 写入 `Preferred DropEffect`（DROPEFFECT_COPY）。尽力而为，不报错。
unsafe fn set_preferred_drop_effect() {
    const DROPEFFECT_COPY: u32 = 1;
    let name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
    let id = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
    if id == 0 {
        return;
    }
    let mem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, 4) };
    if mem.is_null() {
        return;
    }
    let ptr = unsafe { GlobalLock(mem) };
    if ptr.is_null() {
        unsafe { GlobalFree(mem) };
        return;
    }
    unsafe {
        (ptr as *mut u32).write_unaligned(DROPEFFECT_COPY.to_le());
        let _ = GlobalUnlock(mem);
        if SetClipboardData(id, mem).is_null() {
            GlobalFree(mem);
        }
    }
}

/// 读取本机剪贴板文本（CF_UNICODETEXT）；没有文本时返回 None。
/// 与文件列表一样直接用 Win32 API，不依赖 WebView 的 navigator.clipboard
/// （窗口失焦时后者会被浏览器策略拒绝）。
pub fn read_text() -> Result<Option<String>, String> {
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) == 0 {
            return Ok(None);
        }
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
        if handle.is_null() {
            return Ok(None);
        }
        let mem = handle as HGLOBAL;
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            return Ok(None);
        }
        let units = std::slice::from_raw_parts(ptr as *const u16, GlobalSize(mem) / 2);
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(mem);
        Ok(Some(text))
    }
}

/// 写入本机剪贴板文本（CF_UNICODETEXT，UTF-16LE + 结尾 NUL）。
pub fn write_text(text: &str) -> Result<(), String> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * std::mem::size_of::<u16>();
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        if EmptyClipboard() == 0 {
            return Err(last_error("清空剪贴板"));
        }
        let mem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            return Err(last_error("分配剪贴板内存"));
        }
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            GlobalFree(mem);
            return Err(last_error("锁定剪贴板内存"));
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), ptr as *mut u16, units.len());
        let _ = GlobalUnlock(mem);
        if SetClipboardData(u32::from(CF_UNICODETEXT), mem).is_null() {
            GlobalFree(mem);
            return Err(last_error("写入文本剪贴板"));
        }
    }
    Ok(())
}

// ─── 系统原生文件拖出（OLE DoDragDrop + Shell IDataObject）──────────────

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_IDATAOBJECT: GUID = GUID {
    data1: 0x0000_010E,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_IDROPSOURCE: GUID = GUID {
    data1: 0x0000_0121,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

#[repr(C)]
struct DropSourceVtbl {
    query_interface:
        unsafe extern "system" fn(*mut DropSource, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut DropSource) -> u32,
    release: unsafe extern "system" fn(*mut DropSource) -> u32,
    query_continue_drag: unsafe extern "system" fn(*mut DropSource, i32, u32) -> HRESULT,
    give_feedback: unsafe extern "system" fn(*mut DropSource, DROPEFFECT) -> HRESULT,
}

#[repr(C)]
struct DropSource {
    vtbl: *const DropSourceVtbl,
    ref_count: AtomicU32,
}

static DROP_SOURCE_VTBL: DropSourceVtbl = DropSourceVtbl {
    query_interface: drop_source_qi,
    add_ref: drop_source_add_ref,
    release: drop_source_release,
    query_continue_drag: drop_source_query_continue,
    give_feedback: drop_source_give_feedback,
};

unsafe extern "system" fn drop_source_qi(
    this: *mut DropSource,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    let iid = unsafe { &*riid };
    if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IDROPSOURCE) {
        unsafe {
            *ppv = this as *mut c_void;
        }
        unsafe { drop_source_add_ref(this) };
        S_OK
    } else {
        unsafe {
            *ppv = std::ptr::null_mut();
        }
        E_NOINTERFACE
    }
}

unsafe extern "system" fn drop_source_add_ref(this: *mut DropSource) -> u32 {
    unsafe { (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn drop_source_release(this: *mut DropSource) -> u32 {
    let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe {
            drop(Box::from_raw(this));
        }
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn drop_source_query_continue(
    _this: *mut DropSource,
    f_escape_pressed: i32,
    grf_key_state: u32,
) -> HRESULT {
    const MK_LBUTTON: u32 = 0x0001;
    if f_escape_pressed != 0 {
        return DRAGDROP_S_CANCEL;
    }
    if (grf_key_state & MK_LBUTTON) == 0 {
        return DRAGDROP_S_DROP;
    }
    S_OK
}

unsafe extern "system" fn drop_source_give_feedback(
    _this: *mut DropSource,
    _dw_effect: DROPEFFECT,
) -> HRESULT {
    DRAGDROP_S_USEDEFAULTCURSORS
}

/// 释放任意 COM 对象（调用 IUnknown::Release，vtable 槽位 2）。
unsafe fn com_release(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    #[repr(C)]
    struct IUnknownVtbl {
        _qi: *const c_void,
        _add_ref: *const c_void,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }
    let vtbl = unsafe { *(ptr as *const *const IUnknownVtbl) };
    unsafe { ((*vtbl).release)(ptr) };
}

/// 检查鼠标左键当前是否处于物理按下状态（用于判断远端拖出下载完成后用户是否仍在拖拽）。
pub fn is_left_mouse_button_down() -> bool {
    unsafe { (GetAsyncKeyState(i32::from(VK_LBUTTON)) as u16 & 0x8000) != 0 }
}

/// 发起 Windows 原生 OLE 文件拖出（`DoDragDrop` + `SHCreateDataObject`）。
///
/// 必须在 STA UI 线程调用（Tauri 下通过 `window.run_on_main_thread`）；只允许 `DROPEFFECT_COPY`，
/// 避免目标资源管理器把临时目录中的文件直接移走。
pub fn start_file_drag(paths: &[String]) -> Result<bool, String> {
    let files = normalize_paths(paths.iter().cloned());
    if files.is_empty() {
        return Err("没有可拖出的本地文件或目录".into());
    }
    unsafe {
        let ole_hr = OleInitialize(std::ptr::null());
        let should_uninit = ole_hr == S_OK || ole_hr == S_FALSE;
        if !should_uninit {
            return Err(format!("OLE 初始化失败: 0x{:08x}", ole_hr as u32));
        }
        struct OleGuard;
        impl Drop for OleGuard {
            fn drop(&mut self) {
                unsafe {
                    OleUninitialize();
                }
            }
        }
        let _ole = OleGuard;

        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(files.len());
        for f in &files {
            let wide: Vec<u16> = f.encode_utf16().chain(std::iter::once(0)).collect();
            let pidl = ILCreateFromPathW(wide.as_ptr());
            if !pidl.is_null() {
                pidls.push(pidl);
            }
        }
        if pidls.is_empty() {
            return Err("无法解析待拖出文件的 Shell 路径".into());
        }
        let const_pidls: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const _).collect();
        let mut data_obj: *mut c_void = std::ptr::null_mut();
        let hr = SHCreateDataObject(
            std::ptr::null(),
            const_pidls.len() as u32,
            const_pidls.as_ptr(),
            std::ptr::null_mut(),
            &IID_IDATAOBJECT,
            &mut data_obj,
        );
        for p in pidls {
            ILFree(p as *const _);
        }
        if hr < 0 || data_obj.is_null() {
            return Err(format!("构造拖出数据对象失败: 0x{:08x}", hr as u32));
        }

        let drop_source = Box::into_raw(Box::new(DropSource {
            vtbl: &DROP_SOURCE_VTBL,
            ref_count: AtomicU32::new(1),
        }));
        // 释放 WebView2 在 WM_LBUTTONDOWN 时持有的鼠标捕获，避免 OLE DoDragDrop 立即中止或无法跨窗跟踪。
        ReleaseCapture();
        let mut effect: DROPEFFECT = DROPEFFECT_NONE;
        let drag_hr = DoDragDrop(
            data_obj,
            drop_source as *mut c_void,
            DROPEFFECT_COPY,
            &mut effect,
        );
        com_release(data_obj);
        drop_source_release(drop_source);

        Ok(drag_hr == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_roundtrip_utf16_and_chinese_paths() {
        let paths = vec![
            r"C:\tmp\a.txt".to_string(),
            r"D:\资料\报告 final.pdf".to_string(),
        ];
        let data = build_hdrop(&paths);
        assert_eq!(parse_hdrop(&data), paths);
        // 头部字段：pFiles=20、fWide=1。
        assert_eq!(u32::from_le_bytes(data[0..4].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(data[16..20].try_into().unwrap()), 1);
    }

    #[test]
    fn hdrop_empty_and_malformed() {
        assert!(parse_hdrop(&[]).is_empty());
        assert!(parse_hdrop(&[0u8; 10]).is_empty(), "不足头部长度");
        let mut bad = build_hdrop(&["x".to_string()]);
        bad[0] = 0xff; // pFiles 指向越界
        assert!(parse_hdrop(&bad).is_empty());
        // 空列表编码后只有一个结束 NUL，解析为空。
        assert!(parse_hdrop(&build_hdrop(&[])).is_empty());
    }

    #[test]
    fn hdrop_parses_legacy_ansi_list() {
        let mut data = vec![0u8; DROPFILES_HEADER];
        data[16..20].copy_from_slice(&0u32.to_le_bytes()); // fWide = FALSE
        data.extend_from_slice(b"C:\\old\\a.txt\0C:\\old\\b.txt\0\0");
        assert_eq!(
            parse_hdrop(&data),
            vec![r"C:\old\a.txt".to_string(), r"C:\old\b.txt".to_string()]
        );
    }

    #[test]
    fn write_files_rejects_empty_list() {
        // 空列表/全部不存在：在打开剪贴板之前就明确拒绝，不静默成功。
        assert!(write_files(&[]).is_err());
        assert!(write_files(&["Z:\\definitely-missing\\x.txt".into()]).is_err());
    }

    /// 真实系统剪贴板往返（Windows）：写入 CF_HDROP 后用同一实现读回。
    /// 会覆盖当前剪贴板内容，结束时清成空文本，避免留下指向已删除临时文件的
    /// CF_HDROP；只在 Windows 桌面会话有意义。
    #[test]
    fn hdrop_roundtrip_through_system_clipboard() {
        let _guard = clipboard_test_lock();
        let dir = std::env::temp_dir().join(format!("jsh-clip-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("资料 b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let paths = vec![
            a.to_string_lossy().to_string(),
            b.to_string_lossy().to_string(),
        ];

        let written = write_files(&paths).expect("写入系统剪贴板失败");
        assert_eq!(written, 2);
        let expected = normalize_paths(paths.clone());
        let back = read_files().expect("读取系统剪贴板失败");
        assert_eq!(back, expected);

        // 读出的 DROPFILES 也必须能被纯函数解析器还原。
        let raw = read_files().unwrap();
        assert_eq!(raw, expected);

        // 用系统 Shell API（资源管理器粘贴走的就是它）验证 DROPFILES 结构。
        unsafe {
            use windows_sys::Win32::System::DataExchange::{
                CloseClipboard, GetClipboardData, OpenClipboard,
            };
            use windows_sys::Win32::System::Ole::CF_HDROP;
            use windows_sys::Win32::UI::Shell::DragQueryFileW;
            assert_ne!(OpenClipboard(std::ptr::null_mut()), 0, "打开剪贴板失败");
            let hdrop = GetClipboardData(u32::from(CF_HDROP));
            assert!(!hdrop.is_null(), "系统剪贴板里没有 CF_HDROP");
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
            assert_eq!(count as usize, 2, "DragQueryFile 文件数");
            let mut buf = [0u16; 1024];
            let n = DragQueryFileW(hdrop, 0, buf.as_mut_ptr(), buf.len() as u32);
            assert!(n > 0);
            let first = String::from_utf16_lossy(&buf[..n as usize]);
            assert_eq!(first, expected[0]);
            CloseClipboard();
        }

        clear_clipboard_text();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 系统剪贴板是全局资源：真实剪贴板测试必须串行（cargo test 默认多线程）。
    fn clipboard_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 文本剪贴板真实往返：UTF-16（含中文）写入后读回一致。
    #[test]
    fn text_roundtrip_through_system_clipboard() {
        let _guard = clipboard_test_lock();
        write_text("你好 JSH text").unwrap();
        assert_eq!(read_text().unwrap().as_deref(), Some("你好 JSH text"));
        clear_clipboard_text();
    }

    /// 把剪贴板清成空文本（测试收尾，避免 CF_HDROP 指向被删除的临时文件）。
    fn clear_clipboard_text() {
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return;
            }
            let _ = EmptyClipboard();
            let mem = GlobalAlloc(GMEM_MOVEABLE, 2);
            if !mem.is_null() {
                let ptr = GlobalLock(mem);
                if ptr.is_null() {
                    windows_sys::Win32::Foundation::GlobalFree(mem);
                } else {
                    (ptr as *mut u16).write_unaligned(0);
                    let _ = GlobalUnlock(mem);
                    if SetClipboardData(u32::from(CF_UNICODETEXT), mem).is_null() {
                        windows_sys::Win32::Foundation::GlobalFree(mem);
                    }
                }
            }
            CloseClipboard();
        }
    }
}
