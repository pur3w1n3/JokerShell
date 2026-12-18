//! Tauri 事件桥：EventBus 事件 → 前端（batching 终端输出，base64 安全传输二进制）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use jsh_core::SessionId;
use jsh_protocol::{Event, EventBus};
use jsh_store::AppStore;
use tauri::{AppHandle, Emitter};

use crate::audit::AuditLogger;
use crate::gfx_hub::GfxHub;
use crate::runtime::AppRuntime;

const FLUSH_INTERVAL: Duration = Duration::from_millis(16);
/// 没有待刷输出时的空闲等待（事件到达会立即唤醒，仅用于兜底让循环可退出/检查状态）。
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// 下一次等待事件的最长时间：
/// - 有待刷输出：只等到本批 16ms 截止点，保证高吞吐输出仍按帧批量发送；
/// - 空闲：等下一事件，不在无输出时每 16ms 空转。
fn next_event_wait(has_pending_output: bool, since_last_flush: Duration) -> Duration {
    if has_pending_output {
        FLUSH_INTERVAL.saturating_sub(since_last_flush)
    } else {
        IDLE_WAIT
    }
}

/// 是否应立即刷出当前累积输出：空闲超过一个批次间隔后的首包立即发送，
/// 避免旧逻辑「空闲超时重置计时器 → 每个首包都被额外拖延约 16ms」。
fn can_flush_terminal(has_pending_output: bool, since_last_flush: Duration) -> bool {
    has_pending_output && since_last_flush >= FLUSH_INTERVAL
}

/// 会话关闭时，仅当它正是当前活动会话才清空句柄；避免把后来激活的会话误清掉。
fn clear_active_if_match(active_sid: &Arc<Mutex<Option<SessionId>>>, sid: SessionId) {
    if let Ok(mut guard) = active_sid.lock() {
        if *guard == Some(sid) {
            *guard = None;
        }
    }
}

/// 事件总线滞后时重发的会话快照（供前端重新拉取/校对）。
/// 每条会话带 `proto`（与 session:ready 一致，如 "SSH"/"LOCAL"/"RDP"），
/// 避免前端 resync 时把 Telnet/VNC/RDP 硬编码成 LOCAL。
///
/// 与 `session:ready` 保持同一套字段：前端在 ready 丢失时用快照补建标签，
/// 若这里只有 sid/proto，补出来的标签会缺少 profileId/name/user/addr/osKind，
/// 后续拆分窗口、AI 上下文与 OS 图标都会拿到空值。
fn session_snapshot_payload(
    sessions: &[jsh_core::Session],
    active: Option<SessionId>,
    store: Option<&AppStore>,
) -> serde_json::Value {
    let items: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let profile = store.and_then(|st| st.profile(s.profile_id));
            let mut item = serde_json::json!({
                "sid": s.id.get(),
                "tabId": s.tab_id.get(),
                "proto": profile
                    .as_ref()
                    .map(|p| proto_name(p.protocol).to_string())
                    .unwrap_or_else(|| "LOCAL".to_string()),
                "state": format!("{:?}", s.state),
                "active": active == Some(s.id),
            });
            // 无 profile 时保持旧载荷（前端按可选字段兜底）；有则补齐 ready 的字段。
            if let Some(p) = &profile {
                let user = store
                    .and_then(|st| st.credential(&p.credential_ref).ok())
                    .map(|c| c.username)
                    .unwrap_or_default();
                let obj = item.as_object_mut().expect("snapshot item 是对象");
                obj.insert("profileId".into(), p.id.get().to_string().into());
                obj.insert("name".into(), p.name.clone().into());
                obj.insert("user".into(), user.into());
                obj.insert(
                    "addr".into(),
                    if p.host.is_empty() {
                        "127.0.0.1".to_string()
                    } else {
                        p.endpoint()
                    }
                    .into(),
                );
                obj.insert(
                    "osKind".into(),
                    jsh_core::os_kind::normalize(p.options.os_kind.as_deref())
                        .to_string()
                        .into(),
                );
                obj.insert(
                    "smbWmi".into(),
                    p.options
                        .extra
                        .get("smb_wmi")
                        .is_some_and(|v| v == "true")
                        .into(),
                );
            }
            item
        })
        .collect();
    serde_json::json!({ "sessions": items })
}

