// ── metrics / AI panel / forwarding helpers ───────────────────────────────

fn metrics_str(payload: &serde_json::Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn metrics_f64(payload: &serde_json::Value, key: &str) -> f64 {
    payload.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn parse_metrics_payload(payload: &serde_json::Value) -> Option<MetricsData> {
    if !payload.is_object() {
        return None;
    }
    let host = metrics_str(payload, "sysHost");
    if host.is_empty() && payload.get("cpuText").is_none() && payload.get("memText").is_none() {
        return None;
    }
    let cores: Vec<f32> = payload
        .get("cpuCores")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| {
                    x.as_f64()
                        .or_else(|| {
                            x.as_str()
                                .and_then(|s| s.trim().trim_end_matches('%').parse::<f64>().ok())
                        })
                        .or_else(|| x.as_u64().map(|u| u as f64))
                })
                .map(|v| v.clamp(0.0, 100.0) as f32)
                .collect()
        })
        .unwrap_or_default();
    let cpu_raw = metrics_f64(payload, "cpuPct");
    // Service payload: cpuPct = sysinfo global_cpu_usage()/100 (0..1).
    // Accept 0..100 percentage too for synthetic payloads.
    let cpu_pct = if cpu_raw <= 1.5 {
        (cpu_raw * 100.0) as f32
    } else {
        cpu_raw as f32
    }
    .clamp(0.0, 100.0);
    let core_count = payload
        .get("cpuCoreCount")
        .and_then(|v| v.as_u64())
        .map(|v| v as i32)
        .unwrap_or(cores.len() as i32);
    Some(MetricsData {
        host,
        os: metrics_str(payload, "sysOs"),
        kernel: metrics_str(payload, "sysKernel"),
        uptime: metrics_str(payload, "sysUptime"),
        timezone: metrics_str(payload, "timezone"),
        cpu_text: metrics_str(payload, "cpuText"),
        cpu_pct,
        cpu_core_count: core_count,
        cores,
        mem_ratio: metrics_f64(payload, "memRatio").clamp(0.0, 1.0) as f32,
        mem_text: metrics_str(payload, "memText"),
        mem_used: metrics_str(payload, "memUsed"),
        mem_cached: metrics_str(payload, "memCached"),
        mem_free: metrics_str(payload, "memFree"),
        disk_ratio: metrics_f64(payload, "diskRatio").clamp(0.0, 1.0) as f32,
        disk_text: metrics_str(payload, "diskText"),
        disk_read: metrics_str(payload, "diskRead"),
        disk_write: metrics_str(payload, "diskWrite"),
        disk_fs: metrics_str(payload, "diskFs"),
        net_up: metrics_str(payload, "netUp"),
        net_down: metrics_str(payload, "netDown"),
        net_up_total: metrics_str(payload, "netUpTotal"),
        net_down_total: metrics_str(payload, "netDownTotal"),
    })
}

fn metrics_updated_label() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 86400;
    format!(
        "更新于 {:02}:{:02}:{:02} UTC",
        s / 3600,
        (s % 3600) / 60,
        s % 60
    )
}

fn empty_metrics_view(proto: &str, source: &str) -> MetricsView {
    MetricsView {
        has_data: false,
        loading: false,
        error: "".into(),
        source_label: source.into(),
        proto: proto.into(),
        host: "".into(),
        os: "".into(),
        kernel: "".into(),
        uptime: "".into(),
        timezone: "".into(),
        cpu_text: "—".into(),
        cpu_pct: 0.0,
        cpu_core_count: 0,
        mem_pct_label: "0%".into(),
        mem_ratio: 0.0,
        mem_text: "—".into(),
        mem_used: "—".into(),
        mem_cached: "—".into(),
        mem_free: "—".into(),
        disk_pct_label: "0%".into(),
        disk_ratio: 0.0,
        disk_text: "—".into(),
        disk_read: "—".into(),
        disk_write: "—".into(),
        disk_fs: "".into(),
        net_up: "—".into(),
        net_down: "—".into(),
        net_up_total: "—".into(),
        net_down_total: "—".into(),
        updated_label: "".into(),
    }
}

fn push_metrics_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let source = match s.protocol {
        Protocol::Local => "本机",
        Protocol::Ssh => "远端",
        _ => "来源",
    };
    let mut view = empty_metrics_view(s.protocol.as_str(), source);
    let mut cores: Vec<f32> = Vec::new();
    if !s.can_monitor() {
        view.error = "仅 SSH / Local 会话支持监控".into();
    } else if s.phase != Phase::Ready {
        view.error = "会话尚未就绪，监控将在连接建立后开始".into();
    } else if let Some(err) = &s.metrics_error {
        view.error = err.clone().into();
    } else if let Some(m) = &s.metrics {
        view.has_data = true;
        view.host = m.host.clone().into();
        view.os = m.os.clone().into();
        view.kernel = m.kernel.clone().into();
        view.uptime = m.uptime.clone().into();
        view.timezone = m.timezone.clone().into();
        view.cpu_text = if m.cpu_text.is_empty() {
            format!("{:.0}%", m.cpu_pct).into()
        } else {
            m.cpu_text.clone().into()
        };
        view.cpu_pct = m.cpu_pct;
        view.cpu_core_count = m.cpu_core_count;
        view.mem_pct_label = format!("{:.0}%", m.mem_ratio * 100.0).into();
        view.mem_ratio = m.mem_ratio;
        view.mem_text = m.mem_text.clone().into();
        view.mem_used = m.mem_used.clone().into();
        view.mem_cached = m.mem_cached.clone().into();
        view.mem_free = m.mem_free.clone().into();
        view.disk_pct_label = format!("{:.0}%", m.disk_ratio * 100.0).into();
        view.disk_ratio = m.disk_ratio;
        view.disk_text = m.disk_text.clone().into();
        view.disk_read = m.disk_read.clone().into();
        view.disk_write = m.disk_write.clone().into();
        view.disk_fs = m.disk_fs.clone().into();
        view.net_up = m.net_up.clone().into();
        view.net_down = m.net_down.clone().into();
        view.net_up_total = m.net_up_total.clone().into();
        view.net_down_total = m.net_down_total.clone().into();
        view.updated_label = metrics_updated_label().into();
        cores = m.cores.clone();
    } else {
        view.loading = true;
    }
    ui.set_ws_metrics(view);
    ui.set_ws_metrics_cores(model(cores));
}

/// Enable metrics collection only for the visible active monitorable session.
fn sync_metrics_watch(st: &mut Inner) {
    let desired: Option<String> = if st.page == 1 {
        st.active_index().and_then(|idx| {
            let s = &st.sessions[idx];
            if s.phase == Phase::Ready && s.right_panel == 1 && s.can_monitor() && !s.graphics() {
                s.service_sid.clone()
            } else {
                None
            }
        })
    } else {
        None
    };
    if st.metrics_watched == desired {
        return;
    }
    if let Some(old) = st.metrics_watched.take() {
        let _ = st.backend.service().set_metrics_watch(&old, false);
    }
    if let Some(new) = desired {
        // Entering the monitor panel starts in the loading state until the
        // service pushes its first sample for the watched session.
        if let Some(idx) = session_index_by_sid(st, &new) {
            st.sessions[idx].metrics = None;
            st.sessions[idx].metrics_error = None;
        }
        match st.backend.service().set_metrics_watch(&new, true) {
            Ok(()) => st.metrics_watched = Some(new),
            Err(e) => {
                if let Some(idx) = session_index_by_sid(st, &new) {
                    st.sessions[idx].metrics_error = Some(format!("无法启动监控：{e}"));
                }
            }
        }
    }
}

fn ai_has_pending_confirm(chat: &AiChatState) -> bool {
    chat.items
        .iter()
        .any(|i| i.kind == AiItemKind::Tool && i.status == "pending-confirm")
}

fn ai_can_send(chat: &AiChatState) -> bool {
    !chat.in_flight
        && !ai_has_pending_confirm(chat)
        && (!chat.input.trim().is_empty() || !chat.images.is_empty())
}

fn ai_risk_kind(risk: &str) -> i32 {
    match risk.trim().to_ascii_lowercase().as_str() {
        "readonly" => 0,
        "write" => 1,
        "dangerous" => 2,
        _ => 3,
    }
}

fn ai_status_kind(status: &str) -> i32 {
    match status {
        "pending-confirm" => 0,
        "confirming" => 1,
        "running" => 1,
        "success" => 2,
        "failed" => 3,
        "denied" => 4,
        "cancelled" => 5,
        _ => 6,
    }
}

/// 限制 AI 工具参数/结果在 UI 中的预览长度，避免超长文本拖慢布局与滚动。
fn ai_preview_capped(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str(&format!("…（已截断，共 {count} 字符）"));
    out
}

fn build_ai_rows(chat: &AiChatState) -> Vec<AiItemRow> {
    let streaming_idx = if chat.in_flight {
        chat.items.iter().rposition(|i| {
            i.kind == AiItemKind::Assistant
                && (i.request_id == 0 || Some(i.request_id) == chat.streaming_request)
        })
    } else {
        None
    };
    chat.items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let args_preview = ai_preview_capped(&item.args_summary, 2048);
            let args_lines = (args_preview.chars().count() / 64 + 1).clamp(1, 8) as i32;
            AiItemRow {
                index: index as i32,
                kind: match item.kind {
                    AiItemKind::User => 0,
                    AiItemKind::Assistant => 1,
                    AiItemKind::Thinking => 2,
                    AiItemKind::Tool => 3,
                    AiItemKind::Error => 4,
                },
                text: item.text.clone().into(),
                streaming: streaming_idx == Some(index),
                thinking_expanded: item.expanded,
                thinking_chars: item.text.chars().count().min(i32::MAX as usize) as i32,
                request_id: item.request_id.min(i32::MAX as u64) as i32,
                call_id: item.call_id.clone().into(),
                tool_server: item.server.clone().into(),
                tool_name: item.tool.clone().into(),
                tool_risk: item.risk.clone().into(),
                risk_kind: ai_risk_kind(&item.risk),
                tool_status: item.status.clone().into(),
                status_kind: ai_status_kind(&item.status),
                args_summary: args_preview.into(),
                args_lines,
                result_summary: item.result_summary.clone().into(),
                pending_confirm: item.kind == AiItemKind::Tool && item.status == "pending-confirm",
                result_expanded: item.result_expanded,
            }
        })
        .collect()
}

fn push_ai_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    ui.set_ws_ai_items(model(build_ai_rows(&s.ai)));
    let image_rows: Vec<AiImageRow> =
        s.ai.images
            .iter()
            .enumerate()
            .map(|(index, img)| AiImageRow {
                index: index as i32,
                name: img.name.clone().into(),
                preview: decode_attachment_preview(&img.mime, &img.base64).unwrap_or_default(),
            })
            .collect();
    ui.set_ws_ai_images(model(image_rows));
    ui.set_ws_ai_in_flight(s.ai.in_flight);
    ui.set_ws_ai_input(s.ai.input.clone().into());
    ui.set_ws_ai_can_send(ai_can_send(&s.ai));
    ui.set_ws_ai_status(backend::ai_status_label(&st.app_settings.ai).into());
    ui.set_ws_ai_scroll_request(s.ai.scroll_tick);
}

fn ai_target_session_idx(st: &Inner, session_id: Option<&str>, request_id: u64) -> Option<usize> {
    if let Some(sid) = session_id {
        return session_index_by_sid(st, sid);
    }
    if let Some(idx) = st
        .sessions
        .iter()
        .position(|s| s.ai.streaming_request == Some(request_id))
    {
        return Some(idx);
    }
    st.active_index()
}

/// Returns false for a late/out-of-order event from a stopped/cleared round.
fn ai_accept_request(s: &mut Session, request_id: u64) -> bool {
    if request_id != 0 && request_id < s.ai.min_request_id {
        return false;
    }
    if request_id > s.ai.max_request_id {
        s.ai.max_request_id = request_id;
    }
    true
}

fn ai_begin_request(s: &mut Session, request_id: u64) {
    if s.ai.streaming_request.is_none() {
        s.ai.streaming_request = Some(request_id);
    }
    s.ai.in_flight = true;
    for it in s.ai.items.iter_mut() {
        if it.kind == AiItemKind::Assistant && it.request_id == 0 {
            it.request_id = request_id;
        }
    }
}

thread_local! {
    static TEST_CLIPBOARD_IMAGE: RefCell<Option<Result<Option<String>, String>>> =
        const { RefCell::new(None) };
}

/// 自检专用：注入剪贴板图片读取结果（None 表示无图片，Some(base64) 为 PNG）。
pub(crate) fn set_clipboard_image_for_test(value: Option<Result<Option<String>, String>>) {
    TEST_CLIPBOARD_IMAGE.with(|cell| *cell.borrow_mut() = value);
}

/// 读取系统剪贴板中的图片（Windows 通过 STA PowerShell 导出 PNG base64；其它平台明确不支持）。
fn read_clipboard_image_base64() -> Result<Option<String>, String> {
    if let Some(v) = TEST_CLIPBOARD_IMAGE.with(|cell| cell.borrow_mut().take()) {
        return v;
    }
    #[cfg(windows)]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $img=[System.Windows.Forms.Clipboard]::GetImage(); if ($null -eq $img) { exit 2 }; $ms=New-Object System.IO.MemoryStream; $img.Save($ms,[System.Drawing.Imaging.ImageFormat]::Png); [Console]::Out.Write([Convert]::ToBase64String($ms.ToArray()))";
        let powershell = std::env::var_os("SystemRoot")
            .map(|root| {
                std::path::PathBuf::from(root)
                    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
            })
            .filter(|p| p.is_file())
            .unwrap_or_else(|| std::path::PathBuf::from("powershell"));
        let out = std::process::Command::new(powershell)
            .args(["-NoProfile", "-STA", "-NonInteractive", "-Command", script])
            .output()
            .map_err(|e| format!("调用 PowerShell 读取剪贴板失败：{e}"))?;
        if out.status.code() == Some(2) {
            return Ok(None);
        }
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("PowerShell 剪贴板读取失败：{}", err.trim()));
        }
        let b64 = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if b64.is_empty() {
            Ok(None)
        } else {
            Ok(Some(b64))
        }
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// 校验并追加一张图片附件（上限 4 张、≤4MB）。
fn append_ai_attachment(
    s: &mut Session,
    mime: &str,
    base64: String,
    name: &str,
) -> Result<(), String> {
    if s.ai.images.len() >= 4 {
        return Err("单次最多附加 4 张图片".into());
    }
    let raw_len = base64::engine::general_purpose::STANDARD
        .decode(&base64)
        .map(|v| v.len())
        .unwrap_or_else(|_| base64.len() * 3 / 4);
    if raw_len > 4 * 1024 * 1024 {
        return Err(format!("图片 {name} 超过 4MB 限制，已跳过"));
    }
    s.ai.images.push(AiAttachmentState {
        mime: mime.to_string(),
        base64,
        name: name.to_string(),
    });
    Ok(())
}

