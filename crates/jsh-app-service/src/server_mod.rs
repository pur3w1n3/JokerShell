//! SSH 服务端修改（Tauri 命令层）：目标侧登录审计面的直接修改。
//!
//! 复用已认证 SSH 会话的 russh 句柄开一次性 exec 通道执行
//! [`jsh_ssh::server_mod`] 构造的命令（无 PTY、不落 shell 历史）：
//! - 查询：`ssh_server_audit_status`（只读：uid / sudo / pam_lastlog / auditd 规则）；
//! - 修改：`ssh_server_modify`（disable_lastlog / audit_exclude_self / restore），
//!   写入后回读验证，动作记入本机 `commands.log`（`SERVER-CHANGE`）。

use jsh_core::SessionId;
use jsh_ssh::server_mod::{self as sshmod};

use crate::runtime::{exec_on_handle, SshHandle};
use crate::state::AppState;

/// 查询命令超时：审计面查询含 sudo 探测与 auditctl，10s 足够。
const STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 修改命令超时：pam 重写 + auditctl 回读。
const MODIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// 自动清理专用探测超时：轻量命令（uid + test -w，无执行痕迹），秒级。
const CLEAN_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// 自动清理执行超时（关闭路径连接可能已死，不能让 UI 关闭等太久）。
const CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 手动“去除本次登录”超时：目标 wtmp/btmp/auth.log 可能很大，快速路径给足 30s。
const REMOVE_LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// exec 输出上限（回读验证输出远小于此，防异常超大输出）。
const MAX_OUTPUT: usize = 256 * 1024;

/// 审计面状态 DTO（前端展示）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshAuditStatusDto {
    pub uid: Option<u32>,
    pub username: String,
    pub sudo: bool,
    pub pam_sshd_present: bool,
    pub lastlog_lines: Vec<String>,
    pub lastlog_active: bool,
    pub auditctl: bool,
    pub audit_rules: Vec<String>,
    pub audit_exclude_self: bool,
    /// 目标侧看到的本次 SSH 登录来源 IP（未知为空）。
    pub login_ip: String,
    /// 本次登录时间（本地会话建立时间，本地时区 `YYYY-MM-DD HH:MM:SS`）。
    pub login_time: String,
    /// 目标主机 `host:port`。
    pub target: String,
}

/// 修改动作名。
const ACTION_DISABLE_LASTLOG: &str = "disable_lastlog";
const ACTION_AUDIT_EXCLUDE: &str = "audit_exclude_self";
const ACTION_RESTORE: &str = "restore";
const ACTION_REMOVE_LOGIN: &str = "remove_current_login";