fn proto_name(p: jsh_core::Protocol) -> &'static str {
    match p {
        jsh_core::Protocol::Ssh => "SSH",
        jsh_core::Protocol::Rdp => "RDP",
        jsh_core::Protocol::Vnc => "VNC",
        jsh_core::Protocol::Telnet => "TELNET",
        jsh_core::Protocol::Local => "LOCAL",
        jsh_core::Protocol::Ftp => "FTP",
        jsh_core::Protocol::Smb => "SMB",
    }
}

/// 启动事件桥线程（订阅 EventBus，转发给前端）。
pub fn spawn_event_bridge(
    app: AppHandle,
    bus: Arc<EventBus>,
    runtime: Arc<AppRuntime>,
    store: Option<Arc<AppStore>>,
    active_sid: Arc<Mutex<Option<SessionId>>>,
    audit: Arc<AuditLogger>,
    gfx_hub: Arc<GfxHub>,
) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("事件桥 tokio 运行时创建失败");
        rt.block_on(async move {
            let mut events = bus.subscribe();
            let mut pending_out: HashMap<SessionId, Vec<u8>> = HashMap::new();
            let mut last_flush = Instant::now();
            // AI 流式输出按 request_id 分别累计：多个会话可并发提问，
            // 共用一个累加器会把 A/B 的 token 交叉写坏。
            let mut ai_accum: HashMap<u64, String> = HashMap::new();
            let mut ai_order: VecDeque<u64> = VecDeque::new();
            // 诊断（JSH_RDP_LATENCY）：base64 编码 + IPC 发送耗时按 1 秒窗口聚合。
            let latency_diag = std::env::var_os("JSH_RDP_LATENCY").is_some();
            let mut frame_window = Instant::now();
            let mut frame_count = 0u32;
            // 走二进制 Channel 的帧数（其余为旧 JSON 回退），用于对比迁移前后。
            let mut frame_bin = 0u32;
            let mut frame_bytes = 0u64;
            let mut frame_emit = std::time::Duration::ZERO;
            let mut frame_emit_max = std::time::Duration::ZERO;
            loop {
                let wait = next_event_wait(!pending_out.is_empty(), last_flush.elapsed());
                let ev = match tokio::time::timeout(wait, events.recv()).await {
                    Ok(Ok(e)) => e,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                        // 广播滞后会永久丢失被跳过的事件（其中可能有 SessionReady /
                        // DirListing / TransferEvent）。通知前端重新拉取，并尽力重发快照。
                        tracing::warn!("事件桥滞后 {n} 条，请求前端重同步");
                        let _ = app.emit("app:resync", serde_json::json!({}));
                        if store.is_some() {
                            let _ = app.emit("profiles:changed", serde_json::json!({}));
                        }
                        let active = active_sid.lock().map(|v| *v).unwrap_or(None);
                        let _ = app.emit(
                            "session:snapshot",
                            session_snapshot_payload(
                                &runtime.sessions_snapshot(),
                                active,
                                store.as_deref(),
                            ),
                        );
                        continue;
                    }
                    Ok(Err(_)) => break, // 总线关闭
                    Err(_timeout) => {
                        flush_terminal(&app, &mut pending_out, &mut last_flush, &audit);
                        continue;
                    }
                };
                match ev {
                    Event::SessionReady { session_id, .. } => {
                        *active_sid.lock().unwrap() = Some(session_id);
                        // 解析会话对应的 profile 信息（协议/名称/用户/地址）。
                        let session = runtime
                            .sessions_snapshot()
                            .into_iter()
                            .find(|s| s.id == session_id);
                        let profile = session
                            .as_ref()
                            .and_then(|s| store.as_ref().and_then(|st| st.profile(s.profile_id)));
                        let (proto, name, _name_user, addr) = match &profile {
                            Some(p) => (
                                proto_name(p.protocol).to_string(),
                                p.name.clone(),
                                p.name.clone(),
                                if p.host.is_empty() {
                                    "127.0.0.1".to_string()
                                } else {
                                    p.endpoint()
                                },
                            ),
                            None => (
                                "LOCAL".to_string(),
                                "Local Shell".to_string(),
                                "local".to_string(),
                                "127.0.0.1".to_string(),
                            ),
                        };
                        // 审计日志：hostname 用连接名称，IP 用 endpoint 的主机部分；
                        // 隐私登录会话的来源做脱敏。
                        let privacy = profile
                            .as_ref()
                            .map(|p| p.options.privacy_mode)
                            .unwrap_or(false);
                        let login_cleanup = profile
                            .as_ref()
                            .map(|p| p.options.login_cleanup)
                            .unwrap_or(false);
                        audit.register_session(session_id, name.clone(), addr.clone(), privacy);
                        if login_cleanup {
                            audit.log_cleanup_session_login(session_id, &name, &addr);
                        }
                        let user = store
                            .as_ref()
                            .and_then(|st| {
                                profile.as_ref().map(|p| {
                                    st.credential(&p.credential_ref)
                                        .map(|c| c.username)
                                        .unwrap_or_default()
                                })
                            })
                            .unwrap_or_else(|| "local".to_string());
                        let profile_id = profile
                            .as_ref()
                            .map(|p| p.id.get().to_string())
                            .unwrap_or_else(|| "1".to_string());
                        let smb_wmi = profile
                            .as_ref()
                            .is_some_and(|p| p.options.extra.get("smb_wmi").is_some_and(|v| v == "true"));
                        let mut payload = serde_json::json!({
                            "sid": session_id.get(),
                            "tabId": session.as_ref().map(|s| s.tab_id.get()),
                            "profileId": profile_id,
                            "proto": proto,
                            "name": name,
                            "user": user,
                            "addr": addr,
                            "smbWmi": smb_wmi,
                        });
                        // OS 类型：标签图标/监控面板按它选择。没有 profile 时省略
                        // （而不是发 null，前端类型是可选的 string）。
                        if let Some(p) = &profile {
                            payload["osKind"] =
                                jsh_core::os_kind::normalize(p.options.os_kind.as_deref()).into();
                        }
                        app.emit("session:ready", payload).ok();
                    }
                    Event::SessionStateChanged { session_id, state } => {
                        // 所有状态变化都推给前端（标签徽标 / 重连提示）；
                        // 只有 Disconnected 才真正结束标签。
                        app.emit(
                            "session:state",
                            serde_json::json!({
                                "sid": session_id.get(),
                                "state": format!("{state:?}"),
                            }),
                        )
                        .ok();
                        if state == jsh_core::SessionState::Disconnected {
                            // 必须与 AppRuntime::close_session 里清空的 self.active 保持一致：
                            // 否则 ai_prompt 会继续用已关闭会话的 profile 构造上下文。
                            clear_active_if_match(&active_sid, session_id);
                            // 先处理该会话尚未刷出的终端输出，再做结束清理：否则待刷出
                            // 缓冲会在 purge/unregister 之后重新写回日志，且归属退化为 local。
                            if let Some(data) = pending_out.remove(&session_id) {
                                if !data.is_empty() {
                                    audit.log_output(session_id, &data);
                                    let encoded =
                                        base64::engine::general_purpose::STANDARD.encode(&data);
                                    app.emit(
                                        "term:out",
                                        serde_json::json!({ "sid": session_id.get(), "data": encoded }),
                                    )
                                    .ok();
                                }
                            }
                            // 会话结束清理（仅本机）：先落盘「登录即清」强制退出留痕，
                            // 再按当前设置清理该会话的普通审计行，最后注销会话映射。
                            audit.finish_session(session_id);
                            app.emit("session:closed", serde_json::json!({ "sid": session_id.get() }))
                                .ok();
                        }
                    }
                    Event::TerminalOutput { session_id, chunk } => {
                        pending_out
                            .entry(session_id)
                            .or_default()
                            .extend_from_slice(&chunk);
                        if last_flush.elapsed() >= FLUSH_INTERVAL {
                            flush_terminal(&app, &mut pending_out, &mut last_flush, &audit);
                        }
                    }
                    Event::ShellCwdChanged { session_id, path } => {
                        app.emit(
                            "term:cwd",
                            serde_json::json!({ "sid": session_id.get(), "path": path }),
                        )
                        .ok();
                    }
                    Event::DirListing {
                        request_id,
                        entries,
                        session_id,
                    } => {
                        let items: Vec<_> = entries
                            .iter()
                            .map(|e| serde_json::json!({ "name": e.name, "isDir": e.is_dir, "size": e.size }))
                            .collect();
                        // requestId 与 list_dir 命令的返回值 / SFTP 事件的 request_id 一致，
                        // 前端据此把结果回填到正确的面板，避免并发列目录串台。
                        // sid 用于「事件先于命令返回」的直发路径（FTP/SMB），前端优先按它归属。
                        app.emit(
                            "file:entries",
                            serde_json::json!({
                                "requestId": request_id,
                                "sid": session_id.map(|s| s.get()),
                                "entries": items,
                            }),
                        )
                        .ok();
                    }
                    Event::SudoStateChanged { session_id, state, detail } => {
                        let kind = match state {
                            jsh_core::SudoState::Enabled => 1,
                            jsh_core::SudoState::Disabled => 2,
                            _ => 3,
                        };
                        // 带 sid：多会话下 sudo 状态互不串扰（前端按 sid 过滤）。
                        app.emit(
                            "sftp:state",
                            serde_json::json!({ "sid": session_id.get(), "kind": kind, "detail": detail }),
                        )
                        .ok();
                    }
                    Event::TransferEvent {
                        task_id,
                        done,
                        total,
                        state,
                        protocol,
                        direction,
                        name,
                        error,
                        speed,
                        eta,
                        resumable,
                        offset,
                    } => {
                        // 保留 text 兼容旧前端，同时提供结构化字段供并发传输关联。
                        // 新字段（protocol/direction/name/...）供传输中心面板使用，
                        // 旧消费者只读 text/state/done/total，不受影响。
                        app.emit(
                            "transfer",
                            serde_json::json!({
                                "text": format!("{state} {done}/{total}"),
                                "taskId": task_id.get(),
                                "state": state,
                                "done": done,
                                "total": total,
                                "protocol": protocol,
                                "direction": direction,
                                "name": name,
                                "error": error,
                                "speed": speed,
                                "eta": eta,
                                "resumable": resumable,
                                "offset": offset,
                            }),
                        )
                        .ok();
                    }
                    Event::AiThinking {
                        request_id,
                        session_id,
                        text,
                    } => {
                        app.emit(
                            "ai:thinking",
                            serde_json::json!({
                                "sid": session_id.map(|s| s.get()),
                                "requestId": request_id,
                                "text": text,
                            }),
                        )
                        .ok();
                    }
                    Event::AiToken {
                        request_id,
                        session_id,
                        token,
                    } => {
                        // 每个 request_id 独立累计；只保留最近 32 轮，避免长期运行泄漏。
                        let acc = ai_accum.entry(request_id).or_insert_with(|| {
                            ai_order.push_back(request_id);
                            String::new()
                        });
                        acc.push_str(&token);
                        let text = acc.clone();
                        if ai_accum.len() > 32 {
                            if let Some(old) = ai_order.pop_front() {
                                ai_accum.remove(&old);
                            }
                        }
                        app.emit(
                            "ai:token",
                            serde_json::json!({
                                "sid": session_id.map(|s| s.get()),
                                // 前端按 requestId 分段：并发提问时旧回答不覆盖新回答。
                                "requestId": request_id,
                                "text": text,
                            }),
                        )
                        .ok();
                    }
                    Event::AiToolCall {
                        request_id,
                        session_id,
                        call_id,
                        server,
                        tool,
                        args_summary,
                        risk,
                        status,
                        result_summary,
                    } => {
                        // 工具卡片打断文本段：之后的 token 从零累计，
                        // 前端即可把新文本段插到卡片之后（保持到达顺序）。
                        ai_accum.remove(&request_id);
                        ai_order.retain(|id| *id != request_id);
                        app.emit(
                            "ai:tool",
                            serde_json::json!({
                                "sid": session_id.map(|s| s.get()),
                                "requestId": request_id,
                                "callId": call_id,
                                "server": server,
                                "tool": tool,
                                "argsSummary": args_summary,
                                "risk": risk,
                                "status": status,
                                "resultSummary": result_summary,
                            }),
                        )
                        .ok();
                    }
                    Event::AiDone {
                        request_id,
                        session_id,
                        reason,
                    } => {
                        ai_accum.remove(&request_id);
                        ai_order.retain(|id| *id != request_id);
                        app.emit(
                            "ai:done",
                            serde_json::json!({
                                "sid": session_id.map(|s| s.get()),
                                "requestId": request_id,
                                "reason": reason,
                            }),
                        )
                        .ok();
                    }
                    Event::AuthReport {
                        session_id,
                        method,
                        detail,
                    } => {
                        app.emit(
                            "auth:report",
                            serde_json::json!({ "sid": session_id.get(), "method": method, "detail": detail }),
                        )
                        .ok();
                    }
                    Event::FrameUpdated {
                        session_id,
                        left,
                        top,
                        width,
                        height,
                        stride,
                        fb_width,
                        fb_height,
                        rgba,
                        at_ms,
                    } => {
                        let started = Instant::now();
                        // 有二进制订阅者时直接推 Channel（无 base64/JSON/逐字节）；
                        // 发送失败（WebView 已销毁）或没有订阅者时回退旧 JSON 事件。
                        let flags = if left == 0
                            && top == 0
                            && width >= fb_width
                            && height >= fb_height
                        {
                            crate::gfx_hub::FLAG_FULL_REFRESH
                        } else {
                            0
                        };
                        let sent_bin = gfx_hub.has_subscriber(session_id)
                            && gfx_hub.send_frame(
                                session_id,
                                (left, top, width, height),
                                (fb_width, fb_height),
                                u32::from(stride),
                                &rgba,
                                flags,
                                at_ms,
                            );
                        if sent_bin {
                            frame_bin += 1;
                        } else {
                            let data =
                                base64::engine::general_purpose::STANDARD.encode(&rgba);
                            app.emit(
                                "gfx:frame",
                                serde_json::json!({
                                    "sid": session_id.get(),
                                    "left": left,
                                    "top": top,
                                    "width": width,
                                    "height": height,
                                    "stride": stride,
                                    "fbWidth": fb_width,
                                    "fbHeight": fb_height,
                                    "data": data,
                                    // 0 = 未启用诊断；前端据此计算到画布的端到端延迟。
                                    "atMs": at_ms,
                                }),
                            )
                            .ok();
                        }
                        if latency_diag {
                            frame_count += 1;
                            frame_bytes += rgba.len() as u64;
                            let cost = started.elapsed();
                            frame_emit += cost;
                            frame_emit_max = frame_emit_max.max(cost);
                            let elapsed = frame_window.elapsed();
                            if elapsed >= std::time::Duration::from_secs(1) {
                                let secs = elapsed.as_secs_f64();
                                tracing::info!(
                                    "[LATENCY] RDP IPC n={} bin={} {:.1} fps {:.1} MB/s encode+emit avg={:.1}ms max={:.1}ms",
                                    frame_count,
                                    frame_bin,
                                    f64::from(frame_count) / secs,
                                    frame_bytes as f64 / secs / 1_048_576.0,
                                    frame_emit.as_secs_f64() * 1000.0 / f64::from(frame_count),
                                    frame_emit_max.as_secs_f64() * 1000.0
                                );
                                frame_window = Instant::now();
                                frame_count = 0;
                                frame_bin = 0;
                                frame_bytes = 0;
                                frame_emit = std::time::Duration::ZERO;
                                frame_emit_max = std::time::Duration::ZERO;
                            }
                        }
                    }
                    Event::RdpClipboard { session_id, text } => {
                        app.emit(
                            "rdp:clipboard",
                            serde_json::json!({ "sid": session_id.get(), "text": text }),
                        )
                        .ok();
                    }
                    Event::RdpFilesReceived {
                        session_id,
                        dir,
                        files,
                        copied,
                        error,
                    } => {
                        app.emit(
                            "rdp:files",
                            serde_json::json!({
                                "sid": session_id.get(),
                                "dir": dir,
                                "files": files,
                                "copied": copied,
                                "error": error,
                            }),
                        )
                        .ok();
                    }
                    Event::Error { error, .. } => {
                        tracing::error!("{error}");
                        let msg = error.to_string();
                        let is_sftp =
                            msg.contains("SFTP") || msg.contains("列目录") || msg.contains("传输");
                        let short: String = msg.chars().take(160).collect();
                        app.emit("app:error", serde_json::json!({ "message": short.clone() }))
                            .ok();
                        if is_sftp {
                            app.emit("file:status", serde_json::json!({ "text": short }))
                                .ok();
                        }
                    }
                    Event::Info { message } => {
                        tracing::info!("{message}");
                        app.emit("app:info", serde_json::json!({ "message": message }))
                            .ok();
                    }
                    Event::ProfileList { .. } => {
                        // 连接列表变更（如 SSH 登录后的 OS 探测回写）：通知前端重新拉取。
                        // 只发空信号，不携带 profile / 凭证数据，避免敏感信息进入事件通道。
                        app.emit("profiles:changed", serde_json::json!({})).ok();
                    }
                    Event::CommandBlock { .. } | Event::TransferProgress { .. } => {}
                }
                if can_flush_terminal(!pending_out.is_empty(), last_flush.elapsed()) {
                    flush_terminal(&app, &mut pending_out, &mut last_flush, &audit);
                }
            }
        });
    });
}