fn ai_read_image_file(path: &std::path::Path) -> Result<AiAttachmentState, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取图片信息失败：{e}"))?;
    if meta.len() > 4 * 1024 * 1024 {
        return Err("超过 4MB 限制".into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return Err("仅支持 PNG / JPEG / WebP / GIF 图片".into()),
    };
    let bytes = std::fs::read(path).map_err(|e| format!("读取图片失败：{e}"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    Ok(AiAttachmentState {
        mime: mime.to_string(),
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        name,
    })
}

/// 尝试把剪贴板图片附加到当前 AI 输入框；返回 true 表示已处理/已消费该粘贴动作。
fn paste_clipboard_image_into_ai(ui: &AppWindow, st: &mut Inner) -> bool {
    let Some(idx) = st.active_index() else {
        return false;
    };
    if st.sessions[idx].right_panel != 2 {
        return false;
    }
    if st.sessions[idx].ai.in_flight {
        notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再粘贴图片");
        return true;
    }
    if st.sessions[idx].ai.images.len() >= 4 {
        notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
        return true;
    }
    match read_clipboard_image_base64() {
        Ok(Some(b64)) => {
            let session = &mut st.sessions[idx];
            match append_ai_attachment(session, "image/png", b64, "截图.png") {
                Ok(()) => {
                    push_workspace(ui, st);
                    notify(ui, &st.toast_gen, "已从剪贴板粘贴截图");
                }
                Err(e) => notify(ui, &st.toast_gen, e),
            }
            true
        }
        Ok(None) => false,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("读取剪贴板图片失败：{e}"));
            false
        }
    }
}

fn ai_send_text(ui: &AppWindow, st: &mut Inner, text: &str) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let trimmed = text.trim().to_string();
    let attached_count = st.sessions[idx].ai.images.len();
    if trimmed.is_empty() && attached_count == 0 {
        return;
    }
    if st.sessions[idx].ai.in_flight {
        notify(ui, &st.toast_gen, "AI 正在处理中，请先停止或等待完成");
        return;
    }
    if ai_has_pending_confirm(&st.sessions[idx].ai) {
        notify(ui, &st.toast_gen, "请先处理等待中的工具确认");
        return;
    }
    let ai_cfg = st.backend.service().get_settings().ai;
    if let Err(msg) = backend::ai_ready_check(&ai_cfg) {
        {
            let s = &mut st.sessions[idx];
            let mut item = AiItem::new(AiItemKind::Error);
            item.text = msg;
            s.ai.items.push(item);
            s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
        }
        push_workspace(ui, st);
        notify(ui, &st.toast_gen, "AI 未就绪：请检查 设置 → AI 助手");
        return;
    }
    let prompt_text = if trimmed.is_empty() {
        "请分析附带的图片内容并给出建议。".to_string()
    } else {
        trimmed
    };
    let images: Vec<jsh_protocol::AiImageAttachment> = st.sessions[idx]
        .ai
        .images
        .iter()
        .map(|a| jsh_protocol::AiImageAttachment {
            mime_type: a.mime.clone(),
            base64: a.base64.clone(),
        })
        .collect();
    let images_arg = if images.is_empty() {
        None
    } else {
        Some(images)
    };
    let sid = st.sessions[idx].service_sid.clone();
    match st
        .backend
        .service()
        .ai_prompt(&prompt_text, sid.as_deref(), images_arg)
    {
        Ok(()) => {
            {
                let s = &mut st.sessions[idx];
                let mut user = AiItem::new(AiItemKind::User);
                user.text = prompt_text;
                s.ai.items.push(user);
                let assistant = AiItem::new(AiItemKind::Assistant);
                s.ai.items.push(assistant);
                s.ai.input.clear();
                s.ai.images.clear();
                s.ai.in_flight = true;
                s.ai.streaming_request = None;
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
            }
            ui.set_ws_ai_input("".into());
            push_workspace(ui, st);
        }
        Err(e) => {
            {
                let s = &mut st.sessions[idx];
                let mut item = AiItem::new(AiItemKind::Error);
                item.text = format!("发送失败：{e}");
                s.ai.items.push(item);
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
            }
            push_workspace(ui, st);
            notify(ui, &st.toast_gen, format!("AI 请求失败：{e}"));
        }
    }
}

fn parse_forward_rows(values: Vec<serde_json::Value>) -> Vec<ForwardData> {
    values
        .into_iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|x| x.as_u64())
                .or_else(|| v.get("id").and_then(|x| x.as_i64()).map(|i| i as u64))?;
            let kind = v
                .get("kind")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "转发".to_string());
            let desc = v
                .get("desc")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            Some(ForwardData { id, kind, desc })
        })
        .collect()
}

fn refresh_forwards_for_session(st: &mut Inner, idx: usize) {
    let sid = st.sessions[idx].service_sid.clone();
    let rows = if st.sessions[idx].protocol == Protocol::Ssh {
        match sid {
            Some(sid) => parse_forward_rows(st.backend.service().list_forwards(&sid)),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    st.sessions[idx].forwards = rows;
    st.sessions[idx].forwards_loaded = true;
}

fn push_forwards_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let rows: Vec<ForwardRow> = s
        .forwards
        .iter()
        .map(|f| ForwardRow {
            id: f.id.min(i32::MAX as u64) as i32,
            kind: f.kind.clone().into(),
            desc: f.desc.clone().into(),
        })
        .collect();
    ui.set_ws_forwards(model(rows));
    ui.set_ws_forward_kind(s.forward_kind);
    ui.set_ws_forward_listen(s.forward_listen.clone().into());
    ui.set_ws_forward_target(s.forward_target.clone().into());
    let ready = s.protocol == Protocol::Ssh && s.phase == Phase::Ready && s.service_sid.is_some();
    ui.set_ws_forward_session_ready(ready);
    ui.set_ws_agent_forwarding(st.agent_forwarding);
}

fn push_host_targets_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let ready = s.protocol == Protocol::Ssh && s.phase == Phase::Ready && s.service_sid.is_some();
    let mut container_rows: Vec<ContainerRow> = Vec::new();
    let mut shell_rows: Vec<HiddenShellRow> = Vec::new();
    let mut system = String::new();
    let mut notes = String::new();
    let raw_query = s.container_query.clone();
    let query = raw_query.trim().to_lowercase();
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if let Some(targets) = &s.host_targets {
        system = targets.system.clone();
        notes = targets.notes.join("；");
        for (source_index, c) in targets.containers.iter().enumerate() {
            if !tokens.is_empty() {
                let hay = format!(
                    "{} {} {} {} {}",
                    c.name.to_lowercase(),
                    c.kind.label().to_lowercase(),
                    c.id.to_lowercase(),
                    c.about.to_lowercase(),
                    c.status.to_lowercase()
                );
                if !tokens.iter().all(|t| hay.contains(t)) {
                    continue;
                }
            }
            let enter = c.enter_command();
            let enterable = enter.is_ok();
            let tip = match enter {
                Ok(_) => format!("单击在新标签页中进入 {}（{}）", c.name, c.kind.label()),
                Err(e) => e,
            };
            let can_start = !c.running
                && c.action_command(jsh_app_service::HostContainerAction::Start)
                    .is_ok();
            let can_stop = c.running
                && c.action_command(jsh_app_service::HostContainerAction::Stop)
                    .is_ok();
            let can_restart = c
                .action_command(jsh_app_service::HostContainerAction::Restart)
                .is_ok()
                && (!matches!(
                    c.kind,
                    jsh_app_service::HostContainerKind::ProxmoxLxc
                        | jsh_app_service::HostContainerKind::ProxmoxVm
                ) || c.running);
            container_rows.push(ContainerRow {
                kind_code: c.kind.code(),
                kind_label: c.kind.label().into(),
                id: c.id.clone().into(),
                name: c.name.clone().into(),
                about: c.about.clone().into(),
                status: c.status_label().into(),
                running: c.running,
                enterable,
                tip: tip.into(),
                source_index: source_index as i32,
                can_start,
                can_stop,
                can_restart,
            });
        }
        for sh in &targets.shells {
            let attach = sh.attach_command();
            let attachable = attach.is_ok();
            let tip = match attach {
                Ok(_) => format!("单击在新标签页中附加 {} 会话：{}", sh.mux.label(), sh.name),
                Err(e) => e,
            };
            shell_rows.push(HiddenShellRow {
                mux_code: sh.mux.code(),
                mux_label: sh.mux.label().into(),
                id: sh.id.clone().into(),
                name: sh.name.clone().into(),
                detail: format!("在新标签页中附加 {}", sh.mux.label()).into(),
                attachable,
                tip: tip.into(),
            });
        }
    }
    ui.set_ws_container_query(raw_query.into());
    ui.set_ws_containers(model(container_rows));
    ui.set_ws_hidden_shells(model(shell_rows));
    ui.set_ws_host_targets_loading(s.host_targets_loading);
    ui.set_ws_host_targets_error(s.host_targets_error.clone().unwrap_or_default().into());
    ui.set_ws_host_targets_notes(notes.into());
    ui.set_ws_host_targets_system(system.into());
    ui.set_ws_host_targets_ready(ready);
}

fn validate_forward_host_port(raw: &str, label: &str) -> Result<(), String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    let (host, port) = t
        .rsplit_once(':')
        .ok_or_else(|| format!("{label}格式应为 host:port"))?;
    let host = host.trim().trim_matches(|c| c == '[' || c == ']');
    if host.is_empty() {
        return Err(format!("{label}缺少主机名"));
    }
    let port_num: u16 = port
        .trim()
        .parse()
        .map_err(|_| format!("{label}端口无效（应为 1-65535）"))?;
    if port_num == 0 {
        return Err(format!("{label}端口必须在 1-65535"));
    }
    Ok(())
}

/// Validate the port-forward form; returns normalized `(listen, target)`.
pub(crate) fn validate_forward_form(
    kind: i32,
    listen: &str,
    target: &str,
) -> Result<(String, String), String> {
    if !matches!(kind, 0..=2) {
        return Err("无效的转发类型".to_string());
    }
    let listen = listen.trim().to_string();
    validate_forward_host_port(&listen, "监听地址")?;
    if kind == 2 {
        Ok((listen, String::new()))
    } else {
        let target = target.trim().to_string();
        validate_forward_host_port(&target, "目标地址")?;
        Ok((listen, target))
    }
}

fn provider_defaults(provider: &str) -> (&'static str, &'static str, &'static str) {
    match provider {
        "Anthropic" => (
            "https://api.anthropic.com/v1",
            "claude-3-5-sonnet-latest",
            "4096",
        ),
        "Ollama" => ("http://localhost:11434", "llama3.2", "4096"),
        "Echo" => ("", "", "4096"),
        _ => ("https://api.openai.com/v1", "gpt-4o-mini", "4096"),
    }
}

fn build_ai_form_view(st: &Inner) -> AiFormView {
    let f = &st.ai_draft;
    let need_key = matches!(f.provider.as_str(), "OpenAI" | "Anthropic");
    let show_text_fields = f.provider != "Echo";
    let vault_locked = st.vault.mode == "vault" && !st.vault.unlocked;
    let key_status = if !f.key_input.trim().is_empty() {
        "将保存新密钥（不回显）".to_string()
    } else if f.key_clear {
        "保存后将清除已保存密钥".to_string()
    } else if vault_locked && f.has_key {
        "保险库已锁定：已保存密钥暂不可读取；解锁后自动恢复显示与修改".to_string()
    } else if vault_locked {
        "保险库已锁定：解锁后可读取/设置密钥（当前未显示已保存密钥）".to_string()
    } else if f.has_key {
        "已保存密钥（留空保留原 Key）".to_string()
    } else {
        "未设置密钥（仅保存在本机，不写入日志）".to_string()
    };
    let key_placeholder = if f.has_key && !f.key_clear {
        "已保存（留空保留原 Key）"
    } else if need_key {
        "sk-…"
    } else {
        "无需密钥"
    };
    AiFormView {
        enabled: f.enabled,
        provider: f.provider.clone().into(),
        base_url: f.base_url.clone().into(),
        model: f.model.clone().into(),
        key_input: f.key_input.clone().into(),
        key_placeholder: key_placeholder.into(),
        key_status: key_status.into(),
        key_clear_pending: f.key_clear,
        key_can_clear: f.has_key || !f.key_input.is_empty() || f.key_clear,
        show_base_url: show_text_fields,
        show_key: need_key,
        show_model: show_text_fields,
        show_max_tokens: f.provider == "Anthropic",
        max_tokens: f.max_tokens.clone().into(),
        system_prompt: f.system_prompt.clone().into(),
        prompt_preset: f.prompt_preset.clone().into(),
        thinking: f.thinking.clone().into(),
        allowed_hosts: f.allowed_hosts.clone().into(),
        allow_read_terminal: f.allow_read_terminal,
        allow_write_terminal: f.allow_write_terminal,
        allow_list_sessions: f.allow_list_sessions,
        allow_list_profiles: f.allow_list_profiles,
        allow_file_list: f.allow_file_list,
        allow_file_read: f.allow_file_read,
        mcp_tool_names: f.mcp_tool_names.clone().into(),
        require_confirm_write: f.require_confirm_write,
        auto_tools: f.auto_tools_enabled,
        max_rounds: f.max_rounds.clone().into(),
        max_calls: f.max_calls.clone().into(),
        test_busy: st.ai_test_busy,
        test_status: st.ai_test_status.clone().into(),
        status_text: backend::ai_status_label(&st.app_settings.ai).into(),
        fetched_models: model(
            st.ai_fetched_models
                .iter()
                .map(|m| m.clone().into())
                .collect::<Vec<SharedString>>(),
        ),
    }
}

fn push_ai_settings_ui(ui: &AppWindow, st: &Inner) {
    ui.set_ai_form(build_ai_form_view(st));
    ui.set_settings_dirty(st.is_dirty());
}

// ── projection: graphics / MCP / security / about settings ────────────────

fn mcp_info_from(info: &jsh_app_service::commands::McpServerInfoDto) -> McpInfoState {
    let tools_text = info
        .tools
        .iter()
        .map(|t| format!("[{}] {} — {}", t.risk, t.name, t.description))
        .collect::<Vec<_>>()
        .join("\n");
    McpInfoState {
        version: info.version.clone(),
        exe_path: info.exe_path.clone(),
        transport: info.transport.clone(),
        running: info.running_as_server,
        tools_count: info.tools.len() as i32,
        tools_text,
        auth_note: info.auth_note.clone(),
        allow_flags: info.allow_flags.join(" · "),
        audit_log_path: info.audit_log_path.clone(),
    }
}

fn mcp_scope_label(s: &McpServerConfig) -> String {
    match &s.scope {
        None => "全量（仅受全局 ToolPolicy 授权约束）".to_string(),
        Some(sc) => {
            let hosts = if sc.allowed_hosts.is_empty() {
                "不限".to_string()
            } else {
                sc.allowed_hosts.join(",")
            };
            let tools = if sc.allowed_tools.is_empty() {
                "不限".to_string()
            } else {
                sc.allowed_tools.join(",")
            };
            let denied = if sc.denied_tools.is_empty() {
                "无".to_string()
            } else {
                sc.denied_tools.join(",")
            };
            format!(
                "主机 {} · 允许工具 {} · 拒绝 {} · 风险上限 {:?}",
                hosts, tools, denied, sc.max_risk
            )
        }
    }
}

