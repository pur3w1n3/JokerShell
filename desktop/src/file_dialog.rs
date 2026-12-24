//! Blocking native file dialogs (no UI framework dependency).
//!
//! Windows uses raw `comdlg32`/`shell32`/`ole32` FFI (`GetOpenFileNameW`,
//! `GetSaveFileNameW`, `SHBrowseForFolderW`); macOS uses `osascript`;
//! Linux prefers `zenity` and falls back to `kdialog` with an explicit error
//! when neither is installed. A thread-local test picker can be injected so
//! selftest can exercise every call site without opening native dialogs.

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    pub patterns: Vec<String>,
}

impl FileFilter {
    pub fn new(name: &str, patterns: &[&str]) -> Self {
        Self {
            name: name.to_string(),
            patterns: patterns.iter().map(|p| (*p).to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDialogRequest {
    PickFile {
        title: String,
        filters: Vec<FileFilter>,
    },
    SaveFile {
        title: String,
        default_name: String,
        filters: Vec<FileFilter>,
    },
    PickFolder {
        title: String,
    },
}

pub type FilePickerFn = dyn Fn(FileDialogRequest) -> Result<Option<PathBuf>, String>;

pub type MultiFilePickerFn = dyn Fn() -> Result<Vec<PathBuf>, String>;

thread_local! {
    static TEST_PICKER: std::cell::RefCell<Option<std::rc::Rc<FilePickerFn>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_MULTI_PICKER: std::cell::RefCell<Option<std::rc::Rc<MultiFilePickerFn>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install/clear a fake native multi-file picker for selftest.
pub fn set_test_multi_picker(
    picker: Option<std::rc::Rc<MultiFilePickerFn>>,
) -> Option<std::rc::Rc<MultiFilePickerFn>> {
    TEST_MULTI_PICKER.with(|cell| cell.replace(picker))
}

/// Install/clear a fake native picker for selftest (returns the previous one).
pub fn set_test_picker(
    picker: Option<std::rc::Rc<FilePickerFn>>,
) -> Option<std::rc::Rc<FilePickerFn>> {
    TEST_PICKER.with(|cell| cell.replace(picker))
}

pub fn has_test_picker() -> bool {
    TEST_PICKER.with(|cell| cell.borrow().is_some())
}

fn dispatch(request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
    let injected = TEST_PICKER.with(|cell| cell.borrow().clone());
    if let Some(picker) = injected {
        return picker(request);
    }
    native_dispatch(request)
}

pub fn pick_file(title: &str, filters: &[FileFilter]) -> Result<Option<PathBuf>, String> {
    dispatch(FileDialogRequest::PickFile {
        title: clean_text(title),
        filters: effective_filters(filters),
    })
}

/// 原生多选文件（Windows 使用 OFN_ALLOWMULTISELECT；其他平台回退单选；测试注入优先）。
pub fn pick_files(title: &str, filters: &[FileFilter]) -> Result<Vec<PathBuf>, String> {
    let injected = TEST_MULTI_PICKER.with(|cell| cell.borrow().clone());
    if let Some(picker) = injected {
        return picker();
    }
    // 保留了单选 fake picker：回退为单选结果，兼容已有测试/调用方。
    if has_test_picker() {
        return pick_file(title, filters).map(|p| p.into_iter().collect());
    }
    #[cfg(windows)]
    {
        return native::run_multi_dialog(title, filters);
    }
    #[allow(unreachable_code)]
    pick_file(title, filters).map(|p| p.into_iter().collect())
}

pub fn save_file(
    title: &str,
    default_name: &str,
    filters: &[FileFilter],
) -> Result<Option<PathBuf>, String> {
    dispatch(FileDialogRequest::SaveFile {
        title: clean_text(title),
        default_name: clean_text(default_name),
        filters: effective_filters(filters),
    })
}

pub fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
    dispatch(FileDialogRequest::PickFolder {
        title: clean_text(title),
    })
}

/// Strip NUL/control characters that would corrupt Win32/UTF-16 strings or
/// command-line prompts.
fn clean_text(raw: &str) -> String {
    raw.chars()
        .map(|c| if c == '\0' || c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn effective_filters(filters: &[FileFilter]) -> Vec<FileFilter> {
    let cleaned: Vec<FileFilter> = filters
        .iter()
        .map(|f| {
            let name = clean_text(&f.name);
            let patterns: Vec<String> = f
                .patterns
                .iter()
                .map(|p| clean_text(p))
                .filter(|p| !p.is_empty())
                .collect();
            let name = if name.is_empty() {
                "文件".to_string()
            } else {
                name
            };
            let patterns = if patterns.is_empty() {
                vec!["*".to_string()]
            } else {
                patterns
            };
            FileFilter { name, patterns }
        })
        .collect();
    if cleaned.is_empty() {
        vec![FileFilter::new("所有文件", &["*.*"])]
    } else {
        cleaned
    }
}

/// Default extension for the save dialog derived from the first filter
/// pattern (e.g. `*.json` -> `json`); no leading dot.
fn default_extension(filters: &[FileFilter]) -> Option<String> {
    let f = effective_filters(filters).into_iter().next()?;
    for pat in &f.patterns {
        let p = pat.trim().trim_start_matches('*').trim_start_matches('.');
        if !p.is_empty() && !p.contains('*') && !p.contains('?') && !p.contains(';') {
            return Some(clean_text(p));
        }
    }
    None
}

/// Encode Windows `OPENFILENAMEW.lpstrFilter` (`Name\0pattern;pattern\0...\0\0`).
fn encode_win_filter(filters: &[FileFilter]) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::new();
    for f in effective_filters(filters) {
        let name = clean_text(&f.name);
        let patterns = f
            .patterns
            .iter()
            .map(|p| clean_text(p))
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(";");
        out.extend(name.encode_utf16());
        out.push(0);
        out.extend(patterns.encode_utf16());
        out.push(0);
    }
    // Extra NUL terminates the double-NUL-separated filter pairs.
    out.push(0);
    out
}

#[cfg(windows)]
mod native {
    use super::{clean_text, default_extension, encode_win_filter, FileDialogRequest, FileFilter};
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut c_void,
        h_instance: *mut c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *mut c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: *mut c_void,
        pidl_root: *mut c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lpfn: *mut c_void,
        l_param: isize,
        i_image: i32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
        fn GetSaveFileNameW(ofn: *mut OpenFileNameW) -> i32;
        fn CommDlgExtendedError() -> u32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListW(pidl: *const c_void, path: *mut u16) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
        fn CoTaskMemFree(ptr: *mut c_void);
    }

    const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
    const OFN_HIDEREADONLY: u32 = 0x0000_0004;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_EXPLORER: u32 = 0x0008_0000;
    const OFN_DONTADDTORECENT: u32 = 0x0200_0000;

    const BIF_RETURNONLYFSDIRS: u32 = 0x0001;
    const BIF_EDITBOX: u32 = 0x0010;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0040;

    fn wide_z(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_wide_os(buf: &[u16]) -> Option<OsString> {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if end == 0 {
            return None;
        }
        Some(OsString::from_wide(&buf[..end]))
    }

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Self {
            // S_OK = 0, S_FALSE = 1; negative HRESULT means already initialized
            // with another apartment model or failure — do not uninitialize.
            let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), 0x2) };
            Self {
                should_uninit: hr == 0 || hr == 1,
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn run_file_dialog(
        title: &str,
        filters: &[FileFilter],
        default_name: Option<&str>,
        save: bool,
    ) -> Result<Option<PathBuf>, String> {
        let _com = ComGuard::init();
        let filter = encode_win_filter(filters);
        let title_w = wide_z(&clean_text(title));
        let def_ext = if save {
            default_extension(filters).map(|e| wide_z(&e))
        } else {
            None
        };
        let mut file_buf = vec![0u16; 32_768];
        if let Some(name) = default_name {
            let clean = clean_text(name);
            if !clean.is_empty() {
                let mut encoded: Vec<u16> = clean.encode_utf16().collect();
                encoded.truncate(file_buf.len().saturating_sub(1));
                file_buf[..encoded.len()].copy_from_slice(&encoded);
            }
        }
        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: std::ptr::null_mut(),
            h_instance: std::ptr::null_mut(),
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: file_buf.as_mut_ptr(),
            n_max_file: file_buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title_w.as_ptr(),
            flags: if save {
                OFN_EXPLORER
                    | OFN_OVERWRITEPROMPT
                    | OFN_PATHMUSTEXIST
                    | OFN_NOCHANGEDIR
                    | OFN_HIDEREADONLY
                    | OFN_DONTADDTORECENT
            } else {
                OFN_EXPLORER
                    | OFN_FILEMUSTEXIST
                    | OFN_PATHMUSTEXIST
                    | OFN_NOCHANGEDIR
                    | OFN_HIDEREADONLY
                    | OFN_DONTADDTORECENT
            },
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: def_ext.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            l_cust_data: 0,
            lpfn_hook: std::ptr::null_mut(),
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };
        let ok = unsafe {
            if save {
                GetSaveFileNameW(&mut ofn)
            } else {
                GetOpenFileNameW(&mut ofn)
            }
        };
        if ok == 0 {
            let err = unsafe { CommDlgExtendedError() };
            if err == 0 {
                return Ok(None);
            }
            return Err(format!("文件对话框失败（Win32 错误码 0x{err:08X}）"));
        }
        Ok(read_wide_os(&file_buf).map(PathBuf::from))
    }

    fn run_folder_dialog(title: &str) -> Result<Option<PathBuf>, String> {
        let _com = ComGuard::init();
        let title_w = wide_z(&clean_text(title));
        let mut display = vec![0u16; 260];
        let mut bi = BrowseInfoW {
            hwnd_owner: std::ptr::null_mut(),
            pidl_root: std::ptr::null_mut(),
            psz_display_name: display.as_mut_ptr(),
            lpsz_title: title_w.as_ptr(),
            ul_flags: BIF_RETURNONLYFSDIRS | BIF_EDITBOX | BIF_NEWDIALOGSTYLE,
            lpfn: std::ptr::null_mut(),
            l_param: 0,
            i_image: 0,
        };
        let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
        if pidl.is_null() {
            return Ok(None);
        }
        let mut path_buf = vec![0u16; 32_768];
        let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
        unsafe { CoTaskMemFree(pidl) };
        if ok == 0 {
            return Ok(None);
        }
        let end = path_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(path_buf.len());
        if end == 0 {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(OsString::from_wide(&path_buf[..end]))))
    }

    pub(super) fn run_multi_dialog(
        title: &str,
        filters: &[FileFilter],
    ) -> Result<Vec<PathBuf>, String> {
        const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;
        let _com = ComGuard::init();
        let filter = encode_win_filter(filters);
        let title_w = wide_z(&clean_text(title));
        let mut file_buf = vec![0u16; 65_536];
        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: std::ptr::null_mut(),
            h_instance: std::ptr::null_mut(),
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: file_buf.as_mut_ptr(),
            n_max_file: file_buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title_w.as_ptr(),
            flags: OFN_EXPLORER
                | OFN_ALLOWMULTISELECT
                | OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_NOCHANGEDIR
                | OFN_HIDEREADONLY
                | OFN_DONTADDTORECENT,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: std::ptr::null(),
            l_cust_data: 0,
            lpfn_hook: std::ptr::null_mut(),
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            let err = unsafe { CommDlgExtendedError() };
            if err == 0 {
                return Ok(Vec::new());
            }
            return Err(format!("文件对话框失败（Win32 错误 0x{err:08X}）"));
        }
        // 多选结果：目录\0文件名1\0文件名2\0...\0\0；单选：完整路径\0\0
        let max = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
        if max == 0 {
            return Ok(Vec::new());
        }
        let first = OsString::from_wide(&file_buf[..max])
            .to_string_lossy()
            .to_string();
        let mut idx = max + 1;
        let mut names: Vec<String> = Vec::new();
        while idx < file_buf.len() && file_buf[idx] != 0 {
            let start = idx;
            while idx < file_buf.len() && file_buf[idx] != 0 {
                idx += 1;
            }
            names.push(
                OsString::from_wide(&file_buf[start..idx])
                    .to_string_lossy()
                    .to_string(),
            );
            idx += 1;
        }
        if names.is_empty() {
            return Ok(vec![PathBuf::from(first)]);
        }
        let dir = PathBuf::from(first);
        Ok(names.into_iter().map(|n| dir.join(n)).collect())
    }

    pub(super) fn dispatch(request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
        match request {
            FileDialogRequest::PickFile { title, filters } => {
                run_file_dialog(&title, &filters, None, false)
            }
            FileDialogRequest::SaveFile {
                title,
                default_name,
                filters,
            } => run_file_dialog(&title, &filters, Some(&default_name), true),
            FileDialogRequest::PickFolder { title } => run_folder_dialog(&title),
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use super::{clean_text, FileDialogRequest};
    use std::path::PathBuf;
    use std::process::Command;

    fn applescript_quote(raw: &str) -> String {
        let clean = clean_text(raw);
        format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
    }

    fn run_osascript(script: &str) -> Result<Option<PathBuf>, String> {
        let out = Command::new("osascript")
            .args(["-e", script])
            .output()
            .map_err(|e| format!("无法启动 osascript：{e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() {
            if stdout.is_empty() {
                return Ok(None);
            }
            return Ok(Some(PathBuf::from(stdout)));
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.to_ascii_lowercase().contains("cancel")
            || stderr.to_ascii_lowercase().contains("用户已取消")
            || stderr.contains("(-128)")
        {
            Ok(None)
        } else if stderr.is_empty() {
            Err("osascript 文件对话框失败".into())
        } else {
            Err(format!("osascript 文件对话框失败：{stderr}"))
        }
    }

    pub(super) fn dispatch(request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
        match request {
            FileDialogRequest::PickFile { title, .. } => {
                let script = format!(
                    "POSIX path of (choose file with prompt {})",
                    applescript_quote(&title)
                );
                run_osascript(&script)
            }
            FileDialogRequest::SaveFile {
                title,
                default_name,
                ..
            } => {
                let script = format!(
                    "POSIX path of (choose file name with prompt {} default name {})",
                    applescript_quote(&title),
                    applescript_quote(&default_name)
                );
                run_osascript(&script)
            }
            FileDialogRequest::PickFolder { title } => {
                let script = format!(
                    "POSIX path of (choose folder with prompt {})",
                    applescript_quote(&title)
                );
                run_osascript(&script)
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
mod native {
    use super::{clean_text, effective_filters, FileDialogRequest, FileFilter};
    use std::path::PathBuf;
    use std::process::{Command, Output};

    fn zenity_available() -> bool {
        Command::new("zenity")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn kdialog_available() -> bool {
        Command::new("kdialog")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn filter_pairs(filters: &[FileFilter]) -> Vec<(String, String)> {
        effective_filters(filters)
            .into_iter()
            .map(|f| {
                let patterns = f
                    .patterns
                    .iter()
                    .map(|p| clean_text(p))
                    .collect::<Vec<_>>()
                    .join(" ");
                (clean_text(&f.name), patterns)
            })
            .collect()
    }

    fn zenity_args(request: &FileDialogRequest) -> Vec<String> {
        let mut args = vec!["--file-selection".to_string()];
        match request {
            FileDialogRequest::PickFile { title, filters } => {
                args.push(format!("--title={}", clean_text(title)));
                for (name, pats) in filter_pairs(filters) {
                    args.push(format!("--file-filter={name} | {pats}"));
                }
            }
            FileDialogRequest::SaveFile {
                title,
                default_name,
                filters,
            } => {
                args.push("--save".into());
                args.push("--confirm-overwrite".into());
                args.push(format!("--title={}", clean_text(title)));
                if !default_name.trim().is_empty() {
                    args.push(format!("--filename={}", clean_text(default_name)));
                }
                for (name, pats) in filter_pairs(filters) {
                    args.push(format!("--file-filter={name} | {pats}"));
                }
            }
            FileDialogRequest::PickFolder { title } => {
                args.push("--directory".into());
                args.push(format!("--title={}", clean_text(title)));
            }
        }
        args
    }

    fn kdialog_args(request: &FileDialogRequest) -> Vec<String> {
        let mut args = Vec::new();
        match request {
            FileDialogRequest::PickFile { title, filters } => {
                args.push("--title".into());
                args.push(clean_text(title));
                args.push("--getopenfilename".into());
                args.push(".".into());
                let pats = filter_pairs(filters)
                    .into_iter()
                    .flat_map(|(_, p)| p.split_whitespace().map(str::to_string).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
                    .join(" ");
                args.push(if pats.is_empty() { "*".into() } else { pats });
            }
            FileDialogRequest::SaveFile {
                title,
                default_name,
                filters,
            } => {
                args.push("--title".into());
                args.push(clean_text(title));
                args.push("--getsavefilename".into());
                args.push(if default_name.trim().is_empty() {
                    ".".into()
                } else {
                    clean_text(default_name)
                });
                let pats = filter_pairs(filters)
                    .into_iter()
                    .flat_map(|(_, p)| p.split_whitespace().map(str::to_string).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
                    .join(" ");
                args.push(if pats.is_empty() { "*".into() } else { pats });
            }
            FileDialogRequest::PickFolder { title } => {
                args.push("--title".into());
                args.push(clean_text(title));
                args.push("--getexistingdirectory".into());
                args.push(".".into());
            }
        }
        args
    }

    fn run_tool(program: &str, args: &[String]) -> Result<Option<PathBuf>, String> {
        let output: Output = Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("无法启动 {program}：{e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() {
            if stdout.is_empty() {
                return Ok(None);
            }
            return Ok(Some(PathBuf::from(stdout)));
        }
        // zenity/kdialog return 1 (or 252 for some zenity builds) on cancel.
        let code = output.status.code().unwrap_or(-1);
        if stdout.is_empty() && matches!(code, 1 | 5 | 252) {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stdout.is_empty() {
            Err(format!(
                "{program} 文件对话框失败（退出码 {code}{}）",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!("：{stderr}")
                }
            ))
        } else {
            Err(format!("{program} 返回了异常输出：{stdout}"))
        }
    }

    pub(super) fn dispatch(request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
        if zenity_available() {
            let args = zenity_args(&request);
            return run_tool("zenity", &args);
        }
        if kdialog_available() {
            let args = kdialog_args(&request);
            return run_tool("kdialog", &args);
        }
        Err("未找到 zenity 或 kdialog，无法打开原生文件对话框；请安装 zenity（GNOME）或 kdialog（KDE）".into())
    }
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd"
)))]
mod native {
    use super::FileDialogRequest;
    use std::path::PathBuf;

    pub(super) fn dispatch(_request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
        Err("当前平台暂不支持原生文件对话框".into())
    }
}

fn native_dispatch(request: FileDialogRequest) -> Result<Option<PathBuf>, String> {
    native::dispatch(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_encoding_is_double_nul_terminated() {
        let filters = vec![
            FileFilter::new("JSON 文件", &["*.json", "*.jsonc"]),
            FileFilter::new("所有文件", &["*.*"]),
        ];
        let encoded = encode_win_filter(&filters);
        let expected: Vec<u16> = "JSON 文件\0*.json;*.jsonc\0所有文件\0*.*\0\0"
            .encode_utf16()
            .collect();
        assert_eq!(encoded, expected);
        assert_eq!(
            encoded.iter().rev().take(2).collect::<Vec<_>>(),
            vec![&0, &0]
        );
    }

    #[test]
    fn empty_filters_get_default_all_files_pair() {
        let encoded = encode_win_filter(&[]);
        let expected: Vec<u16> = "所有文件\0*.*\0\0".encode_utf16().collect();
        assert_eq!(encoded, expected);
    }

    #[test]
    fn filter_cleaning_strips_nul_and_control_chars() {
        let f = FileFilter::new("Bad\0Name\n", &["*.json\0", " "]);
        let cleaned = effective_filters(&[f]);
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].name, "Bad Name");
        assert_eq!(cleaned[0].patterns, vec!["*.json".to_string()]);
        assert_eq!(clean_text(" a\u{0007}b "), "a b");
    }

    #[test]
    fn default_extension_from_first_pattern() {
        assert_eq!(
            default_extension(&[FileFilter::new("JSON", &["*.json", "*.jsonc"])]),
            Some("json".to_string())
        );
        assert_eq!(default_extension(&[FileFilter::new("All", &["*.*"])]), None);
        assert_eq!(
            default_extension(&[FileFilter::new("PNG", &["*.png"])]),
            Some("png".to_string())
        );
    }

    #[test]
    fn fake_picker_injection_dispatch_and_cancel() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let seen: Rc<RefCell<Vec<FileDialogRequest>>> = Rc::new(RefCell::new(Vec::new()));
        let seen2 = seen.clone();
        let prev = set_test_picker(Some(Rc::new(move |req| {
            seen2.borrow_mut().push(req.clone());
            match req {
                FileDialogRequest::PickFile { title, .. } if title == "cancel" => Ok(None),
                FileDialogRequest::PickFile { .. } => Ok(Some(PathBuf::from("C:/tmp/picked.json"))),
                FileDialogRequest::SaveFile { default_name, .. } => {
                    Ok(Some(PathBuf::from(format!("C:/tmp/{default_name}"))))
                }
                FileDialogRequest::PickFolder { .. } => Ok(Some(PathBuf::from("C:/tmp"))),
            }
        })));
        let picked = pick_file("choose", &[FileFilter::new("JSON", &["*.json"])]);
        assert_eq!(picked, Ok(Some(PathBuf::from("C:/tmp/picked.json"))));
        assert_eq!(pick_file("cancel", &[]), Ok(None));
        assert_eq!(
            save_file("save", "export.json", &[]),
            Ok(Some(PathBuf::from("C:/tmp/export.json")))
        );
        assert_eq!(pick_folder("dir"), Ok(Some(PathBuf::from("C:/tmp"))));
        assert_eq!(seen.borrow().len(), 4);
        set_test_picker(prev);
        assert!(!has_test_picker());
    }
}