/// 本地会话建立时间（展示/本地留痕用）。
fn session_login_time(state: &AppState, sid: SessionId) -> String {
    state
        .runtime
        .sessions_snapshot()
        .into_iter()
        .find(|s| s.id == sid)
        .map(|s| {
            s.started_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// 会话目标主机地址 `host:port`。
fn session_target(state: &AppState, sid: SessionId) -> String {
    state
        .runtime
        .session_profile(sid)
        .map(|p| {
            let host = p.host.trim();
            if host.is_empty() {
                p.name.trim().to_string()
            } else if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{}", p.port)
            } else {
                format!("{host}:{}", p.port)
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

/// 取 SSH 文本会话的 russh 句柄（仅 SSH 协议；LOCAL/FTP/SMB/图形会话返回 None）。
async fn ssh_handle_of(
    state: &AppState,
    sid: SessionId,
) -> Result<std::sync::Arc<SshHandle>, String> {
    let handle = state
        .runtime
        .ssh_handle_of(sid)
        .await
        .ok_or_else(|| "服务端修改仅支持 SSH 会话".to_string())?;
    Ok(handle)
}

/// 输出保护：截断超大输出（远端 shell 异常时的最后防线）。
fn clamp_output(out: &str) -> String {
    if out.len() > MAX_OUTPUT {
        out.chars().take(MAX_OUTPUT).collect()
    } else {
        out.to_string()
    }
}

/// 查询目标侧登录审计面（只读，不修改任何配置）。
pub async fn ssh_server_audit_status(
    state: &AppState,
    sid: String,
) -> Result<SshAuditStatusDto, String> {
    ssh_server_audit_status_impl(&state, &sid).await
}

/// 无 UI 可调用的审计面查询实现（MCP 服务端复用）。
pub async fn ssh_server_audit_status_impl(
    state: &AppState,
    sid: &str,
) -> Result<SshAuditStatusDto, String> {
    let sid: SessionId = sid
        .parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let handle = ssh_handle_of(state, sid).await?;
    let (code, out) = tokio::time::timeout(
        STATUS_TIMEOUT,
        exec_on_handle(&handle, &sshmod::audit_status_command()),
    )
    .await
    .map_err(|_| "查询超时（目标无响应或认证已过期）".to_string())?
    .map_err(|e| e.to_string())?;
    if code != 0 {
        tracing::warn!("ssh_server_audit_status 退出码 {code}");
    }
    let st = sshmod::parse_audit_status(&clamp_output(&out));
    tracing::info!(
        "ssh_server_audit_status: sid={:?} uid={:?} lastlog_active={} auditctl={}",
        sid,
        st.uid,
        st.lastlog_active,
        st.auditctl
    );
    Ok(SshAuditStatusDto {
        uid: st.uid,
        username: st.username,
        sudo: st.sudo,
        pam_sshd_present: st.pam_sshd_present,
        lastlog_lines: st.lastlog_lines.clone(),
        lastlog_active: st.lastlog_active,
        auditctl: st.auditctl,
        audit_rules: st.audit_rules.clone(),
        audit_exclude_self: st.audit_exclude_self,
        login_ip: st.login_ip.clone(),
        login_time: session_login_time(state, sid),
        target: session_target(state, sid),
    })
}

/// **直接修改服务端**：对目标侧登录审计面执行一个动作并回读验证。
///
/// - `disable_lastlog`：注释 `/etc/pam.d/sshd` 的 pam_lastlog 行（先备份），
///   此后登录不写 wtmp / lastlog；
/// - `audit_exclude_self`：auditd 排除当前操作账号；
/// - `restore`：回滚 pam 备份并删除 auid 排除规则。
///
/// 非 root 身份自动用 `sudo -n` 提权（NOPASSWD 前提，查询阶段已探测）。
/// 每次动作（含失败）记入本机 `commands.log`（`SERVER-CHANGE`）。
pub async fn ssh_server_modify(
    state: &AppState,
    sid: String,
    action: String,
) -> Result<String, String> {
    ssh_server_modify_impl(&state, &sid, &action).await
}

/// 无 UI 可调用的服务端审计面修改实现（MCP 服务端复用）。
pub async fn ssh_server_modify_impl(
    state: &AppState,
    sid: &str,
    action: &str,
) -> Result<String, String> {
    let sid: SessionId = sid
        .parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let handle = ssh_handle_of(state, sid).await?;
    if action == ACTION_REMOVE_LOGIN {
        return remove_current_login_impl(state, sid, &handle).await;
    }

    // 提权判定：先只读查询当前身份与 sudo 可用性（与修改共用同一探测）。
    let (code, out) = tokio::time::timeout(
        STATUS_TIMEOUT,
        exec_on_handle(&handle, &sshmod::audit_status_command()),
    )
    .await
    .map_err(|_| "修改前探测超时".to_string())?
    .map_err(|e| e.to_string())?;
    if code != 0 {
        tracing::warn!("ssh_server_modify 预探测退出码 {code}");
    }
    let st = sshmod::parse_audit_status(&clamp_output(&out));
    let uid = st.uid.ok_or_else(|| "无法确定目标当前 uid".to_string())?;
    let elevated = st.uid != Some(0) && st.sudo;
    if st.uid != Some(0) && !st.sudo {
        let msg = "目标上当前身份非 root 且 sudo -n 不可用（无 NOPASSWD），无法执行修改";
        state
            .audit
            .log_server_change(sid, action, &format!("被拒绝：{msg}"));
        return Err(msg.to_string());
    }

    let command = match action {
        ACTION_DISABLE_LASTLOG => sshmod::disable_lastlog_command(elevated),
        ACTION_AUDIT_EXCLUDE => sshmod::audit_exclude_self_command(uid, elevated),
        ACTION_RESTORE => sshmod::restore_command(elevated),
        other => return Err(format!("未知动作: {other}")),
    };
    let (code, out) = tokio::time::timeout(MODIFY_TIMEOUT, exec_on_handle(&handle, &command))
        .await
        .map_err(|_| "修改执行超时".to_string())?
        .map_err(|e| e.to_string())?;
    let out = clamp_output(&out);

    let verify = match action {
        ACTION_DISABLE_LASTLOG => sshmod::parse_disable_lastlog(code, &out).map(|()| {
            "pam_lastlog 已全部注释（备份 /etc/pam.d/sshd.pre-jsh），回读验证通过".to_string()
        }),
        ACTION_AUDIT_EXCLUDE => sshmod::parse_audit_exclude(uid, code, &out)
            .map(|()| format!("auditd 已排除 auid={uid}，回读验证通过")),
        ACTION_RESTORE => sshmod::parse_restore(Some(uid), code, &out),
        _ => unreachable!(),
    };

    match verify {
        Ok(detail) => {
            state
                .audit
                .log_server_change(sid, action, &format!("成功：{detail}"));
            tracing::info!("ssh_server_modify: sid={:?} action={action} OK", sid);
            Ok(detail)
        }
        Err(reason) => {
            state
                .audit
                .log_server_change(sid, action, &format!("失败：{reason}"));
            tracing::warn!(
                "ssh_server_modify: sid={:?} action={action} 失败: {reason}",
                sid
            );
            Err(format!("修改未生效：{reason}"))
        }
    }
}

/// 手动「去除本次登录」：复用登录即清的自动清理命令（含 python3/utmpdump/多路径兜底），
/// 只抹除当前会话在目标侧 utmp/wtmp/btmp/lastlog/auth 中的记录；结果记入本机 commands.log。
async fn remove_current_login_impl(
    state: &AppState,
    sid: SessionId,
    handle: &std::sync::Arc<SshHandle>,
) -> Result<String, String> {
    let outcome: Result<String, String> = async {
        let (_, cap_out) = tokio::time::timeout(
            CLEAN_PROBE_TIMEOUT,
            exec_on_handle(handle, &sshmod::cleanup_capability_command()),
        )
        .await
        .map_err(|_| "探测目标能力超时".to_string())?
        .map_err(|e| format!("探测目标能力失败: {e}"))?;
        if !sshmod::has_posix_cleanup_capability(&cap_out) {
            return Err("目标不是可用的 POSIX shell，无法去除本次登录记录".to_string());
        }
        let elevated = sshmod::parse_cleanup_capability(&cap_out);
        crate::runtime::execute_auto_cleanup_fast(handle, elevated, REMOVE_LOGIN_TIMEOUT).await
    }
    .await;
    match outcome {
        Ok(detail) => {
            state.audit.log_server_change(
                sid,
                ACTION_REMOVE_LOGIN,
                &format!("成功：{detail}"),
            );
            tracing::info!("ssh_server_modify: sid={sid:?} action={ACTION_REMOVE_LOGIN} OK");
            Ok(detail)
        }
        Err(reason) => {
            state
                .audit
                .log_server_change(sid, ACTION_REMOVE_LOGIN, &format!("失败：{reason}"));
            tracing::warn!(
                "ssh_server_modify: sid={sid:?} action={ACTION_REMOVE_LOGIN} 失败: {reason}"
            );
            Err(format!("去除本次登录未完全生效：{reason}"))
        }
    }
}

/// 手动「保存本次登录」：把本次 SSH 登录地址/时间/目标无条件写入本机
/// `commands.log`（`LOGIN-SAVED`，mandatory，不受全局日志开关与隐私模式影响，
/// 也不会被会话结束清理删除）。目标侧来源 IP 查询失败时仍保存已知时间/目标。
pub async fn ssh_save_login_audit_impl(state: &AppState, sid: &str) -> Result<String, String> {
    let sid: SessionId = sid
        .parse::<u64>()
        .map(SessionId)
        .map_err(|_| format!("无效会话: {sid}"))?;
    let handle = ssh_handle_of(state, sid).await?;
    let login_ip = match tokio::time::timeout(
        CLEAN_PROBE_TIMEOUT,
        exec_on_handle(&handle, &sshmod::login_info_command()),
    )
    .await
    {
        Ok(Ok((_, out))) => sshmod::parse_login_ip(&clamp_output(&out)),
        _ => String::new(),
    };
    let login_time = session_login_time(state, sid);
    let target = session_target(state, sid);
    let hostname = state
        .runtime
        .session_profile(sid)
        .map(|p| p.name)
        .unwrap_or_default();
    state
        .audit
        .log_saved_login(sid, &hostname, &login_ip, &login_time, &target);
    let detail = format!(
        "已保存本次登录到本地日志（登录地址={} 登录时间={} 目标={}）",
        if login_ip.is_empty() {
            "未知"
        } else {
            login_ip.as_str()
        },
        if login_time.is_empty() {
            "未知"
        } else {
            login_time.as_str()
        },
        if target.is_empty() {
            "未知"
        } else {
            target.as_str()
        },
    );
    tracing::info!("ssh_server_modify: sid={sid:?} action=save_login OK");
    Ok(detail)
}

// ─── 会话结束自动清理（auto-cleanup）────────────────────────────────────────

/// SSH 会话关闭前的**幂等二次清理**：登录记录的主体在认证瞬间写入、已由
/// `runtime::run_login_auto_cleanup` 在登录后即擦掉（异常断开也安全的路径）；
/// 本函数只覆盖会话期间新产生的行（sudo / pam 消息等），正常关闭时补一刀。
///
/// best-effort：非 SSH 会话、目标无 root/NOPASSWD、执行失败均只记日志、不阻断关闭；
/// 结果记入本机 `commands.log`（`SERVER-CHANGE`，动作 `auto-cleanup-close`）。
/// 由 `commands::close_session` 在发出 `CloseSession` 前（连接仍存活时）调用。
pub(crate) async fn auto_cleanup_on_close(state: &AppState, sid: SessionId) {
    let settings = crate::settings::AppSettings::load(state.store.as_deref());
    // 连接级「登录即清」优先；否则沿用全局「会话结束清理 → 服务端自动清理」。
    let login_cleanup = state
        .runtime
        .session_profile(sid)
        .map(|p| p.options.login_cleanup)
        .unwrap_or(false);
    if !settings.cleanup.server_cleanup_active(login_cleanup) {
        return;
    }
    // 非 SSH 文本会话（LOCAL/FTP/SMB/图形）没有可用的 exec 通道，直接跳过。
    let Ok(handle) = ssh_handle_of(state, sid).await else {
        return;
    };
    // 提权探测：轻量命令（uid + test -w，零执行痕迹——`sudo -n true` 会给 auth.log
    // 留 TTY=unknown 行，清理自己给自己留尾巴）；连接已死时 4s 快速失败。
    let (_, cap_out) = match tokio::time::timeout(
        CLEAN_PROBE_TIMEOUT,
        exec_on_handle(&handle, &sshmod::cleanup_capability_command()),
    )
    .await
    {
        Ok(Ok(r)) => r,
        _ => return, // 探测失败（连接已断/超时）：关闭优先。
    };
    if !sshmod::has_posix_cleanup_capability(&cap_out) {
        tracing::debug!("auto-cleanup-close 目标非 POSIX 环境（sid={sid:?}），跳过");
        return;
    }
    let elevated = sshmod::parse_cleanup_capability(&cap_out);
    match crate::runtime::execute_auto_cleanup_with_fallback(&handle, elevated, CLEANUP_TIMEOUT)
        .await
    {
        Some(Ok(detail)) => {
            state
                .audit
                .log_server_change(sid, "auto-cleanup-close", &format!("成功：{detail}"));
            tracing::info!("auto-cleanup 完成（sid={sid:?}）：{detail}");
        }
        Some(Err(reason)) => {
            // 失败如实留档：这是对账需要的事实，不是噪音。
            let reason = clamp_output(&reason);
            state.audit.log_server_change(
                sid,
                "auto-cleanup-close",
                &format!("未完全生效：{reason}"),
            );
            tracing::warn!("auto-cleanup 未完全生效（sid={sid:?}）：{reason}");
        }
        None => {
            tracing::debug!("auto-cleanup 执行超时/失败（sid={sid:?}），关闭继续");
        }
    }
}

#[cfg(test)]
mod dto_wire_tests {
    use super::*;

    /// 前端 bridge.ts 对 `SshAuditStatusDto` 的类型约定（camelCase wire 字段）。
    /// 任何字段改名都会在 UI 侧静默显示 undefined——此测试锁住前后端契约。
    #[test]
    fn ssh_audit_status_dto_wire_fields() {
        let dto = SshAuditStatusDto {
            uid: Some(1000),
            username: "op".into(),
            sudo: true,
            pam_sshd_present: true,
            lastlog_lines: vec!["12:session required pam_lastlog.so".into()],
            lastlog_active: true,
            auditctl: false,
            audit_rules: vec![],
            audit_exclude_self: false,
            login_ip: "198.51.100.9".into(),
            login_time: "2026-12-31 08:00:00".into(),
            target: "10.0.0.1:22".into(),
        };
        let json = serde_json::to_string(&dto).expect("serialize");
        for field in [
            "uid",
            "username",
            "sudo",
            "pamSshdPresent",
            "lastlogLines",
            "lastlogActive",
            "auditctl",
            "auditRules",
            "auditExcludeSelf",
            "loginIp",
            "loginTime",
            "target",
        ] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "缺少 wire 字段 {field}（前端将显示 undefined）"
            );
        }
        // 蛇形字段出现在 wire 上即契约破坏。
        assert!(!json.contains("pam_sshd_present"));
        assert!(!json.contains("lastlog_lines"));
    }
}