fn build_mcp_config_json(st: &Inner) -> (String, String) {
    let kind = st.extra_ui.mcp_client_kind.clamp(0, 4);
    let http_mode = st.extra_ui.mcp_config_mode == 0;
    let exe = st
        .extra_ui
        .mcp_info
        .as_ref()
        .map(|i| i.exe_path.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "jokershell-desktop".into())
        });
    let mut allow: Vec<String> = Vec::new();
    let grant = st
        .extra_draft
        .mcp_http_grant_level
        .trim()
        .to_ascii_lowercase();
    if grant == "write" || grant == "dangerous" {
        allow.push(grant);
    }
    if st.extra_draft.mcp_http_allow_local_fs {
        allow.push("local-fs".into());
    }
    for t in backend::parse_list_text(&st.extra_draft.mcp_allowed_tags) {
        allow.push(format!("tag:{t}"));
    }
    for h in backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts) {
        allow.push(format!("host:{h}"));
    }
    let mut args = vec!["--mcp-server".to_string()];
    if !allow.is_empty() {
        args.push("--mcp-allow".into());
        args.push(allow.join(","));
    }
    // 内置 HTTP 端点：0.0.0.0 / :: 对外展示回环地址，端口夹在 1024..=65535。
    let raw_host = st.extra_draft.mcp_http_host.trim();
    let host = if raw_host.is_empty() || raw_host == "0.0.0.0" || raw_host == "::" {
        "127.0.0.1"
    } else {
        raw_host
    };
    let port = st
        .extra_draft
        .mcp_http_port
        .trim()
        .parse::<u32>()
        .ok()
        .map(|p| p.clamp(1024, 65535))
        .unwrap_or(18923);
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let url = format!("http://{host_part}:{port}/mcp");
    let token = st
        .extra_ui
        .http_visible_token
        .clone()
        .unwrap_or_else(|| "<请点击「查看历史 Token」解锁后复制，或先启用服务生成 Token>".into());
    let vscode = kind == 3;
    let server = if http_mode {
        if vscode {
            serde_json::json!({
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") }
            })
        } else {
            serde_json::json!({
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") }
            })
        }
    } else if vscode {
        serde_json::json!({
            "type": "stdio",
            "command": exe,
            "args": args
        })
    } else {
        serde_json::json!({
            "command": exe,
            "args": args
        })
    };
    let root_key = if vscode { "servers" } else { "mcpServers" };
    let cfg = serde_json::json!({ root_key: { "jokershell": server } });
    let json = serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| "{}".into());
    let path = match kind {
        0 => "Windows: %APPDATA%\\Claude\\claude_desktop_config.json · macOS: ~/Library/Application Support/Claude/claude_desktop_config.json",
        1 => "全局 ~/.cursor/mcp.json，或项目内 .cursor/mcp.json",
        2 => "%APPDATA%\\Code\\User\\globalStorage\\saoudrizwan.claude-dev\\settings\\cline_mcp_settings.json",
        3 => "工作区 .vscode/mcp.json，或用户级 mcp.json",
        _ => "任何支持 stdio 传输的 MCP 客户端（Continue / Codex / OpenCode 等按各自文档放置）",
    };
    (json, path.to_string())
}

fn build_graphics_form(st: &Inner) -> GraphicsFormView {
    let spec = st.backend.service().runtime().gfx_spec();
    let decode_label = match st.extra_draft.gfx_decode.as_str() {
        "gpu" => "优先 GPU 硬解（失败回退 CPU）",
        "cpu" => "强制 CPU 软件路径",
        _ => "自动（优先 GPU，回退 CPU）",
    };
    let effective = format!(
        "当前服务端图形规格：{}×{} @ {} fps（上限）· 解码偏好：{} · 保存设置后热更新",
        spec.width, spec.height, spec.fps, decode_label
    );
    GraphicsFormView {
        resolution: st.extra_draft.gfx_resolution.clone().into(),
        fps: st.extra_draft.gfx_fps.clone().into(),
        decode: st.extra_draft.gfx_decode.clone().into(),
        effective: effective.into(),
        rdp_share_enabled: st.extra_draft.rdp_share_enabled,
        rdp_share_directory: st.extra_draft.rdp_share_directory.clone().into(),
        rdp_share_read_only: st.extra_draft.rdp_share_read_only,
        rdp_share_confirm: st.extra_ui.rdp_share_confirm.clone().into(),
        gfx_error: st.extra_ui.gfx_error.clone().into(),
    }
}

