//! MCP 服务端工具的后端实现。
//!
//! 所有动作都复用 Tauri 命令层抽出的 `*_impl`（`commands.rs` / `smb.rs` /
//! `server_mod.rs`）与 `AppRuntime` / `AppStore` 服务，不复制一套业务逻辑；
//! 授权（风险级别 / 工具白名单）已由 `jsh_mcp::server::JshMcpServer` 完成。
//!
//! 本模块只做：参数解析与校验（沿用 validate_param / validate_local_path 规范）、
//! 会话解析、以及需要“等待完成”的工具（run_command / 传输）的收敛逻辑。

use std::path::{Path, PathBuf};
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
// 2. 默认只允许「调用 MCP 的目录」内的路径：
//    - MCP 客户端通过 `roots/list` 声明的 workspace 根目录（优先）；
//    - 未声明时回退到服务端启动/构造时捕获的调用方 cwd（而不是后续进程 cwd）；
//    - `JSH_MCP_LOCAL_ROOT` 可显式覆盖；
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

/// 本地默认授权目录（可多个）：
/// 1. `JSH_MCP_LOCAL_ROOT` 显式指定；
/// 2. MCP 客户端 `roots/list` 声明的调用方 workspace 目录；
/// 3. 调用方 cwd 快照（服务端启动/构造时捕获的调用目录）。
fn local_work_roots(ctx: &CallContext) -> Vec<PathBuf> {
    if let Some(explicit) = std::env::var_os("JSH_MCP_LOCAL_ROOT")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return vec![explicit];
    }
    let roots: Vec<PathBuf> = ctx
        .local_roots
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .cloned()
        .collect();
    if !roots.is_empty() {
        return roots;
    }
    if let Some(cwd) = ctx
        .caller_cwd
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        return vec![cwd.clone()];
    }
    vec![std::env::current_dir().unwrap_or_default()]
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
    let roots = local_work_roots(ctx);
    let protected = local_protected_paths(state, &roots);
    check_local_path_policy(
        Path::new(path),
        &protected,
        &roots,
        ctx.local_fs_unrestricted,
    )?;
    let p = Path::new(path);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(primary_local_root(&roots).join(p))
    }
}

/// 纯策略函数（可单测）：`path` 是否允许访问。
fn check_local_path_policy(
    path: &Path,
    protected: &[PathBuf],
    roots: &[PathBuf],
    unrestricted: bool,
) -> Result<(), String> {
    let fallback = std::env::current_dir().unwrap_or_default();
    let normalized_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| policy_absolute_with_base(r, &fallback))
        .collect();
    let base = normalized_roots.first().cloned().unwrap_or(fallback);
    let abs = policy_absolute_with_base(path, &base);
    for dir in protected {
        if path_within(&abs, &policy_absolute_with_base(dir, &base)) {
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
            "路径 {} 不在默认授权目录内：当前默认仅允许 MCP 调用目录 {}。需要访问其它本机路径时，启动 --mcp-server 加 `--mcp-allow local-fs`（应用自身数据仍不可读），或用 JSH_MCP_LOCAL_ROOT 指定目录。",
            path.display(),
            roots_text
        ));
    }
    Ok(())
}