/// 把累积的终端输出按会话批量转发（base64 保证跨包 UTF-8 边界安全）。
fn flush_terminal(
    app: &AppHandle,
    pending: &mut HashMap<SessionId, Vec<u8>>,
    last_flush: &mut Instant,
    audit: &AuditLogger,
) {
    let mut flushed_any = false;
    for (sid, data) in pending.drain() {
        if data.is_empty() {
            continue;
        }
        flushed_any = true;
        // 审计日志：记录该会话的终端回显（开关关闭时为空操作）。
        audit.log_output(sid, &data);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
        app.emit(
            "term:out",
            serde_json::json!({ "sid": sid.get(), "data": encoded }),
        )
        .ok();
    }
    // 只有真正刷出数据才推进计时：空闲轮询不重置批次窗口，否则首个回显包总会被多拖 ~16ms。
    if flushed_any {
        *last_flush = Instant::now();
    }
}

/// 监控采样入口：只安装 AppHandle。会话级指标由 `metrics` 模块按 sid 跟踪，
/// 且仅当前端监控面板打开时才采集；旧的无 sid 全局 fallback 事件已被前端丢弃，不再启动。
pub fn spawn_metrics_thread(app: AppHandle) {
    crate::metrics::install(app);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::{ProfileId, SessionState, TabId};

    fn sample_session(id: u64, state: SessionState) -> jsh_core::Session {
        jsh_core::Session {
            id: SessionId(id),
            profile_id: ProfileId(1),
            state,
            tab_id: TabId(id),
            backend: None,
            started_at: chrono::Utc::now(),
            last_error: None,
        }
    }

    #[test]
    fn disconnect_clears_only_matching_active_session() {
        let active = Arc::new(Mutex::new(Some(SessionId(7))));
        clear_active_if_match(&active, SessionId(8));
        assert_eq!(*active.lock().unwrap(), Some(SessionId(7)));
        clear_active_if_match(&active, SessionId(7));
        assert_eq!(*active.lock().unwrap(), None);
    }

    #[test]
    fn snapshot_payload_marks_active_session_and_proto() {
        let sessions = vec![
            sample_session(1, SessionState::Active),
            sample_session(2, SessionState::Disconnected),
        ];
        let payload = session_snapshot_payload(&sessions, Some(SessionId(2)), None);
        let items = payload["sessions"].as_array().expect("sessions 数组");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["sid"], 1);
        assert_eq!(items[0]["active"], false);
        // 无 store 时按 session:ready 的兜底规则视为 LOCAL。
        assert_eq!(items[0]["proto"], "LOCAL");
        assert_eq!(items[1]["sid"], 2);
        assert_eq!(items[1]["active"], true);
        assert_eq!(items[1]["proto"], "LOCAL");
        assert!(items[1]["state"].as_str().unwrap().contains("Disconnected"));

        // 有 store 时按 profile 协议给出 proto，避免前端 resync 误判为 LOCAL。
        let sqlite = Arc::new(jsh_store::SqliteStore::in_memory().expect("内存数据库"));
        let store = jsh_store::AppStore::new(
            sqlite.clone(),
            sqlite,
            Arc::new(jsh_store::KeyringCredentialStore::new()),
        );
        for (id, protocol) in [
            (jsh_core::ProfileId(1), jsh_core::Protocol::Local),
            (jsh_core::ProfileId(2), jsh_core::Protocol::Ssh),
            (jsh_core::ProfileId(3), jsh_core::Protocol::Rdp),
        ] {
            let mut p = jsh_core::ConnectionProfile::new("p", protocol, "127.0.0.1", 22);
            p.id = id;
            store.upsert_profile(&p).expect("保存 profile");
        }
        let mut ssh_session = sample_session(2, SessionState::Active);
        ssh_session.profile_id = jsh_core::ProfileId(2);
        let mut rdp_session = sample_session(3, SessionState::Active);
        rdp_session.profile_id = jsh_core::ProfileId(3);
        let sessions_with_protos = vec![sessions[0].clone(), ssh_session, rdp_session];
        let payload = session_snapshot_payload(&sessions_with_protos, None, Some(&store));
        let items = payload["sessions"].as_array().expect("sessions 数组");
        assert_eq!(items[0]["proto"], "LOCAL");
        assert_eq!(items[1]["proto"], "SSH");
        assert_eq!(items[2]["proto"], "RDP");
        // 快照与 session:ready 同字段：ready 丢失时前端补建的标签不能缺 profileId 等。
        assert_eq!(items[1]["profileId"], "2");
        assert_eq!(items[1]["name"], "p");
        assert_eq!(items[1]["addr"], "127.0.0.1:22");
        assert_eq!(items[1]["osKind"], "unknown");
        assert_eq!(items[1]["smbWmi"], false);
        assert_eq!(items[2]["profileId"], "3");
        // 无 store 时保持旧载荷：不伪造 profile 字段。
        let bare = session_snapshot_payload(&sessions, None, None);
        assert!(bare["sessions"][0].get("profileId").is_none());
        assert_eq!(bare["sessions"][0]["proto"], "LOCAL");
    }

    #[test]
    fn terminal_flush_sends_idle_burst_immediately_and_batches_busy_stream() {
        // Idle longer than one batch: first chunk is flushed immediately (no fixed 16ms delay).
        assert!(can_flush_terminal(true, FLUSH_INTERVAL));
        assert!(can_flush_terminal(true, Duration::from_millis(500)));
        assert!(!can_flush_terminal(false, Duration::from_secs(10)));
        // Right after a flush, a second chunk waits only the remaining frame budget.
        let wait = next_event_wait(true, Duration::from_millis(4));
        assert_eq!(wait, Duration::from_millis(12));
        assert!(!can_flush_terminal(true, Duration::from_millis(4)));
        // With no pending output the loop does not spin every 16ms.
        assert_eq!(next_event_wait(false, Duration::ZERO), IDLE_WAIT);
        assert_eq!(next_event_wait(false, Duration::from_secs(8)), IDLE_WAIT);
    }
}