fn build_mcp_form(st: &Inner) -> McpFormView {
    let rows: Vec<McpRow> = st
        .extra_draft
        .mcp_servers
        .iter()
        .map(|s| {
            let connected = st.extra_ui.mcp_status.contains_key(&s.id);
            let tools = st.extra_ui.mcp_tools.get(&s.id);
            let tools_count = tools.map(|v| v.len() as i32).unwrap_or(0);
            let tools_text = tools
                .map(|list| {
                    list.iter()
                        .map(|(n, d)| format!("• {n} — {d}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            McpRow {
                id: s.id.clone().into(),
                name: s.name.clone().into(),
                command: s.command.clone().into(),
                args_label: backend::args_to_text(&s.args).into(),
                enabled: s.enabled,
                auto_start: s.auto_start,
                connected,
                status: st
                    .extra_ui
                    .mcp_status
                    .get(&s.id)
                    .cloned()
                    .unwrap_or_default()
                    .into(),
                busy: st.extra_ui.mcp_busy.contains(&s.id),
                tools_count,
                tools_expanded: st.extra_ui.mcp_tools_expanded.contains(&s.id),
                tools_text: tools_text.into(),
                scope_label: mcp_scope_label(s).into(),
            }
        })
        .collect();
    let call_servers: Vec<McpRow> = st
        .extra_draft
        .mcp_servers
        .iter()
        .filter(|s| st.extra_ui.mcp_status.contains_key(&s.id))
        .map(|s| McpRow {
            id: s.id.clone().into(),
            name: s.name.clone().into(),
            command: "".into(),
            args_label: "".into(),
            enabled: s.enabled,
            auto_start: s.auto_start,
            connected: true,
            status: "".into(),
            busy: false,
            tools_count: 0,
            tools_expanded: false,
            tools_text: "".into(),
            scope_label: "".into(),
        })
        .collect();
    let ed = st.extra_ui.mcp_editor.as_ref();
    let editor_title = match ed {
        Some(e) if e.original_id.is_some() => "编辑 MCP 服务器",
        Some(_) => "新增 MCP 服务器",
        None => "",
    };
    let (config_json, client_config_path) = build_mcp_config_json(st);
    let (
        server_version,
        server_exe,
        server_transport,
        server_running,
        server_tools_count,
        server_tools_text,
        server_auth_note,
        server_allow_flags,
        server_audit_path,
    ) = match st.extra_ui.mcp_info.as_ref() {
        Some(i) => (
            i.version.clone(),
            i.exe_path.clone(),
            i.transport.clone(),
            i.running,
            i.tools_count,
            i.tools_text.clone(),
            i.auth_note.clone(),
            i.allow_flags.clone(),
            i.audit_log_path.clone(),
        ),
        None => (
            env!("CARGO_PKG_VERSION").to_string(),
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            "stdio".into(),
            false,
            0,
            String::new(),
            String::new(),
            String::new(),
            st.backend
                .data_dir()
                .join("logs")
                .join("mcp-audit.log")
                .display()
                .to_string(),
        ),
    };
    let hs = st.extra_ui.http_status.as_ref();
    let token_note = hs
        .filter(|s| s.token_locked || s.token_error.is_some())
        .map(|s| {
            if s.token_locked {
                let detail = s
                    .token_error
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(|e| format!("（{e}）"))
                    .unwrap_or_default();
                format!(" · 保险库已锁定，无法读取 Token{detail}；解锁后可用")
            } else {
                format!(
                    " · 读取 Token 状态失败：{}",
                    s.token_error.as_deref().unwrap_or("未知错误")
                )
            }
        })
        .unwrap_or_default();
    let http_status_label = match hs {
        Some(s) if s.running => format!("运行中 · {} · {}{token_note}", s.bind_addr, s.url),
        Some(s) => format!(
            "已停止 · 配置 {}:{} · 权限 {}{token_note}",
            s.host, s.port, s.grant_level
        ),
        None => "状态未知（打开设置后自动刷新）".to_string(),
    };
    let http_error = if !st.extra_ui.http_error.is_empty() {
        st.extra_ui.http_error.clone()
    } else {
        hs.and_then(|s| s.last_error.clone()).unwrap_or_default()
    };
    let scope_query = st.extra_ui.mcp_scope_query.trim().to_lowercase();
    let allowed_hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
    let allowed_tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
    let scope_profiles: Vec<McpScopeProfile> = st
        .model
        .connections
        .iter()
        .filter(|c| {
            scope_query.is_empty()
                || c.name.to_lowercase().contains(&scope_query)
                || c.host.to_lowercase().contains(&scope_query)
                || c.address().to_lowercase().contains(&scope_query)
        })
        .map(|c| {
            let token = if c.name.trim().is_empty() {
                c.address()
            } else {
                c.name.trim().to_string()
            };
            let selected = allowed_hosts
                .iter()
                .any(|h| h == &token || h == &c.host || h == &c.address());
            McpScopeProfile {
                id: c.id,
                name: c.name.clone().into(),
                address: c.address().into(),
                protocol: c.protocol.as_str().into(),
                group: c.group.clone().unwrap_or_default().into(),
                selected,
            }
        })
        .collect();
    let mut tag_names: Vec<String> = Vec::new();
    for c in &st.model.connections {
        if let Some(g) = c.group.as_ref().filter(|g| !g.trim().is_empty()) {
            if !tag_names.contains(g) {
                tag_names.push(g.clone());
            }
        }
    }
    for g in &st.model.groups {
        if !g.trim().is_empty() && !tag_names.contains(g) {
            tag_names.push(g.clone());
        }
    }
    let scope_tags: Vec<McpScopeTag> = tag_names
        .into_iter()
        .map(|t| McpScopeTag {
            selected: allowed_tags.contains(&t),
            name: t.into(),
        })
        .collect();
    McpFormView {
        rows: model(rows),
        editor_open: ed.is_some(),
        editor_title: editor_title.into(),
        edit_id: ed.map(|e| e.id.clone()).unwrap_or_default().into(),
        edit_name: ed.map(|e| e.name.clone()).unwrap_or_default().into(),
        edit_command: ed.map(|e| e.command.clone()).unwrap_or_default().into(),
        edit_args: ed.map(|e| e.args.clone()).unwrap_or_default().into(),
        edit_env: ed.map(|e| e.env.clone()).unwrap_or_default().into(),
        edit_enabled: ed.map(|e| e.enabled).unwrap_or(true),
        edit_auto_start: ed.map(|e| e.auto_start).unwrap_or(false),
        editor_error: st.extra_ui.mcp_editor_error.clone().into(),
        server_version: server_version.into(),
        server_exe: server_exe.into(),
        server_transport: server_transport.into(),
        server_running,
        server_tools_count,
        server_tools_text: server_tools_text.into(),
        server_auth_note: server_auth_note.into(),
        server_allow_flags: server_allow_flags.into(),
        client_kind: st.extra_ui.mcp_client_kind,
        config_mode: st.extra_ui.mcp_config_mode,
        client_config_path: client_config_path.into(),
        config_json: config_json.into(),
        call_servers: model(call_servers),
        call_server: st.extra_ui.mcp_call_server.clone().into(),
        call_tool: st.extra_ui.mcp_call_tool.clone().into(),
        call_args: if st.extra_ui.mcp_call_args.is_empty() {
            "{}".into()
        } else {
            st.extra_ui.mcp_call_args.clone().into()
        },
        call_result: st.extra_ui.mcp_call_result.clone().into(),
        calling: st.extra_ui.mcp_calling,
        edit_limit_scope: ed.map(|e| e.limit_scope).unwrap_or(false),
        edit_scope_hosts: ed.map(|e| e.scope_hosts.clone()).unwrap_or_default().into(),
        edit_scope_tools: ed.map(|e| e.scope_tools.clone()).unwrap_or_default().into(),
        edit_scope_denied: ed
            .map(|e| e.scope_denied.clone())
            .unwrap_or_default()
            .into(),
        edit_scope_risk: ed.map(|e| e.scope_max_risk).unwrap_or(2),
        http_running: hs.map(|s| s.running).unwrap_or(false),
        http_enabled: st.extra_draft.mcp_http_enabled,
        http_host: st.extra_draft.mcp_http_host.clone().into(),
        http_port: st.extra_draft.mcp_http_port.clone().into(),
        http_grant_level: st.extra_draft.mcp_http_grant_level.clone().into(),
        http_allow_local_fs: st.extra_draft.mcp_http_allow_local_fs,
        http_local_root: st.extra_draft.mcp_local_root.clone().into(),
        http_allowed_tags: st.extra_draft.mcp_allowed_tags.clone().into(),
        http_allowed_hosts: st.extra_draft.mcp_allowed_hosts.clone().into(),
        http_busy: st.extra_ui.http_busy,
        http_error: http_error.into(),
        http_status_label: http_status_label.into(),
        http_bind_addr: hs.map(|s| s.bind_addr.clone()).unwrap_or_default().into(),
        http_url: hs.map(|s| s.url.clone()).unwrap_or_default().into(),
        http_has_token: hs.map(|s| s.has_token).unwrap_or(false),
        http_token_mask: hs.map(|s| s.token_mask.clone()).unwrap_or_default().into(),
        http_token_locked: hs.map(|s| s.token_locked).unwrap_or(false),
        http_token_error: hs
            .and_then(|s| s.token_error.clone())
            .unwrap_or_default()
            .into(),
        http_auth_requires_pass: hs.map(|s| s.auth_requires_vault_passphrase).unwrap_or(true),
        http_visible_token: st
            .extra_ui
            .http_visible_token
            .clone()
            .unwrap_or_default()
            .into(),
        audit_tail: st.extra_ui.audit_tail.join("\n").into(),
        audit_path: server_audit_path.into(),
        mcp_error: st.extra_ui.mcp_error.clone().into(),
        scope_query: st.extra_ui.mcp_scope_query.clone().into(),
        scope_profiles: model(scope_profiles),
        scope_tags: model(scope_tags),
    }
}

fn build_security_form(st: &Inner) -> SecurityFormView {
    SecurityFormView {
        vault_old_pass: st.extra_ui.vault_old_pass.clone().into(),
        vault_new_pass: st.extra_ui.vault_new_pass.clone().into(),
        vault_new_confirm: st.extra_ui.vault_new_confirm.clone().into(),
        vault_export_pass: st.extra_ui.vault_export_pass.clone().into(),
        vault_change_error: st.extra_ui.vault_change_error.clone().into(),
        vault_export_status: st.extra_ui.vault_export_status.clone().into(),
        vault_aux_busy: st.extra_ui.vault_aux_busy,
        known_hosts_text: st.extra_ui.known_hosts_text.clone().into(),
        known_hosts_summary: st.extra_ui.known_hosts_summary.clone().into(),
        known_hosts_conflicts: st.extra_ui.known_hosts_conflicts.clone().into(),
        known_hosts_has_result: st.extra_ui.known_hosts_has_result,
        known_hosts_has_conflicts: st.extra_ui.known_hosts_has_conflicts,
        known_hosts_error: st.extra_ui.known_hosts_error.clone().into(),
        logging_enabled: st.extra_draft.logging_enabled,
        logging_transfer: st.extra_draft.logging_transfer,
        logging_command: st.extra_draft.logging_command,
        cleanup_enabled: st.extra_draft.cleanup_enabled,
        cleanup_purge_audit: st.extra_draft.cleanup_purge_audit,
        cleanup_server: st.extra_draft.cleanup_server,
        cleanup_confirm: st.extra_ui.cleanup_confirm.clone().into(),
    }
}

fn build_about_form(st: &Inner) -> AboutFormView {
    let tray_supported = crate::tray::is_supported();
    let close_action = match st.prefs.close_action {
        CloseAction::Ask => "ask",
        CloseAction::Tray => "tray",
        CloseAction::Quit => "quit",
    };
    let close_action_note = match st.prefs.close_action {
        CloseAction::Ask => "关闭窗口时弹出确认框（询问）；取消则保持窗口。",
        CloseAction::Tray if tray_supported => {
            "关闭窗口时隐藏到系统托盘（双击托盘图标或右键菜单可恢复/退出）。"
        }
        CloseAction::Tray => "当前平台暂未实现系统托盘，实际关闭时按「询问」回退处理。",
        CloseAction::Quit => "关闭窗口时直接退出应用并关闭会话/后台服务。",
    };
    let (update_channel, update_channel_note) = match crate::updater::current_channel() {
        Ok(crate::updater::ReleaseChannel::Stable) => (
            "stable",
            "正式渠道：启动与手动检查仅使用 GitHub Release 正式安装包，不接收预览资产。"
                .to_string(),
        ),
        Ok(crate::updater::ReleaseChannel::Preview) => (
            "preview",
            crate::updater::preview_channel_message(env!("CARGO_PKG_VERSION")),
        ),
        Err(e) => (
            "invalid",
            format!("更新渠道配置无效，已禁用自动更新检查：{e}"),
        ),
    };
    let prefs_protected_reason = st.backend.prefs_protection();
    let prefs_protected = prefs_protected_reason.is_some();
    let prefs_attention =
        prefs_protected || !st.prefs_save_error.is_empty() || st.prefs_save_failed;
    let prefs_can_retry =
        st.prefs_dirty_since.is_some() || st.prefs_save_failed || !st.prefs_save_error.is_empty();
    let prefs_status = if let Some(err) = &prefs_protected_reason {
        format!(
            "原生偏好文件受保护（启动时读取失败，原文件字节未被改动）：{err}。请使用「备份原文件并重置默认偏好」或修复/移走原文件后再保存。"
        )
    } else if !st.prefs_save_error.is_empty() {
        format!(
            "原生偏好保存失败，待保存更改已保留：{}。可点击「立即重新保存」重试。",
            st.prefs_save_error
        )
    } else if st.prefs_dirty_since.is_some() {
        "原生偏好有尚未写入磁盘的更改（即将自动重试保存）。".to_string()
    } else {
        format!("原生偏好已同步：{}", st.backend.prefs_path().display())
    };
    AboutFormView {
        version: format!("v{}", env!("CARGO_PKG_VERSION")).into(),
        build_info: "Rust + Slint 1.19 · Winit + Skia".into(),
        data_dir: st.backend.data_dir().display().to_string().into(),
        licenses: "russh · IronRDP · rmcp · portable-pty · sysinfo · jsh-terminal-view · Slint（及传递依赖，遵循 MIT / Apache-2.0 等开源许可）".into(),
        update_status: st.extra_ui.about_update_status.clone().into(),
        update_channel: update_channel.into(),
        update_channel_note: update_channel_note.into(),
        close_action: close_action.into(),
        close_action_note: close_action_note.into(),
        prefs_status: prefs_status.into(),
        prefs_protected,
        prefs_can_retry,
        prefs_attention,
        data_migration_note: "旧版数据迁移：普通启动不会自动复制旧数据目录；如需迁移，请显式传入 `--legacy-data-dir <旧数据目录>`，失败会中止启动且保留源数据。".into(),
    }
}

fn build_update_view(st: &Inner) -> UpdateView {
    let info = st.update_result.as_ref();
    let progress = st.update_progress.as_ref();
    let asset_size_label = info
        .filter(|i| i.asset_size > 0)
        .map(|i| format_size(i.asset_size))
        .unwrap_or_default();
    let progress_size_label = progress
        .map(|p| {
            if p.total > 0 {
                format!("{} / {}", format_size(p.downloaded), format_size(p.total))
            } else if p.downloaded > 0 {
                format_size(p.downloaded)
            } else {
                String::new()
            }
        })
        .unwrap_or_default();
    let progress_active = st.update_updating && progress.is_some();
    UpdateView {
        has_result: info.is_some(),
        current_version: info
            .map(|i| i.current_version.clone())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
            .into(),
        latest_version: info
            .map(|i| i.latest_version.clone())
            .unwrap_or_default()
            .into(),
        has_update: info.is_some_and(|i| i.has_update),
        release_notes: info
            .map(|i| i.release_notes.clone())
            .unwrap_or_default()
            .into(),
        published_at: info
            .map(|i| i.published_at.clone())
            .unwrap_or_default()
            .into(),
        release_url: info
            .map(|i| i.release_url.clone())
            .unwrap_or_default()
            .into(),
        asset_name: info
            .map(|i| i.asset_name.clone().unwrap_or_default())
            .unwrap_or_default()
            .into(),
        asset_size_label: asset_size_label.into(),
        install_mode: info
            .map(|i| i.install_mode.clone())
            .unwrap_or_else(|| crate::updater::detect_install_mode().to_string())
            .into(),
        can_auto_update: info.is_some_and(|i| i.can_auto_update),
        checking: st.update_checking,
        updating: st.update_updating,
        error: st.update_error.clone().into(),
        progress_active,
        progress_percent: progress.map(|p| p.percent as f32).unwrap_or(0.0),
        progress_message: progress
            .map(|p| p.message.clone())
            .unwrap_or_default()
            .into(),
        progress_size_label: progress_size_label.into(),
        banner_dismissed: st.update_banner_dismissed,
        repo: info.map(|i| i.repo.clone()).unwrap_or_default().into(),
    }
}

fn push_update_ui(ui: &AppWindow, st: &Inner) {
    ui.set_update_view(build_update_view(st));
    ui.set_update_modal_open(st.update_modal_open);
}

/// 发起更新检查；silent 用于启动后后台静默检查（失败不打扰用户）。
pub(crate) fn start_update_check(ui: &AppWindow, st: &mut Inner, silent: bool) {
    if st.update_checking || st.update_updating {
        return;
    }
    match crate::updater::current_channel() {
        Ok(crate::updater::ReleaseChannel::Stable) => {}
        Ok(crate::updater::ReleaseChannel::Preview) => {
            let msg = crate::updater::preview_channel_message(env!("CARGO_PKG_VERSION"));
            st.update_checking = false;
            st.update_check_silent = false;
            st.update_result = None;
            st.update_error.clear();
            st.extra_ui.about_update_status = msg.clone();
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
            if !silent {
                notify(ui, &st.toast_gen, msg);
            }
            return;
        }
        Err(e) => {
            let msg = format!("更新渠道配置无效，已跳过更新检查：{e}");
            st.update_checking = false;
            st.update_check_silent = false;
            st.update_result = None;
            st.update_error = if silent { String::new() } else { msg.clone() };
            st.extra_ui.about_update_status = msg.clone();
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
            if !silent {
                notify(ui, &st.toast_gen, msg);
            }
            return;
        }
    }
    st.update_checking = true;
    st.update_check_silent = silent;
    st.update_error.clear();
    push_update_ui(ui, st);
    st.backend.spawn_update_check();
}

fn spawn_pending_update_install(ui: &AppWindow, st: &mut Inner) -> bool {
    let Some(path) = st.pending_update_install.clone() else {
        return false;
    };
    if st.update_updating {
        return true;
    }
    st.update_updating = true;
    st.update_error.clear();
    st.update_progress = Some(crate::updater::UpdateProgressEvent::new(
        "installing",
        0,
        0,
        "正在启动更新安装程序…",
    ));
    push_update_ui(ui, st);
    st.backend.spawn_update_install(path);
    true
}

/// 下载并校验完成后：如有未保存文件先确认；否则直接启动安装程序（安装成功事件后再退出）。
fn begin_update_install_or_quit(ui: &AppWindow, st: &mut Inner) {
    if st.pending_update_install.is_none() {
        return;
    }
    let dirty = st.file_editor.as_ref().is_some_and(file_editor_dirty)
        || any_detached_dirty_editor();
    if dirty && !st.update_quit_approved {
        open_quit_discard_confirm(ui, st);
        return;
    }
    spawn_pending_update_install(ui, st);
}

/// 取消待安装更新（脏编辑器确认框取消 / 关闭）：保留已验证记录不启动安装程序。
fn cancel_pending_update_install(ui: &AppWindow, st: &mut Inner) {
    let had_pending = st.pending_update_install.take().is_some();
    st.update_quit_approved = false;
    st.update_updating = false;
    if had_pending {
        st.update_progress = None;
        st.update_error = "已取消更新安装（可重新检查并下载更新）".into();
        push_update_ui(ui, st);
        notify(ui, &st.toast_gen, "已取消更新安装");
    }
}

fn start_update_download(ui: &AppWindow, st: &mut Inner) {
    if st.update_updating || st.update_checking {
        return;
    }
    // 已有通过校验的安装包（例如上次安装程序启动失败）：直接重试，无需重新下载。
    if st.pending_update_install.is_some() {
        begin_update_install_or_quit(ui, st);
        return;
    }
    let Some(info) = st.update_result.clone() else {
        return;
    };
    if !info.has_update || !info.can_auto_update {
        return;
    }
    let (Some(url), Some(name)) = (info.asset_url.clone(), info.asset_name.clone()) else {
        st.update_error = "当前 Release 缺少适配平台的安装包".into();
        push_update_ui(ui, st);
        return;
    };
    let token = st.backend.next_token();
    st.update_download_token = token;
    st.update_updating = true;
    st.update_error.clear();
    st.update_progress = Some(crate::updater::UpdateProgressEvent::new(
        "downloading",
        0,
        info.asset_size,
        "正在准备下载更新包…",
    ));
    push_update_ui(ui, st);
    st.backend
        .spawn_update_download(token, url, name, info.checksums_url.clone());
}

/// 交互模式启动 1.5 秒后后台静默检查更新（不阻塞首屏，不自动弹窗）。
/// Preview/未标记渠道直接跳过，避免预览包拉取稳定旧资产或触发跨渠道提示。
pub fn start_startup_update_check(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    if !matches!(
        crate::updater::current_channel(),
        Ok(crate::updater::ReleaseChannel::Stable)
    ) {
        return;
    }
    let weak = ui.as_weak();
    let inner = inner.clone();
    slint::Timer::single_shot(Duration::from_millis(1500), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if let Ok(mut st) = inner.try_borrow_mut() {
            start_update_check(&ui, &mut st, true);
        }
    });
}

fn push_extra_ui(ui: &AppWindow, st: &Inner) {
    ui.set_graphics_form(build_graphics_form(st));
    ui.set_mcp_form(build_mcp_form(st));
    ui.set_security_form(build_security_form(st));
    ui.set_about_form(build_about_form(st));
    ui.set_settings_dirty(st.is_dirty());
}

fn vault_is_locked(st: &Inner) -> bool {
    st.vault.mode == "vault" && !st.vault.unlocked
}

/// 保险库初始化/解锁/重置/锁定后：重新从共享服务读取设置并刷新凭证相关 UI，
/// 使 AI Key 状态与 MCP env 配置在解锁后自动恢复而无需重新录入。
fn refresh_settings_after_vault_change(ui: &AppWindow, st: &mut Inner, reset: bool) {
    let old_ai_saved_has_key = st.ai_saved.has_key;
    let old_ai_draft_has_key = st.ai_draft.has_key;
    let settings_dirty = st.settings_draft != st.settings_saved;
    let ai_dirty = st.ai_draft != st.ai_saved;
    let extra_dirty = st.extra_draft != st.extra_saved;

    let latest = st.backend.service().get_settings();
    st.app_settings = latest.clone();
    let fresh_settings = backend::settings_from_app(&latest);
    st.settings_saved = fresh_settings.clone();
    if !settings_dirty || reset {
        st.settings_draft = fresh_settings;
    }

    let mut fresh_ai = backend::AiFormState::from_ai(&latest.ai);
    let locked = vault_is_locked(st);
    if locked
        && (old_ai_saved_has_key || old_ai_draft_has_key)
        && fresh_ai.key_input.trim().is_empty()
        && !fresh_ai.key_clear
    {
        fresh_ai.has_key = true;
    }
    st.ai_saved = fresh_ai.clone();
    if !ai_dirty || reset {
        st.ai_draft = fresh_ai;
    } else if st.ai_draft.key_input.trim().is_empty() && !st.ai_draft.key_clear {
        // 保留未保存草稿，但同步密钥是否存在，避免解锁后仍显示“未设置密钥”。
        if st.ai_draft.has_key || (!locked && fresh_ai.has_key) {
            st.ai_draft.has_key = true;
        }
    }

    let fresh_extra = backend::ExtraFormState::from_app(&latest);
    st.extra_saved = fresh_extra.clone();
    if !extra_dirty || reset {
        st.extra_draft = fresh_extra;
    }

    apply_theme(ui, &st.active_settings().clone());
    let saved = st.settings_saved.clone();
    terminal::apply_settings(st, &saved);
    publish_settings_broadcast(st);

    reload_home(ui, st);

    // 刷新 MCP 运行时信息 / HTTP 状态 / 审计尾部，并异步拉取 MCP server 状态。
    let (info, http, audit) = {
        let svc = st.backend.service();
        (
            svc.mcp_server_info(),
            svc.mcp_http_status(),
            svc.mcp_audit_tail(Some(100)),
        )
    };
    st.extra_ui.mcp_info = Some(mcp_info_from(&info));
    st.extra_ui.http_status = Some(McpHttpStatusView::from(&http));
    st.extra_ui.audit_tail = audit;
    st.extra_ui.http_error.clear();
    st.backend.spawn_mcp_status();

    push_settings(ui, st);
    push_ai_settings_ui(ui, st);
    push_extra_ui(ui, st);
    push_vault(ui, st);
    push_workspace(ui, st);
}

fn reset_extra_ui_transient(st: &mut Inner) {
    // 保留实时 MCP 运行时状态（服务器连接/工具列表/HTTP 状态），避免关闭或取消
    // 设置页后丢失真实状态；可见明文 Token 仍在关闭设置时清除。
    let client_kind = st.extra_ui.mcp_client_kind;
    let config_mode = st.extra_ui.mcp_config_mode;
    let old = std::mem::take(&mut st.extra_ui);
    st.extra_ui = ExtraUiState {
        mcp_client_kind: client_kind,
        mcp_config_mode: config_mode,
        mcp_call_args: "{}".into(),
        mcp_status: old.mcp_status,
        mcp_tools: old.mcp_tools,
        mcp_tools_expanded: old.mcp_tools_expanded,
        mcp_busy: old.mcp_busy,
        mcp_info: old.mcp_info,
        http_status: old.http_status,
        ..ExtraUiState::default()
    };
}

fn refresh_mcp_runtime_on_open(st: &mut Inner) {
    let (info, http, audit) = {
        let svc = st.backend.service();
        (
            svc.mcp_server_info(),
            svc.mcp_http_status(),
            svc.mcp_audit_tail(Some(100)),
        )
    };
    st.extra_ui.mcp_info = Some(mcp_info_from(&info));
    st.extra_ui.http_status = Some(McpHttpStatusView::from(&http));
    st.extra_ui.audit_tail = audit;
    st.backend.spawn_mcp_status();
}

fn refresh_audit_tail(st: &mut Inner) {
    st.extra_ui.audit_tail = st.backend.service().mcp_audit_tail(Some(100));
    if let Some(i) = st.extra_ui.mcp_info.as_mut() {
        i.audit_log_path = st.backend.service().mcp_server_info().audit_log_path;
    }
}

fn set_extra_validation_error(st: &mut Inner, msg: &str) {
    st.extra_ui.gfx_error.clear();
    st.extra_ui.mcp_error.clear();
    st.extra_ui.http_error.clear();
    if msg.starts_with("图形") || msg.starts_with("RDP 共享") {
        st.extra_ui.gfx_error = msg.to_string();
    } else if msg.starts_with("MCP HTTP") || msg.starts_with("MCP 本机文件工作目录") {
        st.extra_ui.http_error = msg.to_string();
    } else {
        st.extra_ui.mcp_error = msg.to_string();
    }
}

fn next_mcp_id(servers: &[McpServerConfig]) -> String {
    for n in 1..10_000 {
        let candidate = format!("mcp-{n}");
        if !servers
            .iter()
            .any(|s| s.id.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    format!(
        "mcp-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )
}

fn commit_mcp_editor(st: &mut Inner) -> Result<(), String> {
    let Some(ed) = st.extra_ui.mcp_editor.clone() else {
        return Ok(());
    };
    let id = ed.id.trim().to_string();
    let name = ed.name.trim().to_string();
    let command = ed.command.trim().to_string();
    backend::validate_mcp_server_config(&id, &name, &command)?;
    let args = backend::split_args_text(&ed.args);
    let env = backend::parse_env_text(&ed.env)?;
    let orig_idx = ed
        .original_id
        .as_ref()
        .and_then(|oid| st.extra_draft.mcp_servers.iter().position(|s| &s.id == oid));
    for (i, s) in st.extra_draft.mcp_servers.iter().enumerate() {
        if Some(i) == orig_idx {
            continue;
        }
        if s.id.eq_ignore_ascii_case(&id) {
            return Err(format!("MCP 服务器 ID 重复：{id}"));
        }
        if s.name.eq_ignore_ascii_case(&name) {
            return Err(format!("MCP 服务器名称重复：{name}"));
        }
    }
    let max_risk = match ed.scope_max_risk {
        0 => ToolRisk::ReadOnly,
        1 => ToolRisk::Write,
        _ => ToolRisk::Dangerous,
    };
    let scope = if ed.limit_scope {
        Some(McpResourceScope {
            allowed_hosts: backend::parse_list_text(&ed.scope_hosts),
            allowed_tools: backend::parse_list_text(&ed.scope_tools),
            denied_tools: backend::parse_list_text(&ed.scope_denied),
            max_risk,
        })
    } else {
        None
    };
    let old_id = orig_idx.map(|i| st.extra_draft.mcp_servers[i].id.clone());
    let cfg = McpServerConfig {
        id: id.clone(),
        name,
        command,
        args,
        env,
        enabled: ed.enabled,
        auto_start: ed.auto_start,
        scope,
    };
    if let Some(i) = orig_idx {
        st.extra_draft.mcp_servers[i] = cfg;
    } else {
        st.extra_draft.mcp_servers.push(cfg);
    }
    if let Some(old) = old_id {
        if old != id {
            st.extra_ui.mcp_status.remove(&old);
            st.extra_ui.mcp_tools.remove(&old);
            st.extra_ui.mcp_tools_expanded.remove(&old);
        }
    }
    st.extra_ui.mcp_editor = None;
    st.extra_ui.mcp_editor_error.clear();
    st.extra_ui.mcp_error.clear();
    Ok(())
}

fn sync_http_baseline(st: &mut Inner, status: &McpHttpStatusView) {
    let tags = status.allowed_tags.join(", ");
    let hosts = status.allowed_hosts.join(", ");
    let apply = |f: &mut ExtraFormState| {
        f.mcp_http_enabled = status.enabled;
        f.mcp_http_host = status.host.clone();
        f.mcp_http_port = status.port.to_string();
        f.mcp_http_grant_level = status.grant_level.clone();
        f.mcp_http_allow_local_fs = status.allow_local_fs;
        f.mcp_allowed_tags = tags.clone();
        f.mcp_allowed_hosts = hosts.clone();
    };
    apply(&mut st.extra_draft);
    apply(&mut st.extra_saved);
    st.extra_ui.http_status = Some(status.clone());
    st.extra_ui.http_error.clear();
    st.app_settings = st.backend.service().get_settings();
}

fn update_known_hosts_result(
    st: &mut Inner,
    res: jsh_app_service::KnownHostsImportDto,
    source: Option<(Option<String>, Option<String>)>,
) {
    let mut details = String::new();
    for (i, c) in res.conflict_details.iter().enumerate() {
        if i > 0 {
            details.push('\n');
        }
        let alg = c
            .algorithm
            .as_ref()
            .map(|a| format!(" [{a}]"))
            .unwrap_or_default();
        details.push_str(&format!(
            "{}{}\n  新指纹：{}\n  现有：{}\n",
            c.host,
            alg,
            c.incoming,
            if c.existing.is_empty() {
                "(无)".to_string()
            } else {
                c.existing.join(", ")
            }
        ));
    }
    st.extra_ui.known_hosts_summary = format!(
        "成功导入 {} 条 · 已存在跳过 {} 条 · 冲突 {} 条 · 已撤销 {} 条 · 无效 {} 条",
        res.imported, res.skipped, res.conflicts, res.revoked, res.invalid
    );
    st.extra_ui.known_hosts_conflicts = details;
    st.extra_ui.known_hosts_has_result = true;
    st.extra_ui.known_hosts_has_conflicts = res.conflicts > 0;
    st.extra_ui.known_hosts_error.clear();
    st.extra_ui.known_hosts_source = source;
}

fn native_pick_file(
    ui: &AppWindow,
    st: &Inner,
    title: &str,
    filters: &[FileFilter],
) -> Option<std::path::PathBuf> {
    match file_dialog::pick_file(title, filters) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开文件对话框失败：{e}"));
            None
        }
    }
}

fn native_save_file(
    ui: &AppWindow,
    st: &Inner,
    title: &str,
    default_name: &str,
    filters: &[FileFilter],
) -> Option<std::path::PathBuf> {
    match file_dialog::save_file(title, default_name, filters) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开保存对话框失败：{e}"));
            None
        }
    }
}

fn native_pick_folder(ui: &AppWindow, st: &Inner, title: &str) -> Option<std::path::PathBuf> {
    match file_dialog::pick_folder(title) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开文件夹选择框失败：{e}"));
            None
        }
    }
}