/// 规范化成绝对路径：已存在则 canonicalize；不存在则规范化最近已存在祖先再拼回。
fn policy_absolute_with_base(path: &Path, base: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(base) = cur.canonicalize() {
            let mut out = base;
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
            _ => return cur,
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

fn profile_of(state: &AppState, sid: SessionId) -> Option<jsh_core::ConnectionProfile> {
    let session = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)?;
    state
        .store
        .as_ref()
        .and_then(|st| st.profile(session.profile_id))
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

/// 判断连接是否命中 MCP 授权范围（标签/分组 或 IP/主机/别名，取并集；均为空时不限制）。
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
        if profile.tags.iter().any(|tag| {
            let bare = tag.strip_prefix("group:").unwrap_or(tag).trim();
            !bare.is_empty() && allowed_tags.iter().any(|t| t.eq_ignore_ascii_case(bare))
        }) {
            return true;
        }
    }
    if !allowed_hosts.is_empty() {
        let host = profile.host.trim();
        let host_port = format!("{}:{}", host, profile.port);
        let name = profile.name.trim();
        if allowed_hosts.iter().any(|raw| {
            let pat = raw.trim();
            !pat.is_empty()
                && (wildcard_eq_ignore_case(pat, host)
                    || wildcard_eq_ignore_case(pat, &host_port)
                    || wildcard_eq_ignore_case(pat, name))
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
        state.runtime.active_session_id().await
    };
    if let Some(sid) = resolved {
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
        .ok_or_else(|| "当前没有活动会话；请先 connect_profile 或在参数中指定 sid".to_string())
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
        if let Some(raw) = args.get("sid") {
            let raw = raw
                .as_str()
                .ok_or_else(|| format!("sid 必须是字符串（例如 \"42\"），收到: {raw}"))?;
            if !raw.trim().is_empty() {
                check_session_scope(state, parse_sid(raw)?, ctx)?;
            }
        }
    }
    match tool {
        // ── 连接管理 ──
        "list_profiles" => list_profiles(state, ctx),
        "get_profile" => get_profile(state, args, ctx),
        "create_profile" => create_profile(state, args),
        "update_profile" => update_profile(state, args, ctx),
        "delete_profile" => delete_profile(state, args, ctx),
        "connect_profile" => connect_profile(state, args, ctx).await,
        "reconnect_session" => reconnect_session(state, args, ctx).await,
        "close_session" => close_session(state, args, ctx).await,
        // ── 会话与终端 ──
        "list_sessions" => list_sessions(state, ctx),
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
        .map(|p| serde_json::to_value(commands::profile_dto(s, p)).unwrap_or(Value::Null))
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
    serde_json::to_value(commands::profile_dto(s, &p)).map_err(|e| e.to_string())
}

/// 给 NewConnection 补齐表单必填字段：MCP 调用方只需提供关心的字段。
fn normalize_connection(raw: Option<&Value>) -> Result<commands::NewConnection, String> {
    let mut v = raw
        .cloned()
        .ok_or_else(|| "缺少参数 connection（对象）".to_string())?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| "connection 必须是 JSON 对象".to_string())?;
    // kind 允许数字或协议名，方便 agent 直接写 "SSH" / "ssh"。
    if let Some(kind) = obj.get("kind").cloned() {
        if let Some(name) = kind.as_str() {
            let n = match name.to_ascii_uppercase().as_str() {
                "SSH" => 0,
                "RDP" => 1,
                "VNC" => 2,
                "TELNET" => 3,
                "FTP" | "FTPS" => 4,
                "SMB" => 5,
                "SERIAL" => 6,
                "LOCAL" => 6,
                other => return Err(format!("未知协议: {other}")),
            };
            obj.insert("kind".into(), json!(n));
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

fn create_profile(state: &AppState, args: &Value) -> Result<Value, String> {
    let conn = normalize_connection(args.get("connection"))?;
    let dto = commands::create_profile_impl(state, conn)?;
    serde_json::to_value(dto).map_err(|e| e.to_string())
}

fn update_profile(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let id = arg_str(args, "id")?;
    if let Ok(pid) = id.parse::<u64>().map(jsh_core::ProfileId) {
        check_profile_scope(state, pid, ctx)?;
    }
    let conn = normalize_connection(args.get("connection"))?;
    let dto = commands::update_profile_impl(state, &id, conn)?;
    serde_json::to_value(dto).map_err(|e| e.to_string())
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
    if let Ok(pid) = id.parse::<u64>().map(jsh_core::ProfileId) {
        check_profile_scope(state, pid, ctx)?;
    }
    commands::connect_impl(state, &id).await?;
    Ok(json!({
        "id": id,
        "message": "连接已发起；用 list_sessions / read_terminal 查看结果（SSH/FTP/SMB 建立需要时间）"
    }))
}

async fn reconnect_session(
    state: &AppState,
    args: &Value,
    ctx: &CallContext,
) -> Result<Value, String> {
    let raw = arg_str(args, "sid")?;
    let sid = parse_sid(&raw)?;
    check_session_scope(state, sid, ctx)?;
    let session = state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)
        .ok_or_else(|| format!("会话 {raw} 不存在；用 list_sessions 查看"))?;
    let profile_id =
        opt_str(args, "profileId").unwrap_or_else(|| session.profile_id.get().to_string());
    let tab_id = opt_str(args, "tabId").unwrap_or_else(|| session.tab_id.get().to_string());
    let sid = commands::reconnect_session_impl(state, &raw, &profile_id, &tab_id).await?;
    Ok(json!({ "sid": sid, "message": "重连完成" }))
}

async fn close_session(state: &AppState, args: &Value, ctx: &CallContext) -> Result<Value, String> {
    let sid = arg_str(args, "sid")?;
    let parsed = parse_sid(&sid)?;
    check_session_scope(state, parsed, ctx)?;
    commands::close_session_impl(state, &sid).await?;
    Ok(json!({ "sid": sid, "message": "关闭命令已发送" }))
}

// ─── 会话与终端 ─────────────────────────────────────────────────────────

fn list_sessions(state: &AppState, ctx: &CallContext) -> Result<Value, String> {
    let active = *state.active_sid.lock().unwrap();
    let mut items: Vec<Value> = state
        .runtime
        .sessions_snapshot()
        .iter()
        .filter(|s| check_session_scope(state, s.id, ctx).is_ok())
        .map(|s| {
            let profile = state.store.as_ref().and_then(|st| st.profile(s.profile_id));
            json!({
                "id": s.id.get().to_string(),
                "profileId": s.profile_id.get().to_string(),
                "tabId": s.tab_id.get().to_string(),
                "name": session_name(state, s.id),
                "protocol": profile.as_ref().map(|p| commands::proto_name(p.protocol)).unwrap_or(""),
                "state": format!("{:?}", s.state),
                "active": active == Some(s.id),
            })
        })
        .collect();
    // FTP/SMB 是独立会话表，不在 SessionManager 快照里，但同样是可操作会话。
    if !has_scope_filter(ctx) {
        for sid in state.ftp_sessions.iter().map(|e| *e.key()) {
            items.push(json!({
                "id": sid.get().to_string(), "name": "FTP 会话", "protocol": "FTP",
                "state": "Active", "active": false
            }));
        }
        for sid in state.smb_sessions.iter().map(|e| *e.key()) {
            items.push(json!({
                "id": sid.get().to_string(), "name": "SMB 会话", "protocol": "SMB",
                "state": "Active", "active": false
            }));
        }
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
            // 未显式给 sid：有活动会话且具备文件后端时优先用会话后端，
            // 否则回退本机目录（传 `sid: "local"` 可在活动会话期间强制操作本机文件）。
            let active = *state.active_sid.lock().unwrap_or_else(|e| e.into_inner());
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
    let listen = arg_str(args, "listen")?;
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
        settings.accent = v
            .as_str()
            .ok_or_else(|| "accent 必须是字符串".to_string())?
            .to_string();
    }
    if let Some(v) = patch.get("background") {
        settings.background = v
            .as_str()
            .ok_or_else(|| "background 必须是字符串".to_string())?
            .to_string();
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
    settings.save(state.store.as_deref())?;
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
}
