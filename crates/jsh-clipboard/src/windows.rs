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
    GlobalFree, DRAGDROP_S_DROP, DV_E_FORMATETC, E_NOINTERFACE, E_NOTIMPL, E_POINTER, HGLOBAL,
    OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
};
use windows_sys::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Ole::{
    OleInitialize, OleUninitialize, CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY,
    DROPEFFECT_LINK, DROPEFFECT_NONE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, VK_LBUTTON,
};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHBindToParent, SHDoDragDrop};

/// 剪贴板可能被其它程序（资源管理器 / RDP 等）短暂占用：重试几次再报错。
fn open_clipboard_retry() -> Result<(), String> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(15));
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

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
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

const IID_IENUMFORMATETC: GUID = GUID {
    data1: 0x0000_0103,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

fn preferred_drop_effect_format() -> u16 {
    let name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
    unsafe { RegisterClipboardFormatW(name.as_ptr()) as u16 }
}

fn alloc_hglobal_bytes(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if mem.is_null() {
            return None;
        }
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            GlobalFree(mem);
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(mem);
        Some(mem)
    }
}

#[repr(C)]
struct EnumFormatEtcVtbl {
    query_interface:
        unsafe extern "system" fn(*mut EnumFormatEtc, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut EnumFormatEtc) -> u32,
    release: unsafe extern "system" fn(*mut EnumFormatEtc) -> u32,
    next: unsafe extern "system" fn(*mut EnumFormatEtc, u32, *mut FORMATETC, *mut u32) -> HRESULT,
    skip: unsafe extern "system" fn(*mut EnumFormatEtc, u32) -> HRESULT,
    reset: unsafe extern "system" fn(*mut EnumFormatEtc) -> HRESULT,
    clone: unsafe extern "system" fn(*mut EnumFormatEtc, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct EnumFormatEtc {
    vtbl: *const EnumFormatEtcVtbl,
    ref_count: AtomicU32,
    index: AtomicU32,
    formats: Vec<FORMATETC>,
}

static ENUM_FORMAT_ETC_VTBL: EnumFormatEtcVtbl = EnumFormatEtcVtbl {
    query_interface: enum_fmt_qi,
    add_ref: enum_fmt_add_ref,
    release: enum_fmt_release,
    next: enum_fmt_next,
    skip: enum_fmt_skip,
    reset: enum_fmt_reset,
    clone: enum_fmt_clone,
};

unsafe extern "system" fn enum_fmt_qi(
    this: *mut EnumFormatEtc,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    let iid = unsafe { &*riid };
    if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IENUMFORMATETC) {
        unsafe { *ppv = this as *mut c_void };
        unsafe { enum_fmt_add_ref(this) };
        S_OK
    } else {
        unsafe { *ppv = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn enum_fmt_add_ref(this: *mut EnumFormatEtc) -> u32 {
    unsafe { (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn enum_fmt_release(this: *mut EnumFormatEtc) -> u32 {
    let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this)) };
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn enum_fmt_next(
    this: *mut EnumFormatEtc,
    celt: u32,
    rgelt: *mut FORMATETC,
    pcelt_fetched: *mut u32,
) -> HRESULT {
    if rgelt.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*this };
    let mut fetched = 0u32;
    while fetched < celt {
        let idx = obj.index.load(Ordering::Relaxed) as usize;
        if idx >= obj.formats.len() {
            break;
        }
        obj.index.store((idx + 1) as u32, Ordering::Relaxed);
        unsafe { *rgelt.add(fetched as usize) = obj.formats[idx] };
        fetched += 1;
    }
    if !pcelt_fetched.is_null() {
        unsafe { *pcelt_fetched = fetched };
    }
    if fetched == celt { S_OK } else { S_FALSE }
}

unsafe extern "system" fn enum_fmt_skip(this: *mut EnumFormatEtc, celt: u32) -> HRESULT {
    let obj = unsafe { &*this };
    let next = (obj.index.load(Ordering::Relaxed) as usize).saturating_add(celt as usize);
    if next <= obj.formats.len() {
        obj.index.store(next as u32, Ordering::Relaxed);
        S_OK
    } else {
        obj.index.store(obj.formats.len() as u32, Ordering::Relaxed);
        S_FALSE
    }
}

unsafe extern "system" fn enum_fmt_reset(this: *mut EnumFormatEtc) -> HRESULT {
    unsafe { (*this).index.store(0, Ordering::Relaxed) };
    S_OK
}

unsafe extern "system" fn enum_fmt_clone(
    this: *mut EnumFormatEtc,
    ppenum: *mut *mut c_void,
) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*this };
    let cloned = Box::into_raw(Box::new(EnumFormatEtc {
        vtbl: &ENUM_FORMAT_ETC_VTBL,
        ref_count: AtomicU32::new(1),
        index: AtomicU32::new(obj.index.load(Ordering::Relaxed)),
        formats: obj.formats.clone(),
    }));
    unsafe { *ppenum = cloned as *mut c_void };
    S_OK
}

#[repr(C)]
struct DataObjectVtbl {
    query_interface:
        unsafe extern "system" fn(*mut HdropDataObject, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut HdropDataObject) -> u32,
    release: unsafe extern "system" fn(*mut HdropDataObject) -> u32,
    get_data: unsafe extern "system" fn(
        *mut HdropDataObject,
        *const FORMATETC,
        *mut STGMEDIUM,
    ) -> HRESULT,
    get_data_here: unsafe extern "system" fn(
        *mut HdropDataObject,
        *const FORMATETC,
        *mut STGMEDIUM,
    ) -> HRESULT,
    query_get_data: unsafe extern "system" fn(*mut HdropDataObject, *const FORMATETC) -> HRESULT,
    get_canonical_format_etc: unsafe extern "system" fn(
        *mut HdropDataObject,
        *const FORMATETC,
        *mut FORMATETC,
    ) -> HRESULT,
    set_data: unsafe extern "system" fn(
        *mut HdropDataObject,
        *const FORMATETC,
        *const STGMEDIUM,
        i32,
    ) -> HRESULT,
    enum_format_etc:
        unsafe extern "system" fn(*mut HdropDataObject, u32, *mut *mut c_void) -> HRESULT,
    d_advise: unsafe extern "system" fn(
        *mut HdropDataObject,
        *const FORMATETC,
        u32,
        *mut c_void,
        *mut u32,
    ) -> HRESULT,
    d_unadvise: unsafe extern "system" fn(*mut HdropDataObject, u32) -> HRESULT,
    enum_d_advise: unsafe extern "system" fn(*mut HdropDataObject, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct HdropDataObject {
    vtbl: *const DataObjectVtbl,
    ref_count: AtomicU32,
    hdrop_bytes: Vec<u8>,
    pref_effect_fmt: u16,
}

static DATA_OBJECT_VTBL: DataObjectVtbl = DataObjectVtbl {
    query_interface: data_obj_qi,
    add_ref: data_obj_add_ref,
    release: data_obj_release,
    get_data: data_obj_get_data,
    get_data_here: data_obj_get_data_here,
    query_get_data: data_obj_query_get_data,
    get_canonical_format_etc: data_obj_get_canonical,
    set_data: data_obj_set_data,
    enum_format_etc: data_obj_enum_format_etc,
    d_advise: data_obj_d_advise,
    d_unadvise: data_obj_d_unadvise,
    enum_d_advise: data_obj_enum_d_advise,
};

impl HdropDataObject {
    fn new(paths: &[String]) -> *mut Self {
        Box::into_raw(Box::new(Self {
            vtbl: &DATA_OBJECT_VTBL,
            ref_count: AtomicU32::new(1),
            hdrop_bytes: build_hdrop(paths),
            pref_effect_fmt: preferred_drop_effect_format(),
        }))
    }

    fn supports(&self, fmt: &FORMATETC) -> bool {
        let ok_aspect = fmt.dwAspect == DVASPECT_CONTENT;
        let ok_tymed = (fmt.tymed & (TYMED_HGLOBAL as u32)) != 0;
        let ok_cf = fmt.cfFormat == CF_HDROP
            || (self.pref_effect_fmt != 0 && fmt.cfFormat == self.pref_effect_fmt);
        ok_aspect && ok_tymed && ok_cf
    }
}

unsafe extern "system" fn data_obj_qi(
    this: *mut HdropDataObject,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    let iid = unsafe { &*riid };
    if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IDATAOBJECT) {
        unsafe { *ppv = this as *mut c_void };
        unsafe { data_obj_add_ref(this) };
        S_OK
    } else {
        unsafe { *ppv = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn data_obj_add_ref(this: *mut HdropDataObject) -> u32 {
    unsafe { (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn data_obj_release(this: *mut HdropDataObject) -> u32 {
    let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this)) };
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn data_obj_query_get_data(
    this: *mut HdropDataObject,
    pformatetc: *const FORMATETC,
) -> HRESULT {
    if pformatetc.is_null() {
        return E_POINTER;
    }
    if unsafe { (*this).supports(&*pformatetc) } {
        S_OK
    } else {
        DV_E_FORMATETC
    }
}

unsafe extern "system" fn data_obj_get_data(
    this: *mut HdropDataObject,
    pformatetc: *const FORMATETC,
    pmedium: *mut STGMEDIUM,
) -> HRESULT {
    if pformatetc.is_null() || pmedium.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*this };
    let fmt = unsafe { &*pformatetc };
    if !obj.supports(fmt) {
        return DV_E_FORMATETC;
    }
    let mem = if fmt.cfFormat == CF_HDROP {
        alloc_hglobal_bytes(&obj.hdrop_bytes)
    } else {
        alloc_hglobal_bytes(&DROPEFFECT_COPY.to_le_bytes())
    };
    let Some(hglobal) = mem else {
        return DV_E_FORMATETC;
    };
    unsafe {
        *pmedium = STGMEDIUM {
            tymed: TYMED_HGLOBAL as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: std::ptr::null_mut(),
        };
    }
    S_OK
}

unsafe extern "system" fn data_obj_get_data_here(
    _this: *mut HdropDataObject,
    _pformatetc: *const FORMATETC,
    _pmedium: *mut STGMEDIUM,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn data_obj_get_canonical(
    _this: *mut HdropDataObject,
    _pformatect_in: *const FORMATETC,
    pformatetc_out: *mut FORMATETC,
) -> HRESULT {
    if !pformatetc_out.is_null() {
        unsafe { (*pformatetc_out).ptd = std::ptr::null_mut() };
    }
    E_NOTIMPL
}

unsafe extern "system" fn data_obj_set_data(
    _this: *mut HdropDataObject,
    _pformatetc: *const FORMATETC,
    _pmedium: *const STGMEDIUM,
    _f_release: i32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn data_obj_enum_format_etc(
    this: *mut HdropDataObject,
    dw_direction: u32,
    ppenum_format_etc: *mut *mut c_void,
) -> HRESULT {
    const DATADIR_GET: u32 = 1;
    if ppenum_format_etc.is_null() {
        return E_POINTER;
    }
    if dw_direction != DATADIR_GET {
        unsafe { *ppenum_format_etc = std::ptr::null_mut() };
        return E_NOTIMPL;
    }
    let obj = unsafe { &*this };
    let mut formats = vec![FORMATETC {
        cfFormat: CF_HDROP,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    }];
    if obj.pref_effect_fmt != 0 {
        formats.push(FORMATETC {
            cfFormat: obj.pref_effect_fmt,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        });
    }
    let enumerator = Box::into_raw(Box::new(EnumFormatEtc {
        vtbl: &ENUM_FORMAT_ETC_VTBL,
        ref_count: AtomicU32::new(1),
        index: AtomicU32::new(0),
        formats,
    }));
    unsafe { *ppenum_format_etc = enumerator as *mut c_void };
    S_OK
}

unsafe extern "system" fn data_obj_d_advise(
    _this: *mut HdropDataObject,
    _pformatetc: *const FORMATETC,
    _advf: u32,
    _padv_sink: *mut c_void,
    _pdw_connection: *mut u32,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn data_obj_d_unadvise(
    _this: *mut HdropDataObject,
    _dw_connection: u32,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn data_obj_enum_d_advise(
    _this: *mut HdropDataObject,
    _ppenum_advise: *mut *mut c_void,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

const IID_ISHELLFOLDER: GUID = GUID {
    data1: 0x0002_14E6,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

/// 通过 Windows 原生 Shell API (`SHBindToParent` + `IShellFolder::GetUIObjectOf`) 获取
/// 与资源管理器自身拖出文件完全相同的官方 `CIDLDataObj`（自带完整跨进程 COM 封送、
/// `CF_HDROP`、`Shell IDList Array`、`DragImageBits` 等全部格式）。
unsafe fn create_shell_ui_data_object(files: &[String]) -> Option<*mut c_void> {
    #[repr(C)]
    struct IShellFolderVtbl {
        _qi: *const c_void,
        _addref: *const c_void,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        _parse: *const c_void,
        _enum: *const c_void,
        _bind_obj: *const c_void,
        _bind_st: *const c_void,
        _cmp: *const c_void,
        _create_view: *const c_void,
        _get_attrs: *const c_void,
        get_ui_object_of: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            u32,
            *const *const ITEMIDLIST,
            *const GUID,
            *mut u32,
            *mut *mut c_void,
        ) -> HRESULT,
    }

    let first = files.first()?;
    let first_parent = std::path::Path::new(first).parent()?;
    // 仅当所有文件位于同一父目录时使用单次 GetUIObjectOf（文件面板拖出天然满足）。
    if !files
        .iter()
        .all(|f| std::path::Path::new(f).parent() == Some(first_parent))
    {
        return None;
    }

    let mut full_pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(files.len());
    let mut child_pidls: Vec<*const ITEMIDLIST> = Vec::with_capacity(files.len());
    let mut parent_folder: *mut c_void = std::ptr::null_mut();

    for f in files {
        let wide: Vec<u16> = f.encode_utf16().chain(std::iter::once(0)).collect();
        let pidl = unsafe { ILCreateFromPathW(wide.as_ptr()) };
        if pidl.is_null() {
            continue;
        }
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        let mut folder: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            SHBindToParent(
                pidl as *const _,
                &IID_ISHELLFOLDER,
                &mut folder,
                &mut child,
            )
        };
        if hr < 0 || folder.is_null() || child.is_null() {
            unsafe { ILFree(pidl as *const _) };
            if !folder.is_null() {
                unsafe { com_release(folder) };
            }
            continue;
        }
        if parent_folder.is_null() {
            parent_folder = folder;
        } else {
            unsafe { com_release(folder) };
        }
        full_pidls.push(pidl);
        child_pidls.push(child as *const ITEMIDLIST);
    }

    let mut data_obj: *mut c_void = std::ptr::null_mut();
    if !parent_folder.is_null() && !child_pidls.is_empty() {
        let vtbl = unsafe { *(parent_folder as *const *const IShellFolderVtbl) };
        let hr = unsafe {
            ((*vtbl).get_ui_object_of)(
                parent_folder,
                std::ptr::null_mut(),
                child_pidls.len() as u32,
                child_pidls.as_ptr(),
                &IID_IDATAOBJECT,
                std::ptr::null_mut(),
                &mut data_obj,
            )
        };
        if hr < 0 {
            data_obj = std::ptr::null_mut();
        }
    }
    if !parent_folder.is_null() {
        unsafe { com_release(parent_folder) };
    }
    for p in full_pidls {
        unsafe { ILFree(p as *const _) };
    }
    if data_obj.is_null() {
        None
    } else {
        Some(data_obj)
    }
}

/// 发起 Windows 原生 OLE 文件拖出（优先使用 Shell `IShellFolder::GetUIObjectOf` 构造的官方
/// `CIDLDataObj`，跨目录混合时回退 `HdropDataObject`）。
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

        let data_obj = create_shell_ui_data_object(&files)
            .unwrap_or_else(|| HdropDataObject::new(&files) as *mut c_void);
        // 释放窗口在 WM_LBUTTONDOWN 时持有的鼠标捕获，避免 OLE 拖放立即中止或无法跨窗跟踪。
        ReleaseCapture();
        let mut effect: DROPEFFECT = DROPEFFECT_NONE;
        // 使用 Windows Shell 官方 SHDoDragDrop（Vista / Win10 / Win11 通用，pdsrc=NULL 由系统自动提供
        // 标准 IDropSource 与原生文件拖拽预览图，避免自定义 DropSource 在跨进程时的光标/封送异常）。
        let drag_hr = SHDoDragDrop(
            std::ptr::null_mut(),
            data_obj,
            std::ptr::null_mut(),
            DROPEFFECT_COPY | DROPEFFECT_LINK,
            &mut effect,
        );
        com_release(data_obj);

        if drag_hr < 0 {
            return Err(format!("SHDoDragDrop 失败: 0x{:08x}", drag_hr as u32));
        }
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

    #[test]
    fn hdrop_data_object_serves_valid_cf_hdrop_and_preferred_effect() {
        let dir = std::env::temp_dir().join(format!("jsh_ole_hdrop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("drag_me_中文.txt");
        std::fs::write(&f, b"hello drag").unwrap();
        let paths = vec![f.to_string_lossy().to_string()];
        unsafe {
            let obj = HdropDataObject::new(&paths);
            let fmt = FORMATETC {
                cfFormat: CF_HDROP,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT,
                lindex: -1,
                tymed: TYMED_HGLOBAL as u32,
            };
            assert_eq!(data_obj_query_get_data(obj, &fmt), S_OK);
            let mut med: STGMEDIUM = std::mem::zeroed();
            assert_eq!(data_obj_get_data(obj, &fmt, &mut med), S_OK);
            assert_eq!(med.tymed, TYMED_HGLOBAL as u32);
            let hglobal = med.u.hGlobal;
            let ptr = GlobalLock(hglobal);
            assert!(!ptr.is_null());
            let len = GlobalSize(hglobal);
            let bytes = std::slice::from_raw_parts(ptr as *const u8, len);
            assert_eq!(parse_hdrop(bytes), paths);
            let _ = GlobalUnlock(hglobal);
            GlobalFree(hglobal);
            data_obj_release(obj);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_drop_target_accepts_hdrop_data_object() {
        use windows_sys::Win32::Foundation::POINTL;
        use windows_sys::Win32::UI::Shell::SHGetDesktopFolder;
        const IID_IDROPTARGET: GUID = GUID {
            data1: 0x0000_0122,
            data2: 0x0000,
            data3: 0x0000,
            data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
        };
        #[repr(C)]
        struct IShellFolderVtbl {
            _qi: *const c_void,
            _addref: *const c_void,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            _parse: *const c_void,
            _enum: *const c_void,
            _bind_obj: *const c_void,
            _bind_st: *const c_void,
            _cmp: *const c_void,
            create_view_object: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT,
        }
        #[repr(C)]
        struct IDropTargetVtbl {
            _qi: *const c_void,
            _addref: *const c_void,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            drag_enter: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                u32,
                POINTL,
                *mut DROPEFFECT,
            ) -> HRESULT,
            _drag_over: *const c_void,
            drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        }

        let dir = std::env::temp_dir().join(format!("jsh_desktop_dt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("drag_desktop.txt");
        std::fs::write(&f, b"hello desktop").unwrap();
        let paths = vec![f.to_string_lossy().to_string()];

        unsafe {
            let ole_hr = OleInitialize(std::ptr::null());
            assert!(ole_hr == S_OK || ole_hr == S_FALSE);
            let mut desktop: *mut c_void = std::ptr::null_mut();
            let hr = SHGetDesktopFolder(&mut desktop);
            assert!(hr >= 0 && !desktop.is_null(), "SHGetDesktopFolder hr=0x{:08x}", hr as u32);
            let sf_vtbl = *(desktop as *const *const IShellFolderVtbl);
            let mut drop_target: *mut c_void = std::ptr::null_mut();
            let hr2 = ((*sf_vtbl).create_view_object)(
                desktop,
                std::ptr::null_mut(),
                &IID_IDROPTARGET,
                &mut drop_target,
            );
            assert!(hr2 >= 0 && !drop_target.is_null(), "CreateViewObject(IDropTarget) hr=0x{:08x}", hr2 as u32);

            let obj = create_shell_ui_data_object(&paths).expect("create_shell_ui_data_object");
            let dt_vtbl = *(drop_target as *const *const IDropTargetVtbl);
            let mut effect: DROPEFFECT = DROPEFFECT_COPY | DROPEFFECT_LINK;
            let enter_hr = ((*dt_vtbl).drag_enter)(
                drop_target,
                obj,
                0x0001, // MK_LBUTTON
                POINTL { x: 100, y: 100 },
                &mut effect,
            );
            let _ = ((*dt_vtbl).drag_leave)(drop_target);
            eprintln!("DESKTOP_DRAG_ENTER(ShellCIDLDataObj) hr=0x{:08x} effect={}", enter_hr as u32, effect);

            com_release(obj);
            com_release(drop_target);
            com_release(desktop);
            OleUninitialize();
            assert!(enter_hr >= 0, "DragEnter failed: 0x{:08x}", enter_hr as u32);
            assert_ne!(effect, DROPEFFECT_NONE, "Desktop rejected HdropDataObject with DROPEFFECT_NONE!");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