fn import_profiles_json_file(ui: &AppWindow, st: &mut Inner, path: &std::path::Path) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("读取文件失败：{e}"));
            return;
        }
    };
    // 与现版一致：先让用户选择「替换现有 / 合并到现有」，再执行导入。
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::ImportProfiles { text });
    st.confirm_open = true;
    ui.set_confirm_title("导入连接".into());
    ui.set_confirm_message(
        "请选择导入方式：\n\n替换现有：清空后导入，原有连接不可恢复。\n合并到现有：保留现有连接，仅导入 ID 不冲突的连接。"
            .into(),
    );
    ui.set_confirm_label("替换现有".into());
    ui.set_confirm_third_label("合并到现有".into());
    ui.set_confirm_third_primary(true);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_open(true);
}

/// 执行连接导入（replace = 替换现有；merge = 合并到现有）。
fn run_import_profiles(ui: &AppWindow, st: &mut Inner, text: String, mode: &str) {
    match st.backend.service().import_profiles(&text, mode) {
        Ok(n) => {
            reload_home(ui, st);
            notify(ui, &st.toast_gen, format!("已导入 {n} 条连接"));
        }
        Err(e) => notify(ui, &st.toast_gen, format!("导入连接失败：{e}")),
    }
}

fn import_known_hosts_file(ui: &AppWindow, st: &mut Inner, path: &std::path::Path) {
    let path_str = path.to_string_lossy().to_string();
    match st
        .backend
        .service()
        .import_known_hosts(Some(&path_str), None, None)
    {
        Ok(res) => {
            let imported = res.imported;
            let conflicts = res.conflicts;
            let revoked = res.revoked;
            update_known_hosts_result(st, res, Some((Some(path_str), None)));
            st.extra_ui.known_hosts_error.clear();
            push_extra_ui(ui, st);
            notify(
                ui,
                &st.toast_gen,
                if conflicts > 0 {
                    format!(
                        "known_hosts：已导入 {imported} 条（含已撤销 {revoked} 条），{conflicts} 条冲突指纹默认未覆盖，请二次确认"
                    )
                } else if revoked > 0 {
                    format!("known_hosts 导入完成：写入 {imported} 条，已撤销 {revoked} 条")
                } else {
                    format!("known_hosts 导入完成：写入 {imported} 条")
                },
            );
        }
        Err(e) => {
            st.extra_ui.known_hosts_error = format!("导入失败：{e}");
            push_extra_ui(ui, st);
            notify(ui, &st.toast_gen, format!("导入 known_hosts 失败：{e}"));
        }
    }
}

fn start_vault_export_to_path(
    ui: &AppWindow,
    st: &mut Inner,
    passphrase: String,
    path: std::path::PathBuf,
) {
    if st.extra_ui.vault_aux_busy {
        notify(ui, &st.toast_gen, "已有导出或改口令操作正在进行，请稍候");
        return;
    }
    st.extra_ui.vault_aux_busy = true;
    st.extra_ui.vault_export_status.clear();
    st.backend.spawn_vault_export(passphrase, path);
    push_extra_ui(ui, st);
}

fn open_dir_in_os(path: &std::path::Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    let res = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(path).spawn();
    res.map(|_| ())
        .map_err(|e| format!("打开目录失败 ({}): {e}", path.display()))
}

/// 手动调用 MCP 工具：先做表单校验并异步发起（疑似需确认的工具由服务返回 RequiresConfirmation 后弹确认框）。
fn start_mcp_manual_call(ui: &AppWindow, st: &mut Inner) {
    if st.extra_ui.mcp_calling {
        return;
    }
    let server = st.extra_ui.mcp_call_server.trim().to_string();
    let tool = st.extra_ui.mcp_call_tool.trim().to_string();
    if server.is_empty() || tool.is_empty() {
        notify(ui, &st.toast_gen, "请选择服务器与工具");
        return;
    }
    let raw = st.extra_ui.mcp_call_args.trim();
    let raw = if raw.is_empty() { "{}" } else { raw };
    let parsed: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("参数不是合法 JSON：{e}"));
            return;
        }
    };
    if !parsed.is_object() {
        notify(ui, &st.toast_gen, "参数必须是 JSON 对象");
        return;
    }
    let token = st.backend.next_token();
    st.extra_ui.mcp_call_token = token;
    st.extra_ui.mcp_calling = true;
    st.extra_ui.mcp_call_result.clear();
    st.extra_ui.mcp_call_pending_args = Some(parsed.clone());
    st.backend
        .spawn_mcp_call_tool(token, server, tool, parsed, false);
    push_extra_ui(ui, st);
}

fn settings_extra_edit(ui: &AppWindow, st: &mut Inner, field: &str, value: &str) {
    match field {
        "gfx:fps" => {
            st.extra_draft.gfx_fps = value.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-share-dir" => {
            st.extra_draft.rdp_share_directory = value.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "mcp:edit-id" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.id = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-name" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.name = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-command" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.command = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-args" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.args = value.to_string();
            }
        }
        "mcp:edit-env" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.env = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-hosts" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_hosts = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-tools" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_tools = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-denied" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_denied = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:call-tool" => {
            st.extra_ui.mcp_call_tool = value.to_string();
        }
        "mcp:call-args" => {
            st.extra_ui.mcp_call_args = value.to_string();
        }
        "mcp-http:host" => {
            st.extra_draft.mcp_http_host = value.to_string();
            st.extra_ui.http_error.clear();
        }
        "mcp-http:port" => {
            st.extra_draft.mcp_http_port = value.to_string();
            st.extra_ui.http_error.clear();
        }
        "mcp-http:tags" => {
            st.extra_draft.mcp_allowed_tags = value.to_string();
        }
        "mcp-http:hosts" => {
            st.extra_draft.mcp_allowed_hosts = value.to_string();
        }
        "mcp-http:local-root" => {
            st.extra_draft.mcp_local_root = value.to_string();
            st.extra_ui.http_error.clear();
        }
        "mcp-scope:query" => {
            st.extra_ui.mcp_scope_query = value.to_string();
        }
        "vault:old" => {
            st.extra_ui.vault_old_pass = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:new" => {
            st.extra_ui.vault_new_pass = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:new-confirm" => {
            st.extra_ui.vault_new_confirm = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:export-pass" => {
            st.extra_ui.vault_export_pass = value.to_string();
            st.extra_ui.vault_export_status.clear();
        }
        "known_hosts:text" => {
            st.extra_ui.known_hosts_text = value.to_string();
            st.extra_ui.known_hosts_error.clear();
        }
        _ => {}
    }
    push_extra_ui(ui, st);
}

fn start_mcp_http_apply(ui: &AppWindow, st: &mut Inner, enabled_override: Option<bool>) {
    if st.extra_ui.http_busy {
        return;
    }
    let enabled = enabled_override.unwrap_or(st.extra_draft.mcp_http_enabled);
    let bad = |st: &mut Inner, msg: &str| {
        st.extra_ui.http_error = msg.to_string();
        push_extra_ui(ui, st);
        notify(ui, &st.toast_gen, msg);
    };
    // 停止操作优先：禁用时跳过 host/port 校验，沿用当前状态/已保存配置，
    // 即使草稿中残留无效地址/端口也能成功停止监听。
    let (host, port) = if enabled {
        let host = st.extra_draft.mcp_http_host.trim().to_string();
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bad(st, "MCP HTTP：监听地址不能为空且不能包含空白或控制字符");
            return;
        }
        let port: u16 = match st.extra_draft.mcp_http_port.trim().parse::<u16>() {
            Ok(p) if p >= 1024 => p,
            _ => {
                bad(st, "MCP HTTP：监听端口必须为 1024–65535 的整数");
                return;
            }
        };
        (host, port)
    } else {
        let fallback_host = st
            .extra_ui
            .http_status
            .as_ref()
            .map(|s| s.host.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| st.app_settings.mcp_http.host.trim().to_string());
        let host = if fallback_host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            fallback_host
        };
        let fallback_port = st
            .extra_ui
            .http_status
            .as_ref()
            .map(|s| s.port)
            .filter(|p| *p >= 1024)
            .unwrap_or(st.app_settings.mcp_http.port);
        let port = if fallback_port >= 1024 {
            fallback_port
        } else {
            18923
        };
        (host, port)
    };
    let grant = match st
        .extra_draft
        .mcp_http_grant_level
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "write" => "write",
        "dangerous" => "dangerous",
        _ => "read",
    }
    .to_string();
    let allow_local_fs = st.extra_draft.mcp_http_allow_local_fs;
    // 停止服务时跳过本机工作目录草稿校验（非法草稿由后端忽略并沿用已保存值），
    // 但合法草稿仍会随“应用/停止”保存，与 host/port 行为一致。
    let local_root = st.extra_draft.mcp_local_root.trim().to_string();
    if enabled {
        if let Err(e) = jsh_app_service::mcp_caps::validate_mcp_local_root(
            &local_root,
            Some(st.backend.data_dir()),
        ) {
            bad(st, &e);
            return;
        }
    }
    let tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
    let hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
    st.extra_ui.http_busy = true;
    st.extra_ui.http_error.clear();
    st.backend.spawn_mcp_http_apply(
        enabled,
        host,
        port,
        grant,
        allow_local_fs,
        tags,
        hosts,
        local_root,
    );
    push_extra_ui(ui, st);
}

fn settings_extra_action(ui: &AppWindow, st: &mut Inner, action: &str, arg: &str) {
    match action {
        // ── graphics ─────────────────────────────────────────────────────
        "gfx:resolution" => {
            if matches!(arg, "1280x720" | "1600x900" | "1920x1080" | "window") {
                st.extra_draft.gfx_resolution = arg.to_string();
                st.extra_ui.gfx_error.clear();
            }
        }
        "gfx:fps" => {
            st.extra_draft.gfx_fps = arg.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "gfx:decode" => {
            if matches!(arg, "auto" | "gpu" | "cpu") {
                st.extra_draft.gfx_decode = arg.to_string();
                st.extra_ui.gfx_error.clear();
            }
        }
        "gfx:rdp-share-toggle" => {
            if st.extra_draft.rdp_share_enabled {
                st.extra_draft.rdp_share_enabled = false;
                st.extra_ui.rdp_share_confirm.clear();
            } else {
                st.extra_ui.rdp_share_confirm = "enable".into();
            }
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-confirm" => {
            match arg {
                "enable" => {
                    st.extra_draft.rdp_share_enabled = true;
                    st.extra_ui.rdp_share_confirm.clear();
                }
                "write" => {
                    st.extra_draft.rdp_share_read_only = false;
                    st.extra_ui.rdp_share_confirm.clear();
                }
                _ => {}
            }
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-confirm-cancel" => {
            st.extra_ui.rdp_share_confirm.clear();
        }
        "gfx:rdp-share-mode" => {
            if arg == "rw" {
                if st.extra_draft.rdp_share_read_only {
                    st.extra_ui.rdp_share_confirm = "write".into();
                } else {
                    st.extra_ui.rdp_share_confirm.clear();
                }
            } else {
                st.extra_draft.rdp_share_read_only = true;
                st.extra_ui.rdp_share_confirm.clear();
            }
        }
        // ── external MCP servers ─────────────────────────────────────────
        "mcp:new" => {
            let id = next_mcp_id(&st.extra_draft.mcp_servers);
            st.extra_ui.mcp_editor = Some(McpEditorState {
                original_id: None,
                id,
                name: "新 MCP 服务器".into(),
                command: String::new(),
                args: String::new(),
                env: String::new(),
                enabled: true,
                auto_start: false,
                limit_scope: false,
                scope_hosts: String::new(),
                scope_tools: String::new(),
                scope_denied: String::new(),
                scope_max_risk: 2,
            });
            st.extra_ui.mcp_editor_error.clear();
        }
        "mcp:edit" => {
            if let Some(s) = st
                .extra_draft
                .mcp_servers
                .iter()
                .find(|s| s.id == arg)
                .cloned()
            {
                st.extra_ui.mcp_editor = Some(McpEditorState {
                    original_id: Some(s.id.clone()),
                    id: s.id,
                    name: s.name,
                    command: s.command,
                    args: backend::args_to_text(&s.args),
                    env: backend::env_to_text(&s.env),
                    enabled: s.enabled,
                    auto_start: s.auto_start,
                    limit_scope: s.scope.is_some(),
                    scope_hosts: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.allowed_hosts.join(", "))
                        .unwrap_or_default(),
                    scope_tools: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.allowed_tools.join(", "))
                        .unwrap_or_default(),
                    scope_denied: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.denied_tools.join(", "))
                        .unwrap_or_default(),
                    scope_max_risk: match s.scope.as_ref().map(|sc| &sc.max_risk) {
                        Some(ToolRisk::ReadOnly) => 0,
                        Some(ToolRisk::Write) => 1,
                        _ => 2,
                    },
                });
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:scope-risk" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_max_risk = arg.parse::<i32>().unwrap_or(2).clamp(0, 2);
            }
        }
        "mcp:save-edit" => {
            if let Err(e) = commit_mcp_editor(st) {
                st.extra_ui.mcp_editor_error = e;
            }
        }
        "mcp:cancel-edit" => {
            st.extra_ui.mcp_editor = None;
            st.extra_ui.mcp_editor_error.clear();
        }
        "mcp:edit-toggle" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                match arg {
                    "enabled" => ed.enabled = !ed.enabled,
                    "auto_start" => ed.auto_start = !ed.auto_start,
                    "limit_scope" => ed.limit_scope = !ed.limit_scope,
                    _ => {}
                }
            }
        }
        "mcp:delete" => {
            let id = arg.to_string();
            // 仅在草稿中移除：不立即断开实时 MCP 服务器，也不删除实时状态/工具缓存，
            // 以便用户取消设置时恢复完整草稿与连接状态；真正断开由保存设置时服务端差量执行。
            st.extra_draft.mcp_servers.retain(|s| s.id != id);
            if st
                .extra_ui
                .mcp_editor
                .as_ref()
                .is_some_and(|e| {
                    e.original_id.as_deref() == Some(id.as_str()) || e.id == id
                })
            {
                st.extra_ui.mcp_editor = None;
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:connect" => {
            let id = arg.to_string();
            let draft_srv = st
                .extra_draft
                .mcp_servers
                .iter()
                .find(|s| s.id == id)
                .cloned();
            let Some(draft_srv) = draft_srv else {
                return;
            };
            if let Err(e) = backend::validate_mcp_server_config(
                &draft_srv.id,
                &draft_srv.name,
                &draft_srv.command,
            ) {
                st.extra_ui.mcp_error = e;
                push_extra_ui(ui, st);
                return;
            }
            if !draft_srv.enabled {
                notify(
                    ui,
                    &st.toast_gen,
                    "MCP 服务器未启用：请启用并保存设置后再连接",
                );
                return;
            }
            let saved = st.backend.service().get_settings().mcp_servers;
            let Some(saved_srv) = saved.iter().find(|s| s.id == id) else {
                notify(
                    ui,
                    &st.toast_gen,
                    "请先保存设置，再连接该 MCP 服务器（服务端仅使用已保存配置）",
                );
                return;
            };
            if !saved_srv.enabled
                || saved_srv.command != draft_srv.command
                || saved_srv.args != draft_srv.args
                || saved_srv.env != draft_srv.env
            {
                notify(
                    ui,
                    &st.toast_gen,
                    "请先保存设置，再连接该 MCP 服务器（启动配置已变化或未启用）",
                );
                return;
            }
            if !st.extra_ui.mcp_busy.insert(id.clone()) {
                return;
            }
            st.extra_ui.mcp_error.clear();
            st.backend.spawn_mcp_connect(id);
        }
        "mcp:disconnect" => {
            let id = arg.to_string();
            if !st.extra_ui.mcp_busy.insert(id.clone()) {
                return;
            }
            st.backend.spawn_mcp_disconnect(id);
        }
        "mcp:toggle-tools" => {
            let id = arg.to_string();
            let expanded = if st.extra_ui.mcp_tools_expanded.contains(&id) {
                st.extra_ui.mcp_tools_expanded.remove(&id);
                false
            } else {
                st.extra_ui.mcp_tools_expanded.insert(id.clone());
                true
            };
            if expanded
                && !st.extra_ui.mcp_tools.contains_key(&id)
                && st.extra_ui.mcp_status.contains_key(&id)
            {
                st.backend.spawn_mcp_tools(id);
            }
        }
        "mcp:refresh-status" => {
            st.backend.spawn_mcp_status();
        }
        "mcp:refresh-audit" => {
            refresh_audit_tail(st);
        }
        "mcp:client-kind" => {
            if let Ok(k) = arg.parse::<i32>() {
                st.extra_ui.mcp_client_kind = k.clamp(0, 4);
            }
        }
        "mcp:config-mode" => {
            if let Ok(k) = arg.parse::<i32>() {
                st.extra_ui.mcp_config_mode = k.clamp(0, 1);
            }
        }
        "mcp:call-server" => {
            if st.extra_ui.mcp_status.contains_key(arg) {
                st.extra_ui.mcp_call_server = arg.to_string();
            }
        }
        "mcp:call" => {
            start_mcp_manual_call(ui, st);
        }
        "mcp:copy-config" => {
            let (json, _) = build_mcp_config_json(st);
            match copy_to_clipboard(&json) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制 MCP 客户端配置 JSON"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制配置失败：{e}")),
            }
        }
        // ── built-in MCP HTTP service ────────────────────────────────────
        "mcp-http:toggle-enabled" => {
            st.extra_draft.mcp_http_enabled = !st.extra_draft.mcp_http_enabled;
            st.extra_ui.http_error.clear();
        }
        "mcp-http:grant" => {
            st.extra_draft.mcp_http_grant_level = match arg {
                "write" | "dangerous" => arg.to_string(),
                _ => "read".to_string(),
            };
            st.extra_ui.http_error.clear();
        }
        "mcp-http:toggle-local-fs" => {
            st.extra_draft.mcp_http_allow_local_fs = !st.extra_draft.mcp_http_allow_local_fs;
            st.extra_ui.http_error.clear();
        }
        "mcp-http:toggle-profile" => {
            if let Ok(pid) = arg.parse::<i32>() {
                if let Some(c) = st.model.find(pid).cloned() {
                    let token = if c.name.trim().is_empty() {
                        c.address()
                    } else {
                        c.name.trim().to_string()
                    };
                    let mut hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
                    let selected = hosts
                        .iter()
                        .any(|h| h == &token || h == &c.host || h == &c.address());
                    if selected {
                        hosts.retain(|h| h != &token && h != &c.host && h != &c.address());
                    } else {
                        hosts.push(token);
                    }
                    st.extra_draft.mcp_allowed_hosts = hosts.join(", ");
                    st.extra_ui.http_error.clear();
                }
            }
        }
        "mcp-http:toggle-tag" => {
            let tag = arg.trim().to_string();
            if !tag.is_empty() {
                let mut tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
                if let Some(pos) = tags.iter().position(|t| t == &tag) {
                    tags.remove(pos);
                } else {
                    tags.push(tag);
                }
                st.extra_draft.mcp_allowed_tags = tags.join(", ");
                st.extra_ui.http_error.clear();
            }
        }
        "mcp-http:apply" => {
            start_mcp_http_apply(ui, st, None);
        }
        "mcp-http:stop" => {
            start_mcp_http_apply(ui, st, Some(false));
        }
        "mcp-http:rotate" => {
            if !st.extra_ui.http_busy {
                st.extra_ui.http_busy = true;
                st.extra_ui.http_error.clear();
                st.backend.spawn_mcp_http_rotate_token();
            }
        }
        "mcp-http:reveal" => {
            let needs_pass = st
                .extra_ui
                .http_status
                .as_ref()
                .map(|s| s.auth_requires_vault_passphrase)
                .unwrap_or(true);
            if needs_pass {
                show_prompt(
                    ui,
                    st,
                    PromptMode::McpRevealToken,
                    "查看历史 MCP Auth Token",
                    "输入凭证保险库主口令（仅本次校验，不保存、不写入日志）。",
                    "主口令",
                    "校验并查看",
                    "",
                );
                ui.set_prompt_password(true);
            } else {
                match st.backend.service().mcp_http_reveal_token(None) {
                    Ok(tok) => {
                        st.extra_ui.http_visible_token = Some(tok);
                        st.extra_ui.http_error.clear();
                        notify(
                            ui,
                            &st.toast_gen,
                            "已显示历史 MCP Auth Token（仅本次显示，请妥善保管）",
                        );
                    }
                    Err(e) => {
                        st.extra_ui.http_error = format!("查看 Token 失败：{e}");
                        notify(ui, &st.toast_gen, format!("查看 MCP Auth Token 失败：{e}"));
                    }
                }
            }
        }
        "mcp-http:hide-token" => {
            st.extra_ui.http_visible_token = None;
        }
        "mcp-http:copy-token" => {
            if let Some(tok) = st.extra_ui.http_visible_token.clone() {
                match copy_to_clipboard(&tok) {
                    Ok(()) => notify(ui, &st.toast_gen, "已复制 MCP Auth Token 到剪贴板"),
                    Err(e) => notify(ui, &st.toast_gen, format!("复制 Token 失败：{e}")),
                }
            }
        }
        // ── known_hosts ──────────────────────────────────────────────────
        "known-hosts:pick-path" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入 known_hosts 文件",
                &[FileFilter::new(
                    "known_hosts / 文本文件",
                    &["known_hosts", "*.txt", "*.*"],
                )],
            ) {
                import_known_hosts_file(ui, st, &path);
            }
        }
        "known-hosts:import-text" => {
            let text = st.extra_ui.known_hosts_text.trim().to_string();
            if text.is_empty() {
                st.extra_ui.known_hosts_error = "请粘贴 known_hosts 文本".into();
            } else {
                let source = (None, Some(text.clone()));
                match st
                    .backend
                    .service()
                    .import_known_hosts(None, Some(&text), None)
                {
                    Ok(res) => {
                        let imported = res.imported;
                        let conflicts = res.conflicts;
                        let revoked = res.revoked;
                        update_known_hosts_result(st, res, Some(source));
                        notify(
                            ui,
                            &st.toast_gen,
                            if conflicts > 0 {
                                format!("known_hosts：导入 {imported} 条（含已撤销 {revoked} 条），{conflicts} 条冲突指纹默认未覆盖，需二次确认")
                            } else if revoked > 0 {
                                format!("known_hosts 导入完成：写入 {imported} 条，已撤销 {revoked} 条")
                            } else {
                                format!("known_hosts 导入完成：写入 {imported} 条")
                            },
                        );
                    }
                    Err(e) => {
                        st.extra_ui.known_hosts_error = format!("导入失败：{e}");
                        notify(ui, &st.toast_gen, format!("known_hosts 导入失败：{e}"));
                    }
                }
            }
        }
        "known-hosts:append-conflicts" => {
            if let Some((path, text)) = st.extra_ui.known_hosts_source.clone() {
                match st.backend.service().import_known_hosts(
                    path.as_deref(),
                    text.as_deref(),
                    Some(true),
                ) {
                    Ok(res) => {
                        let imported = res.imported;
                        update_known_hosts_result(st, res, Some((path, text)));
                        st.extra_ui.known_hosts_has_conflicts = false;
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已确认追加冲突指纹：新增导入 {imported} 条"),
                        );
                    }
                    Err(e) => {
                        st.extra_ui.known_hosts_error = format!("追加冲突失败：{e}");
                        notify(ui, &st.toast_gen, format!("known_hosts 追加冲突失败：{e}"));
                    }
                }
            }
        }
        "known-hosts:clear" => {
            st.extra_ui.known_hosts_summary.clear();
            st.extra_ui.known_hosts_conflicts.clear();
            st.extra_ui.known_hosts_has_result = false;
            st.extra_ui.known_hosts_has_conflicts = false;
            st.extra_ui.known_hosts_error.clear();
            st.extra_ui.known_hosts_source = None;
        }
        // ── vault extra ops ──────────────────────────────────────────────
        "vault:change-pass" => {
            let old = st.extra_ui.vault_old_pass.clone();
            let new = st.extra_ui.vault_new_pass.clone();
            let confirm = st.extra_ui.vault_new_confirm.clone();
            st.extra_ui.vault_old_pass.clear();
            st.extra_ui.vault_new_pass.clear();
            st.extra_ui.vault_new_confirm.clear();
            if st.extra_ui.vault_aux_busy {
                return;
            }
            let err = if old.is_empty() {
                Some("请输入当前主口令".to_string())
            } else if new.chars().count() < 8 {
                Some("新主口令至少需要 8 个字符".to_string())
            } else if new != confirm {
                Some("两次输入的新主口令不一致".to_string())
            } else {
                None
            };
            if let Some(e) = err {
                st.extra_ui.vault_change_error = e;
            } else {
                st.extra_ui.vault_change_error.clear();
                st.extra_ui.vault_aux_busy = true;
                st.backend.spawn_vault_change_passphrase(old, new);
            }
        }
        "vault:export" => {
            let pass = st.extra_ui.vault_export_pass.clone();
            st.extra_ui.vault_export_pass.clear();
            if st.extra_ui.vault_aux_busy {
                return;
            }
            if pass.trim().is_empty() {
                st.extra_ui.vault_export_status = "导出失败：请先输入当前主口令验证".into();
            } else if let Some(path) = native_save_file(
                ui,
                st,
                "加密导出凭证",
                "jokershell-vault-export.json",
                &[FileFilter::new("JSON 文件", &["*.json"])],
            ) {
                start_vault_export_to_path(ui, st, pass, path);
            }
        }
        // ── logging / cleanup ────────────────────────────────────────────
        "logging:toggle" => match arg {
            "enabled" => st.extra_draft.logging_enabled = !st.extra_draft.logging_enabled,
            "transfer" => st.extra_draft.logging_transfer = !st.extra_draft.logging_transfer,
            "command" => st.extra_draft.logging_command = !st.extra_draft.logging_command,
            _ => {}
        },
        "cleanup:toggle" => match arg {
            "enabled" => {
                if st.extra_draft.cleanup_enabled {
                    st.extra_draft.cleanup_enabled = false;
                    if st.extra_ui.cleanup_confirm == "enabled" {
                        st.extra_ui.cleanup_confirm.clear();
                    }
                } else {
                    st.extra_ui.cleanup_confirm = "enabled".into();
                }
            }
            "purge_audit" => {
                st.extra_draft.cleanup_purge_audit = !st.extra_draft.cleanup_purge_audit;
            }
            "server" => {
                if st.extra_draft.cleanup_server {
                    st.extra_draft.cleanup_server = false;
                    if st.extra_ui.cleanup_confirm == "server" {
                        st.extra_ui.cleanup_confirm.clear();
                    }
                } else {
                    st.extra_ui.cleanup_confirm = "server".into();
                }
            }
            _ => {}
        },
        "cleanup:confirm" => {
            match arg {
                "enabled" => st.extra_draft.cleanup_enabled = true,
                "server" => st.extra_draft.cleanup_server = true,
                _ => {}
            }
            st.extra_ui.cleanup_confirm.clear();
        }
        "cleanup:confirm-cancel" => {
            st.extra_ui.cleanup_confirm.clear();
        }
        "audit:open-log-dir" => {
            let dir = st.backend.data_dir().join("logs");
            match open_dir_in_os(&dir) {
                Ok(()) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已打开日志目录：{}", dir.display()),
                ),
                Err(e) => notify(ui, &st.toast_gen, e),
            }
        }
        // ── about ────────────────────────────────────────────────────────
        "about:check-update" => {
            if !st.update_checking && !st.update_updating {
                st.update_result = None;
                start_update_check(ui, st, false);
            }
        }
        "about:open-update" => {
            st.update_modal_open = true;
            push_update_ui(ui, st);
        }
        "about:copy-data-dir" => {
            let dir = st.backend.data_dir().display().to_string();
            match copy_to_clipboard(&dir) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制数据目录路径：{dir}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制数据目录失败：{e}")),
            }
        }
        "about:open-data-dir" => {
            let dir = st.backend.data_dir().to_path_buf();
            match open_dir_in_os(&dir) {
                Ok(()) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已打开数据目录：{}", dir.display()),
                ),
                Err(e) => notify(ui, &st.toast_gen, e),
            }
        }
        "about:import-legacy-prefs" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入旧版偏好文件",
                &[FileFilter::new("旧版偏好 JSON", &["*.json"])],
            ) {
                if let Err(e) = import_legacy_preferences_into(ui, st, &path) {
                    notify(ui, &st.toast_gen, format!("导入旧版偏好失败：{e}"));
                }
            }
        }
        "about:prefs-retry-save" => {
            retry_save_prefs_now(ui, st);
        }
        "about:prefs-backup-reset" => {
            if st.backend.prefs_protection().is_none() {
                notify(
                    ui,
                    &st.toast_gen,
                    "当前原生偏好文件未处于受保护状态，无需备份重置",
                );
            } else {
                terminal::clear_focus(st);
                st.confirm_action = Some(ConfirmAction::BackupResetPrefs);
                st.confirm_open = true;
                ui.set_confirm_third_label("".into());
                ui.set_confirm_third_primary(false);
                ui.set_confirm_check_label("".into());
                ui.set_confirm_checked(false);
                ui.set_confirm_danger(true);
                ui.set_confirm_title("备份原文件并重置默认偏好".into());
                ui.set_confirm_message(
                    format!(
                        "将先把 {} 的原字节复制为同目录 .bak 备份，然后把偏好重置为默认值；此操作不会删除备份。",
                        st.backend.prefs_path().display()
                    )
                    .into(),
                );
                ui.set_confirm_label("备份并重置".into());
                ui.set_confirm_open(true);
            }
        }
        "close:action" => {
            let action = match arg {
                "tray" => CloseAction::Tray,
                "quit" => CloseAction::Quit,
                _ => CloseAction::Ask,
            };
            let changed = st.prefs.close_action != action;
            st.prefs.mark_scalar_explicit(ScalarField::CloseAction);
            st.prefs.close_action = action;
            let tray_supported = crate::tray::is_supported();
            if let Some(e) = persist_prefs_now(st) {
                notify(ui, &st.toast_gen, format!("保存关闭行为失败：{e}"));
            } else if changed {
                let label = match action {
                    CloseAction::Ask => "询问",
                    CloseAction::Tray if tray_supported => "最小化到托盘",
                    CloseAction::Tray => "最小化到托盘（当前平台不支持，实际按询问回退）",
                    CloseAction::Quit => "直接退出",
                };
                notify(ui, &st.toast_gen, format!("关闭窗口行为已保存：{label}"));
            }
        }
        _ => {}
    }
    push_extra_ui(ui, st);
}

fn strip_ansi_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters/intermediates until final byte 0x40..=0x7E
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: until BEL or ST (ESC \)
                    while let Some(c) = chars.next() {
                        if c == '\u{07}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' => {
                lines.push(std::mem::take(&mut cur));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    lines.push(std::mem::take(&mut cur));
                } else {
                    // Carriage return: the line is rewritten from the start.
                    cur.clear();
                }
            }
            '\u{08}' => {
                cur.pop();
            }
            '\t' => cur.push(' '),
            c if c.is_control() => {}
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect()
}

fn term_line(text: impl Into<SharedString>, color: Color, bold: bool) -> TermLine {
    TermLine {
        text: text.into(),
        color,
        bold,
    }
}

/// Build placeholder terminal lines for a real session:
/// connecting / failed / disconnected notices and, once ready, the recent
/// output tail (the next round replaces this view with slint-term).
fn build_terminal(s: &Session, settings: &Settings) -> (Vec<TermLine>, String, bool) {
    let bg = get_background(&settings.background);
    let tt: &TermTheme = resolve_term_theme(&settings.term_theme, bg.light);
    let fg = parse_hex(tt.fg);
    let accent = parse_hex(tt.cursor);
    let dim = with_alpha(fg, 0.55);
    let (ok_hex, warn_hex, danger_hex) = if tt.dark {
        ("#4ade80", "#fbbf24", "#f87171")
    } else {
        ("#15803d", "#b45309", "#dc2626")
    };
    let _ = (parse_hex(ok_hex), parse_hex(warn_hex));
    let warn = parse_hex(warn_hex);
    let danger = parse_hex(danger_hex);
    let ok = parse_hex(ok_hex);

    if s.graphics() {
        return (Vec::new(), String::new(), false);
    }

    let mut lines = Vec::new();
    match s.phase {
        Phase::Connecting => {
            lines.push(term_line(
                format!("正在连接 {}（{}）…", s.name, s.user_host()),
                warn,
                false,
            ));
            lines.push(term_line(
                "等待共享服务建立会话（SessionReady）…",
                dim,
                false,
            ));
        }
        Phase::Failed => {
            lines.push(term_line(format!("连接失败：{}", s.name), danger, true));
            let err = s.error.clone().unwrap_or_else(|| "未知错误".into());
            for l in err.lines() {
                lines.push(term_line(l.to_string(), fg, false));
            }
            lines.push(term_line(
                "可关闭此标签后重试，或编辑连接检查地址与凭证（设置 → 凭证保险库可解锁/初始化保险库）。",
                dim,
                false,
            ));
        }
        Phase::Disconnected => {
            lines.push(term_line(format!("会话「{}」已断开", s.name), warn, true));
            lines.push(term_line(
                "连接已由远端或本机终止；可关闭此标签后重新连接。",
                dim,
                false,
            ));
        }
        Phase::Ready => {
            let sid = s.service_sid.clone().unwrap_or_default();
            lines.push(term_line(
                format!(
                    "● 真实会话已就绪 · {} 会话（sid {}）· 下一轮由 slint-term 渲染真实终端，以下为最近输出：",
                    s.protocol.as_str(),
                    sid
                ),
                ok,
                false,
            ));
            let out_lines = strip_ansi_lines(&s.output);
            let start = out_lines.len().saturating_sub(16);
            let mut added = 0usize;
            for l in out_lines[start..].iter() {
                if l.is_empty() && added == 0 && out_lines.len() == 1 {
                    continue;
                }
                lines.push(term_line(l.clone(), fg, false));
                added += 1;
            }
            if added == 0 {
                lines.push(term_line("（会话已连接，等待终端输出…）", dim, false));
            }
        }
    }
    let _ = accent;
    (lines, String::new(), matches!(s.phase, Phase::Ready))
}

/// 切换会话录像（工具栏 / 标签右键菜单共用）。
fn toggle_session_recording(ui: &AppWindow, st: &mut Inner) {
    let next = !st.recording_enabled;
    match st.backend.service().set_session_recording(next) {
        Ok(()) => {
            st.recording_enabled = next;
            st.recording_status_at = Some(Instant::now());
            refresh_recording_ui(ui, st);
            let msg = if next {
                "会话录像已开启（文件保存在用户数据目录 sessions/）"
            } else {
                "会话录像已关闭"
            };
            notify(ui, &st.toast_gen, msg);
        }
        Err(e) => notify(ui, &st.toast_gen, format!("切换会话录像失败：{e}")),
    }
}

/// 同步会话录像开关与当前活动会话的 REC 状态文本。
fn refresh_recording_ui(ui: &AppWindow, st: &mut Inner) {
    if ui.get_ws_recording_enabled() != st.recording_enabled {
        ui.set_ws_recording_enabled(st.recording_enabled);
    }
    let label = if st.recording_enabled {
        st.active_index()
            .and_then(|idx| st.sessions[idx].service_sid.clone())
            .and_then(|sid| st.backend.service().get_session_recording(&sid).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| {
                let active = v.get("active").and_then(|x| x.as_bool()).unwrap_or(false);
                let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
                if active && !path.is_empty() {
                    let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                    Some(format!("REC {path} · {bytes} B"))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    if ui.get_ws_recording_status() != label {
        ui.set_ws_recording_status(label.clone().into());
    }
    st.recording_status = label;
}

fn push_workspace(ui: &AppWindow, st: &mut Inner) {
    sync_metrics_watch(st);
    ui.set_detached_window(st.detached_window_id.is_some());
    let tabs: Vec<TabItem> = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .map(|s| TabItem {
            id: s.id,
            name: s.name.clone().into(),
            protocol: s.protocol.as_str().into(),
            active: s.id == st.active_sid,
            state: s.phase.code(),
            os: s.os.as_str().into(),
            has_output: s.has_output,
            waiting: s.waiting_input,
        })
        .collect();
    ui.set_tabs(model(tabs));
    ui.set_session_count(st.top_level_session_count() as i32);
    ui.set_page(st.page);
    ui.set_status_left(compute_status_left(st).into());

    let Some(idx) = st.active_index() else {
        ui.set_ws_file_only(false);
        ui.set_ws_auth_report("".into());
        ui.set_ws_session_error("".into());
        ui.set_ws_waiting_input(false);
        ui.set_active_tab(-1);
        ui.set_split_open(false);
        ui.set_split_direction(0);
        ui.set_split_ratio(SPLIT_RATIO_DEFAULT);
        ui.set_active_pane(0);
        ui.set_pane2_empty(true);
        ui.set_pane_choices(model(Vec::new()));
        ui.set_pane_profile_choices(model(Vec::new()));
        ui.set_pane_count(0);
        ui.set_active_leaf_id(-1);
        ui.set_pane_dividers(model(Vec::new()));
        ui.set_pane1_empty(true);
        ui.set_pane1_leaf_id(-1);
        ui.set_pane3_empty(true);
        ui.set_pane3_leaf_id(-1);
        ui.set_pane4_empty(true);
        ui.set_pane4_leaf_id(-1);
        push_transfers_ui(ui, st);
        refresh_recording_ui(ui, st);
        terminal::tick(ui, st);
        return;
    };
    let settings = st.active_settings().clone();
    let backend_sid_for_active = st.sessions[idx].service_sid.clone();
    ensure_primary_pane_tree(st, idx);

    // Capability flags + panel constraints. Container floating windows expose
    // the terminal plus the container-backed files panel (and transfer/AI
    // panels); host-only monitor/forward/container-discovery panels stay hidden.
    let container_window = st.container_window;
    let (can_files, can_monitor, can_forward) = {
        let s = &mut st.sessions[idx];
        let cf = s.can_files();
        let cm = s.can_monitor() && !container_window;
        let cw = s.can_forward() && !container_window;
        let rp = if container_window {
            match s.right_panel {
                2 => 2,
                4 => 4,
                _ => 0,
            }
        } else {
            match s.right_panel {
                1 if cm => 1,
                3 if cw => 3,
                2 => 2,
                4 => 4,
                5 => 5,
                6 => 6,
                _ => 0,
            }
        };
        s.right_panel = rp;
        (cf, cm, cw)
    };
    if st.sessions[idx].right_panel == 4
        && (st.transfers_dirty || st.transfers_last_poll.elapsed() >= Duration::from_millis(300))
    {
        refresh_transfers(st);
    }
    if st.sessions[idx].right_panel == 3
        && st.sessions[idx].protocol == Protocol::Ssh
        && (!st.sessions[idx].forwards_loaded || st.forwards_dirty)
    {
        refresh_forwards_for_session(st, idx);
        st.forwards_dirty = false;
        st.forwards_last_poll = Instant::now();
    }

    let (lines, prompt, show_cursor) = build_terminal(&st.sessions[idx], &settings);
    let (file_rows, count_label) = build_files(&st.sessions[idx], &st.transfers);

    {
        let s = &st.sessions[idx];
        let (mode, badge) = if container_window {
            ("container", "容器")
        } else {
            s.file_mode()
        };
        ui.set_active_tab(s.id);
        ui.set_ws_name(s.name.clone().into());
        ui.set_ws_protocol(
            if container_window {
                "CONTAINER"
            } else {
                s.protocol.as_str()
            }
            .into(),
        );
        ui.set_ws_user_host(
            if container_window {
                String::new()
            } else {
                s.user_host()
            }
            .into(),
        );
        ui.set_ws_container_window(container_window);
        ui.set_ws_file_only(s.file_only() && !container_window);
        ui.set_ws_auth_report(
            if container_window {
                String::new()
            } else {
                s.auth_report.clone()
            }
            .into(),
        );
        ui.set_ws_files_open(s.files_open && can_files);
        ui.set_ws_can_files(can_files);
        ui.set_ws_can_monitor(can_monitor);
        ui.set_ws_can_forward(can_forward);
        ui.set_ws_right_panel(s.right_panel);
        ui.set_ws_file_mode(mode.into());
        ui.set_ws_file_badge(badge.into());
        ui.set_ws_file_path(file_operation_target_dir(s).into());
        ui.set_ws_file_filter(s.file_filter.clone().into());
        ui.set_ws_file_tree(s.file_view_tree);
        ui.set_ws_file_show_hidden(s.file_show_hidden);
        ui.set_ws_file_follow_cwd(s.file_follow_cwd);
        ui.set_ws_file_sort_mode(s.file_sort_mode);
        ui.set_ws_path_crumbs(model(path_crumbs(s)));
        ui.set_ws_files_loading(s.files_loading);
        ui.set_ws_file_error(s.file_error.clone().unwrap_or_default().into());
        ui.set_ws_file_count_label(count_label.into());
        ui.set_ws_files(model(file_rows));
        ui.set_ws_graphics(s.graphics());
        ui.set_ws_cwd(s.cwd.clone().into());
        ui.set_ws_state(s.phase.code());
        ui.set_ws_waiting_input(s.waiting_input);
        ui.set_ws_session_error(
            if s.error_dismissed {
                String::new()
            } else {
                s.error.clone().unwrap_or_default()
            }
            .into(),
        );
        ui.set_ws_term_cursor(show_cursor);
        ui.set_ws_sudo_enabled(s.sudo_enabled);
        ui.set_ws_sudo_state(s.sudo_state);
        ui.set_ws_smb_ram_busy(st.smb_ram_busy);
        ui.set_ws_smb_ram_label(st.smb_ram_label.clone().into());
        ui.set_ws_file_hint(file_hint(s).into());
        let term_active = st.settings_saved.term_theme.clone();
        let term_light = get_background(&st.settings_saved.background).light;
        ui.set_ws_term_theme_label(resolve_term_theme(&term_active, term_light).name.into());
        let quick: Vec<TermThemeItem> = QUICK_COMBOS
            .iter()
            .filter_map(|c| {
                TERM_THEMES
                    .iter()
                    .find(|t| t.id == c.term)
                    .map(|t| TermThemeItem {
                        id: t.id.into(),
                        name: format!("{} · {}", c.name, t.name).into(),
                        bg: parse_hex(t.bg),
                        fg: parse_hex(t.fg),
                        cursor: parse_hex(t.cursor),
                        dark: t.dark,
                        active: term_active == t.id,
                        section: "".into(),
                    })
            })
            .collect();
        ui.set_ws_term_quick(model(quick));
        ui.set_ws_term_auto(term_active == AUTO_TERM_THEME_ID);
        ui.set_ws_term_themes(model(build_workspace_term_items(&term_active)));
    }
    ui.set_term_lines(model(lines));
    ui.set_term_prompt(prompt.into());
    let accent = parse_hex(
        resolve_term_theme(
            &settings.term_theme,
            get_background(&settings.background).light,
        )
        .cursor,
    );
    ui.set_term_prompt_color(accent);

    // ── recursive pane tree projection ────────────────────────────────────
    push_pane_tree_data(ui, st, idx, accent, &settings);

    let _ = backend_sid_for_active;
    push_transfers_ui(ui, st);
    push_metrics_ui(ui, st);
    push_ai_ui(ui, st);
    push_forwards_ui(ui, st);
    push_host_targets_ui(ui, st);
    refresh_recording_ui(ui, st);
    terminal::tick(ui, st);
    crate::graphics::sync(ui, st);
}

// ── projection: settings ──────────────────────────────────────────────────

fn build_draft(st: &Inner) -> SettingsDraft {
    let d = &st.settings_draft;
    let bg = get_background(&d.background);
    let acc = get_accent(&d.accent);
    let tt = resolve_term_theme(&d.term_theme, bg.light);
    let tt_name = if d.term_theme == AUTO_TERM_THEME_ID {
        format!("跟随界面主题（当前：{}）", tt.name)
    } else {
        tt.name.to_string()
    };
    SettingsDraft {
        background: d.background.clone().into(),
        background_name: bg.name.into(),
        accent: d.accent.clone().into(),
        accent_name: acc.name.into(),
        accent_hex: acc.accent.into(),
        accent_light: acc.light,
        bg_filter: st.bg_filter,
        term_theme: d.term_theme.clone().into(),
        term_theme_name: tt_name.into(),
        ui_scale: d.ui_scale as i32,
        ui_font: d.ui_font as i32,
        compact: d.compact,
        window_opacity: d.window_opacity as i32,
        term_font_size: d.term_font_size as i32,
        term_line_height: d.term_line_height as i32,
        line_height_label: format!("{:.2}", d.term_line_height as f32 / 100.0).into(),
        term_cursor: d.term_cursor.clone().into(),
        term_scrollback: d.term_scrollback.to_string().into(),
        term_font: d.term_font.clone().into(),
        confirm_multiline: d.confirm_multiline_paste,
        term_font_bytes: d.term_font.len() as i32,
    }
}

fn build_combos(draft: &Settings) -> Vec<ComboItem> {
    QUICK_COMBOS
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let bg = get_background(c.bg);
            let acc = get_accent(c.accent);
            ComboItem {
                index: i as i32,
                name: c.name.into(),
                tag: c.tag.into(),
                bg: parse_hex(bg.bg),
                accent: parse_hex(acc.accent),
                active: draft.background == c.bg && draft.accent == c.accent,
            }
        })
        .collect()
}

fn build_bg_items(st: &Inner) -> Vec<BgItem> {
    let draft = &st.settings_draft;
    BACKGROUNDS
        .iter()
        .filter(|b| match st.bg_filter {
            1 => !b.light,
            2 => b.light,
            _ => true,
        })
        .map(|b| BgItem {
            id: b.id.into(),
            name: b.name.into(),
            light: b.light,
            bg: parse_hex(b.bg),
            panel: parse_hex(b.panel),
            raised: parse_hex(b.raised),
            line: parse_hex(b.line),
            linehi: parse_hex(b.linehi),
            txt1: parse_hex(b.txt1),
            dot: parse_hex(get_accent(b.accent).accent),
            active: draft.background == b.id,
        })
        .collect()
}

fn build_accent_items(st: &Inner) -> Vec<AccentItem> {
    let draft = &st.settings_draft;
    let light = get_background(&draft.background).light;
    crate::presets::ACCENTS
        .iter()
        .filter(|a| a.light == light)
        .map(|a| AccentItem {
            id: a.id.into(),
            name: a.name.into(),
            accent: parse_hex(a.accent),
            on_accent: parse_hex(a.on_accent),
            active: draft.accent == a.id,
        })
        .collect()
}

fn build_term_items(active_id: &str, ids: Option<&[&str]>) -> Vec<TermThemeItem> {
    TERM_THEMES
        .iter()
        .filter(|t| match ids {
            Some(list) => list.contains(&t.id),
            None => true,
        })
        .map(|t| TermThemeItem {
            id: t.id.into(),
            name: t.name.into(),
            bg: parse_hex(t.bg),
            fg: parse_hex(t.fg),
            cursor: parse_hex(t.cursor),
            dark: t.dark,
            active: active_id == t.id,
            section: "".into(),
        })
        .collect()
}

/// 工作区配色面板：按旧版分组（护眼柔和 / 深色 / 浅色 / 高对比），组前插入标题行。
fn build_workspace_term_items(active_id: &str) -> Vec<TermThemeItem> {
    let all = build_term_items(active_id, None);
    let soft = [
        "soft-slate",
        "forest-night",
        "warm-espresso",
        "twilight-blue",
        "warm-paper",
        "sage-light",
        "soft-daylight",
    ];
    let hi = ["high-contrast-dark", "high-contrast-light", "cyber-vivid"];
    let is_soft = |id: &str| soft.contains(&id);
    let is_hi = |id: &str| hi.contains(&id);
    let mut out = Vec::new();
    let mut push_group = |title: &str, items: Vec<TermThemeItem>| {
        if items.is_empty() {
            return;
        }
        out.push(TermThemeItem {
            id: "".into(),
            name: title.into(),
            bg: transparent_color(),
            fg: transparent_color(),
            cursor: transparent_color(),
            dark: false,
            active: false,
            section: title.into(),
        });
        out.extend(items);
    };
    push_group(
        "护眼柔和",
        all.iter()
            .filter(|t| is_soft(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "深色",
        all.iter()
            .filter(|t| t.dark && !is_soft(t.id.as_str()) && !is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "浅色",
        all.iter()
            .filter(|t| !t.dark && !is_soft(t.id.as_str()) && !is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "高对比 / 鲜艳",
        all.iter()
            .filter(|t| is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    out
}

fn transparent_color() -> Color {
    Color::from_argb_f32(0.0, 0.0, 0.0, 0.0)
}

fn split_cols<T: Clone>(items: Vec<T>, cols: usize) -> Vec<Vec<T>> {
    let mut out = vec![Vec::new(); cols];
    for (i, item) in items.into_iter().enumerate() {
        out[i % cols].push(item);
    }
    out
}

fn push_settings(ui: &AppWindow, st: &Inner) {
    let draft = build_draft(st);
    let term_theme_id = st.settings_draft.term_theme.clone();
    ui.set_draft(draft);
    ui.set_tt_query(st.term_theme_query.clone().into());
    ui.set_tt_filter(st.term_theme_filter);
    let q = st.term_theme_query.trim().to_lowercase();
    let dark_n = TERM_THEMES.iter().filter(|t| t.dark).count();
    let filtered: Vec<TermThemeItem> = build_term_items(&term_theme_id, None)
        .into_iter()
        .filter(|t| {
            let name = t.name.to_string();
            (q.is_empty() || name.to_lowercase().contains(&q) || t.id.contains(q.as_str()))
                && match st.term_theme_filter {
                    1 => t.dark,
                    2 => !t.dark,
                    _ => true,
                }
        })
        .collect();
    ui.set_tt_count_label(
        format!(
            "显示 {} / {} 套 · 深色 {} · 浅色 {}",
            filtered.len(),
            TERM_THEMES.len(),
            dark_n,
            TERM_THEMES.len() - dark_n
        )
        .into(),
    );

    let combos = split_cols(build_combos(&st.settings_draft), 3);
    ui.set_combo_a(model(combos[0].clone()));
    ui.set_combo_b(model(combos[1].clone()));
    ui.set_combo_c(model(combos[2].clone()));

    let bgs = split_cols(build_bg_items(st), 3);
    ui.set_bg_a(model(bgs[0].clone()));
    ui.set_bg_b(model(bgs[1].clone()));
    ui.set_bg_c(model(bgs[2].clone()));

    let accs = split_cols(build_accent_items(st), 5);
    ui.set_acc_a(model(accs[0].clone()));
    ui.set_acc_b(model(accs[1].clone()));
    ui.set_acc_c(model(accs[2].clone()));
    ui.set_acc_d(model(accs[3].clone()));
    ui.set_acc_e(model(accs[4].clone()));

    let tq = split_cols(build_term_items(&term_theme_id, Some(&QUICK_TERM_IDS)), 3);
    ui.set_tq_a(model(tq[0].clone()));
    ui.set_tq_b(model(tq[1].clone()));
    ui.set_tq_c(model(tq[2].clone()));

    let tt = split_cols(filtered, 3);
    ui.set_tt_a(model(tt[0].clone()));
    ui.set_tt_b(model(tt[1].clone()));
    ui.set_tt_c(model(tt[2].clone()));

    ui.set_settings_dirty(st.is_dirty());
    ui.set_settings_page(st.settings_page);
    ui.set_settings_dialog_w(st.dialog_w);
    ui.set_settings_dialog_h(st.dialog_h);
    ui.set_settings_font_text(st.settings_draft.term_font.clone().into());
    ui.set_settings_scrollback_text(st.scrollback_text.clone().into());
    ui.set_ai_form(build_ai_form_view(st));
    push_extra_ui(ui, st);
}

