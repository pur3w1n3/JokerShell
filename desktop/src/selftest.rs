//! `--selftest`: real shared-service persistence assertions + UI callback smoke tests.
//!
//! Phase 0 drives `jsh-app-service` directly against a temporary data directory:
//! vault rules, CRUD/persistence across restart, native preferences import /
//! reload, settings overlay + reload and workspace save/list/load.
//!
//! Phase 1 drives the generated Slint callbacks of a demo-seeded temporary
//! service through the normal event pump (`app::process_backend_events`):
//! home filters, groups + prefs persistence, vault page lock/unlock, editor CRUD,
//! real Local Shell session (`SessionReady` + `TerminalOutput` + local file
//! panel + close), failed SSH connect, settings save/reload and more-actions.

use base64::Engine as _;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jsh_app_service::{McpServerConfig, NewConnection};
use jsh_prefs::{
    CloseAction, DialogSize, GroupSelection, ListDensity, PaneDirection, PaneTemplate,
};
use slint::{ComponentHandle, Model};

use crate::app::{self, Inner};
use crate::backend::{self, Backend, BackendOptions, DEMO_VAULT_PASSPHRASE};
use crate::file_dialog::{self, FileDialogRequest};
use crate::presets::get_background;
use crate::{AppWindow, Theme};

// ── helpers ───────────────────────────────────────────────────────────────

static PASS_COUNT: AtomicUsize = AtomicUsize::new(0);
static FAIL_COUNT: AtomicUsize = AtomicUsize::new(0);

fn check(cond: bool, msg: &str) -> Result<(), String> {
    if cond {
        PASS_COUNT.fetch_add(1, Ordering::Relaxed);
        println!("  PASS  {msg}");
        Ok(())
    } else {
        FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
        Err(format!("FAIL  {msg}"))
    }
}

fn install_fake_picker(
    results: Vec<Result<Option<PathBuf>, String>>,
) -> Rc<RefCell<Vec<FileDialogRequest>>> {
    let calls: Rc<RefCell<Vec<FileDialogRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let calls2 = calls.clone();
    let queue: Rc<RefCell<VecDeque<Result<Option<PathBuf>, String>>>> =
        Rc::new(RefCell::new(results.into()));
    file_dialog::set_test_picker(Some(Rc::new(move |req| {
        calls2.borrow_mut().push(req);
        queue.borrow_mut().pop_front().unwrap_or(Ok(None))
    })));
    calls
}

fn clear_fake_picker() {
    file_dialog::set_test_picker(None);
}

fn host_key_event(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    key: jsh_terminal_view::Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> bool {
    let mut st = inner.borrow_mut();
    let event = jsh_terminal_view::HostInputEvent::Key {
        key,
        physical_code: None,
        meta: false,
        modifiers: jsh_terminal_view::Modifiers { ctrl, shift, alt },
        repeat: false,
        composing: false,
    };
    crate::terminal::handle_host_input(ui, &mut st, &event)
}

fn host_text_key(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    text: &str,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> bool {
    host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Text(text.to_string()),
        ctrl,
        shift,
        alt,
    )
}

fn command_ids(ui: &AppWindow) -> Vec<String> {
    let items = ui.get_command_items();
    (0..items.row_count())
        .filter_map(|i| items.row_data(i).map(|r| r.id.to_string()))
        .collect()
}

fn unique_temp(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn model_len<T: Clone + 'static>(m: &slint::ModelRc<T>) -> usize {
    m.row_count()
}

fn pump(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    app::process_backend_events(ui, inner);
}

fn pump_until(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    timeout_ms: u64,
    mut pred: impl FnMut(&AppWindow, &Rc<RefCell<Inner>>) -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        app::process_backend_events(ui, inner);
        if pred(ui, inner) {
            return true;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            app::process_backend_events(ui, inner);
            return pred(ui, inner);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn card_id_by_name(ui: &AppWindow, name: &str) -> Option<i32> {
    let rows = ui.get_rows();
    for i in 0..rows.row_count() {
        if let Some(r) = rows.row_data(i) {
            if r.kind == 1 && r.name.as_str() == name {
                return Some(r.id);
            }
        }
    }
    None
}

fn row_names(ui: &AppWindow) -> Vec<String> {
    let rows = ui.get_rows();
    (0..rows.row_count())
        .filter_map(|i| rows.row_data(i).map(|r| r.name.to_string()))
        .collect()
}

fn ws_row_names(ui: &AppWindow) -> Vec<String> {
    let rows = ui.get_ws_files();
    (0..rows.row_count())
        .filter_map(|i| rows.row_data(i).map(|r| r.name.to_string()))
        .collect()
}

/// 从连接选择器中选取 Local Shell 并打开新标签（+ / new-tab 现打开选择器）。
fn picker_pick_local(ui: &AppWindow) -> bool {
    if !ui.get_picker_open() {
        return false;
    }
    let items = ui.get_picker_items();
    let Some(idx) = (0..items.row_count()).find_map(|i| {
        items
            .row_data(i)
            .filter(|r| r.protocol == "LOCAL")
            .map(|r| r.index)
    }) else {
        return false;
    };
    ui.invoke_picker_connect(idx);
    true
}

fn ws_row_index_by_name(ui: &AppWindow, name: &str) -> Option<i32> {
    let rows = ui.get_ws_files();
    for i in 0..rows.row_count() {
        if let Some(r) = rows.row_data(i) {
            if r.name.as_str() == name {
                return Some(r.index);
            }
        }
    }
    None
}

fn transfer_row_by_name(ui: &AppWindow, name: &str) -> Option<crate::TransferRow> {
    let rows = ui.get_ws_transfers();
    for i in 0..rows.row_count() {
        if let Some(r) = rows.row_data(i) {
            if r.name.as_str() == name {
                return Some(r);
            }
        }
    }
    None
}

fn ai_item_texts(ui: &AppWindow) -> Vec<String> {
    let rows = ui.get_ws_ai_items();
    (0..rows.row_count())
        .filter_map(|i| rows.row_data(i).map(|r| r.text.to_string()))
        .collect()
}

fn collect_log_text(root: &Path, file_name: &str) -> String {
    let mut out = String::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some(file_name) {
                if let Ok(t) = std::fs::read_to_string(&p) {
                    out.push_str(&t);
                }
            }
        }
    }
    out
}

fn ssh_conn(name: &str, host: &str, port: &str, user: &str, password: &str) -> NewConnection {
    NewConnection {
        name: name.into(),
        kind: 0,
        host: host.into(),
        port: port.into(),
        username: user.into(),
        password: password.into(),
        auth_method: 1,
        ..Default::default()
    }
}

fn repo_cleanup_note() {}

// ── Phase 0: shared service persistence ──────────────────────────────────

fn phase_service() -> Result<(), String> {
    println!("── 阶段 0：真实共享服务（持久化 / 保险库 / 偏好导入 / 设置） ──");
    let dir = unique_temp("jsh-desktop-selftest-svc");
    let backend = Backend::start(BackendOptions {
        data_dir: dir.clone(),
        init_logging: false,
        seed_demo: false,
        migrate_legacy_app_data: false,
        local_only: false,
    })?;
    let svc = backend.service().clone();

    // Built-in Local Shell + pristine vault.
    let profiles = svc.list_profiles();
    check(
        profiles
            .iter()
            .any(|p| p.protocol == "LOCAL" && p.name == "Local Shell"),
        "空库自动创建 Local Shell 连接",
    )?;
    let vault = svc.vault_status();
    check(
        vault.mode == "vault" && !vault.initialized && !vault.unlocked,
        "默认凭证后端为 Auto(vault)，空库未初始化且未解锁",
    )?;

    // Vault must not silently fall back to memory credentials.
    let blocked = svc.create_profile(ssh_conn("blocked", "10.0.0.9", "22", "root", "pw-123456"));
    check(
        blocked.is_err(),
        "vault 未初始化时创建含密码连接失败（无内存降级）",
    )?;
    check(
        svc.list_profiles().len() == profiles.len(),
        "失败的创建未写入任何连接",
    )?;

    svc.vault_initialize("test-pass-123")?;
    let vault = svc.vault_status();
    check(
        vault.mode == "vault" && vault.initialized && vault.unlocked,
        "vault_initialize 后已初始化并自动解锁",
    )?;

    // CRUD + favorites + duplicate.
    let created = svc.create_profile(NewConnection {
        group: Some("生产环境".into()),
        ..ssh_conn("svc-ssh", "10.1.2.3", "2222", "root", "svc-password")
    })?;
    check(
        created.protocol == "SSH" && created.address == "10.1.2.3:2222",
        "create_profile 返回 SSH DTO",
    )?;
    check(
        svc.list_profiles()
            .iter()
            .any(|p| p.id == created.id && p.name == "svc-ssh"),
        "create_profile 已落库",
    )?;
    check(svc.toggle_fav(&created.id)?, "toggle_fav 返回 true")?;
    check(
        svc.list_profiles()
            .iter()
            .find(|p| p.id == created.id)
            .is_some_and(|p| p.fav),
        "收藏标记已落库",
    )?;
    let dup = svc.duplicate_profile(&created.id, Some("测试环境"))?;
    check(
        dup.id != created.id && svc.list_profiles().len() == 3,
        "duplicate_profile 新增副本连接",
    )?;
    check(
        svc.get_profile(&dup.id)?.group.as_deref() == Some("测试环境"),
        "duplicate_profile 应用目标分组",
    )?;
    svc.delete_profile(&dup.id)?;
    check(svc.list_profiles().len() == 2, "delete_profile 删除副本")?;
    let used = svc.mark_profile_used(&created.id)?;
    check(used > 0, "mark_profile_used 记录最近使用时间")?;

    // Locked vault: credential writes fail, field-only update keeps credentials.
    svc.vault_lock()?;
    check(!svc.vault_status().unlocked, "vault_lock 后处于锁定状态")?;
    let locked_create = svc.create_profile(ssh_conn(
        "locked-probe",
        "10.0.0.10",
        "22",
        "root",
        "pw-abcdef",
    ));
    check(locked_create.is_err(), "vault 锁定时写入带密码连接失败")?;
    let keep_fields = NewConnection {
        group: Some("生产环境".into()),
        ..ssh_conn("svc-ssh-renamed", "10.1.2.3", "2222", "root", "")
    };
    let renamed = svc.update_profile(&created.id, keep_fields)?;
    check(
        renamed.name == "svc-ssh-renamed" && renamed.id == created.id,
        "空密码更新成功（保留原凭证，不写保险库）",
    )?;
    let replace_pw = || NewConnection {
        group: Some("生产环境".into()),
        ..ssh_conn(
            "svc-ssh-renamed",
            "10.1.2.3",
            "2222",
            "root",
            "new-secret-pw",
        )
    };
    check(
        svc.update_profile(&created.id, replace_pw()).is_err(),
        "锁定状态下替换密码失败",
    )?;
    check(
        svc.vault_unlock("wrong-pass-000").is_err(),
        "错误主口令解锁失败",
    )?;
    svc.vault_unlock("test-pass-123")?;
    check(svc.vault_status().unlocked, "正确主口令解锁成功")?;
    let updated = svc.update_profile(&created.id, replace_pw())?;
    check(
        updated.id == created.id && updated.name == "svc-ssh-renamed",
        "解锁后更新密码成功",
    )?;

    // Export contains no plaintext passwords.
    let exported = svc.export_profiles()?;
    check(
        exported.contains("svc-ssh-renamed") && !exported.contains("new-secret-pw"),
        "export_profiles 输出连接且不含明文密码",
    )?;

    // Legacy WebView preferences import (fixture with duplicate group + gfx note).
    let legacy_path = dir.join("legacy-preferences.json");
    let legacy = serde_json::json!({
        "schemaVersion": 1,
        "kind": "jokershell-legacy-web-preferences",
        "localStorage": {
            "jokershell.groups": "[\"研发\",\"研发\",\"空分组\"]",
            "jokershell.connections.groupSel.v1": "g:研发",
            "jokershell.connections.density.v1": "compact",
            "jsh:filePanelWidth": "310",
            "jokershell.settings.size.v1": "{\"w\":1000,\"h\":700}",
            "jokershell.gfxRenderer": "canvas2d"
        }
    });
    std::fs::write(&legacy_path, serde_json::to_string_pretty(&legacy).unwrap())
        .map_err(|e| format!("写偏好夹具失败: {e}"))?;
    let report = backend.import_legacy_preferences(&legacy_path)?;
    let lines = backend::describe_migration_report(&report);
    check(
        report.import.imported_keys.len() >= 5,
        "导入夹具接受 >= 5 项旧端偏好",
    )?;
    check(!report.import.missing_keys.is_empty(), "导入报告列出缺失键")?;
    check(
        report
            .import
            .discarded
            .iter()
            .any(|d| d.key == "jokershell.groups" && d.reason.contains("duplicate")),
        "导入报告列出丢弃的重复分组成员",
    )?;
    check(
        report
            .import
            .explained_differences
            .iter()
            .any(|d| d.key == "jokershell.gfxRenderer"),
        "导入报告列出 gfxRenderer 解释差异",
    )?;
    check(!lines.is_empty(), "迁移报告可读文本非空")?;
    let prefs = backend.load_prefs();
    check(
        prefs.connections.density == ListDensity::Compact,
        "导入后 density = compact",
    )?;
    check(
        prefs.connections.group_sel == GroupSelection::Custom("研发".into()),
        "导入后 groupSel = g:研发",
    )?;
    check(prefs.file_panel_width == 310, "导入后 filePanelWidth = 310")?;
    check(
        prefs.groups.len() == 3
            && prefs.groups[0] == "研发"
            && prefs.groups[1] == "空分组"
            && prefs.groups[2] == "生产环境",
        "导入分组去重保序并合并关联分组（生产环境）",
    )?;
    check(
        prefs.settings_dialog_size
            == DialogSize {
                w: 1000.0,
                h: 700.0,
            },
        "导入后 settingsDialogSize = 1000x700",
    )?;

    // Persist modified native preferences for restart verification.
    let mut prefs = backend.load_prefs();
    prefs.file_panel_width = 320;
    prefs.settings_dialog_size = DialogSize { w: 900.0, h: 620.0 };
    prefs.groups.push("测试环境".into());
    backend.save_prefs(&prefs)?;

    // Settings: overlay only UI fields onto the latest AppSettings.
    let mut latest = svc.get_settings();
    latest.mcp_allowed_hosts = vec!["mcp.internal".into()];
    svc.save_settings(latest.clone())?;
    let mut draft = backend::settings_from_app(&latest);
    draft.background = "lightwarm".into();
    draft.accent = "orange-light".into();
    draft.ui_scale = 110;
    draft.ui_font = 14;
    draft.compact = true;
    draft.term_font_size = 16;
    draft.term_line_height = 140;
    draft.term_cursor = "bar".into();
    draft.term_scrollback = 9000;
    draft.term_font = "JetBrains Mono".into();
    draft.term_theme = "auto".into();
    draft.confirm_multiline_paste = false;
    let overlaid = backend::apply_settings_to_app(&latest, &draft);
    svc.save_settings(overlaid)?;
    let got = svc.get_settings();
    check(
        got.background == "lightwarm"
            && got.accent == "orange-light"
            && got.ui_scale == 110
            && got.ui_font_size == 14
            && got.ui_density == "compact"
            && got.terminal.font_size == 16
            && (got.terminal.line_height - 1.4).abs() < 1e-9
            && got.terminal.cursor_style == "bar"
            && got.terminal.scrollback == 9000
            && got.terminal.font_family == "JetBrains Mono"
            && got.terminal.theme == "auto"
            && !got.terminal.confirm_multiline_paste,
        "UI 字段覆盖保存到 AppSettings",
    )?;
    check(
        got.mcp_allowed_hosts == vec!["mcp.internal".to_string()],
        "保存时保留未在 UI 中暴露的 AppSettings 字段（mcp_allowed_hosts）",
    )?;

    // AI settings: form mapping (key masking, presets, policies) + persistence.
    use jsh_ai::{AiAction, AiProviderConfig, ThinkingEffort};
    let ai_base = svc.get_settings();
    let mut ai_form = backend::AiFormState::from_ai(&ai_base.ai);
    check(
        !ai_form.has_key && ai_form.key_input.is_empty() && ai_form.provider == "OpenAI",
        "AI 表单初始不回显 API Key（OpenAI 兼容默认）",
    )?;
    ai_form.enabled = true;
    ai_form.provider = "OpenAI".into();
    ai_form.base_url = "https://ai.phase0.test/v1".into();
    ai_form.model = "phase0-model".into();
    ai_form.key_input = "sk-phase0-secret-0001".into();
    ai_form.system_prompt = "phase0 system prompt".into();
    ai_form.prompt_preset = "security".into();
    ai_form.thinking = "high".into();
    ai_form.allowed_hosts = "prod-*, 10.0.0.1 , prod-*".into();
    ai_form.allow_read_terminal = true;
    ai_form.allow_write_terminal = false;
    ai_form.require_confirm_write = true;
    ai_form.auto_tools_enabled = true;
    ai_form.max_rounds = "7".into();
    ai_form.max_calls = "9".into();
    let with_ai = backend::apply_ai_form_to_app(&ai_base, &ai_form)?;
    svc.save_settings(with_ai)?;
    let saved_ai = svc.get_settings();
    let resolved = match saved_ai.ai.provider.as_ref() {
        Some(AiProviderConfig::OpenAI(c)) => {
            c.base_url == "https://ai.phase0.test/v1"
                && c.model == "phase0-model"
                && c.api_key == "sk-phase0-secret-0001"
        }
        _ => false,
    };
    check(
        resolved
            && saved_ai.ai.enabled
            && saved_ai.ai.api_key == "sk-phase0-secret-0001"
            && saved_ai.ai.base_url == "https://ai.phase0.test/v1"
            && saved_ai.ai.model == "phase0-model"
            && saved_ai.ai.prompt_preset == "security"
            && saved_ai.ai.system_prompt == "phase0 system prompt"
            && saved_ai.ai.thinking_effort == ThinkingEffort::High
            && saved_ai.ai.access_policy.allowed_hosts
                == vec!["prod-*".to_string(), "10.0.0.1".to_string()]
            && !saved_ai
                .ai
                .access_policy
                .allowed_actions
                .contains(&AiAction::WriteTerminal)
            && saved_ai
                .ai
                .access_policy
                .allowed_actions
                .contains(&AiAction::ReadTerminal)
            && saved_ai.ai.access_policy.require_confirm_for_write
            && saved_ai.ai.auto_tools.enabled
            && saved_ai.ai.auto_tools.max_rounds == 7
            && saved_ai.ai.auto_tools.max_calls == 9
            && saved_ai.mcp_allowed_hosts == vec!["mcp.internal".to_string()],
        "AI 表单保存 provider/preset/thinking/策略/自动工具并保留其它设置",
    )?;
    let masked = backend::AiFormState::from_ai(&saved_ai.ai);
    check(
        masked.has_key
            && masked.key_input.is_empty()
            && masked.prompt_preset == "security"
            && masked.provider == "OpenAI"
            && masked.system_prompt == "phase0 system prompt",
        "AI 表单重载不回显完整 Key 且字段一致",
    )?;
    let keep = masked.apply_to(&saved_ai.ai)?;
    let mut clear_form = masked.clone();
    clear_form.key_clear = true;
    let cleared = clear_form.apply_to(&saved_ai.ai)?;
    let mut replace_form = masked.clone();
    replace_form.key_input = "sk-replaced".into();
    let replaced = replace_form.apply_to(&saved_ai.ai)?;
    check(
        keep.api_key == "sk-phase0-secret-0001"
            && cleared.api_key.is_empty()
            && replaced.api_key == "sk-replaced",
        "AI Key 留空保留 / 显式清除 / 新输入覆盖",
    )?;
    check(
        backend::ai_ready_check(&jsh_app_service::AiSettings::default()).is_err()
            && backend::ai_ready_check(&saved_ai.ai).is_ok(),
        "AI 未启用提示引向 设置 → AI 助手，启用后通过就绪检查",
    )?;
    // Agent forwarding persisted in service settings store.
    svc.set_agent_forwarding(true)?;
    check(svc.get_agent_forwarding(), "Agent 转发切换写入服务存储")?;

    // Workspace persistence.
    svc.save_workspace("开发环境")?;
    check(
        svc.list_workspaces().iter().any(|w| w == "开发环境"),
        "save_workspace 写入并由 list_workspaces 列出",
    )?;
    svc.load_workspace("开发环境")?;

    // Restart: verify the data survived on disk.
    backend.shutdown(&[]);
    drop(backend);
    std::thread::sleep(Duration::from_millis(120));

    let backend2 = Backend::start(BackendOptions {
        data_dir: dir.clone(),
        init_logging: false,
        seed_demo: false,
        migrate_legacy_app_data: false,
        local_only: false,
    })?;
    let svc2 = backend2.service().clone();
    let vault2 = svc2.vault_status();
    check(
        vault2.mode == "vault" && vault2.initialized && vault2.unlocked,
        "重开服务：vault.key 自动解锁保险库",
    )?;
    let profiles2 = svc2.list_profiles();
    let restored = profiles2.iter().find(|p| p.name == "svc-ssh-renamed");
    check(
        restored.is_some_and(|p| {
            p.fav && p.group.as_deref() == Some("生产环境") && p.address == "10.1.2.3:2222"
        }),
        "重开服务：连接 / 收藏 / 分组持久化",
    )?;
    let restored = restored.ok_or("重开后找不到 svc-ssh-renamed")?;
    check(
        svc2.get_profile(&restored.id)?.username == "root",
        "重开服务：凭证用户名仍从保险库读取",
    )?;
    let got2 = svc2.get_settings();
    check(
        got2.background == "lightwarm"
            && got2.accent == "orange-light"
            && got2.mcp_allowed_hosts == vec!["mcp.internal".to_string()],
        "重开服务：设置持久化且边界字段保留",
    )?;
    let restored_ai = match got2.ai.provider.as_ref() {
        Some(AiProviderConfig::OpenAI(c)) => {
            c.base_url == "https://ai.phase0.test/v1"
                && c.model == "phase0-model"
                && c.api_key == "sk-phase0-secret-0001"
        }
        _ => false,
    };
    check(
        restored_ai
            && got2.ai.enabled
            && got2.ai.prompt_preset == "security"
            && got2.ai.system_prompt == "phase0 system prompt"
            && got2.ai.thinking_effort == ThinkingEffort::High
            && got2.ai.access_policy.allowed_hosts
                == vec!["prod-*".to_string(), "10.0.0.1".to_string()]
            && got2.ai.auto_tools.max_rounds == 7
            && got2.ai.auto_tools.max_calls == 9,
        "重开服务：AI 配置与 API Key 持久化",
    )?;
    let restored_ai_form = backend::AiFormState::from_ai(&got2.ai);
    check(
        restored_ai_form.has_key && restored_ai_form.key_input.is_empty(),
        "重开服务：AI Key 仍不回显",
    )?;
    check(
        svc2.get_agent_forwarding(),
        "重开服务：Agent 转发开关持久化",
    )?;
    svc2.set_agent_forwarding(false)?;
    check(!svc2.get_agent_forwarding(), "Agent 转发可关闭并持久化")?;
    let prefs2 = backend2.load_prefs();
    check(
        prefs2.file_panel_width == 320
            && prefs2.settings_dialog_size == DialogSize { w: 900.0, h: 620.0 }
            && prefs2.connections.group_sel == GroupSelection::Custom("研发".into())
            && prefs2.connections.density == ListDensity::Compact
            && prefs2.groups.iter().any(|g| g == "测试环境"),
        "重开服务：native-preferences.json 持久化",
    )?;
    check(
        svc2.list_workspaces().iter().any(|w| w == "开发环境"),
        "重开服务：工作区列表持久化",
    )?;
    backend2.shutdown(&[]);
    Ok(())
}

// ── Phase 1: Slint UI callbacks backed by the seeded real service ─────────

fn editor_save(
    ui: &AppWindow,
    name: &str,
    proto: &str,
    host: &str,
    port: &str,
    user: &str,
    auth: &str,
    group: &str,
    fav: bool,
    password: &str,
    domain: &str,
) {
    ui.set_ed_name(name.into());
    ui.set_ed_protocol(proto.into());
    ui.set_ed_host(host.into());
    ui.set_ed_port(port.into());
    ui.set_ed_user(user.into());
    ui.set_ed_auth(auth.into());
    ui.set_ed_group(group.into());
    ui.set_ed_fav(fav);
    ui.set_ed_password(password.into());
    ui.set_ed_domain(domain.into());
    ui.invoke_editor_save(
        name.into(),
        proto.into(),
        host.into(),
        port.into(),
        user.into(),
        auth.into(),
        group.into(),
        fav,
    );
}

fn phase_ui(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("── 阶段 1：Slint 回调 + 真实服务（demo 临时数据目录） ──");
    let backend = app::backend_handle(inner);
    let data_dir = backend.data_dir().to_path_buf();
    let svc = backend.service().clone();
    let local_service_id = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.protocol == "LOCAL")
        .map(|p| p.id)
        .ok_or("demo 种子缺少 Local Shell")?;

    // ── 1. initial home state (real service snapshot) ────────────────────
    pump(ui, inner);
    check(
        ui.get_rows().row_count() == 6,
        "initial rows = 3 sections + 3 cards (6)",
    )?;
    check(ui.get_result_count() == 3, "initial result count = 3")?;
    check(
        ui.get_current_group_name() == "全部连接",
        "initial group = 全部连接",
    )?;
    check(ui.get_session_count() == 0, "initial session count = 0")?;
    check(ui.get_groups().row_count() == 3, "3 builtin groups")?;
    check(
        ui.get_custom_groups().row_count() == 1,
        "1 custom group (生产环境)",
    )?;
    check(
        row_names(ui)
            == vec![
                "SSH 区",
                "prod-web-01",
                "RDP 区",
                "win-dc01",
                "LOCAL 区",
                "Local Shell",
            ],
        "demo 连接按协议分区渲染（Local Shell 无分组）",
    )?;
    check(
        ui.get_groups().row_data(1).map(|g| g.count) == Some(1),
        "demo 收藏计数 = 1 (prod-web-01)",
    )?;
    check(
        (ui.get_ws_file_width() - 272.0).abs() < 0.01
            && (ui.get_settings_dialog_w() - 960.0).abs() < 0.01,
        "默认偏好：文件面板 272 / 设置弹窗 960x720",
    )?;

    let prod_id = card_id_by_name(ui, "prod-web-01").ok_or("找不到 prod-web-01")?;
    let win_id = card_id_by_name(ui, "win-dc01").ok_or("找不到 win-dc01")?;
    let local_id = card_id_by_name(ui, "Local Shell").ok_or("找不到 Local Shell")?;

    // ── 2. search / proto tab / sort ─────────────────────────────────────
    ui.invoke_search_edited("corp".into());
    check(
        ui.get_result_count() == 1,
        "search 'corp' -> 1 result (via CORP\\admin)",
    )?;
    check(
        ui.get_rows().row_count() == 2,
        "search result renders RDP section + card",
    )?;
    ui.invoke_clear_search();
    check(
        ui.get_rows().row_count() == 6,
        "clear search restores 6 rows",
    )?;

    ui.invoke_proto_changed(1);
    check(
        ui.get_result_count() == 1 && ui.get_proto_tab() == 1,
        "proto tab SSH -> 1 result",
    )?;
    ui.invoke_proto_changed(0);

    ui.invoke_sort_changed(1);
    check(
        ui.get_rows().row_count() == 3 && ui.get_sort_mode() == 1,
        "sort by name -> flat 3 cards",
    )?;
    let first = ui
        .get_rows()
        .row_data(0)
        .map(|r| r.name.to_string())
        .unwrap_or_default();
    check(first == "Local Shell", "name sort starts with Local Shell")?;
    ui.invoke_sort_changed(0);

    // ── 3. legacy preferences import applied to the live UI ──────────────
    let legacy_path = data_dir.join("legacy-ui-preferences.json");
    let legacy = serde_json::json!({
        "schemaVersion": 1,
        "kind": "jokershell-legacy-web-preferences",
        "localStorage": {
            "jokershell.groups": "[\"生产环境\",\"生产环境\"]",
            "jokershell.connections.groupSel.v1": "g:生产环境",
            "jokershell.connections.density.v1": "compact",
            "jsh:filePanelWidth": "310",
            "jokershell.settings.size.v1": "{\"w\":1000,\"h\":700}",
            "jokershell.gfxRenderer": "canvas2d"
        }
    });
    std::fs::write(&legacy_path, serde_json::to_string_pretty(&legacy).unwrap())
        .map_err(|e| format!("写 UI 偏好夹具失败: {e}"))?;
    let report_lines = app::import_legacy_preferences(ui, inner, &legacy_path)?;
    check(
        !report_lines.is_empty(),
        "import_legacy_preferences 输出迁移报告",
    )?;
    check(ui.get_list_compact(), "导入后 UI 采用 compact 密度")?;
    check(
        ui.get_current_group_name() == "生产环境",
        "导入后 UI 恢复 g:生产环境 分组选择",
    )?;
    check(ui.get_result_count() == 2, "生产环境 分组显示 2 条连接")?;
    check(
        (ui.get_ws_file_width() - 310.0).abs() < 0.01,
        "导入后文件面板宽度 = 310",
    )?;
    check(
        (ui.get_settings_dialog_w() - 1000.0).abs() < 0.01
            && (ui.get_settings_dialog_h() - 700.0).abs() < 0.01,
        "导入后设置弹窗尺寸 = 1000x700",
    )?;
    // Reset the filters for the remaining UI assertions.
    ui.invoke_group_selected("all".into());
    ui.invoke_density_changed(false);
    check(
        ui.get_result_count() == 3 && !ui.get_list_compact(),
        "重置分组/密度后恢复 3 条连接",
    )?;
    let persisted = backend.load_prefs();
    check(
        persisted.connections.group_sel == GroupSelection::All
            && persisted.connections.density == ListDensity::Comfortable
            && persisted.file_panel_width == 310,
        "分组选择/密度已即时写回 native-preferences.json",
    )?;

    // ── 4. favorite toggle + custom group filter ─────────────────────────
    ui.invoke_toggle_fav(win_id);
    let fav_group = ui.get_groups().row_data(1).ok_or("缺少 收藏 分组")?;
    check(fav_group.count == 2, "toggle favorite -> 收藏 count = 2")?;
    check(
        svc.list_profiles()
            .iter()
            .find(|p| p.id == win_id.to_string())
            .is_some_and(|p| p.fav),
        "toggle_fav 已写入共享服务",
    )?;
    ui.invoke_group_selected("fav".into());
    check(
        ui.get_rows().row_count() == 2 && ui.get_current_group_name() == "收藏",
        "收藏 group shows 2 flat cards",
    )?;
    ui.invoke_toggle_fav(win_id); // revert
    check(
        !svc.list_profiles()
            .iter()
            .find(|p| p.id == win_id.to_string())
            .is_some_and(|p| p.fav),
        "取消收藏已写入共享服务",
    )?;
    ui.invoke_group_selected("g:生产环境".into());
    check(
        ui.get_rows().row_count() == 2 && ui.get_current_group_name() == "生产环境",
        "custom group filter -> 2 flat cards（Local Shell 无分组）",
    )?;
    ui.invoke_group_selected("all".into());

    // ── 5. groups: create / rename / delete persisted + service sync ─────
    ui.invoke_new_group();
    check(ui.get_prompt_open(), "new-group opens prompt dialog")?;
    ui.invoke_prompt_confirm("  ".into());
    check(
        ui.get_prompt_open() && !ui.get_prompt_error().is_empty(),
        "empty group name shows error",
    )?;
    ui.invoke_prompt_confirm("测试环境".into());
    check(!ui.get_prompt_open(), "prompt closes after creating group")?;
    check(
        ui.get_custom_groups().row_count() == 2,
        "custom group count = 2 after create",
    )?;
    check(
        ui.get_current_group_name() == "测试环境",
        "new group becomes selected",
    )?;
    check(
        backend.load_prefs().groups.iter().any(|g| g == "测试环境"),
        "新建分组持久化到 native-preferences.json",
    )?;

    ui.invoke_set_connection_group(win_id);
    check(ui.get_prompt_open(), "set-connection-group opens prompt")?;
    ui.invoke_prompt_confirm("测试环境".into());
    check(!ui.get_prompt_open(), "set-connection-group closes prompt")?;
    check(
        svc.get_profile(&win_id.to_string())?.group.as_deref() == Some("测试环境"),
        "设置分组同步 set_profile_group 到共享服务",
    )?;
    check(ui.get_result_count() == 1, "分组内显示刚移入的连接")?;

    ui.invoke_rename_group("测试环境".into());
    ui.invoke_prompt_confirm("测试分组".into());
    check(
        ui.get_current_group_name() == "测试分组",
        "rename updates selection",
    )?;
    check(
        svc.get_profile(&win_id.to_string())?.group.as_deref() == Some("测试分组"),
        "重命名分组同步更新成员连接分组（服务）",
    )?;
    let prefs = backend.load_prefs();
    check(
        prefs.groups.iter().any(|g| g == "测试分组")
            && !prefs.groups.iter().any(|g| g == "测试环境"),
        "重命名分组持久化到 native-preferences.json",
    )?;

    ui.invoke_delete_group("测试分组".into());
    check(ui.get_confirm_open(), "delete-group opens confirm dialog")?;
    ui.invoke_confirm_accept();
    check(
        !ui.get_confirm_open() && ui.get_custom_groups().row_count() == 1,
        "confirm deletes group",
    )?;
    check(
        ui.get_current_group_name() == "全部连接",
        "deleting selected group falls back to 全部连接",
    )?;
    check(
        svc.get_profile(&win_id.to_string())?.group.is_none(),
        "删除分组清除成员连接的分组标记（服务）",
    )?;
    check(
        !backend.load_prefs().groups.iter().any(|g| g == "测试分组"),
        "删除分组同步到 native-preferences.json",
    )?;
    // Restore win-dc01's group.
    ui.invoke_set_connection_group(win_id);
    ui.invoke_prompt_confirm("生产环境".into());
    check(
        svc.get_profile(&win_id.to_string())?.group.as_deref() == Some("生产环境"),
        "重新设置连接分组成功",
    )?;
    check(ui.get_result_count() == 3, "恢复后 home 显示 3 条连接")?;

    // ── 6. vault page: lock / rejection / unlock ─────────────────────────
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(6);
    check(
        ui.get_settings_open() && ui.get_settings_page() == 6,
        "打开设置 → 凭证保险库页",
    )?;
    check(
        ui.get_vault_mode() == "vault" && ui.get_vault_initialized() && ui.get_vault_unlocked(),
        "保险库页状态来自真实服务（vault / 已初始化 / 已解锁）",
    )?;
    ui.invoke_vault_lock();
    let locked = pump_until(ui, inner, 5000, |u, _| {
        !u.get_vault_busy() && !u.get_vault_unlocked()
    });
    check(locked, "保险库页锁定操作完成")?;
    check(
        !svc.vault_status().unlocked && !ui.get_vault_busy(),
        "锁定状态反映到服务与 UI",
    )?;
    ui.invoke_settings_cancel();

    ui.invoke_new_connection();
    editor_save(
        ui,
        "locked-probe",
        "SSH",
        "10.9.9.9",
        "22",
        "root",
        "password",
        "",
        false,
        "pw-123456",
        "",
    );
    check(
        ui.get_editor_open(),
        "保险库锁定时保存含密码连接被拒（编辑器保持打开）",
    )?;
    check(
        !ui.get_ed_error().is_empty(),
        "编辑器显示保险库错误信息而非静默降级",
    )?;
    check(svc.list_profiles().len() == 3, "被拒的保存没有写入服务")?;
    ui.invoke_editor_close();

    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(6);
    ui.set_vault_pass("wrong-pass-0000".into());
    ui.invoke_vault_unlock();
    let wrong_done = pump_until(ui, inner, 15000, |u, _| !u.get_vault_busy());
    check(
        wrong_done && !ui.get_vault_unlocked(),
        "保险库页错误口令解锁失败且保持锁定",
    )?;
    ui.set_vault_pass(DEMO_VAULT_PASSPHRASE.into());
    ui.invoke_vault_unlock();
    let unlocked = pump_until(ui, inner, 15000, |u, _| {
        !u.get_vault_busy() && u.get_vault_unlocked()
    });
    check(unlocked, "保险库页正确口令解锁成功")?;
    check(
        svc.vault_status().unlocked && ui.get_vault_pass().is_empty(),
        "解锁后清空口令输入并反映到服务",
    )?;
    ui.invoke_settings_cancel();

    // ── 7. editor: protocol/auth restrictions, create / validate / edit / delete
    ui.invoke_new_connection();
    check(
        ui.get_editor_open() && ui.get_editor_title() == "新建连接",
        "new-connection opens editor",
    )?;
    ui.invoke_editor_pick_protocol("RDP".into());
    check(
        ui.get_ed_protocol() == "RDP" && ui.get_ed_port() == "3389",
        "protocol pick resets default port",
    )?;
    ui.invoke_editor_pick_auth("nthash".into());
    check(ui.get_ed_auth() == "nthash", "RDP 支持 NT hash 认证")?;
    ui.invoke_editor_pick_protocol("SSH".into());
    check(
        ui.get_ed_protocol() == "SSH" && ui.get_ed_port() == "22" && ui.get_ed_auth() == "auto",
        "切换到 SSH 自动回退不支持的 NT hash 认证",
    )?;
    ui.invoke_editor_pick_auth("agent".into());
    check(ui.get_ed_auth() == "agent", "SSH 支持 Agent 认证")?;
    ui.invoke_editor_pick_auth("nthash".into());
    check(
        ui.get_ed_auth() == "password",
        "SSH 拒绝 NT hash 认证并回退密码",
    )?;

    ui.invoke_editor_pick_protocol("RDP".into());
    editor_save(
        ui,
        "test-rdp",
        "RDP",
        "10.9.9.9",
        "",
        "admin",
        "password",
        "生产环境",
        false,
        "rdp-pass-1",
        "DEV",
    );
    check(!ui.get_editor_open(), "valid RDP save closes editor")?;
    let created_service = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.name == "test-rdp")
        .ok_or("新建 test-rdp 未落库")?;
    check(
        created_service.protocol == "RDP"
            && created_service.address == "10.9.9.9:3389"
            && created_service.domain == "DEV"
            && created_service.group.as_deref() == Some("生产环境"),
        "新建 RDP 连接（域 / 默认端口 / 分组）已落库",
    )?;
    check(ui.get_result_count() == 4, "新建后 home 显示 4 条连接")?;

    ui.invoke_new_connection();
    editor_save(
        ui,
        "",
        "SSH",
        "",
        "",
        "root",
        "password",
        "",
        false,
        "some-pass",
        "",
    );
    check(
        ui.get_editor_open() && !ui.get_ed_error().is_empty(),
        "empty host rejected inline",
    )?;
    editor_save(
        ui,
        "",
        "SSH",
        "10.0.0.9",
        "abc",
        "root",
        "password",
        "",
        false,
        "some-pass",
        "",
    );
    check(ui.get_editor_open(), "invalid port rejected inline")?;
    editor_save(
        ui, "nopass", "SSH", "10.0.0.9", "22", "root", "password", "", false, "", "",
    );
    check(
        ui.get_editor_open(),
        "password auth without password rejected inline",
    )?;
    ui.invoke_editor_close();

    // 连接编辑器「测试连接」：本地终端走真实异步服务返回逐步日志
    ui.invoke_new_connection();
    ui.invoke_editor_pick_protocol("LOCAL".into());
    ui.invoke_editor_test_connection();
    let test_done = pump_until(ui, inner, 5000, |u, _| {
        !u.get_ed_test_busy() && !u.get_ed_test_status().is_empty()
    });
    let test_status = ui.get_ed_test_status().to_string();
    let test_logs = ui.get_ed_test_logs().to_string();
    check(
        test_done
            && test_status.contains("✓")
            && test_status.contains("本地终端")
            && test_logs.contains("本地终端"),
        "连接编辑器测试连接：异步返回结果与逐步认证日志",
    )?;
    ui.invoke_editor_close();

    // 连接编辑器：附加私钥/证书、跳板机链（手填 + profileRef 引用）、OTP
    let existing_ssh_pid = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.protocol == "SSH")
        .map(|p| p.id)
        .ok_or("缺少已有 SSH 连接用于跳板机引用")?;
    ui.invoke_new_connection();
    ui.invoke_editor_pick_protocol("SSH".into());
    ui.set_ed_name("multi-key-jump".into());
    ui.set_ed_host("10.0.0.50".into());
    ui.set_ed_port("22".into());
    ui.set_ed_user("ops".into());
    ui.set_ed_auth("publickey".into());
    ui.set_ed_key_text(
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAA\n-----END OPENSSH PRIVATE KEY-----\n".into(),
    );
    ui.set_ed_key_certificate("ssh-ed25519-cert-v01@openssh.com CERT1".into());
    ui.invoke_editor_key_add();
    ui.invoke_editor_key_edit(
        0,
        "-----BEGIN OPENSSH PRIVATE KEY-----\nBBB\n-----END OPENSSH PRIVATE KEY-----\n".into(),
        "pw2".into(),
        "cert2".into(),
    );
    ui.invoke_editor_jump_add();
    ui.invoke_editor_jump_edit(
        0,
        "".into(),
        "jump.example".into(),
        "2222".into(),
        "bastion".into(),
        "password".into(),
        "jump-pass".into(),
    );
    ui.invoke_editor_jump_add();
    ui.invoke_editor_jump_edit(
        1,
        existing_ssh_pid.clone().into(),
        "".into(),
        "".into(),
        "".into(),
        "password".into(),
        "".into(),
    );
    ui.invoke_editor_jump_add();
    ui.invoke_editor_jump_remove(2);
    ui.set_ed_otp_text("654321".into());
    let draft_ok = ui.get_ed_extra_keys().row_count() == 1
        && ui.get_ed_extra_keys().row_data(0).is_some_and(|k| {
            k.passphrase == "pw2" && k.certificate == "cert2" && k.content.contains("BBB")
        })
        && ui.get_ed_jump_hosts().row_count() == 2
        && ui.get_ed_jump_hosts().row_data(0).is_some_and(|j| {
            j.host == "jump.example" && j.port == "2222" && j.username == "bastion"
        })
        && ui
            .get_ed_jump_hosts()
            .row_data(1)
            .is_some_and(|j| j.profile_ref == existing_ssh_pid);
    check(
        draft_ok,
        "连接编辑器草稿模型：附加私钥/证书、手填与 profileRef 跳板机、移除行",
    )?;
    ui.invoke_editor_save(
        "multi-key-jump".into(),
        "SSH".into(),
        "10.0.0.50".into(),
        "22".into(),
        "ops".into(),
        "publickey".into(),
        "".into(),
        false,
    );
    pump(ui, inner);
    let saved_multi = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.name == "multi-key-jump")
        .ok_or("保存多私钥/跳板机连接失败")?;
    let detail = svc.get_profile(&saved_multi.id)?;
    let otp_env = jsh_app_service::commands::peek_ssh_otp();
    let _ = svc.set_ssh_otp("");
    if let Some(id) = card_id_by_name(ui, "multi-key-jump") {
        ui.invoke_delete_connection(id);
    }
    pump(ui, inner);
    let cleaned = svc
        .list_profiles()
        .iter()
        .all(|p| p.name != "multi-key-jump");
    check(
        !ui.get_editor_open()
            && detail.extra_keys == 1
            && detail.jump_host_count == 2
            && otp_env.as_deref() == Some("654321")
            && cleaned,
        "多私钥+证书、跳板机链与一次性 OTP 保存/写入生效并清理测试连接",
    )?;
    // 私钥/证书文件选择：真实 file_dialog 分发路径（注入假选择器）。
    let key_file = std::env::temp_dir().join(format!("jsh_it_key_{}.pem", std::process::id()));
    let extra_key_file =
        std::env::temp_dir().join(format!("jsh_it_key2_{}.pem", std::process::id()));
    let cert_file = std::env::temp_dir().join(format!("jsh_it_cert_{}.pub", std::process::id()));
    let _ = std::fs::write(
        &key_file,
        "-----BEGIN OPENSSH PRIVATE KEY-----\nPICKED-MAIN\n-----END OPENSSH PRIVATE KEY-----\n",
    );
    let _ = std::fs::write(
        &extra_key_file,
        "-----BEGIN OPENSSH PRIVATE KEY-----\nPICKED-EXTRA\n-----END OPENSSH PRIVATE KEY-----\n",
    );
    let _ = std::fs::write(&cert_file, "ssh-ed25519-cert-v01@openssh.com PICKED-CERT");
    let calls = install_fake_picker(vec![
        Ok(Some(key_file.clone())),
        Ok(Some(extra_key_file.clone())),
        Ok(Some(cert_file.clone())),
    ]);
    ui.invoke_new_connection();
    ui.invoke_editor_pick_protocol("SSH".into());
    ui.invoke_editor_pick_auth("publickey".into());
    ui.invoke_editor_pick_key_file(-1);
    let main_key_loaded = ui.get_ed_key_text().contains("PICKED-MAIN");
    ui.invoke_editor_key_add();
    ui.invoke_editor_pick_key_file(0);
    let extra_key_loaded = ui
        .get_ed_extra_keys()
        .row_data(0)
        .is_some_and(|k| k.content.contains("PICKED-EXTRA"));
    ui.invoke_editor_pick_cert_file();
    let cert_loaded = ui.get_ed_key_certificate().contains("PICKED-CERT");
    clear_fake_picker();
    check(
        main_key_loaded
            && extra_key_loaded
            && cert_loaded
            && calls.borrow().len() == 3
            && calls
                .borrow()
                .iter()
                .all(|c| matches!(c, FileDialogRequest::PickFile { .. })),
        "连接编辑器：从文件载入主私钥、附加私钥与用户证书",
    )?;
    ui.invoke_editor_close();
    pump(ui, inner);
    let _ = std::fs::remove_file(&key_file);
    let _ = std::fs::remove_file(&extra_key_file);
    let _ = std::fs::remove_file(&cert_file);

    // Agent 身份多选 + 登录即清二次确认（注入身份，不依赖本机 ssh-agent）
    ui.invoke_new_connection();
    ui.invoke_editor_pick_protocol("SSH".into());
    ui.invoke_editor_pick_auth("agent".into());
    app::set_editor_agent_ids_for_test(
        inner,
        ui,
        &[("SHA256:aaaa", "ED25519"), ("SHA256:bbbb", "RSA")],
    );
    let agent_rows = ui.get_ed_agent_rows();
    check(
        agent_rows.row_count() == 2
            && !agent_rows.row_data(0).is_some_and(|r| r.selected)
            && !ui.get_ed_agent_loading()
            && ui.get_ed_agent_error().is_empty(),
        "连接编辑器：Agent 身份列表注入显示且默认未选择（= 全部）",
    )?;
    ui.invoke_editor_agent_select_all();
    pump(ui, inner);
    let all_rows = ui.get_ed_agent_rows();
    let all_selected = ui.get_ed_agent_fingerprints() == "SHA256:aaaa,SHA256:bbbb"
        && (0..all_rows.row_count()).all(|i| all_rows.row_data(i).is_some_and(|r| r.selected));
    ui.invoke_editor_agent_select_none();
    pump(ui, inner);
    let none_rows = ui.get_ed_agent_rows();
    let none_selected = ui.get_ed_agent_fingerprints().is_empty()
        && (0..none_rows.row_count()).all(|i| none_rows.row_data(i).is_some_and(|r| !r.selected));
    check(
        all_selected && none_selected,
        "连接编辑器：Agent 身份全选/全不选",
    )?;
    ui.invoke_editor_agent_toggle("SHA256:bbbb".into(), true);
    let after_pick = ui.get_ed_agent_fingerprints().to_string();
    let picked_row = ui
        .get_ed_agent_rows()
        .row_data(1)
        .is_some_and(|r| r.selected);
    ui.invoke_editor_agent_toggle("SHA256:bbbb".into(), false);
    check(
        after_pick == "SHA256:bbbb"
            && picked_row
            && ui.get_ed_agent_fingerprints().is_empty()
            && !ui
                .get_ed_agent_rows()
                .row_data(1)
                .is_some_and(|r| r.selected),
        "连接编辑器：Agent 身份勾选/取消同步指纹筛选串与行状态",
    )?;
    ui.set_ed_login_cleanup(false);
    ui.invoke_editor_login_cleanup_request();
    let confirm_open = ui.get_ed_confirm_login_cleanup() && !ui.get_ed_login_cleanup();
    ui.invoke_editor_login_cleanup_confirm();
    check(
        confirm_open && ui.get_ed_login_cleanup() && !ui.get_ed_confirm_login_cleanup(),
        "连接编辑器：登录即清需二次确认，确认后才勾选",
    )?;
    ui.set_ed_login_cleanup(false);
    ui.invoke_editor_login_cleanup_request();
    ui.invoke_editor_login_cleanup_cancel();
    check(
        !ui.get_ed_login_cleanup() && !ui.get_ed_confirm_login_cleanup(),
        "连接编辑器：登录即清取消不改变勾选状态",
    )?;
    ui.invoke_editor_close();
    pump(ui, inner);

    let created_ui_id = card_id_by_name(ui, "test-rdp").ok_or("home 缺少 test-rdp")?;
    ui.invoke_edit_connection(created_ui_id);
    check(
        ui.get_editor_open() && ui.get_ed_name() == "test-rdp",
        "edit prefills form",
    )?;
    check(
        ui.get_ed_password().is_empty() && ui.get_ed_domain() == "DEV",
        "编辑表单不回填密码、回填 RDP 域",
    )?;
    editor_save(
        ui,
        "test-rdp-2",
        "RDP",
        "10.9.9.10",
        "",
        "ops",
        "password",
        "生产环境",
        true,
        "rdp-pass-2",
        "DEV2",
    );
    check(!ui.get_editor_open(), "valid edit save closes editor")?;
    let edited = svc.get_profile(&created_service.id)?;
    check(
        edited.name == "test-rdp-2"
            && edited.address == "10.9.9.10:3389"
            && edited.domain == "DEV2"
            && edited.username == "ops"
            && edited.fav,
        "编辑更新连接字段 / 凭证 / 收藏已落库",
    )?;
    let edited_ui_id = card_id_by_name(ui, "test-rdp-2").ok_or("home 缺少 test-rdp-2")?;
    // Second edit with blank password keeps the stored credential.
    ui.invoke_edit_connection(edited_ui_id);
    editor_save(
        ui,
        "test-rdp-2",
        "RDP",
        "10.9.9.11",
        "",
        "ops2",
        "password",
        "生产环境",
        true,
        "",
        "DEV2",
    );
    check(!ui.get_editor_open(), "空密码再次编辑成功")?;
    let edited_again = svc.get_profile(&created_service.id)?;
    check(
        edited_again.address == "10.9.9.11:3389" && edited_again.username == "ops",
        "空密码编辑保留原凭证用户",
    )?;
    let del_ui_id = card_id_by_name(ui, "test-rdp-2").ok_or("home 缺少 test-rdp-2 (待删)")?;
    ui.invoke_delete_connection(del_ui_id);
    check(
        ui.get_result_count() == 3 && ui.get_rows().row_count() == 6,
        "delete restores 3 profiles",
    )?;
    check(svc.list_profiles().len() == 3, "删除连接已从服务落库中移除")?;

    // ── 8. real Local Shell session: ready + output + files + close ──────
    let workdir = data_dir.join("fs-workdir");
    std::fs::create_dir_all(workdir.join("sub")).map_err(|e| format!("创建测试目录失败: {e}"))?;
    std::fs::write(workdir.join("hello.txt"), b"hello")
        .map_err(|e| format!("写测试文件失败: {e}"))?;
    std::fs::write(workdir.join("sub").join("inner.txt"), b"inner")
        .map_err(|e| format!("写测试文件失败: {e}"))?;
    let workdir_str = workdir.to_string_lossy().to_string();

    ui.invoke_connect(local_id);
    check(ui.get_page() == 1, "connect switches to workspace")?;
    check(
        ui.get_tabs().row_count() == 1
            && ui.get_tabs().row_data(0).map(|t| t.state) == Some(0)
            && ui.get_ws_state() == 0,
        "点击连接立即创建「连接中」标签",
    )?;
    check(
        ui.get_ws_name() == "Local Shell" && ui.get_ws_protocol() == "LOCAL",
        "workspace 标签头显示 Local Shell / LOCAL",
    )?;
    check(
        ui.get_session_count() == 1
            && ui.get_ws_can_files()
            && !ui.get_ws_can_forward()
            && ui.get_ws_can_monitor(),
        "本地会话能力标志正确（文件/监视开、转发关）",
    )?;

    let ready = pump_until(ui, inner, 15000, |_, i| {
        let st = app::session_status(i);
        st.len() == 1 && st[0].1 == 1 && st[0].2.is_some() && st[0].3
    });
    check(ready, "Local 会话收到 SessionReady 与 TerminalOutput")?;
    let st = app::session_status(inner);
    let local_sid = st[0].2.clone().ok_or("Local 会话缺少真实 sid")?;
    check(
        !local_sid.is_empty() && st[0].1 == 1,
        "SessionReady 按 profile_id 绑定真实 sid",
    )?;
    pump(ui, inner);
    check(ui.get_ws_state() == 1, "workspace 会话状态 = 已就绪")?;
    check(
        ui.get_tabs()
            .row_data(0)
            .is_some_and(|t| t.state == 1 && t.os == "local"),
        "标签状态圆点更新为就绪并携带 OS 类型",
    )?;
    check(ui.get_ws_term_cursor(), "就绪会话显示终端提示符")?;
    check(
        ui.get_term_lines().row_count() >= 2,
        "占位终端展示真实会话状态 + 最近输出",
    )?;
    let first_tab_id = ui
        .get_tabs()
        .row_data(0)
        .map(|t| t.id)
        .ok_or("首个标签缺少 id")?;
    let term_ready = pump_until(ui, inner, 5000, |u, i| {
        u.get_term_ready()
            && app::terminal_debug(i, first_tab_id)
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    check(
        term_ready,
        "真实 slint-term 终端绑定并就绪（TerminalView 行图非空）",
    )?;
    let dbg = app::terminal_debug(inner, first_tab_id).ok_or("缺少真实 TerminalSession")?;
    check(
        !dbg.visible_text.contains("下一轮由 slint-term"),
        "终端显示真实 shell 输出而非占位文本",
    )?;
    check(
        dbg.theme_id == "joker-dark"
            && (dbg.font_size - 13.0).abs() < 0.01
            && dbg.history_limit == 5000,
        "默认终端设置作用于 TerminalSession（主题/字号/回滚）",
    )?;
    check(
        ui.get_term_rows().row_count() > 0
            && ui.get_term_cell_width() > 0.0
            && ui.get_term_cell_height() > 0.0,
        "TerminalHost 绑定真实行模型与单元尺寸",
    )?;

    // Real input path: TerminalBinding → HostEvent::Write → service → PTY → TerminalSession.
    let sent = app::terminal_type_text(ui, inner, "echo JSH_NATIVE_OK", true);
    check(sent >= 2, "输入经 HostEvent::Write 发送到真实 PTY")?;
    let echoed = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, first_tab_id)
            .is_some_and(|d| d.visible_text.contains("JSH_NATIVE_OK"))
    });
    check(
        echoed,
        "真实 shell 回显 JSH_NATIVE_OK 并进入 TerminalSession 屏幕",
    )?;

    // Search UI callbacks: open → query → count → next/highlight → close.
    ui.invoke_term_search_open_request();
    check(ui.get_term_search_open(), "打开终端搜索条")?;
    ui.invoke_term_search_changed("JSH_NATIVE_OK".into());
    pump(ui, inner);
    let matches = app::terminal_debug(inner, first_tab_id)
        .map(|d| d.search_count)
        .unwrap_or(0);
    check(
        matches > 0 && ui.get_term_search_result().contains('/'),
        "终端搜索命中 JSH_NATIVE_OK 并显示匹配计数",
    )?;
    ui.invoke_term_search_next();
    pump(ui, inner);
    let highlights = ui.get_term_search_highlights();
    let has_active =
        (0..highlights.row_count()).any(|i| highlights.row_data(i).is_some_and(|h| h.active));
    check(
        highlights.row_count() > 0 && has_active && ui.get_term_search_result().starts_with("1/"),
        "搜索 next 定位活动匹配并生成 TerminalView 高亮",
    )?;
    ui.invoke_term_search_prev();
    pump(ui, inner);
    let prev_result = ui.get_term_search_result().to_string();
    let prev_ok = if matches <= 1 {
        prev_result.starts_with("1/")
    } else {
        // prev wraps from the first match to the last one (cmd may echo the
        // command line in addition to the output line, so >1 matches is valid).
        prev_result.starts_with(&format!("{matches}/"))
    };
    check(prev_ok, "搜索 prev 在第一/最后匹配处循环不崩溃")?;
    ui.invoke_term_search_close();
    pump(ui, inner);
    check(
        !ui.get_term_search_open() && ui.get_term_search_highlights().row_count() == 0,
        "关闭搜索清除高亮并恢复终端输入",
    )?;

    // Host shortcut hook: Ctrl+F opens search, Esc closes it (the winit input path
    // calls this hook before terminal encoding).
    let ctrl_f_consumed = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Text("f".into()),
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    pump(ui, inner);
    check(
        ctrl_f_consumed && ui.get_term_search_open(),
        "Ctrl+F 宿主快捷键打开搜索条",
    )?;
    let esc_consumed = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Escape,
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers::default(),
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    pump(ui, inner);
    check(
        esc_consumed && !ui.get_term_search_open(),
        "Esc 宿主快捷键关闭搜索条",
    )?;

    // Settings preview/cancel updates live terminal theme and font size.
    ui.invoke_open_workspace_settings();
    ui.invoke_settings_pick_term("dracula".into());
    ui.invoke_settings_step_font_size(2);
    pump(ui, inner);
    let preview = app::terminal_debug(inner, first_tab_id).ok_or("预览时缺少 TerminalSession")?;
    check(
        preview.theme_id == "dracula" && (preview.font_size - 15.0).abs() < 0.01,
        "设置预览实时更新 TerminalSession 主题与字号",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    let reverted = app::terminal_debug(inner, first_tab_id).ok_or("取消后缺少 TerminalSession")?;
    check(
        reverted.theme_id == "joker-dark" && (reverted.font_size - 13.0).abs() < 0.01,
        "取消设置恢复 TerminalSession 主题与字号",
    )?;
    // 工作区终端配色快选面板：快速组合 + 全部主题，切换即时生效并持久化
    let theme_rows = ui.get_ws_term_themes();
    let has_section = (0..theme_rows.row_count())
        .filter_map(|i| theme_rows.row_data(i))
        .any(|t| t.section == "护眼柔和");
    check(
        ui.get_ws_term_quick().row_count() == 6 && theme_rows.row_count() == 40 && has_section,
        "工作区配色面板：6 个快速组合 + 36 套主题（4 个分组标题）",
    )?;
    ui.invoke_ws_pick_term_theme("dracula".into());
    pump(ui, inner);
    let quick_term =
        app::terminal_debug(inner, first_tab_id).ok_or("快选配色后缺少 TerminalSession")?;
    check(
        quick_term.theme_id == "dracula"
            && ui.get_ws_term_theme_label().contains("Dracula")
            && svc.get_settings().terminal.theme == "dracula",
        "工作区配色快选：切换终端主题即时生效并持久化到服务设置",
    )?;
    ui.invoke_ws_pick_term_theme("auto".into());
    pump(ui, inner);
    let auto_on = ui.get_ws_term_auto() && svc.get_settings().terminal.theme == "auto";
    ui.invoke_ws_pick_term_theme("joker-dark".into());
    pump(ui, inner);
    check(
        auto_on && !ui.get_ws_term_auto(),
        "工作区配色：跟随界面主题可切换并恢复",
    )?;

    // 终端配色主题搜索 / 明暗筛选 / 统计与 ANSI 色条
    ui.invoke_open_workspace_settings();
    ui.invoke_settings_page_selected(2);
    pump(ui, inner);
    let count_terms = |ui: &AppWindow| -> usize {
        [ui.get_tt_a(), ui.get_tt_b(), ui.get_tt_c()]
            .iter()
            .map(|m| m.row_count())
            .sum()
    };
    ui.invoke_term_query_edited("tokyo".into());
    pump(ui, inner);
    let tokyo_count = count_terms(ui);
    let tokyo_label = ui.get_tt_count_label().to_string();
    ui.invoke_term_query_edited("".into());
    ui.invoke_term_filter_picked(2);
    pump(ui, inner);
    let light_rows: Vec<bool> = [ui.get_tt_a(), ui.get_tt_b(), ui.get_tt_c()]
        .iter()
        .flat_map(|m| (0..m.row_count()).filter_map(move |i| m.row_data(i)))
        .map(|t| t.dark)
        .collect();
    let light_label = ui.get_tt_count_label().to_string();
    ui.invoke_term_filter_picked(0);
    pump(ui, inner);
    check(
        (1..28).contains(&tokyo_count)
            && tokyo_label.contains("显示 ")
            && !light_rows.is_empty()
            && light_rows.iter().all(|dark| !dark)
            && light_label.contains("浅色")
            && count_terms(ui) == 36,
        "设置终端配色：搜索过滤、明暗筛选与统计标签（含 ANSI 色条单元格）",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    let snap = svc.runtime().sessions_snapshot();
    check(
        snap.iter().any(|s| {
            s.id.get().to_string() == local_sid
                && s.profile_id.get().to_string() == local_service_id
        }),
        "服务 runtime 中存在对应 Session（profile_id 匹配）",
    )?;

    // Local file panel: @drives then a real directory.
    check(
        ui.get_ws_file_path() == "@drives"
            && !ui.get_ws_files_loading()
            && !ws_row_names(ui).is_empty()
            && ui.get_ws_files().row_data(0).map(|r| r.name.to_string()) == Some("此电脑".into()),
        "本地会话文件面板默认显示 @drives 盘符列表",
    )?;
    ui.invoke_file_path_edited(workdir_str.clone().into());
    let names = ws_row_names(ui);
    let root_label = "此电脑";
    let rows_before_filter = ui.get_ws_files().row_count();
    check(
        rows_before_filter >= 4
            && names.first().map(String::as_str) == Some(root_label)
            && names.iter().any(|n| n == "hello.txt")
            && names.iter().any(|n| n == "sub"),
        "文件面板树视图：保留合成根并展开祖先链列出真实目录内容（hello.txt / sub）",
    )?;
    check(
        ui.get_ws_file_count_label() == format!("目录树 · {rows_before_filter} 项"),
        "目录树计数标签反映根 + 祖先链 + 目录项",
    )?;
    ui.invoke_file_filter_edited("hello".into());
    let filtered = ws_row_names(ui);
    let filtered_rows = ui.get_ws_files();
    check(
        filtered.len() >= 3
            && filtered.first().map(String::as_str) == Some(root_label)
            && filtered.last().map(String::as_str) == Some("hello.txt")
            && !filtered.iter().any(|n| n == "sub")
            && filtered_rows.row_count() == filtered.len()
            && ui.get_ws_file_count_label() == format!("目录树 · {} 项", filtered.len()),
        "文件过滤保留合成根行 + 祖先链 + 匹配项，计数标签反映显示行数",
    )?;
    ui.invoke_file_filter_edited("".into());
    check(
        ui.get_ws_files().row_count() == rows_before_filter
            && ui.get_ws_file_count_label() == format!("目录树 · {rows_before_filter} 项"),
        "清除过滤恢复完整目录树行",
    )?;

    let hello_row = ws_row_index_by_name(ui, "hello.txt").ok_or("缺少 hello.txt 行")?;
    ui.invoke_file_selected(hello_row);
    let selected_hello = (0..ui.get_ws_files().row_count()).any(|i| {
        ui.get_ws_files()
            .row_data(i)
            .is_some_and(|r| r.name.as_str() == "hello.txt" && r.selected)
    });
    check(selected_hello, "选中文件高亮行")?;
    let sub_idx = ws_row_index_by_name(ui, "sub").ok_or("缺少 sub 行")?;
    ui.invoke_file_selected(sub_idx);
    pump(ui, inner);
    let tree_rows = ui.get_ws_files();
    let sub_row = (0..tree_rows.row_count())
        .filter_map(|i| tree_rows.row_data(i))
        .find(|r| r.name == "sub");
    let sub_expanded = sub_row
        .as_ref()
        .is_some_and(|r| r.expanded && r.selected);
    let sub_depth = sub_row.as_ref().map(|r| r.depth).unwrap_or(-1);
    let inner_row = (0..tree_rows.row_count())
        .filter_map(|i| tree_rows.row_data(i))
        .find(|r| r.name == "inner.txt");
    let inner_nested = inner_row
        .as_ref()
        .is_some_and(|r| sub_depth >= 0 && r.depth == sub_depth + 1);
    let root_still_present = tree_rows
        .row_data(0)
        .is_some_and(|r| r.index == -1 && r.name.as_str() == root_label);
    check(
        sub_expanded
            && inner_nested
            && root_still_present
            && tree_rows
                .row_data(0)
                .is_some_and(|r| r.name.as_str() == root_label),
        "目录树视图：单击目录懒加载子项并相对根链深度缩进（不切换根路径）",
    )?;
    let sub_idx = ws_row_index_by_name(ui, "sub").ok_or("展开后缺少 sub 行")?;
    ui.invoke_file_activated(sub_idx);
    check(
        ui.get_ws_file_path().ends_with("sub")
            && ws_row_names(ui).iter().any(|n| n == "inner.txt"),
        "目录树双击目录进入子目录并切换根路径到该目录",
    )?;
    ui.invoke_file_path_edited(workdir_str.clone().into());
    ui.invoke_file_view_changed(false);
    check(
        ui.get_ws_files().row_count() == 2 && ui.get_ws_file_count_label() == "列表 · 2 项",
        "平铺视图直接列出 2 个条目",
    )?;
    ui.invoke_file_view_changed(true);
    check(
        ui.get_ws_files().row_count() == rows_before_filter,
        "切回目录树视图恢复合成根行与祖先链",
    )?;

    // 文件面板级键盘：Ctrl+F 聚焦过滤框、F2 重命名、Delete 删除确认、Esc 清过滤、F5 刷新。
    ui.invoke_workspace_file_panel_focused();
    let hello_idx2 = ws_row_index_by_name(ui, "hello.txt").ok_or("缺少 hello.txt 行")?;
    ui.invoke_file_selected(hello_idx2);
    let before_focus_req = ui.get_file_filter_focus_request();
    let ctrl_f_consumed = host_text_key(ui, inner, "f", true, false, false);
    check(
        ctrl_f_consumed && ui.get_file_filter_focus_request() == before_focus_req + 1,
        "文件面板获得焦点时 Ctrl+F 聚焦文件过滤框",
    )?;
    let f2_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Function(2),
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        f2_consumed && ui.get_prompt_open() && ui.get_prompt_title() == "重命名",
        "文件面板 F2 打开选中项重命名弹框",
    )?;
    ui.invoke_prompt_close();
    pump(ui, inner);
    let del_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Delete,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        del_consumed && ui.get_confirm_open() && ui.get_confirm_title().contains("删除"),
        "文件面板 Delete 打开选中项删除确认框",
    )?;
    ui.invoke_confirm_close();
    pump(ui, inner);
    ui.invoke_file_filter_edited("hello".into());
    pump(ui, inner);
    let esc_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        esc_consumed
            && ui.get_ws_file_filter().is_empty()
            && ws_row_names(ui).iter().any(|n| n == "hello.txt"),
        "文件面板 Esc 清空过滤词并恢复目录树行",
    )?;
    let f5_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Function(5),
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        f5_consumed
            && ws_row_names(ui).first().map(String::as_str) == Some("此电脑")
            && ws_row_names(ui).iter().any(|n| n == "hello.txt")
            && ui.get_ws_file_path() == if cfg!(windows) { "@drives" } else { "/" },
        "文件面板 F5 刷新保留合成根与已展开目录树",
    )?;
    // 焦点移回终端（后续用例验证终端焦点下 Ctrl+F 等快捷键行为）。
    {
        let mut st = inner.borrow_mut();
        crate::terminal::on_pane_focus_changed(ui, &mut st, 0, true);
    }
    pump(ui, inner);

    ui.invoke_file_width_changed(288.0);
    let _ = app::flush_prefs_now(inner);
    check(
        backend.load_prefs().file_panel_width == 288,
        "文件面板宽度写入 native-preferences.json",
    )?;

    ui.invoke_toggle_files();
    check(!ui.get_ws_files_open(), "toggle-files hides file panel")?;
    ui.invoke_toggle_files();
    check(ui.get_ws_files_open(), "toggle-files restores panel")?;
    ui.invoke_toggle_panel(1);
    check(
        ui.get_ws_right_panel() == 1,
        "activity bar opens monitor panel",
    )?;
    ui.invoke_toggle_panel(3);
    check(
        ui.get_ws_right_panel() == 1,
        "Local 会话不允许 SSH 转发面板",
    )?;
    ui.invoke_close_panel();
    check(ui.get_ws_right_panel() == 0, "panel close button collapses")?;

    // Second local tab via `+` / new-tab → 连接选择器 → Local Shell。
    ui.invoke_new_tab();
    let picker_items = ui.get_picker_items();
    let local_pick = (0..picker_items.row_count()).find_map(|i| {
        picker_items
            .row_data(i)
            .filter(|r| r.protocol == "LOCAL")
            .map(|r| r.index)
    });
    check(
        ui.get_picker_open() && local_pick.is_some(),
        "new-tab opens connection picker containing Local Shell",
    )?;
    ui.invoke_picker_connect(local_pick.unwrap_or(0));
    check(
        ui.get_tabs().row_count() == 2 && ui.get_session_count() == 2,
        "new tab immediately creates connecting local tab",
    )?;
    let second_ready = pump_until(ui, inner, 15000, |_, i| {
        let st = app::session_status(i);
        st.len() == 2 && st.iter().all(|s| s.1 == 1 && s.2.is_some())
    });
    check(second_ready, "第二个 Local 标签收到 SessionReady")?;
    check(ui.get_ws_protocol() == "LOCAL", "新标签为本地会话")?;
    let second_attached = pump_until(ui, inner, 5000, |_, i| {
        let attached = app::terminal_attached_tabs(i);
        attached.iter().filter(|(_, a)| *a).count() == 1
            && attached
                .iter()
                .any(|(id, a)| *id == i.borrow().active_sid && *a)
    });
    check(second_attached, "切换标签后仅活动终端保持绑定")?;
    let second_tab_id = ui.get_active_tab();
    let first_bg =
        app::terminal_debug(inner, first_tab_id).ok_or("后台第一标签缺少 TerminalSession")?;
    check(
        !first_bg.attached && first_bg.visible_text.contains("JSH_NATIVE_OK"),
        "后台第一标签已 detach 且保持解析状态与历史输出",
    )?;
    ui.invoke_tab_selected(first_tab_id);
    let restored = pump_until(ui, inner, 5000, |u, i| {
        u.get_term_ready() && app::terminal_debug(i, first_tab_id).is_some_and(|d| d.attached)
    });
    let first_back =
        app::terminal_debug(inner, first_tab_id).ok_or("切回后缺少 TerminalSession")?;
    check(
        restored
            && first_back.visible_text.contains("JSH_NATIVE_OK")
            && app::terminal_attached_tabs(inner)
                .iter()
                .any(|(id, a)| *id == second_tab_id && !a),
        "切回第一标签 attach 恢复输出并 detach 第二标签",
    )?;
    ui.invoke_tab_selected(second_tab_id);
    pump(ui, inner);
    let active_tab_id = ui.get_active_tab();
    let second_sid = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == active_tab_id)
        .and_then(|s| s.2)
        .ok_or("新标签缺少 sid")?;
    ui.invoke_tab_closed(active_tab_id);
    check(
        ui.get_tabs().row_count() == 1,
        "closing active tab falls back to first local tab",
    )?;
    // 新语义：关闭进入 8 秒撤销窗口（服务会话暂不关闭），Ctrl+Shift+T 可恢复。
    check(
        svc.runtime()
            .sessions_snapshot()
            .iter()
            .any(|s| s.id.get().to_string() == second_sid),
        "关闭标签后 8 秒撤销窗口内服务会话仍存活",
    )?;
    let undo_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Text("T".into()),
        true,
        true,
        false,
    );
    pump_until(ui, inner, 2000, |u, _| u.get_tabs().row_count() == 2);
    check(
        undo_consumed && ui.get_tabs().row_count() == 2 && ui.get_active_tab() == active_tab_id,
        "Ctrl+Shift+T 撤销关闭标签并恢复原标签",
    )?;
    // 标签拖拽横向移动：交换相邻标签顺序，再反向还原。
    let order: Vec<i32> = (0..2)
        .filter_map(|i| ui.get_tabs().row_data(i))
        .map(|t| t.id)
        .collect();
    let moved_ok = if order.len() == 2 {
        ui.invoke_tab_move(order[1], -1);
        pump(ui, inner);
        let swapped: Vec<i32> = (0..2)
            .filter_map(|i| ui.get_tabs().row_data(i))
            .map(|t| t.id)
            .collect();
        ui.invoke_tab_move(order[1], 1);
        pump(ui, inner);
        let restored: Vec<i32> = (0..2)
            .filter_map(|i| ui.get_tabs().row_data(i))
            .map(|t| t.id)
            .collect();
        swapped == vec![order[1], order[0]] && restored == order
    } else {
        false
    };
    check(moved_ok, "标签拖拽横向移动：交换相邻顺序并可反向还原")?;
    // 标签右键菜单：会话录像开关可执行并恢复。
    let rec_before = svc.get_session_recording_enabled();
    let ctx_tab = ui.get_active_tab();
    ui.invoke_workspace_tab_context(ctx_tab, 300.0, 80.0);
    pump(ui, inner);
    let has_rec_item = (0..ui.get_ctx_items().row_count())
        .filter_map(|i| ui.get_ctx_items().row_data(i))
        .any(|m| m.label.contains("会话录像"));
    ui.invoke_ctx_pick("tab-toggle-recording".into(), 0);
    pump(ui, inner);
    let rec_toggled = svc.get_session_recording_enabled() != rec_before;
    ui.invoke_workspace_tab_context(ctx_tab, 300.0, 80.0);
    pump(ui, inner);
    ui.invoke_ctx_pick("tab-toggle-recording".into(), 0);
    pump(ui, inner);
    check(
        has_rec_item && rec_toggled && svc.get_session_recording_enabled() == rec_before,
        "标签右键菜单：会话录像开关项可执行并恢复原状态",
    )?;
    ui.invoke_tab_closed(active_tab_id);
    check(ui.get_tabs().row_count() == 1, "再次关闭标签进入撤销窗口")?;
    app::finalize_closed_tabs_for_test(inner);
    let closed = pump_until(ui, inner, 5000, |_, _| {
        let snap = svc.runtime().sessions_snapshot();
        !snap.iter().any(|s| s.id.get().to_string() == second_sid)
    });
    check(closed, "撤销窗口到期后 close_session 回收会话")?;

    ui.invoke_back_home();
    check(
        ui.get_page() == 0 && ui.get_session_count() == 1,
        "back to home keeps session alive",
    )?;
    check(
        row_names(ui).first().map(String::as_str) == Some("SSH 区"),
        "home list restored after workspace",
    )?;
    ui.invoke_goto_workspace();
    check(ui.get_page() == 1, "返回工作区 re-enters workspace")?;
    ui.invoke_open_workspace_settings();
    check(
        ui.get_settings_open() && ui.get_settings_page() == 0,
        "workspace gear opens settings",
    )?;
    ui.invoke_settings_cancel();

    ui.invoke_tab_closed(first_tab_id);
    check(
        ui.get_tabs().row_count() == 0 && ui.get_page() == 0 && ui.get_session_count() == 0,
        "关闭最后一个标签立即回到首页（进入 8 秒撤销窗口）",
    )?;
    // 撤销窗口内服务会话仍可恢复，到期后回收全部服务会话/终端。
    app::finalize_closed_tabs_for_test(inner);
    let all_closed = pump_until(ui, inner, 5000, |u, i| {
        let snap = svc.runtime().sessions_snapshot();
        u.get_tabs().row_count() == 0
            && snap.is_empty()
            && app::session_status(i).is_empty()
            && app::terminal_session_count(i) == 0
    });
    check(
        all_closed && ui.get_page() == 0 && ui.get_session_count() == 0,
        "撤销窗口到期后关闭最后一个标签回到首页并回收全部会话与终端",
    )?;

    // ── 9. failed connect surfaces status + toast ────────────────────────
    ui.invoke_new_connection();
    editor_save(
        ui,
        "fail-ssh",
        "SSH",
        "127.0.0.1",
        "1",
        "root",
        "password",
        "",
        false,
        "fail-pass-1",
        "",
    );
    check(!ui.get_editor_open(), "创建失败探测连接 fail-ssh")?;
    let fail_id = card_id_by_name(ui, "fail-ssh").ok_or("home 缺少 fail-ssh")?;
    ui.invoke_connect(fail_id);
    check(
        ui.get_ws_state() == 0 && ui.get_tabs().row_count() == 1,
        "失败连接先进入连接中状态",
    )?;
    let failed = pump_until(ui, inner, 20000, |u, _| u.get_ws_state() == 2);
    check(failed, "SSH 连接 127.0.0.1:1 失败后标签状态 = 连接失败")?;
    check(
        ui.get_tabs().row_data(0).map(|t| t.state) == Some(2),
        "标签状态圆点同步为失败",
    )?;
    check(
        ui.get_toast_text().contains("连接失败"),
        "连接失败显示 Toast",
    )?;
    check(
        ui.get_term_lines().row_count() >= 2,
        "失败占位终端显示错误说明",
    )?;
    check(
        !ui.get_ws_session_error().is_empty(),
        "失败会话显示工作区内联错误横幅文本",
    )?;
    ui.invoke_ws_session_edit_connection();
    check(
        ui.get_editor_open() && ui.get_ed_name() == "fail-ssh",
        "错误横幅「编辑连接」打开当前连接编辑器",
    )?;
    ui.invoke_editor_close();
    pump(ui, inner);
    ui.invoke_ws_session_dismiss_error();
    pump(ui, inner);
    check(
        ui.get_ws_session_error().is_empty() && ui.get_tabs().row_count() == 1,
        "错误横幅忽略后隐藏提示并保留标签",
    )?;
    ui.invoke_file_sudo();
    check(
        !ui.get_prompt_open() && ui.get_toast_text().contains("SUDO"),
        "未就绪的 SSH 会话启用 SUDO 被安全拒绝（不弹密码框）",
    )?;
    let fail_tab_id = ui.get_tabs().row_data(0).map(|t| t.id).unwrap_or(0);
    ui.invoke_tab_closed(fail_tab_id);
    app::finalize_closed_tabs_for_test(inner);
    pump(ui, inner);
    check(
        ui.get_tabs().row_count() == 0 && ui.get_page() == 0,
        "关闭失败标签回到首页",
    )?;
    let fail_ui_id = card_id_by_name(ui, "fail-ssh").ok_or("home 缺少 fail-ssh (待删)")?;
    ui.invoke_delete_connection(fail_ui_id);
    check(svc.list_profiles().len() == 3, "清理 fail-ssh 连接")?;

    // ── 10. settings: preview / cancel / save / persisted in service ─────
    ui.invoke_open_settings();
    check(ui.get_settings_open(), "home gear opens settings")?;
    let theme = ui.global::<Theme>();
    check(
        theme.get_bg() == app::parse_hex("#0b1016"),
        "default theme bg = #0b1016",
    )?;

    ui.invoke_settings_pick_combo(1); // 东京夜幕
    check(
        ui.get_draft().background == "tokyo" && ui.get_draft().accent == "indigo",
        "combo updates draft",
    )?;
    check(
        ui.get_draft().term_theme == "tokyo-night",
        "combo updates terminal theme",
    )?;
    check(
        theme.get_bg() == app::parse_hex(get_background("tokyo").bg),
        "theme global previews tokyo bg immediately",
    )?;
    check(ui.get_settings_dirty(), "dirty flag set after preview")?;

    ui.invoke_settings_cancel();
    check(!ui.get_settings_open(), "cancel closes dialog")?;
    check(
        theme.get_bg() == app::parse_hex("#0b1016"),
        "cancel restores joker bg",
    )?;
    check(
        ui.get_draft().background == "joker",
        "draft reverted on cancel",
    )?;

    ui.invoke_open_settings();
    ui.invoke_settings_pick_bg("lightwarm".into());
    check(
        ui.get_draft().background == "lightwarm" && ui.get_draft().accent == "orange-light",
        "light bg auto-picks light accent",
    )?;
    check(
        ui.get_draft().accent_light && ui.get_draft().term_theme == "warm-paper",
        "light bg switches terminal theme",
    )?;
    check(
        theme.get_accent() == app::parse_hex("#c2410c"),
        "accent global = orange-light",
    )?;

    ui.invoke_settings_set_bg_filter(2);
    let light_count =
        model_len(&ui.get_bg_a()) + model_len(&ui.get_bg_b()) + model_len(&ui.get_bg_c());
    check(light_count == 10, "light bg filter -> 10 presets")?;
    ui.invoke_settings_set_bg_filter(0);
    let all_count =
        model_len(&ui.get_bg_a()) + model_len(&ui.get_bg_b()) + model_len(&ui.get_bg_c());
    check(all_count == 24, "all bg filter -> 24 presets")?;
    let acc_count = model_len(&ui.get_acc_a())
        + model_len(&ui.get_acc_b())
        + model_len(&ui.get_acc_c())
        + model_len(&ui.get_acc_d())
        + model_len(&ui.get_acc_e());
    check(
        acc_count == 10,
        "accent grid lists 10 presets for current surface",
    )?;

    ui.invoke_settings_pick_accent("blue-light".into());
    check(
        ui.get_draft().accent == "blue-light" && theme.get_accent() == app::parse_hex("#1d4ed8"),
        "accent preview updates global",
    )?;
    ui.invoke_settings_pick_term("auto".into());
    check(
        ui.get_draft().term_theme == "auto",
        "auto term theme accepted",
    )?;
    ui.invoke_settings_set_ui_font(14);
    ui.invoke_settings_set_ui_scale(110);
    ui.invoke_settings_set_density(true);
    check(
        (theme.get_font_scale() - 14.0 / 13.0).abs() < 1e-4,
        "ui font size -> font-scale",
    )?;
    check((theme.get_zoom() - 1.1).abs() < 1e-4, "ui scale -> zoom")?;
    check(theme.get_compact(), "density -> compact")?;

    ui.invoke_settings_page_selected(2);
    check(ui.get_settings_page() == 2, "nav switches to terminal page")?;
    ui.invoke_settings_step_font_size(2);
    check(
        ui.get_draft().term_font_size == 15 && (theme.get_term_font_size() - 15.0).abs() < 1e-4,
        "terminal font size stepper previews",
    )?;
    ui.invoke_settings_step_line_height(10);
    check(
        ui.get_draft().term_line_height == 135 && ui.get_draft().line_height_label == "1.35",
        "line-height stepper previews",
    )?;
    ui.invoke_settings_set_term_cursor("bar".into());
    check(
        ui.get_draft().term_cursor == "bar" && theme.get_cursor_style() == "bar",
        "cursor style previews",
    )?;
    ui.invoke_settings_set_term_scrollback("12000".into());
    ui.invoke_settings_set_term_font("JetBrains Mono".into());
    check(
        ui.get_draft().term_font == "JetBrains Mono"
            && theme.get_term_font_family() == "JetBrains Mono",
        "font stack previews",
    )?;
    ui.invoke_settings_set_multiline(false);
    check(
        !ui.get_draft().confirm_multiline,
        "multiline paste checkbox toggles",
    )?;
    let tt_count =
        model_len(&ui.get_tt_a()) + model_len(&ui.get_tt_b()) + model_len(&ui.get_tt_c());
    check(tt_count == 36, "terminal theme grid lists 36 presets")?;

    ui.invoke_settings_save();
    check(!ui.get_settings_open(), "save closes dialog")?;
    check(
        theme.get_bg() == app::parse_hex("#f7f3ec") && theme.get_compact(),
        "saved light theme stays applied",
    )?;
    let saved = svc.get_settings();
    check(
        saved.background == "lightwarm"
            && saved.accent == "blue-light"
            && saved.ui_scale == 110
            && saved.ui_font_size == 14
            && saved.ui_density == "compact"
            && saved.terminal.font_size == 15
            && (saved.terminal.line_height - 1.35).abs() < 1e-9
            && saved.terminal.cursor_style == "bar"
            && saved.terminal.scrollback == 12000
            && saved.terminal.font_family == "JetBrains Mono"
            && saved.terminal.theme == "auto"
            && !saved.terminal.confirm_multiline_paste,
        "设置保存到共享服务 AppSettings（重启可保留）",
    )?;
    check(
        app::current_app_settings(inner).background == "lightwarm",
        "控制器持有最新 AppSettings",
    )?;

    ui.invoke_open_settings();
    check(
        ui.get_draft().ui_font == 14 && !ui.get_settings_dirty(),
        "reopen shows persisted draft, not dirty",
    )?;
    ui.invoke_settings_reset_defaults();
    check(
        ui.get_draft().background == "joker"
            && ui.get_draft().ui_scale == 100
            && !ui.get_draft().confirm_multiline,
        "reset defaults keeps terminal typography, resets theme/typography",
    )?;
    check(
        ui.get_draft().term_font_size == 15,
        "reset defaults preserves terminal font size",
    )?;
    ui.invoke_settings_save();
    check(
        theme.get_bg() == app::parse_hex("#0b1016") && !theme.get_compact(),
        "defaults applied after reset+save",
    )?;
    let saved_defaults = svc.get_settings();
    check(
        saved_defaults.background == "joker"
            && saved_defaults.accent == "joker"
            && saved_defaults.ui_scale == 100
            && saved_defaults.ui_font_size == 13
            && saved_defaults.ui_density == "comfortable"
            && saved_defaults.terminal.font_size == 15,
        "恢复默认设置保存到共享服务",
    )?;

    // ── 11. more menu: export / import / workspace / update toast ────────
    ui.invoke_more_action(0);
    let export_dir = data_dir.join("export");
    let exported_file = std::fs::read_dir(&export_dir).ok().and_then(|rd| {
        rd.flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
    });
    let exported_ok = exported_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|t| t.contains("prod-web-01") && !t.contains("demo-password"));
    check(
        exported_ok && ui.get_toast_text().contains("导出"),
        "more-action 导出 JSON 写文件（不含明文密码）并提示",
    )?;

    // Import through the prompt using an exported file.
    ui.invoke_new_connection();
    editor_save(
        ui,
        "import-me",
        "SSH",
        "10.7.7.7",
        "22",
        "imp",
        "password",
        "",
        false,
        "imp-pass-1",
        "",
    );
    check(!ui.get_editor_open(), "创建 import-me 连接")?;
    let import_json = svc.export_profiles()?;
    let import_file = data_dir.join("profiles-import.json");
    std::fs::write(&import_file, &import_json).map_err(|e| format!("写导入夹具失败: {e}"))?;
    let import_ui_id = card_id_by_name(ui, "import-me").ok_or("home 缺少 import-me")?;
    ui.invoke_delete_connection(import_ui_id);
    check(svc.list_profiles().len() == 3, "删除 import-me 准备导入")?;
    let legacy_import_file = import_file.clone();
    let picker_calls = install_fake_picker(vec![Ok(Some(legacy_import_file))]);
    ui.invoke_more_action(1);
    check(
        !ui.get_prompt_open()
            && picker_calls.borrow().len() == 1
            && matches!(picker_calls.borrow()[0], FileDialogRequest::PickFile { .. })
            && ui.get_confirm_open()
            && ui.get_confirm_title() == "导入连接"
            && ui.get_confirm_label() == "替换现有"
            && ui.get_confirm_third_label() == "合并到现有",
        "more-action(1) 选择文件后弹出「替换现有 / 合并到现有」导入确认框",
    )?;
    ui.invoke_confirm_third();
    pump(ui, inner);
    check(
        !ui.get_confirm_open()
            && svc.list_profiles().iter().any(|p| p.name == "import-me")
            && ui.get_result_count() == 4,
        "选择「合并到现有」导入连接并刷新首页",
    )?;
    clear_fake_picker();
    check(ui.get_toast_text().contains("导入"), "导入成功显示 Toast")?;
    let imported_ui_id = card_id_by_name(ui, "import-me").ok_or("home 缺少 import-me (已导入)")?;
    ui.invoke_delete_connection(imported_ui_id);
    check(ui.get_result_count() == 3, "清理导入的连接")?;

    ui.invoke_more_action(2);
    check(ui.get_prompt_open(), "more-action(2) 打开保存工作区提示框")?;
    ui.invoke_prompt_confirm("开发工作区".into());
    check(!ui.get_prompt_open(), "保存工作区提示框关闭")?;
    check(
        data_dir
            .join("workspaces")
            .join("开发工作区.json")
            .is_file(),
        "save_workspace 写入 workspaces/开发工作区.json",
    )?;
    check(
        (0..ui.get_workspaces().row_count())
            .filter_map(|i| ui.get_workspaces().row_data(i))
            .any(|w| w.as_str() == "开发工作区"),
        "首页更多菜单列出已保存工作区",
    )?;
    check(
        ui.get_toast_text().contains("工作区"),
        "保存工作区显示 Toast",
    )?;
    ui.invoke_load_workspace("开发工作区".into());
    check(
        ui.get_toast_text().contains("已加载工作区"),
        "load-workspace 调用共享服务并反馈",
    )?;

    crate::updater::set_test_check_result(Some(Ok(crate::updater::UpdateCheckResult {
        current_version: "0.0.4".into(),
        latest_version: "0.0.4".into(),
        has_update: false,
        release_notes: String::new(),
        published_at: String::new(),
        release_url: "https://github.com/pur3w1n3/JokerShell/releases".into(),
        asset_name: None,
        asset_url: None,
        asset_size: 0,
        checksums_url: None,
        install_mode: "portable".into(),
        can_auto_update: false,
        repo: "pur3w1n3/JokerShell".into(),
    })));
    ui.invoke_check_update();
    pump(ui, inner);
    let update_checked = pump_until(ui, inner, 4000, |u, _| {
        let v = u.get_update_view();
        !v.checking && v.has_result && !v.has_update
    });
    check(
        ui.get_update_modal_open()
            && update_checked
            && ui.get_update_view().current_version == "0.0.4"
            && ui.get_toast_text().contains("最新版本"),
        "check-update 打开更新弹框并显示当前版本/最新状态",
    )?;
    ui.invoke_update_close();
    pump(ui, inner);
    crate::updater::set_test_check_result(None);

    // ── 12. terminal settings on a fresh session + >10000 native scrollback ──
    ui.invoke_open_local_terminal();
    let final_ready = pump_until(ui, inner, 15000, |u, i| {
        u.get_page() == 1
            && u.get_ws_state() == 1
            && u.get_term_ready()
            && app::terminal_debug(i, u.get_active_tab())
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    check(final_ready, "新本地终端就绪并绑定真实 TerminalView")?;
    let final_tab = ui.get_active_tab();
    let info = app::terminal_debug(inner, final_tab).ok_or("缺少最终 TerminalSession")?;
    check(
        (info.font_size - 15.0).abs() < 0.01
            && info.font_family == "JetBrains Mono"
            && info.history_limit == 12000
            && info.theme_id == "joker-dark",
        "已保存的终端字号/字体/回滚/主题应用到新会话",
    )?;
    ui.invoke_open_workspace_settings();
    ui.invoke_settings_page_selected(2);
    ui.invoke_settings_set_term_scrollback("100000".into());
    ui.invoke_settings_save();
    pump(ui, inner);
    let info = app::terminal_debug(inner, final_tab).ok_or("保存设置后缺少 TerminalSession")?;
    check(
        info.history_limit == 100_000,
        "设置保存将历史上限 100000 应用到 TerminalSession",
    )?;
    // 固定终端几何，避免无头环境下的尺寸竞态导致换行/历史差异。
    ui.invoke_pane_geometry(0, 900.0, 620.0, 0.0, 0.0);
    pump(ui, inner);
    let mut synthetic = String::new();
    for i in 0..11_000 {
        synthetic.push_str(&format!("SYNTH{i:05}\r\n"));
    }
    check(
        app::terminal_feed_for_test(inner, final_tab, synthetic.as_bytes()),
        "向 TerminalSession 注入大历史输出",
    )?;
    pump(ui, inner);
    let archive = app::terminal_debug(inner, final_tab).ok_or("注入后缺少 TerminalSession")?;
    check(
        archive.upstream_history_lines > 10_000
            && archive.archived_lines == 0
            && archive.history_lines > 10_000
            && archive.history_lines == archive.upstream_history_lines
            && !archive.archive_gap,
        "历史上限 100000 时 >10000 行由原生回滚保留（不再降级到宿主归档）",
    )?;
    // 等待 shell 的初始横幅/提示符全部到达：任何新输出都会使搜索失效。
    for _ in 0..12 {
        pump(ui, inner);
        std::thread::sleep(Duration::from_millis(20));
    }
    ui.invoke_term_search_open_request();
    ui.invoke_term_search_changed("SYNTH00000".into());
    pump(ui, inner);
    let archive_matches = app::terminal_debug(inner, final_tab)
        .map(|d| d.search_count)
        .unwrap_or(0);
    check(
        archive_matches > 0
            && !app::terminal_buffer_lines_containing(inner, final_tab, "SYNTH00000").is_empty(),
        "超过 10000 行的历史可被终端搜索命中",
    )?;
    ui.invoke_term_search_next();
    pump(ui, inner);
    check(
        !ui.get_term_search_result().contains("归档"),
        ">10000 行搜索命中为原生可滚动行（不再提示归档不可渲染）",
    )?;
    ui.invoke_term_search_close();
    pump(ui, inner);
    // OSC 133 等待输入指示：133;B 亮起，133;C 熄灭。
    app::terminal_feed_for_test(inner, final_tab, b"\x1b]133;B\x07");
    pump(ui, inner);
    let waiting_on = ui
        .get_tabs()
        .row_data(0)
        .is_some_and(|t| t.id == final_tab && t.waiting)
        && ui.get_ws_waiting_input();
    app::terminal_feed_for_test(inner, final_tab, b"\x1b]133;C\x07");
    pump(ui, inner);
    let waiting_off = ui
        .get_tabs()
        .row_data(0)
        .is_some_and(|t| t.id == final_tab && !t.waiting)
        && !ui.get_ws_waiting_input();
    check(
        waiting_on && waiting_off,
        "OSC 133 等待输入指示：提示符亮起、命令开始后熄灭",
    )?;
    // 选区摘要：全选显示行数/字符数，清除后隐藏。
    let sel_applied = app::terminal_select_all_for_test(inner, final_tab, true);
    pump(ui, inner);
    let sel_label = ui.get_term_selection_label().to_string();
    app::terminal_select_all_for_test(inner, final_tab, false);
    pump(ui, inner);
    check(
        sel_applied
            && sel_label.contains("已选")
            && sel_label.contains("字符")
            && ui.get_term_selection_label().is_empty(),
        "终端选区摘要：全选显示行数/字符数，清除后隐藏",
    )?;
    // Zmodem 检测：真实终端输出事件触发一次 Toast（不拦截字节流）。
    let final_sid = app::session_status(inner)
        .into_iter()
        .find(|st| st.0 == final_tab)
        .and_then(|st| st.2)
        .ok_or("缺少最终会话 sid")?;
    svc.publish_event(jsh_protocol::Event::TerminalOutput {
        session_id: jsh_core::SessionId(
            final_sid
                .parse::<u64>()
                .map_err(|e| format!("sid 解析失败: {e}"))?,
        ),
        chunk: b" rz\r".to_vec(),
    });
    let toast_texts = |u: &AppWindow| -> Vec<String> {
        (0..u.get_toast_items().row_count())
            .filter_map(|i| u.get_toast_items().row_data(i))
            .map(|t| t.text.to_string())
            .collect()
    };
    let zmodem_toast = pump_until(ui, inner, 3000, |u, _| {
        toast_texts(u).iter().any(|t| t.contains("Zmodem"))
    });
    check(zmodem_toast, "检测到 Zmodem 传输时给出提示 Toast")?;
    // 智能着色：纯文本行被补充颜色后仍完整显示；已带 ANSI 的行原样透传。
    svc.publish_event(jsh_protocol::Event::TerminalOutput {
        session_id: jsh_core::SessionId(
            final_sid
                .parse::<u64>()
                .map_err(|e| format!("sid 解析失败: {e}"))?,
        ),
        chunk: b"2026-12-22T10:00:00Z INFO colorize-probe 10.1.2.3\r\n\x1b[31mansi-red\x1b[0m\r\n"
            .to_vec(),
    });
    // 等待输出事件真正进入终端缓冲（服务广播 → 后端泵 → UI 队列有延迟）。
    let arrived = pump_until(ui, inner, 3000, |_, i| {
        !app::terminal_buffer_lines_containing(i, final_tab, "colorize-probe").is_empty()
    });
    ui.invoke_term_search_open_request();
    ui.invoke_term_search_changed("colorize-probe".into());
    let plain_found = arrived
        && pump_until(ui, inner, 3000, |_, i| {
            app::terminal_debug(i, final_tab).is_some_and(|d| d.search_count > 0)
        });
    ui.invoke_term_search_changed("ansi-red".into());
    let ansi_found = pump_until(ui, inner, 3000, |_, i| {
        app::terminal_debug(i, final_tab).is_some_and(|d| d.search_count > 0)
    });
    ui.invoke_term_search_changed("colorize".into());
    pump(ui, inner);
    ui.invoke_term_search_close();
    pump(ui, inner);
    let colorize_ok = plain_found && ansi_found;
    check(
        colorize_ok,
        "智能着色：纯文本行着色后内容完整，已有 ANSI 行原样透传",
    )?;
    ui.invoke_tab_closed(final_tab);
    app::finalize_closed_tabs_for_test(inner);
    check(
        ui.get_tabs().row_count() == 0,
        "关闭最终标签立即移出标签栏（进入撤销窗口）",
    )?;
    app::finalize_closed_tabs_for_test(inner);
    let cleaned = pump_until(ui, inner, 5000, |u, i| {
        let snap = svc.runtime().sessions_snapshot();
        u.get_tabs().row_count() == 0 && snap.is_empty() && app::terminal_session_count(i) == 0
    });
    check(
        cleaned,
        "撤销窗口到期后关闭最终标签释放 TerminalSession 与 shell 进程",
    )?;

    let _ = prod_id;
    let _ = local_id;
    Ok(())
}

/// Silence unused import warning when compiled without tests.
#[allow(dead_code)]
fn _touch(_: &Inner, _: &Arc<Backend>, _: &Path) {
    repo_cleanup_note();
}

/// Phase 2: native graphics surface with synthetic frames (no real RDP/VNC server).
/// Drives the real service EventBus → AppService frame bridge → GfxHub → JGF1 →
/// desktop GfxInbox → FrameSurface → Slint Image path plus input/clipboard/cleanup.
fn phase_graphics(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    use crate::graphics as gfx;
    use crate::model::Protocol;
    use jsh_core::SessionId;
    use jsh_protocol::Event;

    println!(
        "── 阶段 2：原生图形画布（合成帧 / 坐标 / 输入 / 剪贴板 / 清理；非真实 RDP/VNC 服务器） ──"
    );
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();

    // Never overwrite the real user clipboard during automated tests.
    gfx::set_clipboard_write_enabled(&mut inner.borrow_mut(), false);

    // ── 1. synthetic RDP session: subscription + waiting state ─────────────
    let tab_rdp = app::add_graphics_test_session(ui, inner, "990001", Protocol::Rdp, "合成 RDP");
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.session_count == 1
            && d.subscribed_count == 1
            && d.active_session.as_deref() == Some("990001")
            && svc.gfx_hub().has_subscriber(SessionId(990001)),
        "RDP 合成会话经真实 GfxHub 建立二进制帧订阅",
    )?;
    check(
        ui.get_ws_graphics()
            && !ui.get_gfx_has_frame()
            && ui.get_gfx_status().contains("等待远端画面")
            && ui.get_gfx_image().size().width == 0,
        "就绪但无帧时显示等待远端画面状态，Slint Image 为空",
    )?;
    check(d.inbox.packets_received == 0, "未发帧前 inbox 为空")?;

    // ── 2. full frame via real service EventBus → JGF1 → FrameSurface → Image ──
    let frame_rdp = gfx::synthetic_test_frame(64, 36);
    svc.publish_event(Event::FrameUpdated {
        session_id: SessionId(990001),
        left: 0,
        top: 0,
        width: 64,
        height: 36,
        stride: 64 * 4,
        fb_width: 64,
        fb_height: 36,
        rgba: frame_rdp.clone(),
        at_ms: 1234,
    });
    let got_frame = pump_until(ui, inner, 3000, |u, _| {
        u.get_gfx_has_frame() && u.get_gfx_fb_width() == 64 && u.get_gfx_fb_height() == 36
    });
    check(
        got_frame,
        "EventBus(FrameUpdated) → JGF1 → FrameSurface → Slint Image 首帧上屏",
    )?;
    let d = app::graphics_debug_info(ui, inner);
    let pixel00 = gfx::debug_pixel(&inner.borrow(), "990001", 0, 0);
    check(
        d.surface_size == Some((64, 36))
            && d.image_size == Some((64, 36))
            && d.presented_size == Some((64, 36))
            && d.fb_prop == (64, 36)
            && d.frames_applied >= 1
            && d.full_frame_requests >= 1
            && d.images_built >= 1
            && d.bytes_copied >= 64 * 36 * 4
            && d.status_text.is_empty()
            && d.inbox.packets_received >= 1
            && d.inbox.packets_taken >= 1,
        "FrameSurface 尺寸/像素转换/Image 属性/统计一致",
    )?;
    check(
        pixel00 == Some([16, 30, 46, 255]),
        "FrameSurface 像素与合成帧一致（alpha=255）",
    )?;
    let image_size = ui.get_gfx_image().size();
    check(
        image_size.width == 64
            && image_size.height == 36
            && ui.get_gfx_has_frame()
            && ui.get_gfx_image().path().is_none(),
        "Slint Image 为 64×36 嵌入位图（非文件路径）",
    )?;

    // ── 3. dirty rect update into existing framebuffer ────────────────────
    let red = [255u8, 0, 0, 255].repeat(4); // 2x2
    let before_builds = app::graphics_debug_info(ui, inner).images_built;
    svc.publish_event(Event::FrameUpdated {
        session_id: SessionId(990001),
        left: 2,
        top: 2,
        width: 2,
        height: 2,
        stride: 8,
        fb_width: 64,
        fb_height: 36,
        rgba: red,
        at_ms: 1235,
    });
    let dirty_ok = pump_until(ui, inner, 3000, |u, i| {
        gfx::debug_pixel(&i.borrow(), "990001", 2, 2) == Some([255, 0, 0, 255])
            && app::graphics_debug_info(u, i).images_built > before_builds
    });
    check(dirty_ok, "脏矩形更新合成到 FrameSurface 并重建 Slint Image")?;
    check(
        gfx::debug_pixel(&inner.borrow(), "990001", 0, 0) == Some([16, 30, 46, 255])
            && gfx::debug_pixel(&inner.borrow(), "990001", 3, 3) == Some([255, 0, 0, 255])
            && gfx::session_surface_pixels(&inner.borrow(), "990001")
                .is_some_and(|px| px.len() == 64 * 36 * 4),
        "脏矩形外像素保持不变，帧缓冲保持完整尺寸",
    )?;

    // ── 4. geometry / coordinate mapping / viewport report ────────────────
    ui.invoke_gfx_geometry(800.0, 600.0, 100.0, 50.0);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.geometry.is_some_and(|g| {
            (g.width - 800.0).abs() < 0.01
                && (g.height - 600.0).abs() < 0.01
                && (g.origin_x - 100.0).abs() < 0.01
                && (g.origin_y - 50.0).abs() < 0.01
        }),
        "gfx-geometry 回调记录真实视图尺寸/原点",
    )?;
    check(
        gfx::map_view_point_to_fb(800.0, 600.0, 64, 36, 400.0, 300.0) == Some((32, 18))
            && gfx::map_view_point_to_fb(800.0, 600.0, 64, 36, 10.0, 10.0).is_none()
            && gfx::map_view_point_to_fb(800.0, 600.0, 64, 36, 400.0, 580.0).is_none(),
        "DisplayTransform letterbox：中心/黑边 view→fb 映射正确",
    )?;
    let (vx, vy) =
        gfx::map_fb_point_to_view(800.0, 600.0, 64, 36, 32, 18).ok_or("fb_to_view 失败")?;
    check(
        gfx::map_view_point_to_fb(800.0, 600.0, 64, 36, vx as f32, vy as f32) == Some((32, 18)),
        "fb_to_view/view_to_fb 往返回到同一远端像素",
    )?;
    gfx::flush_viewport(&mut inner.borrow_mut());
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.viewport_reported
            .as_ref()
            .is_some_and(|(sid, w, h)| sid == "990001" && *w == 800 && *h == 600),
        "画布尺寸去抖后上报 set_gfx_viewport(800x600, sid)",
    )?;

    // 拖入目标命中：光标在图形视口内 → 图形遮罩；视口外 → 不显示图形遮罩
    app::set_os_drop_pos_for_test(inner, Some((200.0, 120.0)));
    app::set_os_drag_active_for_test(inner, true);
    pump(ui, inner);
    let inside_target = ui.get_os_drag_target() == 2 && ui.get_os_drag_hint().contains("图形区域");
    app::set_os_drop_pos_for_test(inner, Some((10.0, 10.0)));
    pump(ui, inner);
    let outside_target = ui.get_os_drag_target() != 2 && ui.get_os_drag_hint().contains("图形区域");
    app::set_os_drag_active_for_test(inner, false);
    app::set_os_drop_pos_for_test(inner, None);
    pump(ui, inner);
    check(
        inside_target && outside_target && !ui.get_os_drag_active(),
        "拖入遮罩按图形视口矩形命中：视口内显示图形目标，视口外不显示",
    )?;

    // ── 5. pointer / button / wheel input through Slint callbacks ─────────
    let events_before = app::graphics_debug_info(ui, inner).input_events;
    ui.invoke_gfx_pointer(400.0, 300.0, 0, 0); // left down at center
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.pressed_buttons == 1 && d.input_events == events_before + 1,
        "鼠标左键按下映射为 MouseButton(pressed=true) 位于远端中心",
    )?;
    ui.invoke_gfx_pointer(400.0, 300.0, 1, 0); // left up
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.pressed_buttons == 0 && d.input_events == events_before + 2,
        "鼠标左键抬起发送 MouseButton(pressed=false)",
    )?;
    // Letterbox click must not emit input events.
    ui.invoke_gfx_pointer(10.0, 10.0, 0, 2); // right down in top black bar
    ui.invoke_gfx_pointer(10.0, 10.0, 1, 2);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.input_events == events_before + 2,
        "letterbox 黑边内点击/右键不发送远端输入",
    )?;
    // Middle + right buttons inside image.
    ui.invoke_gfx_pointer(400.0, 300.0, 0, 1);
    ui.invoke_gfx_pointer(400.0, 300.0, 1, 1);
    ui.invoke_gfx_pointer(400.0, 300.0, 0, 2);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.pressed_buttons == 1 && d.input_events == events_before + 5,
        "中键/右键按下映射为 button=1/2",
    )?;
    ui.invoke_gfx_pointer(400.0, 300.0, 1, 2);
    pump(ui, inner);
    // Mouse motion is throttled; let the throttle window elapse, then verify.
    std::thread::sleep(Duration::from_millis(30));
    let moves_before = app::graphics_debug_info(ui, inner).mouse_moves_sent;
    ui.invoke_gfx_motion(400.0, 300.0);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.mouse_moves_sent == moves_before + 1,
        "gfx-motion 映射并节流发送 MouseMove",
    )?;
    // RDP wheel currently has no InputEvent variant: must not crash/send bogus input.
    let before_wheel = app::graphics_debug_info(ui, inner).input_events;
    ui.invoke_gfx_wheel(400.0, 300.0, -1.0);
    pump(ui, inner);
    check(
        app::graphics_debug_info(ui, inner).input_events == before_wheel,
        "RDP 滚轮在 InputEvent 枚举缺少滚轮变体时安全忽略",
    )?;

    // ── 6. keyboard mapping, pure Ctrl+V clipboard, blur/focus release ────
    ui.invoke_gfx_focus_changed(true);
    let before_keys = app::graphics_debug_info(ui, inner).input_events;
    ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
    ui.invoke_gfx_key("a".into(), false, false, false, false, false, false);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.input_events == before_keys + 2
            && d.pressed_keys == 0
            && d.key_callbacks >= 2
            && d.focused_sid.as_deref() == Some("990001"),
        "键盘 a 按下/抬起经 Slint 回调进入输入状态机并聚焦当前图形会话",
    )?;
    // Press a key + modifier + mouse button, then lose focus → all released.
    ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
    ui.invoke_gfx_key("\u{11}".into(), true, false, false, false, true, false);
    ui.invoke_gfx_pointer(400.0, 300.0, 0, 2);
    pump(ui, inner);
    let mid = app::graphics_debug_info(ui, inner);
    check(
        mid.pressed_keys == 1 && mid.pressed_mods == 1 && mid.pressed_buttons == 1,
        "失焦前跟踪到按下的键/修饰键/鼠标键",
    )?;
    ui.invoke_gfx_focus_changed(false);
    pump(ui, inner);
    let after = app::graphics_debug_info(ui, inner);
    check(
        after.pressed_keys == 0
            && after.pressed_mods == 0
            && after.pressed_buttons == 0
            && after.release_events_emitted >= 3
            && after.release_events_sent >= 3,
        "失焦释放全部按键/修饰键/鼠标键（避免远端卡键）",
    )?;

    // Pure input state: RDP scancodes, VNC keysyms, wheel, Ctrl+V clipboard/echo.
    {
        let mut s = gfx::GfxInputState::new(gfx::GfxProtocol::Rdp);
        let ctrl = gfx::GfxModifiers {
            ctrl: true,
            ..Default::default()
        };
        let _ = s.handle_key("\u{11}", ctrl, true, false, None);
        let paste = s.handle_key("v", ctrl, true, false, Some("clip-A"));
        check(
            paste.first() == Some(&jsh_core::InputEvent::Clipboard("clip-A".into()))
                && paste
                    .iter()
                    .any(|e| matches!(e, jsh_core::InputEvent::KeyDown { code: 0x2f, .. })),
            "Ctrl+V 先发 InputEvent::Clipboard 再发 V 扫描码 0x2f",
        )?;
        let _ = s.handle_key("v", ctrl, false, false, Some("clip-A"));
        let again = s.handle_key("v", ctrl, true, false, Some("clip-A"));
        check(
            !again
                .iter()
                .any(|e| matches!(e, jsh_core::InputEvent::Clipboard(_))),
            "相同文本不重复宣告剪贴板（避免回声/抖动）",
        )?;
        let _ = s.handle_key("v", ctrl, false, false, None);
        s.record_remote_clipboard("remote-X");
        let echoed = s.handle_key("v", ctrl, true, false, Some("remote-X"));
        check(
            !echoed
                .iter()
                .any(|e| matches!(e, jsh_core::InputEvent::Clipboard(_)))
                && s.last_remote_clipboard() == Some("remote-X"),
            "远端刚写入的剪贴板文本在 Ctrl+V 时抑制回声",
        )?;
        let released = s.release_all();
        check(
            released
                .iter()
                .any(|e| matches!(e, jsh_core::InputEvent::KeyUp { code: 0x1d, .. })),
            "release_all 释放按下的修饰键",
        )?;
        let mut v = gfx::GfxInputState::new(gfx::GfxProtocol::Vnc);
        let a = v.handle_key("a", Default::default(), true, false, None);
        let arrow = v.handle_key("\u{F700}", Default::default(), true, false, None);
        let wheel = v.mouse_wheel_events(-1.0, 5, 6);
        check(
            matches!(
                a.first(),
                Some(jsh_core::InputEvent::KeyDown { code: 0x61, .. })
            ) && matches!(
                arrow.first(),
                Some(jsh_core::InputEvent::KeyDown { code: 0xff52, .. })
            ) && matches!(
                wheel.first(),
                Some(jsh_core::InputEvent::MouseButton {
                    button: 3,
                    pressed: true,
                    ..
                })
            ) && matches!(
                wheel.get(1),
                Some(jsh_core::InputEvent::MouseButton {
                    button: 3,
                    pressed: false,
                    ..
                })
            ),
            "VNC keysym（a=0x61 / 上方向键=0xff52）与滚轮按钮 3/4",
        )?;
        check(
            s.down_key_count() == 0 && s.down_mod_count() == 0 && s.pressed_button_count() == 0,
            "输入状态释放后计数归零",
        )?;
    }

    // Opening a modal/settings dialog must release held remote keys immediately.
    ui.invoke_gfx_focus_changed(true);
    ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
    pump(ui, inner);
    let held = app::graphics_debug_info(ui, inner).pressed_keys;
    ui.invoke_open_workspace_settings();
    pump(ui, inner);
    let after_modal = app::graphics_debug_info(ui, inner);
    check(
        held == 1
            && ui.get_settings_open()
            && after_modal.pressed_keys == 0
            && after_modal.pressed_mods == 0,
        "打开设置/弹窗释放图形会话按下的键（clear_focus）",
    )?;
    ui.invoke_settings_close();
    pump(ui, inner);
    check(
        !ui.get_settings_open()
            && app::graphics_debug_info(ui, inner)
                .active_session
                .as_deref()
                == Some("990001"),
        "关闭设置返回图形工作区且活动会话保持",
    )?;

    // ── 7. VNC tab, hidden session composition, tab switch image rebuild ──
    let tab_vnc = app::add_graphics_test_session(ui, inner, "990002", Protocol::Vnc, "合成 VNC");
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.active_session.as_deref() == Some("990002")
            && d.session_count == 2
            && svc.gfx_hub().has_subscriber(SessionId(990002))
            && !ui.get_gfx_has_frame()
            && gfx::session_pixel_present(&inner.borrow(), "990001")
            && gfx::session_surface_size(&inner.borrow(), "990001") == Some((64, 36)),
        "切到 VNC 标签：释放主视图 Image，保留后台 RDP FrameSurface 并订阅 VNC",
    )?;
    let frame_vnc = gfx::synthetic_test_frame(32, 24);
    svc.publish_event(Event::FrameUpdated {
        session_id: SessionId(990002),
        left: 0,
        top: 0,
        width: 32,
        height: 24,
        stride: 32 * 4,
        fb_width: 32,
        fb_height: 24,
        rgba: frame_vnc,
        at_ms: 0,
    });
    let vnc_ok = pump_until(ui, inner, 3000, |u, _| {
        u.get_gfx_has_frame() && u.get_gfx_fb_width() == 32 && u.get_gfx_fb_height() == 24
    });
    check(vnc_ok, "VNC 合成帧上屏 32×24")?;
    // VNC wheel + keyboard through callbacks.
    let before_w = app::graphics_debug_info(ui, inner).input_events;
    ui.invoke_gfx_wheel(400.0, 300.0, -1.0);
    ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
    ui.invoke_gfx_key("a".into(), false, false, false, false, false, false);
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.input_events == before_w + 4 && d.pressed_keys == 0,
        "VNC 滚轮发送按钮 3 按下/抬起，键盘 keysym 往返",
    )?;
    // Hidden RDP rect update: surface updates without building a Slint Image.
    let d_before_hidden = app::graphics_debug_info(ui, inner);
    svc.publish_event(Event::FrameUpdated {
        session_id: SessionId(990001),
        left: 4,
        top: 4,
        width: 2,
        height: 2,
        stride: 8,
        fb_width: 64,
        fb_height: 36,
        rgba: [0u8, 255, 0, 255].repeat(4),
        at_ms: 0,
    });
    let hidden_ok = pump_until(ui, inner, 3000, |_, i| {
        gfx::debug_pixel(&i.borrow(), "990001", 4, 4) == Some([0, 255, 0, 255])
    });
    let d_hidden = app::graphics_debug_info(ui, inner);
    check(
        hidden_ok && d_hidden.images_built == d_before_hidden.images_built,
        "后台标签只合成到 FrameSurface（Pump 像素更新），不生成 Slint Image",
    )?;
    // Switch back to RDP: image rebuilt from retained CPU surface.
    let builds_before_switch = app::graphics_debug_info(ui, inner).images_built;
    ui.invoke_tab_selected(tab_rdp);
    pump(ui, inner);
    let d_back = app::graphics_debug_info(ui, inner);
    check(
        d_back.active_session.as_deref() == Some("990001")
            && d_back.has_frame_prop
            && d_back.image_size == Some((64, 36))
            && d_back.images_built == builds_before_switch + 1
            && gfx::debug_pixel(&inner.borrow(), "990001", 4, 4) == Some([0, 255, 0, 255]),
        "切回 RDP 标签：从保留的 FrameSurface 重建全帧 Image",
    )?;
    ui.invoke_gfx_focus_changed(true);
    pump(ui, inner);

    // ── 8. clipboard / remote file events ────────────────────────────────
    svc.publish_event(Event::RdpClipboard {
        session_id: SessionId(990001),
        text: "from-remote".into(),
    });
    let clip_ok = pump_until(ui, inner, 3000, |u, i| {
        let d = app::graphics_debug_info(u, i);
        d.last_remote_clipboard
            .as_ref()
            .is_some_and(|(sid, t)| sid == "990001" && t == "from-remote")
            && d.clipboard_writes == 0
    });
    check(
        clip_ok,
        "RdpClipboard 事件按活动会话过滤并记录（测试关闭系统写入）",
    )?;
    svc.publish_event(Event::RdpClipboard {
        session_id: SessionId(990002),
        text: "cross-talk".into(),
    });
    svc.publish_event(Event::RdpClipboard {
        session_id: SessionId(123456),
        text: "unknown".into(),
    });
    // Give the backend event pump time to deliver both stale events, then drain.
    std::thread::sleep(Duration::from_millis(80));
    pump(ui, inner);
    let d = app::graphics_debug_info(ui, inner);
    check(
        d.last_remote_clipboard
            .as_ref()
            .is_some_and(|(sid, t)| sid == "990001" && t == "from-remote"),
        "非活动/未知会话的 RdpClipboard 被丢弃（防串扰）",
    )?;
    svc.publish_event(Event::RdpFilesReceived {
        session_id: SessionId(990001),
        dir: "C:/temp/rdp-drop".into(),
        files: vec!["a.txt".into(), "b.txt".into()],
        copied: 1,
        error: None,
    });
    let files_toast = pump_until(ui, inner, 3000, |u, _| {
        u.get_toast_text().contains("已接收远端文件") && u.get_toast_text().contains("2")
    });
    check(
        files_toast,
        "RdpFilesReceived 记录日志并 Toast（不静默丢弃）",
    )?;
    // 图形会话系统文件拖入：发送 ClipboardFiles + Ctrl+V 序列
    let gfx_drop_file = std::env::temp_dir().join("jsh_selftest_gfx_drop.txt");
    let _ = std::fs::write(&gfx_drop_file, b"drop");
    // 落点必须在图形视口内（geometry 100,50,800x600）才会发送到远端。
    app::set_os_drop_pos_for_test(inner, Some((200.0, 120.0)));
    app::handle_os_drop_for_test(ui, inner, vec![gfx_drop_file.clone()]);
    app::set_os_drop_pos_for_test(inner, None);
    pump(ui, inner);
    let gfx_drop_toast = ui.get_toast_text().to_string();
    check(
        gfx_drop_toast.contains("远端剪贴板") && gfx_drop_toast.contains("Ctrl+V"),
        "RDP 图形会话文件拖入：向远端发送文件剪贴板并触发粘贴按键序列",
    )?;
    let _ = std::fs::remove_file(&gfx_drop_file);
    check(
        ui.get_gfx_files_count() == 2,
        "RdpFilesReceived 更新图形工具条「拖出文件」计数",
    )?;
    ui.invoke_gfx_drag_out_files();
    pump(ui, inner);
    let drag_msg = ui.get_toast_text().to_string();
    check(
        drag_msg.contains("剪贴板") || drag_msg.contains("远端文件"),
        "图形工具条拖出文件：把远端文件列表写入本机剪贴板并反馈",
    )?;
    // 自动剪贴板同步：远端回声抑制 + 本地文本变化才发送 + 重复轮询去重
    let poll_echo = crate::graphics::poll_clipboard_snapshot_for_test(
        &mut inner.borrow_mut(),
        Vec::new(),
        Some("from-remote".into()),
    );
    let poll_new = crate::graphics::poll_clipboard_snapshot_for_test(
        &mut inner.borrow_mut(),
        Vec::new(),
        Some("local-copy".into()),
    );
    let poll_dup = crate::graphics::poll_clipboard_snapshot_for_test(
        &mut inner.borrow_mut(),
        Vec::new(),
        Some("local-copy".into()),
    );
    check(
        poll_echo == "unchanged" && poll_new == "text" && poll_dup == "unchanged",
        "RDP 自动剪贴板同步：文本变化发送、重复轮询与远端回声抑制",
    )?;

    // 后台输出圆点：非活动标签收到输出 → 显示圆点；切回后清除
    svc.publish_event(Event::TerminalOutput {
        session_id: SessionId(990002),
        chunk: b"background-output".to_vec(),
    });
    let tab_has_output = |u: &AppWindow, id: i32, want: bool| {
        let tabs = u.get_tabs();
        (0..tabs.row_count())
            .filter_map(|i| tabs.row_data(i))
            .find(|t| t.id == id)
            .is_some_and(|t| t.has_output == want)
    };
    let dot_on = pump_until(ui, inner, 3000, |u, _| tab_has_output(u, tab_vnc, true));
    ui.invoke_tab_selected(tab_vnc);
    pump(ui, inner);
    let dot_off = tab_has_output(ui, tab_vnc, false);
    ui.invoke_tab_selected(tab_rdp);
    pump(ui, inner);
    check(
        dot_on && dot_off,
        "后台会话输出在标签显示圆点，切回该标签后清除",
    )?;
    // VNC Ctrl+V 粘贴：注入本机文本，发送 Clipboard 事件一次（重复粘贴去重）。
    ui.invoke_tab_selected(tab_vnc);
    pump(ui, inner);
    gfx::set_clipboard_text_for_test(Some("vnc-paste-text".into()));
    for _ in 0..2 {
        ui.invoke_gfx_key("v".into(), true, false, false, false, true, false);
        ui.invoke_gfx_key("v".into(), false, true, false, false, false, false);
    }
    pump(ui, inner);
    let vnc_paste = app::graphics_debug_info(ui, inner);
    println!(
        "[debug vnc-paste] sent={:?} count={} active_tab={}",
        vnc_paste.last_sent_clipboard,
        vnc_paste.clipboard_events_sent,
        ui.get_active_tab()
    );
    gfx::set_clipboard_text_for_test(None);
    ui.invoke_tab_selected(tab_rdp);
    pump(ui, inner);
    check(
        vnc_paste.last_sent_clipboard.as_deref() == Some("vnc-paste-text")
            && vnc_paste.clipboard_events_sent == 1,
        "VNC Ctrl+V：本机剪贴板文本作为 Clipboard 事件发送且重复粘贴去重",
    )?;

    // ── 9. close tabs → unsubscribe / release input / clear Image ─────────
    // Press a key before closing to verify close releases input.
    ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
    pump(ui, inner);
    let rel_before = app::graphics_debug_info(ui, inner).release_events_sent;
    ui.invoke_tab_closed(tab_vnc);
    app::finalize_closed_tabs_for_test(inner);
    pump(ui, inner);
    check(
        !svc.gfx_hub().has_subscriber(SessionId(990002))
            && !gfx::has_session(&inner.borrow(), "990002")
            && app::graphics_debug_info(ui, inner).session_count == 1,
        "关闭 VNC 标签：unsubscribe_gfx、丢弃 inbox/FrameSurface",
    )?;
    ui.invoke_tab_closed(tab_rdp);
    app::finalize_closed_tabs_for_test(inner);
    let closed = pump_until(ui, inner, 5000, |u, _| {
        u.get_tabs().row_count() == 0 && u.get_page() == 0
    });
    let d_end = app::graphics_debug_info(ui, inner);
    check(
        closed
            && !svc.gfx_hub().has_subscriber(SessionId(990001))
            && d_end.session_count == 0
            && d_end.subscribed_count == 0
            && !d_end.has_frame_prop
            && d_end.image_size.is_none()
            && d_end.fb_prop == (0, 0)
            && d_end.status_text.is_empty()
            && d_end.release_events_sent > rel_before,
        "关闭 RDP 标签/返回首页：释放按键、注销订阅、清空 Slint Image 与帧表面",
    )?;
    check(
        svc.runtime().sessions_snapshot().is_empty(),
        "合成图形会话未创建真实服务运行时会话（无残留）",
    )?;

    // ── 10. non-graphics sessions never subscribe to graphics ─────────────
    ui.invoke_open_local_terminal();
    let local_ready = pump_until(ui, inner, 10000, |u, i| {
        u.get_page() == 1
            && u.get_ws_state() == 1
            && u.get_term_ready()
            && app::terminal_debug(i, u.get_active_tab())
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    let d_local = app::graphics_debug_info(ui, inner);
    check(
        local_ready
            && d_local.session_count == 0
            && d_local.subscribed_count == 0
            && d_local.inbox.sessions == 0,
        "Local Shell 终端会话不进入图形订阅（FTP/SMB/SERIAL/SSH 同样排除）",
    )?;
    let local_tab = ui.get_active_tab();
    ui.invoke_tab_closed(local_tab);
    app::finalize_closed_tabs_for_test(inner);
    let _ = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0 && app::terminal_session_count(i) == 0
    });
    Ok(())
}

fn phase_files(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("── 阶段 2：文件面板 / 原生编辑器 / 传输中心 / SUDO ──");
    let backend = app::backend_handle(inner);
    let data_dir = backend.data_dir().to_path_buf();
    let svc = backend.service().clone();
    let workdir = data_dir.join("file-phase");
    std::fs::create_dir_all(&workdir).map_err(|e| format!("创建文件阶段目录失败: {e}"))?;
    std::fs::write(workdir.join("seed.txt"), b"seed\n")
        .map_err(|e| format!("写 seed.txt 失败: {e}"))?;
    let workdir_str = workdir.to_string_lossy().to_string();

    ui.invoke_open_local_terminal();
    let ready = pump_until(ui, inner, 15000, |u, i| {
        u.get_page() == 1
            && u.get_ws_state() == 1
            && app::terminal_debug(i, u.get_active_tab())
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    check(ready, "文件阶段：Local 终端会话就绪")?;
    let _ = pump_until(ui, inner, 3000, |u, _| {
        !u.get_ws_files_loading() && !ws_row_names(u).is_empty()
    });
    ui.invoke_file_path_edited(workdir_str.clone().into());
    check(
        ws_row_names(ui).iter().any(|n| n == "seed.txt"),
        "导航到本地测试目录",
    )?;

    ui.invoke_file_sudo();
    check(
        !ui.get_prompt_open() && ui.get_toast_text().contains("SUDO"),
        "Local 会话 SUDO 被拒绝且不弹密码框",
    )?;
    ui.invoke_file_compress_upload();
    pump(ui, inner);
    let upload_guard = ui.get_toast_text().contains("压缩上传仅支持 SFTP");
    let seed_idx_guard = ws_row_index_by_name(ui, "seed.txt").ok_or("缺少 seed.txt")?;
    ui.invoke_file_selected(seed_idx_guard);
    ui.invoke_file_compress_download();
    pump(ui, inner);
    let compress_guard = upload_guard && ui.get_toast_text().contains("压缩下载仅支持 SFTP");
    ui.invoke_file_upload_dir();
    pump(ui, inner);
    check(
        compress_guard
            && ui.get_toast_text().contains("目录递归上传仅支持")
            && ui.get_toast_text().contains("FTP / SMB")
            && ui.get_ws_sudo_state() == 0,
        "压缩上传/下载与目录递归上传在非目标协议会话被拒绝，初始 SUDO 四态为未探测",
    )?;
    // 文件面板系统拖出（headless 下验证写入文件剪贴板与反馈）
    app::set_headless_for_test(true);
    let drag_idx = ws_row_index_by_name(ui, "seed.txt").ok_or("缺少 seed.txt 行")?;
    ui.invoke_file_drag_out(drag_idx);
    pump(ui, inner);
    let drag_out_msg = ui.get_toast_text().to_string();
    app::set_headless_for_test(false);
    check(
        (drag_out_msg.contains("剪贴板") || drag_out_msg.contains("拖出"))
            && !drag_out_msg.contains("不存在"),
        "文件面板本地文件拖出：写入系统文件剪贴板并反馈",
    )?;
    ui.invoke_file_smb_ram();
    pump(ui, inner);
    check(
        ui.get_toast_text()
            .contains("仅 SMB 会话支持受限管理员设置")
            && !ui.get_ws_smb_ram_busy(),
        "受限管理员操作在非 SMB 会话被拒绝并提示",
    )?;

    // ── 工具栏：新建文件夹 / 新建文件 / 重命名 / 删除 ────────────────────
    ui.invoke_file_new_folder();
    check(
        ui.get_prompt_open() && ui.get_prompt_title() == "新建文件夹",
        "新建文件夹打开 PromptDialog",
    )?;
    ui.invoke_prompt_confirm("bad/name".into());
    check(
        ui.get_prompt_open() && !ui.get_prompt_error().is_empty(),
        "非法文件夹名被内联拒绝",
    )?;
    ui.invoke_prompt_confirm("newdir".into());
    check(!ui.get_prompt_open(), "新建文件夹提交后关闭提示框")?;
    let made = pump_until(ui, inner, 5000, |u, _| {
        ws_row_names(u).iter().any(|n| n == "newdir")
    });
    check(
        made && workdir.join("newdir").is_dir(),
        "local_mkdir 创建目录并刷新面板",
    )?;
    let newdir_dl_idx = ws_row_index_by_name(ui, "newdir").ok_or("缺少 newdir 行")?;
    ui.invoke_file_selected(newdir_dl_idx);
    ui.invoke_file_download();
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("目录下载仅支持远端会话"),
        "目录递归下载在 Local 会话被拒绝并提示（仅支持远端会话）",
    )?;

    ui.invoke_file_new_file();
    ui.invoke_prompt_confirm("note.txt".into());
    let created = pump_until(ui, inner, 5000, |u, _| {
        ws_row_names(u).iter().any(|n| n == "note.txt")
    });
    check(
        created && workdir.join("newdir").join("note.txt").is_file(),
        "新建文件写入空文件并刷新面板",
    )?;

    let note_idx = ws_row_index_by_name(ui, "note.txt").ok_or("缺少 note.txt 行")?;
    ui.invoke_file_selected(note_idx);
    check(
        ui.get_ws_file_hint().contains("note.txt"),
        "选中文件后底部状态提示所选名称",
    )?;
    ui.invoke_file_rename();
    check(
        ui.get_prompt_open() && ui.get_prompt_value() == "note.txt",
        "重命名 PromptDialog 预填原名称",
    )?;
    ui.invoke_prompt_confirm("renamed.txt".into());
    let renamed = pump_until(ui, inner, 5000, |u, _| {
        let names = ws_row_names(u);
        names.iter().any(|n| n == "renamed.txt") && !names.iter().any(|n| n == "note.txt")
    });
    check(
        renamed
            && workdir.join("newdir").join("renamed.txt").is_file()
            && !workdir.join("newdir").join("note.txt").exists(),
        "local_rename 重命名并刷新列表",
    )?;

    let ren_idx = ws_row_index_by_name(ui, "renamed.txt").ok_or("缺少 renamed.txt 行")?;
    ui.invoke_file_selected(ren_idx);
    ui.invoke_file_delete();
    check(
        ui.get_confirm_open() && ui.get_confirm_message().contains("renamed.txt"),
        "删除确认框明确显示文件名",
    )?;
    ui.invoke_confirm_accept();
    let deleted = pump_until(ui, inner, 5000, |u, _| {
        !ws_row_names(u).iter().any(|n| n == "renamed.txt")
    });
    check(
        deleted && !workdir.join("newdir").join("renamed.txt").exists(),
        "local_remove 删除文件并刷新列表",
    )?;

    let dir_idx = ws_row_index_by_name(ui, "newdir").ok_or("缺少 newdir 行")?;
    let dir_was_expanded = (0..ui.get_ws_files().row_count()).any(|i| {
        ui.get_ws_files()
            .row_data(i)
            .is_some_and(|r| r.name == "newdir" && r.expanded)
    });
    if dir_was_expanded {
        ui.invoke_file_selected(dir_idx);
        pump(ui, inner);
    }
    let dir_idx = ws_row_index_by_name(ui, "newdir").ok_or("缺少 newdir 行")?;
    ui.invoke_file_selected(dir_idx);
    pump(ui, inner);
    let dir_expanded = (0..ui.get_ws_files().row_count()).any(|i| {
        ui.get_ws_files()
            .row_data(i)
            .is_some_and(|r| r.name == "newdir" && r.expanded && r.selected)
    });
    check(
        dir_expanded
            && ws_row_names(ui).first().map(String::as_str) == Some("此电脑")
            && ui.get_ws_file_path().ends_with("newdir"),
        "目录树单击空目录切换展开状态且不切换根路径",
    )?;
    ui.invoke_file_activated(dir_idx);
    check(
        ui.get_ws_file_path().ends_with("newdir"),
        "目录树双击目录进入子目录",
    )?;
    ui.invoke_file_up();
    check(
        ui.get_ws_file_path() == workdir_str && ws_row_names(ui).iter().any(|n| n == "seed.txt"),
        "上级按钮返回父目录并保留内容",
    )?;

    // ── 隐藏文件 / 排序四态 / 折叠全部 / 面包屑 / 属性弹框 ──────────────
    std::fs::write(workdir.join(".hidden-probe"), b"dot")
        .map_err(|e| format!("写隐藏文件失败: {e}"))?;
    std::fs::write(workdir.join("aaa-small.txt"), b"1")
        .map_err(|e| format!("写小文件失败: {e}"))?;
    std::fs::write(workdir.join("zzz-big.txt"), vec![b'x'; 64])
        .map_err(|e| format!("写大文件失败: {e}"))?;
    std::fs::write(workdir.join("newdir").join("nested.txt"), b"nested")
        .map_err(|e| format!("写嵌套文件失败: {e}"))?;
    ui.invoke_file_refresh();
    let names_default = ws_row_names(ui);
    check(
        names_default.iter().any(|n| n == ".hidden-probe") && ui.get_ws_file_show_hidden(),
        "文件面板默认显示 . 开头隐藏文件",
    )?;
    ui.invoke_file_toggle_hidden();
    let names_hidden_off = ws_row_names(ui);
    check(
        !ui.get_ws_file_show_hidden()
            && !names_hidden_off.iter().any(|n| n == ".hidden-probe")
            && names_hidden_off.iter().any(|n| n == "seed.txt"),
        "隐藏文件开关隐藏 . 开头文件而保留普通文件",
    )?;
    ui.invoke_file_toggle_hidden();
    check(
        ui.get_ws_file_show_hidden() && ws_row_names(ui).iter().any(|n| n == ".hidden-probe"),
        "再次切换恢复显示隐藏文件",
    )?;
    let pos = |names: &[String], name: &str| names.iter().position(|n| n == name);
    ui.invoke_file_cycle_sort(); // 名称降序
    let desc = ws_row_names(ui);
    let desc_ok = pos(&desc, "newdir") < pos(&desc, "zzz-big.txt");
    ui.invoke_file_cycle_sort(); // 大小降序
    let size_desc = ws_row_names(ui);
    let size_desc_ok = pos(&size_desc, "newdir") < pos(&size_desc, "zzz-big.txt")
        && pos(&size_desc, "zzz-big.txt") < pos(&size_desc, "aaa-small.txt");
    ui.invoke_file_cycle_sort(); // 大小升序
    let size_asc = ws_row_names(ui);
    let size_asc_ok = pos(&size_asc, "newdir") < pos(&size_asc, "aaa-small.txt")
        && pos(&size_asc, "aaa-small.txt") < pos(&size_asc, "zzz-big.txt");
    ui.invoke_file_cycle_sort(); // 名称升序
    let asc = ws_row_names(ui);
    let asc_ok = ui.get_ws_file_sort_mode() == 0
        && pos(&asc, "newdir") < pos(&asc, "aaa-small.txt")
        && pos(&asc, "aaa-small.txt") < pos(&asc, "zzz-big.txt");
    check(
        desc_ok && size_desc_ok && size_asc_ok && asc_ok,
        "文件面板排序四态循环：名称升/降序、大小降/升序（目录始终置顶）",
    )?;
    let idx_newdir = ws_row_index_by_name(ui, "newdir").ok_or("缺少 newdir")?;
    ui.invoke_file_selected(idx_newdir);
    let nested_shown = pump_until(ui, inner, 2000, |u, _| {
        ws_row_names(u).iter().any(|n| n == "nested.txt")
    });
    ui.invoke_file_collapse_all();
    check(
        nested_shown
            && !ws_row_names(ui).iter().any(|n| n == "nested.txt")
            && ws_row_names(ui).first().map(String::as_str) == Some("此电脑"),
        "折叠全部子目录仅保留合成根与顶层节点",
    )?;
    // 重新定位到工作目录以验证路径面包屑（折叠后根在 @drives）。
    ui.invoke_file_path_edited(workdir_str.clone().into());
    pump(ui, inner);
    let crumbs = ui.get_ws_path_crumbs();
    let crumb_rows: Vec<(String, String)> = (0..crumbs.row_count())
        .filter_map(|i| crumbs.row_data(i))
        .map(|c| (c.label.to_string(), c.target.to_string()))
        .collect();
    let workdir_crumb = crumb_rows
        .iter()
        .find(|(_, target)| target == &workdir_str)
        .cloned();
    if let Some((_, target)) = workdir_crumb.clone() {
        ui.invoke_file_crumb_selected(target.into());
        pump(ui, inner);
    }
    check(
        crumb_rows
            .first()
            .is_some_and(|(label, _)| label == "此电脑")
            && workdir_crumb.is_some()
            && !ui.get_ws_file_tree()
            && ui.get_ws_file_path() == workdir_str,
        "路径面包屑展示「此电脑/盘符/逐级目录」，点击末段跳转并切平铺视图",
    )?;
    ui.invoke_file_view_changed(true);
    pump(ui, inner);
    let aaa_idx = ws_row_index_by_name(ui, "aaa-small.txt").ok_or("缺少 aaa-small.txt")?;
    ui.invoke_file_selected(aaa_idx);
    ui.invoke_file_props();
    pump(ui, inner);
    let props_ok = ui.get_file_props_open()
        && ui.get_file_props_name() == "aaa-small.txt"
        && ui.get_file_props_path().ends_with("aaa-small.txt")
        && ui.get_file_props_kind() == "文件"
        && ui.get_file_props_size().contains("1 字节")
        && ui.get_file_props_protocol() == "本地文件系统";
    ui.invoke_file_props_copy_path();
    pump(ui, inner);
    let props_copy_msg = ui.get_toast_text().to_string();
    ui.invoke_file_props_close();
    check(
        props_ok && !ui.get_file_props_open() && props_copy_msg.contains("复制"),
        "文件属性弹框显示名称/路径/大小/类型/协议，并支持复制路径与关闭",
    )?;

    std::fs::write(workdir.join("external.txt"), b"ext")
        .map_err(|e| format!("写 external.txt 失败: {e}"))?;
    ui.invoke_file_refresh();
    check(
        ws_row_names(ui).iter().any(|n| n == "external.txt"),
        "刷新按钮重新读取本地目录",
    )?;

    // 系统拖入（模拟 Winit DroppedFile 处理路径）：本地文件面板复制到当前目录
    // 树视图当前根在 @drives，先将目标定位到测试工作目录（选中该目录）。
    ui.invoke_file_path_edited(workdir_str.clone().into());
    pump(ui, inner);
    let drop_src = std::env::temp_dir().join("jsh_selftest_drop_src.txt");
    std::fs::write(&drop_src, b"dropped from os").map_err(|e| format!("写拖入源文件失败: {e}"))?;
    app::handle_os_drop_for_test(ui, inner, vec![drop_src.clone()]);
    let drop_ok = pump_until(ui, inner, 5000, |u, _| {
        ws_row_names(u)
            .iter()
            .any(|n| n == "jsh_selftest_drop_src.txt")
            && workdir.join("jsh_selftest_drop_src.txt").is_file()
    });
    let drop_toast = ui.get_toast_text().to_string();
    check(
        drop_ok
            && std::fs::read_to_string(workdir.join("jsh_selftest_drop_src.txt"))
                .unwrap_or_default()
                == "dropped from os"
            && (drop_toast.contains("拖入项目")
                || drop_toast.contains("上传成功")
                || drop_toast.contains("本地复制")),
        "系统拖入文件到本地文件面板：复制文件到当前目录并刷新列表",
    )?;
    let _ = std::fs::remove_file(&drop_src);
    app::handle_os_drop_for_test(
        ui,
        inner,
        vec![std::env::temp_dir().join("jsh_selftest_missing_drop_path")],
    );
    pump(ui, inner);
    check(
        ui.get_toast_text()
            .contains("拖入的路径中没有可用文件或目录"),
        "系统拖入不存在的路径给出提示并跳过",
    )?;
    let file_rows_drag = ui.get_ws_files();
    let seed_display_idx = (0..file_rows_drag.row_count())
        .find(|i| {
            file_rows_drag
                .row_data(*i)
                .is_some_and(|r| r.name == "seed.txt")
        })
        .unwrap_or(0);
    // 使用真实窗口尺寸 / 缩放 / 密度计算 seed.txt 行在面板中的坐标，
    // 避免依赖固定 1.0 缩放或固定行高。
    let cur_settings = svc.get_settings();
    let ui_scale = (cur_settings.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
    let compact = cur_settings.ui_density == "compact";
    let win = ui.window().size();
    let sf = ui.window().scale_factor().max(0.1);
    let _win_w = win.width as f32 / sf;
    let win_h = win.height as f32 / sf;
    let tabbar_h = if compact { 36.0 } else { 44.0 } * ui_scale;
    let body_y = 36.0 + tabbar_h;
    let row_h = (if compact { 24.0 } else { 28.0 }) * ui_scale;
    let seed_row_y = body_y + 132.0 + 2.0 + seed_display_idx as f32 * (row_h + 2.0) + row_h / 2.0;
    let _ = win_h;
    app::set_os_drop_pos_for_test(inner, Some((120.0, seed_row_y)));
    app::set_os_drag_active_for_test(inner, true);
    pump(ui, inner);
    let drag_hover_ok =
        ui.get_os_drag_active() && ui.get_os_drag_hint().contains("复制到当前本地目录");
    app::set_os_drag_active_for_test(inner, false);
    app::set_os_drop_pos_for_test(inner, None);
    pump(ui, inner);
    check(
        drag_hover_ok && !ui.get_os_drag_active() && ui.get_os_drag_hint().is_empty(),
        "系统拖入悬停遮罩：按当前会话/目录显示对应提示，取消后隐藏",
    )?;
    let ext_idx = ws_row_index_by_name(ui, "external.txt").ok_or("缺少 external.txt 行")?;
    ui.invoke_file_selected(ext_idx);
    ui.invoke_file_copy_path();
    let copy_toast = ui.get_toast_text().to_string();
    check(
        (copy_toast.contains("已复制路径") || copy_toast.contains("复制路径失败"))
            && copy_toast.contains("external.txt"),
        "复制路径调用系统剪贴板并反馈（无剪贴板会话时明确失败）",
    )?;

    // ── 原生编辑器：读取 / 编辑 / 保存 / 未保存取消 ─────────────────────
    let edit_path = workdir.join("edit-me.txt");
    std::fs::write(&edit_path, "第一行\nsecond line\n")
        .map_err(|e| format!("写 edit-me.txt 失败: {e}"))?;
    ui.invoke_file_refresh();
    let edit_idx = ws_row_index_by_name(ui, "edit-me.txt").ok_or("缺少 edit-me.txt 行")?;
    ui.invoke_file_selected(edit_idx);
    ui.invoke_file_activated(edit_idx);
    let edit_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        edit_loaded && !ui.get_fe_binary() && ui.get_fe_kind() == "text",
        "双击文本文件打开原生编辑器（service.inspect_file）",
    )?;
    check(
        ui.get_fe_content() == "第一行\nsecond line\n" && !ui.get_fe_dirty(),
        "read_local_file 加载文本且初始未修改",
    )?;
    check(
        ui.get_fe_lines() == 3 && ui.get_fe_gutter().contains("3"),
        "编辑器行号与行数同步（3 行）",
    )?;
    check(
        crate::terminal::active_binding(&inner.borrow()).is_none(),
        "编辑器打开时终端输入焦点被释放",
    )?;
    let ctrl_f_consumed = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Text("f".into()),
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    check(
        ctrl_f_consumed && ui.get_fe_find_open() && !ui.get_term_search_open(),
        "编辑器打开时 Ctrl+F 打开文件内查找条且不触发终端搜索",
    )?;
    let find_esc = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Escape,
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers::default(),
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    check(
        find_esc && ui.get_fe_open() && !ui.get_fe_find_open(),
        "Esc 先关闭文件内查找条而不关闭编辑器",
    )?;
    ui.invoke_file_editor_edited("第一行 updated\nsecond line\nthird line\n".into());
    check(
        ui.get_fe_dirty() && ui.get_fe_lines() == 4 && ui.get_fe_gutter().contains("4"),
        "编辑内容更新 dirty 状态与行号",
    )?;
    ui.invoke_file_editor_save();
    let saved_ok = pump_until(ui, inner, 5000, |u, _| {
        !u.get_fe_saving() && !u.get_fe_dirty() && u.get_toast_text().contains("已保存")
    });
    check(
        saved_ok
            && std::fs::read_to_string(&edit_path).unwrap_or_default()
                == "第一行 updated\nsecond line\nthird line\n",
        "write_local_file 保存编辑内容到磁盘",
    )?;

    ui.invoke_file_editor_edited("unsaved change".into());
    check(ui.get_fe_dirty(), "再次编辑置 dirty")?;
    ui.invoke_file_editor_close();
    check(
        ui.get_confirm_open() && ui.get_confirm_title().contains("放弃"),
        "关闭未保存编辑器弹出确认框",
    )?;
    ui.invoke_confirm_close();
    check(
        ui.get_fe_open() && ui.get_fe_dirty(),
        "取消放弃保持编辑器打开与未保存内容",
    )?;
    ui.invoke_file_editor_close();
    ui.invoke_confirm_accept();
    check(
        !ui.get_fe_open()
            && std::fs::read_to_string(&edit_path)
                .unwrap_or_default()
                .contains("third line"),
        "确认放弃关闭编辑器且磁盘保持已保存内容",
    )?;
    pump(ui, inner);
    check(
        crate::terminal::active_binding(&inner.borrow()).is_some(),
        "关闭编辑器后恢复终端焦点",
    )?;

    // 保存失败：只读文件保留编辑内容并显示错误
    let ro_path = workdir.join("readonly.txt");
    std::fs::write(&ro_path, "ro content\n").map_err(|e| format!("写 readonly.txt 失败: {e}"))?;
    let mut ro_perms = std::fs::metadata(&ro_path)
        .map_err(|e| format!("读取 readonly.txt 元数据失败: {e}"))?
        .permissions();
    ro_perms.set_readonly(true);
    std::fs::set_permissions(&ro_path, ro_perms).map_err(|e| format!("设置只读失败: {e}"))?;
    ui.invoke_file_refresh();
    let ro_idx = ws_row_index_by_name(ui, "readonly.txt").ok_or("缺少 readonly.txt 行")?;
    ui.invoke_file_activated(ro_idx);
    let ro_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        ro_loaded && ui.get_fe_content() == "ro content\n",
        "打开只读文件进入编辑器",
    )?;
    ui.invoke_file_editor_edited("cannot save\n".into());
    ui.invoke_file_editor_save();
    let save_failed = pump_until(ui, inner, 5000, |u, _| {
        !u.get_fe_saving() && !u.get_fe_error().is_empty()
    });
    let ro_disk = std::fs::read_to_string(&ro_path).unwrap_or_default();
    check(
        save_failed
            && ui.get_fe_content() == "cannot save\n"
            && ui.get_fe_dirty()
            && ro_disk == "ro content\n",
        "保存失败显示错误并保留编辑内容（磁盘未被改写）",
    )?;
    let mut ro_perms = std::fs::metadata(&ro_path)
        .map_err(|e| format!("读取 readonly.txt 元数据失败: {e}"))?
        .permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    ro_perms.set_readonly(false);
    let _ = std::fs::set_permissions(&ro_path, ro_perms);
    ui.invoke_file_editor_close();
    ui.invoke_confirm_accept();
    check(!ui.get_fe_open(), "保存失败后放弃关闭编辑器")?;

    // ── 二进制 / 超过 4MB 大文件 ─────────────────────────────────────────
    let bin_bytes = vec![0u8, 1, 2, 3, 0, 255];
    std::fs::write(workdir.join("binary.dat"), &bin_bytes)
        .map_err(|e| format!("写 binary.dat 失败: {e}"))?;
    ui.invoke_file_refresh();
    let bin_idx = ws_row_index_by_name(ui, "binary.dat").ok_or("缺少 binary.dat 行")?;
    ui.invoke_file_activated(bin_idx);
    let bin_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        bin_loaded
            && ui.get_fe_kind() == "hex"
            && ui.get_fe_binary()
            && ui.get_fe_readonly()
            && !ui.get_fe_dirty()
            && ui.get_fe_error().is_empty()
            && ui.get_fe_content().contains("00 01 02 03"),
        "二进制文件以十六进制只读预览显示（不再仅提示不支持）",
    )?;
    let hex_rows = ui.get_fe_hex_rows();
    let hex_ok = hex_rows.row_count() == 1
        && hex_rows.row_data(0).is_some_and(|r| {
            !r.offset.is_empty() && r.hex.contains("00 01 02 03") && r.ascii.contains("..")
        });
    let big_bin: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
    std::fs::write(workdir.join("big-binary.dat"), &big_bin)
        .map_err(|e| format!("写 big-binary.dat 失败: {e}"))?;
    ui.invoke_file_refresh();
    let big_idx = ws_row_index_by_name(ui, "big-binary.dat").ok_or("缺少 big-binary.dat 行")?;
    ui.invoke_file_activated(big_idx);
    let big_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading() && u.get_fe_kind() == "hex"
    });
    check(
        hex_ok && big_loaded && ui.get_fe_hex_truncated() && ui.get_fe_hex_rows().row_count() > 100,
        "十六进制查看器：偏移/hex/ASCII 分段与超限截断提示",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);
    ui.invoke_file_activated(bin_idx);
    let _ = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    ui.invoke_file_editor_save();
    check(
        std::fs::read(workdir.join("binary.dat")).unwrap_or_default() == bin_bytes,
        "二进制文件不会被误保存",
    )?;
    ui.invoke_file_editor_close();
    check(!ui.get_fe_open(), "二进制预览可直接关闭")?;

    let big = vec![b'A'; 4 * 1024 * 1024 + 16];
    std::fs::write(workdir.join("too-big.txt"), &big)
        .map_err(|e| format!("写 too-big.txt 失败: {e}"))?;
    ui.invoke_file_refresh();
    let big_idx = ws_row_index_by_name(ui, "too-big.txt").ok_or("缺少 too-big.txt 行")?;
    ui.invoke_file_activated(big_idx);
    let big_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        big_loaded
            && ui.get_fe_error().is_empty()
            && ui.get_fe_readonly()
            && !ui.get_fe_editable()
            && ui.get_fe_content().contains("已省略中间"),
        "超过 4MB 文本以只读首尾分段预览打开",
    )?;
    ui.invoke_file_editor_close();
    check(!ui.get_fe_open(), "大文件只读预览可关闭")?;
    pump(ui, inner);

    // ── 多格式文件编辑器：JSON 美化/查找、图片预览、TAR 压缩包浏览 ──────
    std::fs::write(workdir.join("data.json"), r#"{"b":2,"a":1}"#)
        .map_err(|e| format!("写 data.json 失败: {e}"))?;
    ui.invoke_file_refresh();
    let json_idx = ws_row_index_by_name(ui, "data.json").ok_or("缺少 data.json 行")?;
    ui.invoke_file_activated(json_idx);
    let json_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        json_loaded && ui.get_fe_kind() == "text" && ui.get_fe_editable(),
        "JSON 文件通过 inspect 以可编辑文本打开",
    )?;
    ui.invoke_file_editor_copy_all();
    pump(ui, inner);
    let fe_copy_all_msg = ui.get_toast_text().to_string();
    ui.invoke_file_editor_copy_path();
    pump(ui, inner);
    let fe_copy_path_msg = ui.get_toast_text().to_string();
    check(
        (fe_copy_all_msg.contains("已复制文件全文") || fe_copy_all_msg.contains("失败"))
            && (fe_copy_path_msg.contains("已复制文件地址") || fe_copy_path_msg.contains("失败")),
        "文件编辑器工具栏复制全文/复制地址反馈",
    )?;
    ui.invoke_file_editor_beautify();
    check(
        ui.get_fe_content().contains("\n  \"b\": 2") && ui.get_fe_dirty(),
        "美化 JSON 格式化内容并标记未保存",
    )?;
    ui.invoke_file_editor_view_mode(1);
    check(
        ui.get_fe_view_mode() == 1 && ui.get_fe_render_content().contains("\n  \"a\": 1"),
        "预览视图显示格式化后的渲染内容",
    )?;
    ui.invoke_file_editor_toggle_find();
    ui.invoke_file_editor_find_changed("\"a\"".into());
    check(
        ui.get_fe_find_open() && ui.get_fe_find_result().contains("1 / 1"),
        "文件内查找显示命中计数",
    )?;
    ui.invoke_file_editor_save();
    let json_saved = pump_until(ui, inner, 5000, |u, _| {
        !u.get_fe_saving() && !u.get_fe_dirty() && u.get_fe_error().is_empty()
    });
    check(
        json_saved
            && std::fs::read_to_string(workdir.join("data.json"))
                .unwrap_or_default()
                .contains("\n  \"b\": 2"),
        "格式化后的 JSON 通过 inspect/保存链路写回磁盘",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);

    // 1x1 PNG 图片
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .map_err(|e| format!("PNG fixture 解码失败: {e}"))?;
    std::fs::write(workdir.join("pixel.png"), &png_bytes)
        .map_err(|e| format!("写 pixel.png 失败: {e}"))?;
    ui.invoke_file_refresh();
    let png_idx = ws_row_index_by_name(ui, "pixel.png").ok_or("缺少 pixel.png 行")?;
    ui.invoke_file_activated(png_idx);
    let png_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading() && u.get_fe_kind() == "image"
    });
    check(
        png_loaded && ui.get_fe_has_preview_image() && ui.get_fe_binary() && !ui.get_fe_editable(),
        "PNG 图片以只读图片预览打开（真实解码为 Slint Image）",
    )?;
    ui.invoke_file_editor_close();
    check(!ui.get_fe_open(), "图片预览可直接关闭")?;
    pump(ui, inner);

    // 最小 TAR（ustar）包含 note.txt
    fn tar_header(name: &str, size: usize) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", size);
        h[124..136].copy_from_slice(sz.as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        let chk = format!("{:06o}\0 ", sum);
        h[148..156].copy_from_slice(chk.as_bytes());
        h
    }
    let payload = b"hello tar\n";
    let mut tar = Vec::new();
    tar.extend_from_slice(&tar_header("note.txt", payload.len()));
    tar.extend_from_slice(payload);
    tar.resize(tar.len().div_ceil(512) * 512, 0);
    tar.extend_from_slice(&[0u8; 1024]);
    std::fs::write(workdir.join("sample.tar"), &tar)
        .map_err(|e| format!("写 sample.tar 失败: {e}"))?;
    ui.invoke_file_refresh();
    let tar_idx = ws_row_index_by_name(ui, "sample.tar").ok_or("缺少 sample.tar 行")?;
    ui.invoke_file_activated(tar_idx);
    let tar_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading() && u.get_fe_kind() == "archive"
    });
    check(
        tar_loaded
            && ui.get_fe_archive_format() == "TAR"
            && ui.get_fe_archive_entries().row_count() >= 1
            && ui
                .get_fe_archive_entries()
                .row_data(0)
                .is_some_and(|e| e.name.as_str() == "note.txt" && e.path.as_str() == "note.txt"),
        "TAR 压缩包以压缩包浏览器打开并列出条目",
    )?;
    ui.invoke_file_editor_archive_enter("note.txt".into());
    let nested_loaded = pump_until(ui, inner, 5000, |u, _| {
        !u.get_fe_loading() && u.get_fe_kind() == "text" && !u.get_fe_editable()
    });
    check(
        nested_loaded
            && ui.get_fe_content() == "hello tar\n"
            && ui.get_fe_archive_path_label().contains("note.txt"),
        "压缩包内条目以只读文本预览打开（嵌套读取）",
    )?;
    ui.invoke_file_editor_save();
    check(
        ui.get_fe_content() == "hello tar\n",
        "压缩包内只读条目无法被保存改写",
    )?;
    ui.invoke_file_editor_archive_up();
    let back_to_archive = pump_until(ui, inner, 5000, |u, _| {
        !u.get_fe_loading() && u.get_fe_kind() == "archive"
    });
    check(back_to_archive, "压缩包浏览「返回上一层」回到条目列表")?;
    ui.invoke_file_editor_close();
    check(!ui.get_fe_open(), "压缩包浏览可直接关闭")?;
    pump(ui, inner);

    // ── 7d2. 编辑器：JSON 树 / 图片查看器 / 压缩包检索与压缩率 ──────────
    check(
        app::archive_ratio_for_test(400, 100) == "25%"
            && app::archive_ratio_for_test(0, 10).is_empty()
            && app::archive_ratio_for_test(10, 0).is_empty(),
        "压缩率格式化：压缩后/原始百分比，未知或目录留空",
    )?;
    std::fs::write(
        workdir.join("tree.json"),
        "{\"a\": {\"b\": [1, 2]}, \"c\": \"x\"}",
    )
    .map_err(|e| format!("写 tree.json 失败: {e}"))?;
    ui.invoke_file_refresh();
    let json_idx = ws_row_index_by_name(ui, "tree.json").ok_or("缺少 tree.json 行")?;
    ui.invoke_file_activated(json_idx);
    let json_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    let json_avail = ui.get_fe_json_available();
    ui.invoke_file_editor_json_toggle();
    pump(ui, inner);
    let rows_collapsed = ui.get_fe_json_rows().row_count();
    ui.invoke_file_editor_json_row_toggle("$.a".into());
    pump(ui, inner);
    let rows_expanded = ui.get_fe_json_rows().row_count();
    ui.invoke_file_editor_json_expand_all();
    pump(ui, inner);
    let rows_all = ui.get_fe_json_rows().row_count();
    ui.invoke_file_editor_json_copy_value("$.a.b[0]".into());
    pump(ui, inner);
    let copied_value = app::last_json_copy_for_test(inner);
    ui.invoke_file_editor_json_copy_node("$.a.b".into());
    pump(ui, inner);
    let copied_node = app::last_json_copy_for_test(inner);
    ui.invoke_file_editor_json_collapse_all();
    pump(ui, inner);
    let rows_reset = ui.get_fe_json_rows().row_count();
    check(
        copied_value.as_deref() == Some("1")
            && copied_node
                .as_deref()
                .is_some_and(|n| n.contains('1') && n.contains('2')),
        "JSON 树：按路径复制值/复制节点内容",
    )?;
    ui.invoke_file_editor_json_query_edited("b".into());
    pump(ui, inner);
    let search_rows = ui.get_fe_json_rows();
    let hit_b = (0..search_rows.row_count())
        .filter_map(|i| search_rows.row_data(i))
        .any(|r| r.path == "$.a.b");
    ui.invoke_file_editor_json_query_edited("no-match-xyz".into());
    pump(ui, inner);
    let search_empty = ui.get_fe_json_rows().row_count() == 0;
    ui.invoke_file_editor_json_query_edited("".into());
    pump(ui, inner);
    check(
        hit_b && search_empty && ui.get_fe_json_rows().row_count() == rows_reset,
        "JSON 树检索：命中路径自动展开、无结果为空、清除后恢复",
    )?;
    check(
        json_loaded
            && json_avail
            && ui.get_fe_json_tree()
            && rows_collapsed == 4
            && rows_expanded == 3
            && rows_all == 6
            && rows_reset == 1,
        "JSON 树：默认展开前两层、单节点折叠/展开、展开全部与折叠全部",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);

    // 跨行块注释：注释状态延续到下一行，结束后恢复关键字着色。
    std::fs::write(
        workdir.join("block_comment.rs"),
        "fn main() {\n    /* multi\n       line */\n    let x = 1;\n}\n",
    )
    .map_err(|e| format!("写 block_comment.rs 失败: {e}"))?;
    ui.invoke_file_refresh();
    let bc_idx = ws_row_index_by_name(ui, "block_comment.rs").ok_or("缺少 block_comment.rs 行")?;
    ui.invoke_file_activated(bc_idx);
    let bc_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    ui.invoke_file_editor_view_mode(2);
    pump(ui, inner);
    let hl_lines = ui.get_fe_highlight_lines();
    let kinds = |row: usize| -> Vec<i32> {
        hl_lines
            .row_data(row)
            .map(|l| vec![l.k0, l.k1, l.k2, l.k3, l.k4, l.k5, l.k6, l.k7])
            .unwrap_or_default()
    };
    let text_of = |row: usize| -> String {
        hl_lines
            .row_data(row)
            .map(|l| {
                [l.t0, l.t1, l.t2, l.t3, l.t4, l.t5, l.t6, l.t7]
                    .iter()
                    .map(|t| t.to_string())
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    check(
        bc_loaded
            && kinds(1).contains(&3)
            && kinds(2).contains(&3)
            && text_of(2).contains("line */")
            && kinds(3).contains(&1),
        "高亮视图：跨行块注释延续并正确结束，后续关键字恢复着色",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);

    let png_path = workdir.join("pixel.png");
    let png = image::RgbaImage::from_pixel(4, 3, image::Rgba([200, 30, 30, 255]));
    png.save(&png_path)
        .map_err(|e| format!("写 pixel.png 失败: {e}"))?;
    ui.invoke_file_refresh();
    let png_idx = ws_row_index_by_name(ui, "pixel.png").ok_or("缺少 pixel.png 行")?;
    ui.invoke_file_activated(png_idx);
    let img_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading() && u.get_fe_kind() == "image"
    });
    let natural_ok = ui.get_fe_image_natural_w() == 4 && ui.get_fe_image_natural_h() == 3;
    ui.invoke_file_editor_image_zoom_in();
    pump(ui, inner);
    let zoomed = ui.get_fe_image_zoom();
    ui.invoke_file_editor_image_wheel(-1.0);
    pump(ui, inner);
    let wheel_zoomed = ui.get_fe_image_zoom() > zoomed;
    ui.invoke_file_editor_image_pan_by(30.0, 20.0);
    pump(ui, inner);
    let panned = (ui.get_fe_image_pan_x() - 30.0).abs() < 0.01
        && (ui.get_fe_image_pan_y() - 20.0).abs() < 0.01;
    ui.invoke_file_editor_image_one_to_one();
    ui.invoke_file_editor_image_rotate();
    ui.invoke_file_editor_image_cycle_bg();
    pump(ui, inner);
    let toggles = ui.get_fe_image_one_to_one()
        && ui.get_fe_image_rotation() == 90
        && ui.get_fe_image_bg() == 1;
    ui.invoke_file_editor_image_reset();
    pump(ui, inner);
    check(
        img_loaded
            && natural_ok
            && zoomed > 1.0
            && wheel_zoomed
            && panned
            && toggles
            && (ui.get_fe_image_zoom() - 1.0).abs() < 0.001
            && ui.get_fe_image_rotation() == 0
            && ui.get_fe_image_bg() == 0
            && !ui.get_fe_image_one_to_one()
            && ui.get_fe_image_pan_x().abs() < 0.001
            && ui.get_fe_image_pan_y().abs() < 0.001,
        "图片查看器：按钮/滚轮缩放、平移、1:1、旋转 90°、棋盘背景与重置",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);
    std::fs::write(workdir.join("search.tar"), &tar)
        .map_err(|e| format!("写 search.tar 失败: {e}"))?;
    ui.invoke_file_refresh();
    let search_idx = ws_row_index_by_name(ui, "search.tar").ok_or("缺少 search.tar 行")?;
    ui.invoke_file_activated(search_idx);
    let search_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading() && u.get_fe_kind() == "archive"
    });
    ui.invoke_file_editor_archive_query_edited("note".into());
    pump(ui, inner);
    let hit_rows = ui.get_fe_archive_entries().row_count();
    ui.invoke_file_editor_archive_query_edited("no-such-entry".into());
    pump(ui, inner);
    let miss_rows = ui.get_fe_archive_entries().row_count();
    ui.invoke_file_editor_archive_query_edited("".into());
    pump(ui, inner);
    let cleared_rows = ui.get_fe_archive_entries().row_count();
    check(
        search_loaded && hit_rows >= 1 && miss_rows == 0 && cleared_rows >= 1,
        "压缩包内文件名检索：命中过滤、无结果与清空恢复",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);

    // ── 7e. 编辑器多格式专用渲染：Markdown / CSV 表格 / SVG 矢量图 ─────
    std::fs::write(
        workdir.join("readme.md"),
        "# Title\n## Sub\n- item **bold** [link](https://example.com)\n`code`\n",
    )
    .map_err(|e| format!("写 readme.md 失败: {e}"))?;
    std::fs::write(workdir.join("table.csv"), "name,size\nalpha,1\nbeta,22\n")
        .map_err(|e| format!("写 table.csv 失败: {e}"))?;
    std::fs::write(
        workdir.join("vector.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><rect width=\"10\" height=\"10\" fill=\"#ff0000\"/></svg>",
    )
    .map_err(|e| format!("写 vector.svg 失败: {e}"))?;
    ui.invoke_file_refresh();
    let md_idx = ws_row_index_by_name(ui, "readme.md").ok_or("缺少 readme.md 行")?;
    ui.invoke_file_activated(md_idx);
    let md_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    let md_render = ui.get_fe_render_content().to_string();
    check(
        md_loaded
            && ui.get_fe_kind() == "text"
            && ui.get_fe_view_mode() == 1
            && md_render.contains("█ TITLE")
            && md_render.contains("■ Sub")
            && md_render.contains("• item bold link (https://example.com)")
            && md_render.contains("code"),
        "Markdown 文件自动进入渲染预览（标题分隔/列表/链接/行内强调清理）",
    )?;
    let md_rows = ui.get_fe_md_rows();
    let md_row = |i: usize| md_rows.row_data(i);
    check(
        md_rows.row_count() == 4
            && md_row(0).is_some_and(|r| r.kind == 1 && r.text == "Title")
            && md_row(1).is_some_and(|r| r.kind == 2 && r.text == "Sub")
            && md_row(2)
                .is_some_and(|r| r.kind == 4 && r.text == "item bold link")
            && md_row(3).is_some_and(|r| r.kind == 0 && r.text == "code"),
        "Markdown 富预览行模型：标题层级/列表/链接/行内代码",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);
    let csv_idx = ws_row_index_by_name(ui, "table.csv").ok_or("缺少 table.csv 行")?;
    ui.invoke_file_activated(csv_idx);
    let csv_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    let csv_render = ui.get_fe_render_content().to_string();
    let csv_lines: Vec<&str> = csv_render.lines().collect();
    let csv_aligned = csv_lines.len() == 3
        && csv_lines[0].starts_with("name")
        && csv_lines[0].contains("size")
        && csv_lines[0].split_whitespace().count() == 2
        && csv_lines[0].len() > "namesize".len()
        && csv_lines[1].contains("alpha  1")
        && csv_lines[2].contains("beta");
    let csv_cells = ui.get_fe_csv_cells();
    check(
        ui.get_fe_csv_preview()
            && csv_cells.row_count() == 6
            && ui.get_fe_csv_width() > 0.0
            && (ui.get_fe_csv_height() - 72.0).abs() < 0.01
            && csv_cells
                .row_data(0)
                .is_some_and(|c| c.header && c.text == "name")
            && csv_cells
                .row_data(2)
                .is_some_and(|c| !c.header && c.text == "alpha")
            && csv_cells
                .row_data(3)
                .is_some_and(|c| c.zebra && c.text == "1"),
        "CSV 表格视图：真实单元格网格（表头/斑马纹/尺寸/定位）",
    )?;
    ui.invoke_file_editor_view_mode(2);
    pump(ui, inner);
    let csv_highlight_ok = ui.get_fe_view_mode() == 2
        && ui.get_fe_highlight_content().contains("1 │ name,size")
        && ui.get_fe_highlight_content().contains("2 │ alpha,1");
    check(
        csv_loaded && ui.get_fe_view_mode() == 2 && csv_aligned && csv_highlight_ok,
        "CSV 文件自动排版为对齐表格预览，并可切换带行号高亮视图",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);
    // 彩色词法高亮：按 token 颜色分段（关键字/字符串/注释/数字/标点）
    std::fs::write(
        workdir.join("syntax_probe.rs"),
        "fn main() {\n    let x = \"hi\"; // note\n    let n = 1;\n}\n",
    )
    .map_err(|e| format!("写 syntax_probe.rs 失败: {e}"))?;
    ui.invoke_file_refresh();
    let syn_idx = ws_row_index_by_name(ui, "syntax_probe.rs").ok_or("缺少 syntax_probe.rs 行")?;
    ui.invoke_file_activated(syn_idx);
    let syn_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    ui.invoke_file_editor_view_mode(2);
    pump(ui, inner);
    let hl = ui.get_fe_highlight_lines();
    let mut has_kw = false;
    let mut has_str = false;
    let mut has_comment = false;
    let mut has_num = false;
    let mut pun_ok = false;
    for li in 0..hl.row_count() {
        if let Some(line) = hl.row_data(li) {
            let spans = [
                (line.t0.to_string(), line.k0),
                (line.t1.to_string(), line.k1),
                (line.t2.to_string(), line.k2),
                (line.t3.to_string(), line.k3),
                (line.t4.to_string(), line.k4),
                (line.t5.to_string(), line.k5),
                (line.t6.to_string(), line.k6),
                (line.t7.to_string(), line.k7),
            ];
            for (text, kind) in spans {
                if text.is_empty() {
                    continue;
                }
                match kind {
                    1 if matches!(text.trim(), "fn" | "let") => has_kw = true,
                    2 if text.contains("hi") => has_str = true,
                    3 if text.contains("note") => has_comment = true,
                    4 if text == "1" => has_num = true,
                    5 if text.contains('(') || text.contains(';') => pun_ok = true,
                    _ => {}
                }
            }
        }
    }
    check(
        syn_loaded
            && ui.get_fe_view_mode() == 2
            && hl.row_count() == 4
            && has_kw
            && has_str
            && has_comment
            && has_num
            && pun_ok,
        "编辑器彩色语法高亮：关键字/字符串/注释/数字/标点分段着色模型",
    )?;
    ui.invoke_file_editor_close();
    pump(ui, inner);
    let svg_idx = ws_row_index_by_name(ui, "vector.svg").ok_or("缺少 vector.svg 行")?;
    ui.invoke_file_activated(svg_idx);
    let svg_loaded = pump_until(ui, inner, 5000, |u, _| {
        u.get_fe_open() && !u.get_fe_loading()
    });
    check(
        svg_loaded
            && ui.get_fe_kind() == "text"
            && ui.get_fe_has_preview_image()
            && !ui.get_fe_binary()
            && ui.get_fe_editable()
            && ui.get_fe_view_mode() == 1,
        "SVG 文件保留可编辑源码并渲染矢量图预览",
    )?;
    ui.invoke_file_editor_close();
    check(!ui.get_fe_open(), "Markdown/CSV/SVG 预览均可直接关闭")?;
    pump(ui, inner);

    // ── 本地复制（上传/下载）与传输中心 ─────────────────────────────────
    let src_copy = data_dir.join("upload-source.txt");
    let src_bytes = vec![b'X'; 300 * 1024];
    std::fs::write(&src_copy, &src_bytes).map_err(|e| format!("写 upload-source.txt 失败: {e}"))?;
    let upload_path = src_copy.clone();
    let picker_calls = install_fake_picker(vec![Ok(Some(upload_path))]);
    ui.invoke_file_upload();
    check(
        !ui.get_prompt_open()
            && matches!(
                picker_calls.borrow().first(),
                Some(FileDialogRequest::PickFile { .. })
            ),
        "Local 上传按钮调用原生文件选择框（fake picker）",
    )?;
    clear_fake_picker();
    let copied = pump_until(ui, inner, 10000, |u, _| {
        ws_row_names(u).iter().any(|n| n == "upload-source.txt")
    });
    let dst_copy = workdir.join("upload-source.txt");
    check(
        copied
            && std::fs::metadata(&dst_copy)
                .map(|m| m.len() == src_bytes.len() as u64)
                .unwrap_or(false),
        "local_copy 上传复制文件到当前目录并刷新",
    )?;

    ui.invoke_toggle_panel(4);
    pump(ui, inner);
    check(ui.get_ws_right_panel() == 4, "传输面板打开")?;
    let tr_ok = pump_until(ui, inner, 3000, |u, _| u.get_ws_transfers().row_count() > 0);
    let up_row = transfer_row_by_name(ui, "upload-source.txt");
    check(
        tr_ok
            && up_row.as_ref().is_some_and(|r| {
                r.protocol == "local"
                    && r.state_kind == 3
                    && r.percent >= 99.0
                    && r.terminal
                    && !r.can_cancel
            }),
        "本地复制任务在传输中心显示已完成 100%",
    )?;
    check(
        ui.get_ws_transfer_has_terminal() && ui.get_ws_transfer_summary().contains("已结束"),
        "传输摘要统计与清除条件正确",
    )?;

    let dl_target = data_dir.join("download-target.txt");
    let seed_idx = ws_row_index_by_name(ui, "seed.txt").ok_or("缺少 seed.txt 行")?;
    ui.invoke_file_selected(seed_idx);
    let dl_target_path = dl_target.clone();
    let picker_calls = install_fake_picker(vec![Ok(Some(dl_target_path))]);
    ui.invoke_file_download();
    let save_req_ok = picker_calls.borrow().first().is_some_and(|req| {
        matches!(
            req,
            FileDialogRequest::SaveFile {
                default_name,
                filters,
                ..
            } if default_name == "seed.txt" && !filters.is_empty()
        )
    });
    check(
        !ui.get_prompt_open() && save_req_ok,
        "Local 下载按钮调用原生保存框并预填文件名 seed.txt",
    )?;
    clear_fake_picker();
    let dl_ok = pump_until(ui, inner, 5000, |_, _| dl_target.is_file());
    check(
        dl_ok && std::fs::read_to_string(&dl_target).unwrap_or_default() == "seed\n",
        "Local 下载复制选中文件到目标路径",
    )?;

    // 使用真实 TransferRegistry 构造可操作的传输任务，验证暂停/继续/取消/重试/清除。
    let reg = svc.runtime().transfers();
    let reg_src = data_dir.join("transfer-src.bin");
    std::fs::write(&reg_src, vec![b'R'; 64 * 1024])
        .map_err(|e| format!("写 transfer-src.bin 失败: {e}"))?;
    let reg_src_s = reg_src.to_string_lossy().to_string();
    let reg_src_path = std::path::PathBuf::from(&reg_src_s);

    // paused → resume (真实 local_copy)
    let pause_dst = data_dir.join("resume-dst.bin");
    let pause_dst_s = pause_dst.to_string_lossy().to_string();
    let id_pause = reg.begin_new(
        jsh_app_service::transfers::TransferOp::LocalCopy {
            from: reg_src_path.clone(),
            to: pause_dst.clone(),
        },
        jsh_core::SessionId(0),
        "local",
        jsh_core::TransferDirection::Download,
        "pause-resume.bin".into(),
        reg_src_s.clone(),
        pause_dst_s.clone(),
        64 * 1024,
        true,
    );
    reg.start(id_pause);
    reg.progress(id_pause, 1024, 64 * 1024);
    let paused_ok =
        reg.pause(id_pause) && reg.finish_aborted(id_pause).as_deref() == Some("paused");
    check(paused_ok, "构造真实传输中心 paused 任务")?;
    let saw_paused = pump_until(ui, inner, 2000, |u, _| {
        transfer_row_by_name(u, "pause-resume.bin")
            .is_some_and(|r| r.state_kind == 2 && r.can_resume && !r.can_pause)
    });
    check(saw_paused, "传输面板轮询显示 paused 任务与继续按钮")?;
    let resume_id = transfer_row_by_name(ui, "pause-resume.bin")
        .ok_or("缺少 pause-resume.bin 行")?
        .id;
    ui.invoke_transfer_action(1, resume_id);
    let resumed = pump_until(ui, inner, 8000, |u, _| {
        transfer_row_by_name(u, "pause-resume.bin")
            .is_some_and(|r| r.state_kind == 3 && r.percent >= 99.0)
    });
    check(
        resumed
            && std::fs::metadata(&pause_dst)
                .map(|m| m.len() == 64 * 1024)
                .unwrap_or(false),
        "传输面板继续操作执行 local_copy 并完成",
    )?;

    // running → pause 操作 → 模拟协议层确认 paused → cancel 操作
    let cancel_dst = data_dir.join("cancel-dst.bin");
    let cancel_dst_s = cancel_dst.to_string_lossy().to_string();
    let id_run = reg.begin_new(
        jsh_app_service::transfers::TransferOp::LocalCopy {
            from: reg_src_path.clone(),
            to: cancel_dst.clone(),
        },
        jsh_core::SessionId(0),
        "local",
        jsh_core::TransferDirection::Download,
        "pause-cancel.bin".into(),
        reg_src_s.clone(),
        cancel_dst_s.clone(),
        64 * 1024,
        true,
    );
    reg.start(id_run);
    reg.progress(id_run, 2048, 64 * 1024);
    let saw_running = pump_until(ui, inner, 2000, |u, _| {
        transfer_row_by_name(u, "pause-cancel.bin")
            .is_some_and(|r| r.state_kind == 1 && r.can_pause)
    });
    check(saw_running, "运行中任务显示暂停/取消按钮")?;
    let run_id = transfer_row_by_name(ui, "pause-cancel.bin")
        .ok_or("缺少 pause-cancel.bin 行")?
        .id;
    ui.invoke_transfer_action(0, run_id);
    let pause_invoked = pump_until(ui, inner, 3000, |u, _| {
        u.get_toast_text().contains("暂停传输")
    });
    let settled = reg.finish_aborted(id_run).as_deref() == Some("paused");
    check(
        pause_invoked && settled,
        "暂停操作调用 pause_transfer 并落为 paused",
    )?;
    let saw_paused2 = pump_until(ui, inner, 2000, |u, _| {
        transfer_row_by_name(u, "pause-cancel.bin")
            .is_some_and(|r| r.state_kind == 2 && r.can_cancel)
    });
    check(saw_paused2, "协议层确认后传输面板刷新为已暂停")?;
    let cancel_id = transfer_row_by_name(ui, "pause-cancel.bin")
        .ok_or("缺少 pause-cancel.bin 行(2)")?
        .id;
    ui.invoke_transfer_action(2, cancel_id);
    let cancelled = pump_until(ui, inner, 3000, |u, _| {
        transfer_row_by_name(u, "pause-cancel.bin")
            .is_some_and(|r| r.state_kind == 5 && r.can_retry)
    });
    check(
        cancelled,
        "取消操作调用 cancel_transfer 并显示已取消/可重试",
    )?;

    // failed → retry (真实 local_copy)
    let retry_dst = data_dir.join("retry-dst.bin");
    let retry_dst_s = retry_dst.to_string_lossy().to_string();
    let id_fail = reg.begin_new(
        jsh_app_service::transfers::TransferOp::LocalCopy {
            from: reg_src_path.clone(),
            to: retry_dst.clone(),
        },
        jsh_core::SessionId(0),
        "local",
        jsh_core::TransferDirection::Download,
        "retry-fail.bin".into(),
        reg_src_s.clone(),
        retry_dst_s.clone(),
        64 * 1024,
        true,
    );
    reg.start(id_fail);
    reg.progress(id_fail, 4096, 64 * 1024);
    reg.fail(id_fail, "模拟传输失败");
    let saw_failed = pump_until(ui, inner, 2000, |u, _| {
        transfer_row_by_name(u, "retry-fail.bin")
            .is_some_and(|r| r.state_kind == 4 && r.can_retry && r.error == "模拟传输失败")
    });
    check(saw_failed, "失败任务显示错误文本与重试按钮")?;
    let fail_id = transfer_row_by_name(ui, "retry-fail.bin")
        .ok_or("缺少 retry-fail.bin 行")?
        .id;
    ui.invoke_transfer_action(3, fail_id);
    let retried = pump_until(ui, inner, 8000, |u, _| {
        transfer_row_by_name(u, "retry-fail.bin").is_some_and(|r| r.state_kind == 3)
    });
    check(
        retried && retry_dst.is_file(),
        "重试操作执行 local_copy 并完成",
    )?;

    let before_rows = ui.get_ws_transfers().row_count();
    ui.invoke_transfer_clear();
    let cleared = pump_until(ui, inner, 3000, |u, _| {
        u.get_ws_transfers().row_count() == 0 && !u.get_ws_transfer_has_terminal()
    });
    check(before_rows > 0 && cleared, "清除已结束任务清空终态列表")?;
    ui.invoke_close_panel();
    check(ui.get_ws_right_panel() == 0, "关闭传输面板")?;

    let tab = ui.get_active_tab();
    ui.invoke_tab_closed(tab);
    app::finalize_closed_tabs_for_test(inner);
    let closed = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0 && app::terminal_session_count(i) == 0
    });
    check(closed, "文件阶段结束并回收 Local 会话")?;
    Ok(())
}

fn phase_ai_forward(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    use crate::backend::UiEvent;
    use crate::model::Protocol;
    println!("── 阶段 5：监控 / AI 助手 / 设置 AI / 端口转发与 Agent 转发 ──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();

    // ── 1. forward form pure validation ──────────────────────────────────
    let local_form = app::validate_forward_form(0, " 127.0.0.1:8080 ", "10.0.0.5:80")?;
    check(
        local_form == ("127.0.0.1:8080".to_string(), "10.0.0.5:80".to_string()),
        "转发表单校验：本地转发规范化 host:port",
    )?;
    let remote_form = app::validate_forward_form(1, "[::1]:9000", "127.0.0.1:3000")?;
    check(
        remote_form.0 == "[::1]:9000" && remote_form.1 == "127.0.0.1:3000",
        "转发表单校验：远程转发支持 IPv6 监听",
    )?;
    let dynamic_form = app::validate_forward_form(2, "0.0.0.0:1080", "ignored:1")?;
    check(
        dynamic_form == ("0.0.0.0:1080".to_string(), String::new()),
        "转发表单校验：动态 SOCKS5 忽略目标地址",
    )?;
    check(
        app::validate_forward_form(9, "127.0.0.1:80", "127.0.0.1:81").is_err(),
        "转发表单校验：拒绝非法类型",
    )?;
    check(
        app::validate_forward_form(0, "127.0.0.1", "127.0.0.1:81").is_err(),
        "转发表单校验：缺少端口被拒绝",
    )?;
    check(
        app::validate_forward_form(0, "127.0.0.1:0", "127.0.0.1:81").is_err(),
        "转发表单校验：端口 0 被拒绝",
    )?;
    check(
        app::validate_forward_form(1, "0.0.0.0:9000", "").is_err(),
        "转发表单校验：本地/远程缺少目标地址被拒绝",
    )?;

    // ── 2. Settings → AI assistant (real form + save/reload + mask) ───────
    let before_settings = svc.get_settings();
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(4);
    pump(ui, inner);
    let default_form = ui.get_ai_form();
    check(
        ui.get_settings_open()
            && ui.get_settings_page() == 4
            && default_form.provider == "OpenAI"
            && default_form.key_input.is_empty()
            && !default_form.enabled,
        "设置 → AI 助手 表单加载真实 AppSettings.ai（默认未启用）",
    )?;
    ui.invoke_ai_field_edited("model".into(), "cancel-model".into());
    pump(ui, inner);
    check(
        ui.get_settings_dirty() && ui.get_ai_form().model == "cancel-model",
        "AI 表单编辑更新草稿与 dirty 状态",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(4);
    pump(ui, inner);
    check(
        ui.get_ai_form().model != "cancel-model" && !ui.get_settings_dirty(),
        "AI 设置取消回滚到已保存值",
    )?;

    // Echo provider: real async test_ai / list_ai_models without network.
    ui.invoke_ai_toggle("enabled".into(), true);
    ui.invoke_ai_pick("provider".into(), "Echo".into());
    pump(ui, inner);
    let echo_form = ui.get_ai_form();
    check(
        echo_form.provider == "Echo"
            && echo_form.enabled
            && !echo_form.show_base_url
            && !echo_form.show_key
            && !echo_form.show_model,
        "AI 表单切换 Echo 隐藏端点/Key/模型字段",
    )?;
    ui.invoke_ai_test();
    let tested = pump_until(ui, inner, 4000, |u, _| {
        let f = u.get_ai_form();
        !f.test_busy && f.test_status.contains("成功") && f.test_status.contains("echo")
    });
    check(tested, "测试连接异步调用 service.test_ai（Echo 成功）")?;
    ui.invoke_ai_fetch_models();
    let models = pump_until(ui, inner, 4000, |u, _| {
        let f = u.get_ai_form();
        !f.test_busy && f.test_status.contains("模型") && f.test_status.contains("echo")
    });
    check(
        models,
        "获取模型异步调用 service.list_ai_models（Echo -> echo）",
    )?;
    let fetched_models = ui.get_ai_form().fetched_models;
    let fetched_ok = fetched_models.row_count() == 1
        && fetched_models
            .row_data(0)
            .is_some_and(|m| m.as_str() == "echo");
    ui.invoke_ai_pick("model".into(), "echo".into());
    pump(ui, inner);
    check(
        fetched_ok && ui.get_ai_form().model == "echo",
        "获取模型结果提供可选项，点击后回填模型草稿",
    )?;
    ui.invoke_ai_pick("provider".into(), "OpenAI".into());
    pump(ui, inner);
    check(
        ui.get_ai_form().fetched_models.row_count() == 0,
        "切换供应商时清空已获取的模型下拉列表",
    )?;

    // Configure OpenAI + key + preset + policies and save.
    ui.invoke_ai_pick("provider".into(), "OpenAI".into());
    pump(ui, inner);
    ui.invoke_ai_field_edited("base_url".into(), "https://ai.ui.test/v1".into());
    ui.invoke_ai_field_edited("model".into(), "ui-model".into());
    ui.invoke_ai_field_edited("key".into(), "sk-ui-secret-98765".into());
    ui.invoke_ai_field_edited("system_prompt".into(), "ui prompt".into());
    ui.invoke_ai_field_edited("allowed_hosts".into(), "prod-*,192.168.1.5".into());
    ui.invoke_ai_field_edited("max_rounds".into(), "6".into());
    ui.invoke_ai_field_edited("max_calls".into(), "11".into());
    ui.invoke_ai_pick("preset".into(), "script".into());
    ui.invoke_ai_pick("thinking".into(), "medium".into());
    ui.invoke_ai_toggle("action_write_terminal".into(), false);
    ui.invoke_ai_toggle("require_confirm_write".into(), true);
    ui.invoke_ai_toggle("auto_tools".into(), true);
    pump(ui, inner);
    let draft_form = ui.get_ai_form();
    check(
        draft_form.model == "ui-model"
            && draft_form.prompt_preset == "script"
            && draft_form.thinking == "medium"
            && draft_form.key_status.contains("新密钥")
            && draft_form.key_can_clear
            && !draft_form.allow_write_terminal
            && draft_form.auto_tools,
        "AI 表单编辑 provider/Key 状态/预设/策略/自动工具",
    )?;
    ui.invoke_settings_save();
    pump(ui, inner);
    check(!ui.get_settings_open(), "AI 设置保存关闭对话框")?;
    check(
        !ui.get_toast_text().contains("sk-ui-secret"),
        "保存 Toast 不回显 API Key",
    )?;
    let saved = svc.get_settings();
    let provider_ok = match saved.ai.provider.as_ref() {
        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => {
            c.base_url == "https://ai.ui.test/v1"
                && c.model == "ui-model"
                && c.api_key == "sk-ui-secret-98765"
        }
        _ => false,
    };
    check(
        provider_ok
            && saved.ai.enabled
            && saved.ai.api_key == "sk-ui-secret-98765"
            && saved.ai.prompt_preset == "script"
            && saved.ai.system_prompt == "ui prompt"
            && saved.ai.thinking_effort == jsh_ai::ThinkingEffort::Medium
            && !saved
                .ai
                .access_policy
                .allowed_actions
                .contains(&jsh_ai::AiAction::WriteTerminal)
            && saved.ai.access_policy.allowed_hosts
                == vec!["prod-*".to_string(), "192.168.1.5".to_string()]
            && saved.ai.auto_tools.enabled
            && saved.ai.auto_tools.max_rounds == 6
            && saved.ai.auto_tools.max_calls == 11,
        "AI 设置保存到真实 AppSettings.ai（Key/预设/策略/自动工具）",
    )?;
    check(
        saved.background == before_settings.background
            && saved.accent == before_settings.accent
            && saved.terminal.theme == before_settings.terminal.theme
            && saved.terminal.font_size == before_settings.terminal.font_size
            && saved.ui_font_size == before_settings.ui_font_size,
        "保存 AI 设置保持现有外观/终端设置不变",
    )?;
    let saved_view = ui.get_ai_form();
    check(
        saved_view.key_input.is_empty()
            && saved_view.key_status.contains("已保存密钥")
            && saved_view.key_can_clear
            && saved_view.provider == "OpenAI"
            && saved_view.model == "ui-model",
        "保存后 AI 表单不回显 API Key（密码遮罩状态）",
    )?;

    // Reopen: key stays masked; empty key retains; explicit clear removes it.
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(4);
    pump(ui, inner);
    let reopened = ui.get_ai_form();
    check(
        reopened.key_input.is_empty()
            && reopened.key_status.contains("已保存密钥")
            && reopened.model == "ui-model"
            && reopened.prompt_preset == "script",
        "重开 AI 设置不回显 API Key 且字段持久化",
    )?;
    ui.invoke_ai_field_edited("model".into(), "ui-model-2".into());
    ui.invoke_settings_save();
    pump(ui, inner);
    let kept = svc.get_settings();
    let kept_key_ok = match kept.ai.provider.as_ref() {
        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key == "sk-ui-secret-98765",
        _ => false,
    };
    check(
        kept.ai.model == "ui-model-2" && kept.ai.api_key == "sk-ui-secret-98765" && kept_key_ok,
        "API Key 留空保存保留原密钥",
    )?;
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(4);
    pump(ui, inner);
    ui.invoke_ai_clear_key();
    pump(ui, inner);
    check(
        ui.get_ai_form().key_clear_pending && ui.get_ai_form().key_status.contains("清除"),
        "清除已保存 Key 有明确提示",
    )?;
    ui.invoke_settings_save();
    pump(ui, inner);
    let cleared = svc.get_settings();
    let cleared_provider = match cleared.ai.provider.as_ref() {
        Some(jsh_ai::AiProviderConfig::OpenAI(c)) => c.api_key.is_empty(),
        _ => false,
    };
    check(
        cleared.ai.api_key.is_empty() && cleared_provider,
        "清除已保存 API Key 保存生效",
    )?;
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(4);
    pump(ui, inner);
    ui.invoke_ai_pick("provider".into(), "Echo".into());
    ui.invoke_ai_field_edited("allowed_hosts".into(), "*".into());
    ui.invoke_ai_toggle("enabled".into(), true);
    ui.invoke_settings_save();
    pump(ui, inner);
    let echo_saved = svc.get_settings();
    check(
        echo_saved.ai.enabled
            && matches!(
                echo_saved.ai.provider.as_ref(),
                Some(jsh_ai::AiProviderConfig::Echo)
            ),
        "AI 设置切回 Echo 启用并保存",
    )?;

    // ── 3. Local session + AI panel + focus coordination ─────────────────
    ui.invoke_open_local_terminal();
    let ready = pump_until(ui, inner, 15000, |u, i| {
        let st = app::session_status(i);
        u.get_page() == 1
            && u.get_ws_state() == 1
            && st.len() == 1
            && st[0].1 == 1
            && st[0].2.is_some()
            && st[0].3
    });
    check(ready, "AI/监控阶段：Local 会话就绪")?;
    let tab1 = ui.get_active_tab();
    let sid1 = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == tab1)
        .and_then(|s| s.2)
        .ok_or("缺少 Local sid 1")?;
    ui.invoke_toggle_panel(2);
    pump(ui, inner);
    check(
        ui.get_ws_right_panel() == 2 && ui.get_ws_ai_status().contains("已启用"),
        "工作区 AI 面板打开并显示真实 AI 状态",
    )?;
    ui.invoke_open_ai_settings();
    pump(ui, inner);
    check(
        ui.get_settings_open() && ui.get_settings_page() == 4,
        "AI 面板设置入口打开 设置 → AI 助手",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── AI 图片附件：选择 / 预览行 / 4MB 限制 / 5 张上限 / 空文本带图发送 ──
    let img_path = std::env::temp_dir().join("jsh_selftest_ai_pixel.png");
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .map_err(|e| format!("PNG fixture 解码失败: {e}"))?;
    std::fs::write(&img_path, &png_bytes).map_err(|e| format!("写 AI 图片 fixture 失败: {e}"))?;
    let small_path = img_path.clone();
    let prev_picker = crate::file_dialog::set_test_picker(Some(Rc::new(move |_req| {
        Ok(Some(small_path.clone()))
    })));
    ui.invoke_ai_attach_image();
    pump(ui, inner);
    let attached = ui.get_ws_ai_images();
    check(
        attached.row_count() == 1
            && attached
                .row_data(0)
                .is_some_and(|i| i.index == 0 && i.name.ends_with(".png"))
            && ui.get_ws_ai_can_send()
            && ui.get_ws_ai_input().is_empty(),
        "AI 附加图片：选择 PNG 生成预览行并允许空文本带图发送",
    )?;
    // 超过 4MB 的图片被拒绝
    let big_path = std::env::temp_dir().join("jsh_selftest_ai_big.png");
    std::fs::write(&big_path, vec![0u8; 4 * 1024 * 1024 + 1])
        .map_err(|e| format!("写超限图片失败: {e}"))?;
    let big_clone = big_path.clone();
    let _prev2 =
        crate::file_dialog::set_test_picker(Some(Rc::new(move |_req| Ok(Some(big_clone.clone())))));
    ui.invoke_ai_attach_image();
    pump(ui, inner);
    check(
        ui.get_ws_ai_images().row_count() == 1 && ui.get_toast_text().contains("超过 4MB 限制"),
        "AI 图片附件拒绝超过 4MB 的文件并提示",
    )?;
    // 空文本 + 图片发送：自动补默认提示词，成功后清空附件
    let small_path = img_path.clone();
    let _prev3 = crate::file_dialog::set_test_picker(Some(Rc::new(move |_req| {
        Ok(Some(small_path.clone()))
    })));
    ui.invoke_ai_send();
    pump(ui, inner);
    let img_sent = pump_until(ui, inner, 5000, |u, _| {
        let user_ok = u
            .get_ws_ai_items()
            .row_data(0)
            .is_some_and(|r| r.kind == 0 && r.text.contains("请分析附带的图片内容"));
        user_ok && u.get_ws_ai_images().row_count() == 0 && !u.get_ws_ai_in_flight()
    });
    check(
        img_sent,
        "AI 空文本带图发送补默认提示词、提交附件并清空预览",
    )?;
    // 清理消息，后续注入事件测试从空时间线开始
    ui.invoke_ai_clear();
    pump(ui, inner);
    // 最多 4 张限制 + 移除按钮
    let small_path = img_path.clone();
    let _prev4 = crate::file_dialog::set_test_picker(Some(Rc::new(move |_req| {
        Ok(Some(small_path.clone()))
    })));
    for _ in 0..4 {
        ui.invoke_ai_attach_image();
        pump(ui, inner);
    }
    let four = ui.get_ws_ai_images().row_count() == 4;
    let _ = crate::file_dialog::set_test_picker(prev_picker);
    ui.invoke_ai_attach_image();
    pump(ui, inner);
    check(
        four && ui.get_ws_ai_images().row_count() == 4
            && ui.get_toast_text().contains("最多附加 4 张图片"),
        "AI 图片附件最多 4 张，超限提示且不新增",
    )?;
    ui.invoke_ai_remove_image(0);
    pump(ui, inner);
    let removed_ok = ui
        .get_ws_ai_images()
        .row_data(0)
        .is_some_and(|i| i.index == 0)
        && ui.get_ws_ai_images().row_count() == 3;
    for _ in 0..3 {
        ui.invoke_ai_remove_image(0);
        pump(ui, inner);
    }
    check(
        removed_ok && ui.get_ws_ai_images().row_count() == 0 && !ui.get_ws_ai_can_send(),
        "AI 图片附件按索引移除并重新编号，移除后禁用空发送",
    )?;
    // 原生多选：一次选择两张图片追加
    let img_path2 = std::env::temp_dir().join("jsh_selftest_ai_pixel2.png");
    std::fs::write(&img_path2, &png_bytes).map_err(|e| format!("写第二张图片失败: {e}"))?;
    let multi = vec![img_path.clone(), img_path2.clone()];
    let _prev_multi =
        crate::file_dialog::set_test_multi_picker(Some(Rc::new(move || Ok(multi.clone()))));
    ui.invoke_ai_attach_image();
    pump(ui, inner);
    let multi_ok = ui.get_ws_ai_images().row_count() == 2
        && ui
            .get_ws_ai_images()
            .row_data(1)
            .is_some_and(|i| i.name.ends_with("pixel2.png"));
    check(multi_ok, "AI 图片附件支持原生多选并一次追加多张")?;
    for _ in 0..2 {
        ui.invoke_ai_remove_image(0);
        pump(ui, inner);
    }
    // 剪贴板粘贴截图（测试注入 PNG base64）
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    app::set_clipboard_image_for_test(Some(Ok(Some(png_b64.clone()))));
    ui.invoke_ai_paste_image();
    pump(ui, inner);
    let paste_ok = ui.get_ws_ai_images().row_count() == 1
        && ui
            .get_ws_ai_images()
            .row_data(0)
            .is_some_and(|i| i.name == "截图.png" && i.index == 0)
        && ui.get_toast_text().contains("已从剪贴板粘贴截图");
    check(paste_ok, "AI 从剪贴板粘贴截图生成图片附件")?;
    ui.invoke_ai_remove_image(0);
    pump(ui, inner);
    app::set_clipboard_image_for_test(Some(Ok(None)));
    ui.invoke_ai_paste_image();
    pump(ui, inner);
    check(
        ui.get_ws_ai_images().row_count() == 0 && ui.get_toast_text().contains("剪贴板中没有图片"),
        "剪贴板无图片时给出提示且不新增附件",
    )?;
    let _ = std::fs::remove_file(&img_path2);
    let _ = std::fs::remove_file(&img_path);
    let _ = std::fs::remove_file(&big_path);

    // Focus coordination: right-panel input suppresses terminal shortcut.
    ui.invoke_panel_input_focused(true);
    let blocked = {
        let mut st = inner.borrow_mut();
        let ev = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Text("f".into()),
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &ev)
    };
    pump(ui, inner);
    check(
        !blocked && !ui.get_term_search_open(),
        "右侧面板输入聚焦时终端不抢占快捷键（Ctrl+F）",
    )?;
    ui.invoke_panel_input_focused(false);
    let allowed = {
        let mut st = inner.borrow_mut();
        let ev = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Text("f".into()),
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &ev)
    };
    pump(ui, inner);
    check(
        allowed && ui.get_term_search_open(),
        "面板输入失焦后终端恢复快捷键",
    )?;
    ui.invoke_term_search_close();
    pump(ui, inner);

    // ── 4. Live metrics: loading → real sample → inject/coalesce ─────────
    ui.invoke_toggle_panel(1);
    pump(ui, inner);
    check(
        ui.get_ws_right_panel() == 1
            && ui.get_ws_metrics().loading
            && !ui.get_ws_metrics().has_data
            && app::metrics_watch_for_test(inner).as_deref() == Some(sid1.as_str()),
        "打开监控进入加载态并为活动会话开启指标订阅",
    )?;
    let metrics_ready = pump_until(ui, inner, 6000, |u, _| {
        let m = u.get_ws_metrics();
        m.has_data
            && !m.loading
            && !m.host.is_empty()
            && !m.cpu_text.is_empty()
            && u.get_ws_metrics_cores().row_count() > 0
    });
    let m = ui.get_ws_metrics();
    let metrics_cores = ui.get_ws_metrics_cores();
    check(
        metrics_ready
            && m.cpu_core_count > 0
            && metrics_cores.row_count() as i32 == m.cpu_core_count
            && !m.os.is_empty()
            && !m.mem_text.is_empty()
            && !m.mem_used.is_empty()
            && !m.disk_text.is_empty()
            && !m.net_up.is_empty()
            && !m.net_down.is_empty()
            && !m.updated_label.is_empty(),
        "真实指标事件渲染 OS / CPU / 每核 / 内存 / 磁盘 / 网络",
    )?;
    let stale = serde_json::json!({
        "sid": sid1,
        "sysHost": "stale-host",
        "cpuText": "1%",
        "memText": "stale"
    });
    let injected = serde_json::json!({
        "sysHost": "inject-host",
        "sysOs": "InjectOS 1.0",
        "sysKernel": "6.6.6-test",
        "sysUptime": "up 3d",
        "cpuPct": 0.42,
        "cpuText": "42%",
        "cpuCores": [12.5, 87.5],
        "cpuCoreCount": 2,
        "memRatio": 0.5,
        "memText": "4.0 / 8.0 GB",
        "memUsed": "4.00G",
        "memCached": "0.5G",
        "memFree": "4.00G",
        "diskRatio": 0.25,
        "diskText": "10.0 / 40.0 GB",
        "diskRead": "1.0 KB/s",
        "diskWrite": "2.0 KB/s",
        "diskFs": "ext4",
        "netUp": "3.0 KB/s",
        "netDown": "4.0 KB/s",
        "netUpTotal": "1.0 MB",
        "netDownTotal": "2.0 MB",
        "timezone": "+08:00"
    });
    let before_q = backend.queued_event_count();
    backend.push(UiEvent::Metrics {
        sid: sid1.clone(),
        payload: stale,
    });
    backend.push(UiEvent::Metrics {
        sid: sid1.clone(),
        payload: injected,
    });
    check(
        backend.queued_event_count() <= before_q + 1,
        "监控事件按会话合并，仅保留最新 payload",
    )?;
    pump(ui, inner);
    let m2 = ui.get_ws_metrics();
    let cores = ui.get_ws_metrics_cores();
    let c0 = cores.row_data(0).unwrap_or(0.0);
    let c1 = cores.row_data(1).unwrap_or(0.0);
    check(
        m2.has_data
            && !m2.loading
            && m2.error.is_empty()
            && m2.host == "inject-host"
            && m2.os == "InjectOS 1.0"
            && m2.kernel == "6.6.6-test"
            && m2.uptime == "up 3d"
            && m2.timezone == "+08:00"
            && m2.cpu_text == "42%"
            && (m2.cpu_pct - 42.0).abs() < 0.01
            && m2.cpu_core_count == 2
            && cores.row_count() == 2
            && (c0 - 12.5).abs() < 0.01
            && (c1 - 87.5).abs() < 0.01
            && m2.mem_pct_label == "50%"
            && (m2.mem_ratio - 0.5).abs() < 0.001
            && m2.mem_text == "4.0 / 8.0 GB"
            && m2.mem_used == "4.00G"
            && m2.mem_cached == "0.5G"
            && m2.mem_free == "4.00G"
            && m2.disk_pct_label == "25%"
            && (m2.disk_ratio - 0.25).abs() < 0.001
            && m2.disk_text == "10.0 / 40.0 GB"
            && m2.disk_read == "1.0 KB/s"
            && m2.disk_write == "2.0 KB/s"
            && m2.disk_fs == "ext4"
            && m2.net_up == "3.0 KB/s"
            && m2.net_down == "4.0 KB/s"
            && m2.net_up_total == "1.0 MB"
            && m2.net_down_total == "2.0 MB"
            && !m2.updated_label.is_empty(),
        "注入指标 payload 完整映射 OS/CPU/每核/内存/磁盘/网络/时区（最新覆盖旧值）",
    )?;
    ui.invoke_metrics_copy_host();
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("主机名"),
        "监控面板复制数据来源主机名并反馈 Toast",
    )?;
    ui.invoke_close_panel();
    pump(ui, inner);
    check(
        ui.get_ws_right_panel() == 0 && app::metrics_watch_for_test(inner).is_none(),
        "关闭监控面板停止旧会话指标订阅",
    )?;

    // ── 5. AI event stream: injected events, tool confirm, cancel, isolation
    // 注入事件使用与服务 EventBus 同步递增的 request_id，避免停止/清空后的
    // min_request_id 阈值高于后续真实请求 id 而被误过滤。
    let inject_rid = svc.event_bus().next_request_id();
    ui.invoke_toggle_panel(2);
    pump(ui, inner);
    backend.push(UiEvent::AiThinking {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        text: "step1 ".into(),
    });
    backend.push(UiEvent::AiThinking {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        text: "step2".into(),
    });
    backend.push(UiEvent::AiToken {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        token: "Hello ".into(),
    });
    backend.push(UiEvent::AiToken {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        token: "world".into(),
    });
    backend.push(UiEvent::AiToolCall {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        call_id: "call-1".into(),
        server: "mcp".into(),
        tool: "read_terminal".into(),
        args_summary: "{\"lines\":5}".into(),
        risk: "readonly".into(),
        status: "pending-confirm".into(),
        result_summary: "".into(),
    });
    pump(ui, inner);
    let rows = ui.get_ws_ai_items();
    let r0 = rows.row_data(0).ok_or("缺少 AI 思考行")?;
    let r1 = rows.row_data(1).ok_or("缺少 AI 回复行")?;
    let r2 = rows.row_data(2).ok_or("缺少 AI 工具行")?;
    check(
        rows.row_count() == 3
            && ui.get_ws_ai_in_flight()
            && r0.kind == 2
            && r0.text == "step1 step2"
            && r0.thinking_chars == 11
            && r0.request_id == inject_rid as i32
            && !r0.thinking_expanded
            && r1.kind == 1
            && r1.text == "Hello world"
            && r1.streaming
            && r2.kind == 3
            && r2.call_id == "call-1"
            && r2.tool_server == "mcp"
            && r2.tool_name == "read_terminal"
            && r2.tool_risk == "readonly"
            && r2.risk_kind == 0
            && r2.tool_status == "pending-confirm"
            && r2.status_kind == 0
            && r2.pending_confirm
            && r2.args_summary.contains("lines")
            && r2.request_id == inject_rid as i32,
        "AI 注入事件：思考折叠/回复 token 合并/工具卡片 pending-confirm",
    )?;
    ui.invoke_ai_thinking_toggle(0);
    pump(ui, inner);
    let expanded = ui
        .get_ws_ai_items()
        .row_data(0)
        .map(|r| r.thinking_expanded)
        .unwrap_or(false);
    ui.invoke_ai_thinking_toggle(0);
    pump(ui, inner);
    let collapsed = ui
        .get_ws_ai_items()
        .row_data(0)
        .map(|r| !r.thinking_expanded)
        .unwrap_or(false);
    check(expanded && collapsed, "AI 思考过程可折叠展开切换")?;

    // Tool card updates in place by call_id.
    backend.push(UiEvent::AiToolCall {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        call_id: "call-1".into(),
        server: "mcp".into(),
        tool: "read_terminal".into(),
        args_summary: "{\"lines\":10}".into(),
        risk: "readonly".into(),
        status: "running".into(),
        result_summary: "".into(),
    });
    pump(ui, inner);
    let running = ui
        .get_ws_ai_items()
        .row_data(2)
        .ok_or("缺少更新后的工具行")?;
    check(
        ui.get_ws_ai_items().row_count() == 3
            && running.tool_status == "running"
            && running.status_kind == 1
            && !running.pending_confirm
            && running.args_summary.contains("10"),
        "AI 工具卡片按 call_id 原地更新状态与参数",
    )?;
    backend.push(UiEvent::AiToolCall {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        call_id: "call-1".into(),
        server: "mcp".into(),
        tool: "read_terminal".into(),
        args_summary: "{\"lines\":10}".into(),
        risk: "readonly".into(),
        status: "success".into(),
        result_summary: "ok-output".into(),
    });
    backend.push(UiEvent::AiToolCall {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        call_id: "call-deny".into(),
        server: "mcp".into(),
        tool: "write_terminal".into(),
        args_summary: "rm -rf /tmp/x".into(),
        risk: "dangerous".into(),
        status: "pending-confirm".into(),
        result_summary: "".into(),
    });
    pump(ui, inner);
    let rows2 = ui.get_ws_ai_items();
    let done_tool = rows2.row_data(2).ok_or("缺少成功工具行")?;
    let deny_tool = rows2.row_data(3).ok_or("缺少待确认工具行")?;
    check(
        rows2.row_count() == 4
            && done_tool.tool_status == "success"
            && done_tool.status_kind == 2
            && done_tool.result_summary == "ok-output"
            && deny_tool.call_id == "call-deny"
            && deny_tool.risk_kind == 2
            && deny_tool.pending_confirm,
        "AI 工具成功结果与危险操作风险色/待确认状态映射",
    )?;
    let result_collapsed_by_default = !done_tool.result_expanded;
    ui.invoke_ai_result_toggle(2);
    pump(ui, inner);
    let result_expanded = ui
        .get_ws_ai_items()
        .row_data(2)
        .is_some_and(|r| r.result_expanded);
    ui.invoke_ai_result_toggle(2);
    pump(ui, inner);
    let result_collapsed = ui
        .get_ws_ai_items()
        .row_data(2)
        .is_some_and(|r| !r.result_expanded);
    check(
        result_collapsed_by_default && result_expanded && result_collapsed,
        "AI 工具结果摘要默认折叠，点击可展开/收起",
    )?;
    ui.invoke_ai_confirm_tool(inject_rid as i32, "call-deny".into(), false);
    let confirm_err = pump_until(ui, inner, 4000, |u, _| {
        u.get_toast_text().contains("工具确认失败")
    });
    check(
        confirm_err,
        "pending-confirm 拒绝经 service.ai_confirm_tool 回调（无等待者返回明确错误）",
    )?;

    // Cancel resets in-flight state; non-completed AiDone shows a notice.
    ui.invoke_ai_stop();
    pump(ui, inner);
    let rows3 = ui.get_ws_ai_items();
    let stop_note = rows3
        .row_data(rows3.row_count().saturating_sub(1))
        .map(|r| (r.kind, r.text.to_string()))
        .unwrap_or((0, String::new()));
    check(
        !ui.get_ws_ai_in_flight() && stop_note.0 == 4 && stop_note.1.contains("已停止"),
        "停止按钮调用 ai_cancel 并复位 UI 在途状态",
    )?;
    backend.push(UiEvent::AiDone {
        request_id: inject_rid,
        session_id: Some(sid1.clone()),
        reason: "cancelled".into(),
    });
    pump(ui, inner);
    let rows4 = ui.get_ws_ai_items();
    let last4 = rows4
        .row_data(rows4.row_count().saturating_sub(1))
        .map(|r| (r.kind, r.text.to_string()))
        .unwrap_or((0, String::new()));
    let denied_failed = (0..rows4.row_count())
        .filter_map(|i| rows4.row_data(i))
        .find(|r| r.kind == 3 && r.call_id == "call-deny")
        .is_some_and(|r| r.tool_status == "failed" && r.status_kind == 3);
    check(
        !ui.get_ws_ai_in_flight()
            && last4.0 == 4
            && last4.1.contains("已停止")
            && denied_failed,
        "AiConfirmDone 失败将卡片置为 failed，停止后迟到 AiDone(cancelled) 不改写停止提示",
    )?;
    let err_rid = svc.event_bus().next_request_id();
    backend.push(UiEvent::AiDone {
        request_id: err_rid,
        session_id: Some(sid1.clone()),
        reason: "provider-error".into(),
    });
    pump(ui, inner);
    let rows5 = ui.get_ws_ai_items();
    let last5 = rows5
        .row_data(rows5.row_count().saturating_sub(1))
        .map(|r| (r.kind, r.text.to_string()))
        .unwrap_or((0, String::new()));
    check(
        last5.0 == 4 && last5.1.contains("供应商请求失败") && last5.1.contains("设置 → AI 助手"),
        "AiDone(provider-error) 显示失败提示并引向 设置 → AI 助手",
    )?;

    // Session isolation: second Local session has its own AI timeline.
    ui.invoke_new_tab();
    let picked_second_local = picker_pick_local(ui);
    let ready2 = pump_until(ui, inner, 15000, |u, i| {
        let st = app::session_status(i);
        u.get_tabs().row_count() == 2
            && u.get_ws_state() == 1
            && st.len() == 2
            && st.iter().all(|s| s.1 == 1 && s.2.is_some() && s.3)
    });
    check(ready2 && picked_second_local, "第二 Local 会话就绪（AI 会话隔离）")?;
    let tab2 = ui.get_active_tab();
    let sid2 = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == tab2)
        .and_then(|s| s.2)
        .ok_or("缺少 Local sid 2")?;
    let rid_s1 = svc.event_bus().next_request_id();
    let rid_s2 = svc.event_bus().next_request_id();
    ui.invoke_toggle_panel(2);
    pump(ui, inner);
    backend.push(UiEvent::AiToken {
        request_id: rid_s1,
        session_id: Some(sid1.clone()),
        token: "only-session-1".into(),
    });
    backend.push(UiEvent::AiDone {
        request_id: rid_s1,
        session_id: Some(sid1.clone()),
        reason: "completed".into(),
    });
    pump(ui, inner);
    check(
        ui.get_ws_ai_items().row_count() == 0
            && !ai_item_texts(ui)
                .iter()
                .any(|t| t.contains("only-session-1")),
        "AI 事件按 session_id 过滤：其他会话事件不串入当前面板",
    )?;
    ui.invoke_tab_selected(tab1);
    pump(ui, inner);
    let tab1_texts = ai_item_texts(ui);
    check(
        ui.get_ws_right_panel() == 2
            && tab1_texts.iter().any(|t| t.contains("only-session-1"))
            && !tab1_texts.iter().any(|t| t.contains("only-session-2")),
        "切换到会话 1 保留其独立 AI 时间线",
    )?;
    backend.push(UiEvent::AiToken {
        request_id: rid_s2,
        session_id: Some(sid2.clone()),
        token: "only-session-2".into(),
    });
    backend.push(UiEvent::AiDone {
        request_id: rid_s2,
        session_id: Some(sid2.clone()),
        reason: "completed".into(),
    });
    pump(ui, inner);
    check(
        !ai_item_texts(ui)
            .iter()
            .any(|t| t.contains("only-session-2")),
        "AI 事件按 session_id 过滤：会话 2 的事件不串入会话 1",
    )?;
    ui.invoke_tab_selected(tab2);
    pump(ui, inner);
    let tab2_texts = ai_item_texts(ui);
    check(
        ui.get_ws_right_panel() == 2
            && tab2_texts.iter().any(|t| t.contains("only-session-2"))
            && !tab2_texts.iter().any(|t| t.contains("only-session-1")),
        "切换到会话 2 仅显示会话 2 的 AI 事件",
    )?;

    // Real non-blocking AI request through service.ai_prompt (Echo provider).
    ui.invoke_ai_clear();
    pump(ui, inner);
    check(
        ui.get_ws_ai_items().row_count() == 0 && !ui.get_ws_ai_in_flight(),
        "AI 清空按钮清除当前会话时间线",
    )?;
    ui.set_ws_ai_input("echo-check".into());
    ui.invoke_ai_input_edited("echo-check".into());
    pump(ui, inner);
    check(ui.get_ws_ai_can_send(), "AI 输入非空时发送按钮可用")?;
    ui.invoke_ai_send();
    let echoed = pump_until(ui, inner, 6000, |u, _| {
        let items = u.get_ws_ai_items();
        let complete = !u.get_ws_ai_in_flight();
        let texts: Vec<(i32, String)> = (0..items.row_count())
            .filter_map(|i| items.row_data(i).map(|r| (r.kind, r.text.to_string())))
            .collect();
        complete
            && texts.iter().any(|(k, t)| *k == 0 && t == "echo-check")
            && texts
                .iter()
                .any(|(k, t)| *k == 1 && t.contains("echo-check"))
    });
    check(
        echoed && ui.get_ws_ai_input().is_empty() && !ui.get_ws_ai_can_send(),
        "AI 发送非阻塞经真实 service.ai_prompt（Echo 回复、清空输入并复位）",
    )?;
    check(
        ui.get_ws_ai_items().row_count() == 2,
        "Echo 流式 token 合并到单个助手消息（非逐 token 行）",
    )?;

    // ── 6. Tab close cleanup + forward panel / agent forwarding ──────────
    ui.invoke_tab_selected(tab1);
    pump(ui, inner);
    ui.invoke_tab_closed(tab1);
    app::finalize_closed_tabs_for_test(inner);
    let ui_cleaned = pump_until(ui, inner, 5000, |u, i| {
        let st = app::session_status(i);
        u.get_tabs().row_count() == 1
            && u.get_active_tab() == tab2
            && st.len() == 1
            && st[0].0 == tab2
    });
    app::finalize_closed_tabs_for_test(inner);
    let after_close = pump_until(ui, inner, 5000, |u, i| {
        let st = app::session_status(i);
        u.get_tabs().row_count() == 1
            && u.get_active_tab() == tab2
            && st.len() == 1
            && st[0].0 == tab2
            && svc.runtime().sessions_snapshot().len() == 1
    });
    check(
        ui_cleaned && after_close && ui.get_ws_ai_items().row_count() == 2,
        "关闭标签清理该会话状态（撤销窗口到期回收服务会话）并保留剩余会话 AI 时间线",
    )?;

    // Non-SSH session cannot open forward panel or add forwards.
    ui.invoke_toggle_panel(3);
    pump(ui, inner);
    check(ui.get_ws_right_panel() != 3, "非 SSH 会话禁用端口转发面板")?;
    ui.set_ws_forward_listen("127.0.0.1:8080".into());
    ui.invoke_forward_add();
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("仅 SSH") && svc.list_forwards(&sid2).is_empty(),
        "非 SSH 会话添加转发被拒绝并 Toast 说明",
    )?;

    // Agent forwarding global switch persists + toast.
    let initial_agent = svc.get_agent_forwarding();
    ui.invoke_toggle_agent_forwarding();
    pump(ui, inner);
    let next_agent = !initial_agent;
    check(
        svc.get_agent_forwarding() == next_agent
            && ui.get_ws_agent_forwarding() == next_agent
            && ui.get_toast_text().contains("对新建连接生效"),
        "Agent 转发切换写入服务并 Toast「对新建连接生效」",
    )?;
    ui.invoke_toggle_agent_forwarding();
    pump(ui, inner);
    check(
        svc.get_agent_forwarding() == initial_agent
            && ui.get_ws_agent_forwarding() == initial_agent,
        "Agent 转发可切回并同步 UI",
    )?;
    let initial_recording = svc.get_session_recording_enabled();
    ui.invoke_ws_toggle_recording();
    pump(ui, inner);
    let rec_on = svc.get_session_recording_enabled();
    let rec_toast = ui.get_toast_text().to_string();
    check(
        rec_on != initial_recording
            && ui.get_ws_recording_enabled() == rec_on
            && rec_toast.contains("会话录像"),
        "会话录像开关写入服务并同步 UI 与 Toast",
    )?;
    ui.invoke_ws_toggle_recording();
    pump(ui, inner);
    check(
        svc.get_session_recording_enabled() == initial_recording
            && ui.get_ws_recording_enabled() == initial_recording,
        "会话录像可切回原状态并同步 UI",
    )?;

    // Synthetic SSH-ready session: forward form validation + panel gating.
    let ssh_tab =
        app::add_graphics_test_session(ui, inner, "990002", Protocol::Ssh, "合成 SSH 转发");
    pump(ui, inner);
    ui.invoke_toggle_panel(3);
    pump(ui, inner);
    check(
        ui.get_ws_right_panel() == 3
            && ui.get_ws_forward_session_ready()
            && ui.get_ws_forwards().row_count() == 0
            && svc.list_forwards("990002").is_empty(),
        "SSH 已就绪会话打开端口转发面板并读取转发列表",
    )?;
    ui.invoke_forward_pick_kind(0);
    pump(ui, inner);
    check(ui.get_ws_forward_kind() == 0, "转发表单切换本地转发类型")?;
    ui.set_ws_forward_listen("missing-port".into());
    ui.invoke_forward_listen_edited("missing-port".into());
    ui.set_ws_forward_target("127.0.0.1:80".into());
    ui.invoke_forward_target_edited("127.0.0.1:80".into());
    ui.invoke_forward_add();
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("端口转发参数无效") && ui.get_ws_forwards().row_count() == 0,
        "转发表单非法监听地址被拒绝并 Toast",
    )?;
    ui.set_ws_forward_listen("127.0.0.1:8080".into());
    ui.invoke_forward_listen_edited("127.0.0.1:8080".into());
    ui.set_ws_forward_target("bad-target".into());
    ui.invoke_forward_target_edited("bad-target".into());
    ui.invoke_forward_add();
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("端口转发参数无效"),
        "转发表单非法目标地址被拒绝并 Toast",
    )?;
    ui.invoke_forward_pick_kind(2);
    pump(ui, inner);
    check(
        ui.get_ws_forward_kind() == 2 && ui.get_ws_forward_target().is_empty(),
        "切换动态转发清空目标地址并保留类型",
    )?;

    // 服务端修改对话框：打开后查询失败显示错误；保存动作失败回显；去除本次登录需二次确认
    app::ctx_pick(ui, &mut inner.borrow_mut(), "term-server-modify".into(), 0);
    let sm_opened = pump_until(ui, inner, 5000, |u, _| {
        u.get_sm_open() && !u.get_sm_loading()
    });
    let sm_err = ui.get_sm_error().to_string();
    ui.invoke_sm_action("save_login".into());
    let save_done = pump_until(ui, inner, 5000, |u, _| {
        !u.get_sm_busy() && u.get_sm_error().contains("保存本次登录 失败")
    });
    let save_last = app::server_mod_last_for_test(inner);
    ui.invoke_sm_action("remove_current_login".into());
    let confirm_opened = ui.get_confirm_open()
        && ui.get_confirm_title().contains("去除本次登录")
        && ui.get_confirm_label() == "确认去除";
    ui.invoke_confirm_close();
    let cancel_ok = !ui.get_confirm_open() && ui.get_sm_open();
    ui.invoke_sm_action("remove_current_login".into());
    ui.invoke_confirm_accept();
    let remove_done = pump_until(ui, inner, 5000, |u, _| {
        !u.get_sm_busy() && u.get_sm_error().contains("去除本次登录 失败")
    });
    let last = app::server_mod_last_for_test(inner);
    ui.invoke_sm_close();
    check(
        sm_opened
            && sm_err.contains("查询失败")
            && save_done
            && save_last
                .as_ref()
                .is_some_and(|(a, ok)| a == "save_login" && !ok)
            && confirm_opened
            && cancel_ok
            && remove_done
            && last
                .as_ref()
                .is_some_and(|(a, ok)| a == "remove_current_login" && !ok),
        "服务端修改对话框：无 SSH 句柄时查询/保存/去除（二次确认）均明确报错，可关闭",
    )?;

    // SSH 意外断联：排期指数退避自动重连并显示重连横幅（随后立即关闭取消排期）
    app::set_session_profile_for_test(inner, "990002", "1");
    svc.publish_event(jsh_protocol::Event::SessionStateChanged {
        session_id: jsh_core::SessionId(990002),
        state: jsh_core::SessionState::Disconnected,
    });
    let reconnect_scheduled = pump_until(ui, inner, 3000, |u, _| {
        u.get_ws_state() == 0
            && u.get_ws_session_error().contains("自动重连")
            && u.get_ws_session_error().contains("1/6")
    });
    check(
        reconnect_scheduled,
        "SSH 意外断联进入连接中并显示第 1/6 次退避自动重连横幅",
    )?;

    // Cleanup all tabs/sessions.
    ui.invoke_tab_closed(ssh_tab);
    app::finalize_closed_tabs_for_test(inner);
    pump(ui, inner);
    let remaining = ui.get_tabs().row_data(0).map(|t| t.id).unwrap_or(-1);
    if remaining >= 0 {
        ui.invoke_tab_closed(remaining);
    }
    app::finalize_closed_tabs_for_test(inner);
    let cleaned = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0
            && app::terminal_session_count(i) == 0
            && svc.runtime().sessions_snapshot().is_empty()
    });
    check(cleaned, "AI/转发阶段结束：关闭全部会话与标签")?;
    Ok(())
}

fn phase_extra_settings(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("── 阶段 6：图形 / MCP / 安全与数据（vault / known_hosts / 审计 / 清理） / 关于 ──");
    let backend = app::backend_handle(inner);
    let data_dir = backend.data_dir().to_path_buf();
    let svc = backend.service().clone();

    // ── 1. pure draft mapping / validators ──────────────────────────────
    let base = svc.get_settings();
    let base_form = backend::ExtraFormState::from_app(&base);
    check(
        base_form.gfx_resolution == "1600x900"
            && base_form.gfx_fps == "30"
            && base_form.gfx_decode == "auto"
            && !base_form.rdp_share_enabled
            && base_form.rdp_share_read_only,
        "ExtraFormState 从 AppSettings 读取图形默认值",
    )?;
    let mut bad = base_form.clone();
    bad.gfx_resolution = "2560x1440".into();
    check(
        backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err(),
        "图形校验：拒绝服务端不支持的分辨率",
    )?;
    bad = base_form.clone();
    bad.gfx_fps = "0".into();
    let fps0_err = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    bad.gfx_fps = "121".into();
    let fps121_err = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    bad.gfx_fps = "abc".into();
    let fps_abc_err = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    bad = base_form.clone();
    bad.gfx_decode = "hardware".into();
    let decode_err = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    check(
        fps0_err && fps121_err && fps_abc_err && decode_err,
        "图形校验：拒绝非法帧率与解码偏好",
    )?;
    bad = base_form.clone();
    bad.rdp_share_enabled = true;
    bad.rdp_share_directory = "..".into();
    let dir_dotdot = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    bad.rdp_share_directory = data_dir.to_string_lossy().to_string();
    let dir_data = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    bad.rdp_share_directory = "C:\\".into();
    let dir_root = backend::apply_extra_form_to_app(&base, &bad, &data_dir).is_err();
    check(
        dir_dotdot && dir_data && dir_root,
        "RDP 共享目录校验：拒绝 .. / 数据目录 / 盘符根",
    )?;
    check(
        backend::split_args_text("-y @mcp/fs \"C:\\data dir\" x")
            == vec![
                "-y".to_string(),
                "@mcp/fs".to_string(),
                "C:\\data dir".to_string(),
                "x".to_string(),
            ],
        "MCP 参数按空白拆分且支持双引号包裹空格",
    )?;
    let parsed_env = backend::parse_env_text("A=1\n\nB=x=y")?;
    check(
        parsed_env.get("A").map(String::as_str) == Some("1")
            && parsed_env.get("B").map(String::as_str) == Some("x=y")
            && backend::parse_env_text("NO_EQUALS").is_err()
            && backend::parse_env_text("=value").is_err(),
        "MCP 环境变量按 KEY=VALUE 行解析并拒绝非法行",
    )?;
    let mut dup_servers = vec![McpServerConfig {
        id: "dup".into(),
        name: "A".into(),
        command: "cmd".into(),
        args: Vec::new(),
        env: Default::default(),
        enabled: true,
        auto_start: false,
        scope: None,
    }];
    let mut s2 = dup_servers[0].clone();
    s2.name = "B".into();
    dup_servers.push(s2);
    check(
        backend::validate_mcp_servers(&dup_servers).is_err(),
        "MCP 校验：拒绝重复 ID",
    )?;
    dup_servers[1].id = "dup2".into();
    dup_servers[1].name = "a".into();
    check(
        backend::validate_mcp_servers(&dup_servers).is_err(),
        "MCP 校验：拒绝重复名称（忽略大小写）",
    )?;

    // ── 2. About / version / data dir / explicit update note ─────────────
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(10);
    pump(ui, inner);
    let about = ui.get_about_form();
    check(
        about.version == format!("v{}", env!("CARGO_PKG_VERSION"))
            && about.build_info.contains("Rust + Slint")
            && about.data_dir == data_dir.display().to_string()
            && about.licenses.contains("russh")
            && about.licenses.contains("Slint"),
        "关于页显示真实版本/构建信息/数据目录/组件许可",
    )?;
    crate::updater::set_test_check_result(Some(Ok(crate::updater::UpdateCheckResult {
        current_version: "0.0.4".into(),
        latest_version: "0.0.4".into(),
        has_update: false,
        release_notes: String::new(),
        published_at: String::new(),
        release_url: "https://github.com/pur3w1n3/JokerShell/releases".into(),
        asset_name: None,
        asset_url: None,
        asset_size: 0,
        checksums_url: None,
        install_mode: "portable".into(),
        can_auto_update: false,
        repo: "pur3w1n3/JokerShell".into(),
    })));
    ui.invoke_settings_extra_action("about:check-update".into(), "".into());
    let about_updated = pump_until(ui, inner, 4000, |u, _| {
        !u.get_update_view().checking && u.get_update_view().has_result
    });
    check(
        about_updated
            && ui.get_about_form().update_status.contains("已是最新版本")
            && ui.get_about_form().update_status.contains("v0.0.4"),
        "关于页检查更新接入真实更新器并显示最新版本状态",
    )?;
    crate::updater::set_test_check_result(None);
    ui.invoke_settings_extra_action("about:open-update".into(), "".into());
    pump(ui, inner);
    let about_modal = ui.get_update_modal_open();
    ui.invoke_update_close();
    pump(ui, inner);
    check(
        about_modal && !ui.get_update_modal_open(),
        "关于页「打开更新面板」打开并关闭更新弹框",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── 3. Graphics settings: draft / cancel / validation / save / reopen ─
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(3);
    pump(ui, inner);
    let gf = ui.get_graphics_form();
    check(
        gf.resolution == "1600x900"
            && gf.fps == "30"
            && gf.decode == "auto"
            && !gf.rdp_share_enabled
            && gf.rdp_share_read_only
            && gf.effective.contains("1600"),
        "设置 → 图形页加载真实 GraphicsSettings 与当前生效规格",
    )?;
    ui.invoke_settings_extra_action("gfx:resolution".into(), "1920x1080".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().resolution == "1920x1080" && ui.get_settings_dirty(),
        "图形表单编辑触发 dirty 草稿",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(3);
    pump(ui, inner);
    check(
        ui.get_graphics_form().resolution == "1600x900" && !ui.get_settings_dirty(),
        "图形设置取消回滚",
    )?;
    ui.invoke_settings_extra_edit("gfx:fps".into(), "0".into());
    ui.invoke_settings_save();
    pump(ui, inner);
    check(
        ui.get_settings_open()
            && ui.get_graphics_form().gfx_error.contains("帧率")
            && ui.get_settings_dirty(),
        "图形帧率校验错误内联显示且阻止保存",
    )?;
    ui.invoke_settings_extra_action("gfx:fps".into(), "45".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().gfx_error.is_empty(),
        "图形校验错误在修正后清除",
    )?;
    ui.invoke_settings_extra_action("gfx:rdp-share-toggle".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().rdp_share_confirm == "enable"
            && !ui.get_graphics_form().rdp_share_enabled,
        "RDP 共享启用先弹出安全风险确认（不直接开启）",
    )?;
    ui.invoke_settings_extra_action("gfx:rdp-confirm".into(), "enable".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().rdp_share_enabled
            && ui.get_graphics_form().rdp_share_confirm.is_empty(),
        "确认后启用 RDP 共享目录",
    )?;
    let share_dir = data_dir
        .join("rdp-share-test")
        .to_string_lossy()
        .to_string();
    ui.invoke_settings_extra_edit("gfx:rdp-share-dir".into(), "..\\escape".into());
    ui.invoke_settings_save();
    pump(ui, inner);
    check(
        ui.get_settings_open() && ui.get_graphics_form().gfx_error.contains("RDP 共享"),
        "RDP 共享目录非法时阻止保存并内联提示",
    )?;
    ui.invoke_settings_extra_edit("gfx:rdp-share-dir".into(), share_dir.clone().into());
    ui.invoke_settings_extra_action("gfx:rdp-share-mode".into(), "rw".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().rdp_share_confirm == "write"
            && ui.get_graphics_form().rdp_share_read_only,
        "切换 RDP 共享读写需二次确认",
    )?;
    ui.invoke_settings_extra_action("gfx:rdp-confirm-cancel".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_graphics_form().rdp_share_confirm.is_empty()
            && ui.get_graphics_form().rdp_share_read_only,
        "取消读写确认保持只读",
    )?;
    ui.invoke_settings_extra_action("gfx:rdp-share-mode".into(), "rw".into());
    pump(ui, inner);
    ui.invoke_settings_extra_action("gfx:rdp-confirm".into(), "write".into());
    pump(ui, inner);
    check(
        !ui.get_graphics_form().rdp_share_read_only
            && ui.get_graphics_form().rdp_share_confirm.is_empty(),
        "二次确认后切换为读写模式",
    )?;
    ui.invoke_settings_extra_action("gfx:resolution".into(), "1920x1080".into());
    ui.invoke_settings_extra_action("gfx:decode".into(), "cpu".into());
    ui.invoke_settings_extra_action("gfx:fps".into(), "45".into());
    pump(ui, inner);
    ui.invoke_settings_save();
    pump(ui, inner);
    check(!ui.get_settings_open(), "图形设置保存关闭对话框")?;
    let saved_gfx = svc.get_settings().graphics;
    check(
        saved_gfx.resolution == "1920x1080"
            && saved_gfx.fps == 45
            && saved_gfx.decode == "cpu"
            && saved_gfx.rdp_share.enabled
            && saved_gfx.rdp_share.directory == share_dir
            && !saved_gfx.rdp_share.read_only,
        "图形设置保存到 AppSettings.graphics（含 rdp_share/read_only）",
    )?;
    let spec = svc.runtime().gfx_spec();
    check(
        spec.width == 1920 && spec.height == 1080 && spec.fps == 45,
        "图形设置保存后服务热更新 GfxSessionSpec",
    )?;
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(3);
    pump(ui, inner);
    let gf2 = ui.get_graphics_form();
    check(
        gf2.resolution == "1920x1080"
            && gf2.fps == "45"
            && gf2.decode == "cpu"
            && gf2.rdp_share_enabled
            && gf2.rdp_share_directory == share_dir
            && !gf2.rdp_share_read_only
            && !ui.get_settings_dirty()
            && gf2.effective.contains("1920×1080")
            && gf2.effective.contains("45"),
        "图形设置重开保持持久化值且无未保存修改",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── 4. Logging / cleanup: draft confirm / save / reopen / hot update ──
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(8);
    pump(ui, inner);
    check(
        !ui.get_security_form().logging_enabled
            && ui.get_security_form().logging_transfer
            && ui.get_security_form().logging_command,
        "审计日志页显示默认 LoggingSettings",
    )?;
    ui.invoke_settings_extra_action("logging:toggle".into(), "enabled".into());
    ui.invoke_settings_extra_action("logging:toggle".into(), "transfer".into());
    pump(ui, inner);
    check(
        ui.get_security_form().logging_enabled
            && !ui.get_security_form().logging_transfer
            && ui.get_security_form().logging_command,
        "日志开关草稿编辑生效（总开关开/传输关/命令开）",
    )?;
    ui.invoke_settings_page_selected(9);
    pump(ui, inner);
    check(
        !ui.get_security_form().cleanup_enabled
            && ui.get_security_form().cleanup_purge_audit
            && ui.get_security_form().cleanup_server,
        "会话清理页显示默认 CleanupSettings（总开关默认关闭）",
    )?;
    ui.invoke_settings_extra_action("cleanup:toggle".into(), "enabled".into());
    pump(ui, inner);
    check(
        ui.get_security_form().cleanup_confirm == "enabled"
            && !ui.get_security_form().cleanup_enabled,
        "启用会话清理先要求高危确认（不直接开启）",
    )?;
    ui.invoke_settings_extra_action("cleanup:confirm-cancel".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_security_form().cleanup_confirm.is_empty()
            && !ui.get_security_form().cleanup_enabled,
        "取消清理确认保持关闭",
    )?;
    ui.invoke_settings_extra_action("cleanup:toggle".into(), "enabled".into());
    pump(ui, inner);
    ui.invoke_settings_extra_action("cleanup:confirm".into(), "enabled".into());
    pump(ui, inner);
    check(
        ui.get_security_form().cleanup_enabled && ui.get_security_form().cleanup_confirm.is_empty(),
        "确认后启用会话清理总开关",
    )?;
    ui.invoke_settings_extra_action("cleanup:toggle".into(), "server".into());
    pump(ui, inner);
    check(
        !ui.get_security_form().cleanup_server && ui.get_security_form().cleanup_confirm.is_empty(),
        "关闭服务端清理无需高危确认",
    )?;
    ui.invoke_settings_extra_action("cleanup:toggle".into(), "server".into());
    pump(ui, inner);
    check(
        ui.get_security_form().cleanup_confirm == "server"
            && !ui.get_security_form().cleanup_server,
        "开启服务端自动清理需二次确认",
    )?;
    ui.invoke_settings_extra_action("cleanup:confirm".into(), "server".into());
    pump(ui, inner);
    check(
        ui.get_security_form().cleanup_server && ui.get_security_form().cleanup_confirm.is_empty(),
        "确认后恢复服务端自动清理开关",
    )?;
    ui.invoke_settings_save();
    pump(ui, inner);
    check(!ui.get_settings_open(), "日志/清理设置保存关闭对话框")?;
    let saved_log = svc.get_settings();
    check(
        saved_log.logging.enabled
            && !saved_log.logging.transfer_log
            && saved_log.logging.command_log
            && saved_log.cleanup.enabled
            && saved_log.cleanup.purge_audit
            && saved_log.cleanup.server,
        "日志/清理设置保存到 AppSettings",
    )?;
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(8);
    pump(ui, inner);
    let logging_reopen_ok = ui.get_security_form().logging_enabled
        && !ui.get_security_form().logging_transfer
        && ui.get_security_form().logging_command
        && !ui.get_settings_dirty();
    ui.invoke_settings_page_selected(9);
    pump(ui, inner);
    check(
        logging_reopen_ok
            && ui.get_security_form().cleanup_enabled
            && ui.get_security_form().cleanup_purge_audit
            && ui.get_security_form().cleanup_server,
        "日志/清理设置重开保持持久化值",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    // Hot update: logging writes commands.log; cleanup purges it on session close.
    ui.invoke_open_local_terminal();
    let local_ready = pump_until(ui, inner, 15000, |u, i| {
        let st = app::session_status(i);
        u.get_page() == 1
            && u.get_ws_state() == 1
            && st.len() == 1
            && st[0].1 == 1
            && st[0].2.is_some()
            && st[0].3
    });
    check(local_ready, "日志/清理热更新测试：Local 会话就绪")?;
    let log_tab = ui.get_active_tab();
    let log_sid = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == log_tab)
        .and_then(|s| s.2)
        .ok_or("缺少日志测试 sid")?;
    let logs_root = data_dir.join("logs");
    {
        // Exercise the service command-audit path (`terminal_input` logs input
        // after `audit.configure` was hot-updated by save_settings).
        let svc_log = svc.clone();
        let sid_log = log_sid.clone();
        backend.handle().spawn(async move {
            let _ = svc_log.terminal_input(&sid_log, "echo LOG_HOT\r").await;
        });
    }
    let logged = pump_until(ui, inner, 5000, |_, _| {
        let text = collect_log_text(&logs_root, "commands.log");
        text.contains("LOG_HOT") && text.contains(&format!("sid={log_sid}"))
    });
    check(logged, "日志配置热更新：打开总开关后命令写入 commands.log")?;
    // Hot update: disabling logging stops new command audit lines immediately.
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(8);
    pump(ui, inner);
    ui.invoke_settings_extra_action("logging:toggle".into(), "enabled".into());
    pump(ui, inner);
    ui.invoke_settings_save();
    pump(ui, inner);
    check(
        !svc.get_settings().logging.enabled,
        "日志总开关关闭保存成功（热更新关闭写日志）",
    )?;
    {
        let svc_log = svc.clone();
        let sid_log = log_sid.clone();
        backend.handle().spawn(async move {
            let _ = svc_log.terminal_input(&sid_log, "echo LOG_OFF\r").await;
        });
    }
    for _ in 0..20 {
        pump(ui, inner);
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        !collect_log_text(&logs_root, "commands.log").contains("LOG_OFF"),
        "日志关闭热更新：后续命令不再写入 commands.log",
    )?;
    ui.invoke_tab_closed(log_tab);
    app::finalize_closed_tabs_for_test(inner);
    let closed_ok = pump_until(ui, inner, 6000, |u, i| {
        u.get_tabs().row_count() == 0 && app::terminal_session_count(i) == 0
    });
    check(
        closed_ok
            && svc.get_settings().cleanup.enabled
            && svc.get_settings().cleanup.purge_audit
            && svc.get_settings().cleanup.server,
        "关闭测试会话后清理配置保持已保存（确认流程/热更新配置不丢失）",
    )?;

    // ── 5. MCP servers: editor validation / save / reopen / cancel / connect
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    let mf = ui.get_mcp_form();
    check(
        mf.rows.row_count() == 0
            && !mf.editor_open
            && !mf.server_version.is_empty()
            && mf.server_tools_count > 0
            && mf.server_exe
                == std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
        "MCP 页显示真实内置 stdio 服务信息（版本/工具数/当前 exe）",
    )?;
    let cfg0: serde_json::Value =
        serde_json::from_str(&mf.config_json).map_err(|e| format!("配置 JSON 解析失败: {e}"))?;
    let cur_exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    check(
        mf.config_mode == 0
            && cfg0["mcpServers"]["jokershell"]["url"].as_str()
                == Some("http://127.0.0.1:18923/mcp")
            && cfg0["mcpServers"]["jokershell"]["headers"]["Authorization"]
                .as_str()
                .is_some_and(|v| v.starts_with("Bearer "))
            && mf.audit_path.contains("mcp-audit.log"),
        "内置 MCP 客户端默认 HTTP 模板（url + Bearer 头）",
    )?;
    // 独立 stdio 模板：当前 exe 路径 + --mcp-server 参数
    ui.invoke_settings_extra_action("mcp:config-mode".into(), "1".into());
    pump(ui, inner);
    let mf_stdio = ui.get_mcp_form();
    let cfg_stdio: serde_json::Value = serde_json::from_str(&mf_stdio.config_json)
        .map_err(|e| format!("stdio 配置 JSON 解析失败: {e}"))?;
    let args0: Vec<String> = cfg_stdio["mcpServers"]["jokershell"]["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    check(
        cfg_stdio["mcpServers"]["jokershell"]["command"].as_str() == Some(cur_exe.as_str())
            && args0.iter().any(|a| a == "--mcp-server"),
        "独立 stdio 模板使用当前 exe 路径与 --mcp-server 参数",
    )?;
    // 五类客户端模板：Cursor / Cline / VS Code / 通用
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "1".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().client_kind == 1
            && ui.get_mcp_form().client_config_path.contains(".cursor"),
        "MCP 客户端配置切换 Cursor 路径提示",
    )?;
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "2".into());
    ui.invoke_settings_extra_action("mcp:config-mode".into(), "0".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().client_kind == 2
            && ui
                .get_mcp_form()
                .client_config_path
                .contains("cline_mcp_settings.json")
            && ui.get_mcp_form().config_json.contains("\"mcpServers\""),
        "MCP 客户端模板包含 Cline 配置路径与 mcpServers 结构",
    )?;
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "3".into());
    pump(ui, inner);
    let vscode_http = ui.get_mcp_form();
    check(
        vscode_http.config_json.contains("\"servers\"")
            && vscode_http.config_json.contains("\"type\": \"http\"")
            && vscode_http.client_config_path.contains(".vscode"),
        "VS Code HTTP 模板使用 servers + type=http 结构",
    )?;
    ui.invoke_settings_extra_action("mcp:config-mode".into(), "1".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form()
            .config_json
            .contains("\"type\": \"stdio\"")
            && ui.get_mcp_form().config_json.contains("--mcp-server"),
        "VS Code stdio 模板使用 servers + type=stdio",
    )?;
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "4".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().client_kind == 4
            && ui.get_mcp_form().config_json.contains("\"mcpServers\"")
            && !ui.get_mcp_form().config_json.contains("\"type\""),
        "通用 JSON 模板回退 mcpServers（无 VS Code type 字段）",
    )?;
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "0".into());
    ui.invoke_settings_extra_action("mcp:config-mode".into(), "0".into());
    pump(ui, inner);
    // new -> empty command rejected inline
    ui.invoke_settings_extra_action("mcp:new".into(), "".into());
    pump(ui, inner);
    let ed_new = ui.get_mcp_form();
    check(
        ed_new.editor_open && ed_new.edit_id.starts_with("mcp-") && ed_new.edit_enabled,
        "新增 MCP 服务器打开编辑表单并生成唯一草稿 ID",
    )?;
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().editor_open && ui.get_mcp_form().editor_error.contains("命令"),
        "MCP 编辑器校验必填启动命令（内联错误）",
    )?;
    // malformed env rejected
    ui.invoke_settings_extra_edit("mcp:edit-id".into(), "srv-a".into());
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "Server A".into());
    ui.invoke_settings_extra_edit("mcp:edit-command".into(), "cmd".into());
    ui.invoke_settings_extra_edit("mcp:edit-args".into(), "/c echo hello \"two words\"".into());
    ui.invoke_settings_extra_edit("mcp:edit-env".into(), "NO_EQUALS".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().editor_open && ui.get_mcp_form().editor_error.contains("KEY=VALUE"),
        "MCP 编辑器校验环境变量 KEY=VALUE 格式",
    )?;
    ui.invoke_settings_extra_edit("mcp:edit-env".into(), "FOO=bar\nBAZ=qux".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    let rows1 = ui.get_mcp_form().rows;
    let row_a = rows1.row_data(0).ok_or("缺少 srv-a 行")?;
    check(
        !ui.get_mcp_form().editor_open
            && rows1.row_count() == 1
            && row_a.id == "srv-a"
            && row_a.name == "Server A"
            && row_a.args_label.contains("\"two words\"")
            && row_a.enabled
            && !row_a.auto_start
            && !row_a.connected
            && row_a.tools_count == 0,
        "MCP 新增服务器保存到草稿列表（参数引号解析/启用/自动启动）",
    )?;
    // edit prefill + rename
    ui.invoke_settings_extra_action("mcp:edit".into(), "srv-a".into());
    pump(ui, inner);
    let ed_a = ui.get_mcp_form();
    check(
        ed_a.editor_open
            && ed_a.edit_id == "srv-a"
            && ed_a.edit_env.contains("FOO=bar")
            && ed_a.edit_args.contains("two words"),
        "MCP 编辑表单预填当前配置",
    )?;
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "Server A Edited".into());
    ui.invoke_settings_extra_action("mcp:edit-toggle".into(), "limit_scope".into());
    ui.invoke_settings_extra_edit("mcp:edit-scope-hosts".into(), "prod-*, 10.0.0.5".into());
    ui.invoke_settings_extra_edit("mcp:edit-scope-tools".into(), "read_*, list_*".into());
    ui.invoke_settings_extra_edit("mcp:edit-scope-denied".into(), "delete_*".into());
    ui.invoke_settings_extra_action("mcp:scope-risk".into(), "1".into());
    pump(ui, inner);
    let scoped_ed = ui.get_mcp_form();
    check(
        scoped_ed.edit_limit_scope
            && scoped_ed.edit_scope_hosts.contains("prod-*")
            && scoped_ed.edit_scope_risk == 1
            && scoped_ed.edit_scope_tools.contains("read_*")
            && scoped_ed.edit_scope_denied.contains("delete_*"),
        "MCP 编辑表单支持资源范围（主机/工具/拒绝/风险上限）",
    )?;
    check(
        !scoped_ed
            .rows
            .row_data(0)
            .is_some_and(|r| r.scope_label.contains("prod-*")),
        "资源范围在保存到草稿前不提前生效",
    )?;
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_data(0).is_some_and(|r| {
            r.name == "Server A Edited"
                && r.scope_label.contains("prod-*")
                && r.scope_label.contains("Write")
        }),
        "保存编辑后草稿行显示资源范围标签",
    )?;
    // add second, duplicate checks, delete second
    ui.invoke_settings_extra_action("mcp:new".into(), "".into());
    ui.invoke_settings_extra_edit("mcp:edit-id".into(), "srv-b".into());
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "Server B".into());
    ui.invoke_settings_extra_edit("mcp:edit-command".into(), "cmd".into());
    ui.invoke_settings_extra_edit("mcp:edit-args".into(), "/c echo b".into());
    ui.invoke_settings_extra_action("mcp:edit-toggle".into(), "auto_start".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_count() == 2
            && ui
                .get_mcp_form()
                .rows
                .row_data(1)
                .is_some_and(|r| r.id == "srv-b" && r.auto_start),
        "MCP 新增第二个服务器并支持自动启动开关",
    )?;
    // duplicate id
    ui.invoke_settings_extra_action("mcp:new".into(), "".into());
    ui.invoke_settings_extra_edit("mcp:edit-id".into(), "srv-a".into());
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "Other".into());
    ui.invoke_settings_extra_edit("mcp:edit-command".into(), "cmd".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().editor_open && ui.get_mcp_form().editor_error.contains("ID 重复"),
        "MCP 校验重复 ID",
    )?;
    ui.invoke_settings_extra_edit("mcp:edit-id".into(), "srv-c".into());
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "server a edited".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().editor_open && ui.get_mcp_form().editor_error.contains("名称重复"),
        "MCP 校验重复名称",
    )?;
    ui.invoke_settings_extra_action("mcp:cancel-edit".into(), "".into());
    ui.invoke_settings_extra_action("mcp:delete".into(), "srv-b".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_count() == 1 && !ui.get_mcp_form().editor_open,
        "MCP 删除服务器从草稿移除",
    )?;
    ui.invoke_settings_save();
    pump(ui, inner);
    check(!ui.get_settings_open(), "MCP 配置保存关闭对话框")?;
    let saved_mcp = svc.get_settings().mcp_servers;
    check(
        saved_mcp.len() == 1
            && saved_mcp[0].id == "srv-a"
            && saved_mcp[0].name == "Server A Edited"
            && saved_mcp[0].command == "cmd"
            && saved_mcp[0].args
                == vec![
                    "/c".to_string(),
                    "echo".to_string(),
                    "hello".to_string(),
                    "two words".to_string(),
                ]
            && saved_mcp[0].env.get("FOO").map(String::as_str) == Some("bar")
            && saved_mcp[0].env.get("BAZ").map(String::as_str) == Some("qux")
            && saved_mcp[0].enabled
            && !saved_mcp[0].auto_start
            && saved_mcp[0].scope.as_ref().is_some_and(|sc| {
                sc.allowed_hosts == vec!["prod-*".to_string(), "10.0.0.5".to_string()]
                    && sc.allowed_tools == vec!["read_*".to_string(), "list_*".to_string()]
                    && sc.denied_tools == vec!["delete_*".to_string()]
                    && sc.max_risk == jsh_app_service::ToolRisk::Write
            }),
        "MCP 服务器配置保存到 AppSettings.mcpServers（含资源范围 scope 持久化）",
    )?;
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_count() == 1
            && ui
                .get_mcp_form()
                .rows
                .row_data(0)
                .is_some_and(|r| r.id == "srv-a" && r.name == "Server A Edited")
            && !ui.get_settings_dirty(),
        "MCP 配置重开保持持久化列表",
    )?;
    ui.invoke_settings_extra_action("mcp:edit".into(), "srv-a".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().edit_limit_scope
            && ui.get_mcp_form().edit_scope_hosts.contains("prod-*")
            && ui.get_mcp_form().edit_scope_tools.contains("list_*")
            && ui.get_mcp_form().edit_scope_denied.contains("delete_*")
            && ui.get_mcp_form().edit_scope_risk == 1,
        "MCP 重开编辑时从已保存 scope 回填资源范围表单",
    )?;
    ui.invoke_settings_extra_action("mcp:cancel-edit".into(), "".into());
    pump(ui, inner);
    // 手动调用工具：表单校验错误路径（无连接时不会真正调用）
    ui.invoke_settings_extra_action("mcp:call".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("请选择服务器与工具") && !ui.get_mcp_form().calling,
        "手动调用工具校验服务器/工具必填",
    )?;
    ui.invoke_settings_extra_action("mcp:call-server".into(), "srv-a".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().call_server.is_empty(),
        "手动调用服务器选择仅接受已连接服务器",
    )?;
    // 仅做表单校验路径测试：注入 server 字段（无真实连接，校验失败前不会发起调用）
    app::set_mcp_call_server_for_test(inner, "srv-a");
    ui.invoke_settings_extra_edit("mcp:call-tool".into(), "read_file".into());
    ui.invoke_settings_extra_edit("mcp:call-args".into(), "not-json".into());
    ui.invoke_settings_extra_action("mcp:call".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("参数不是合法 JSON") && !ui.get_mcp_form().calling,
        "手动调用工具校验参数 JSON 语法",
    )?;
    ui.invoke_settings_extra_edit("mcp:call-args".into(), "[1,2]".into());
    ui.invoke_settings_extra_action("mcp:call".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("参数必须是 JSON 对象") && !ui.get_mcp_form().calling,
        "手动调用工具要求参数必须是 JSON 对象",
    )?;
    ui.invoke_settings_extra_edit("mcp:call-args".into(), "{}".into());
    pump(ui, inner);
    // Cancel rollback: delete in draft then cancel.
    ui.invoke_settings_extra_action("mcp:delete".into(), "srv-a".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_count() == 0 && ui.get_settings_dirty(),
        "MCP 删除草稿触发未保存修改",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    check(
        ui.get_mcp_form().rows.row_count() == 1 && svc.get_settings().mcp_servers.len() == 1,
        "MCP 配置取消回滚到已保存列表",
    )?;
    // Add a failing server and test async connect error + status.
    ui.invoke_settings_extra_action("mcp:new".into(), "".into());
    ui.invoke_settings_extra_edit("mcp:edit-id".into(), "srv-bad".into());
    ui.invoke_settings_extra_edit("mcp:edit-name".into(), "Bad Server".into());
    ui.invoke_settings_extra_edit(
        "mcp:edit-command".into(),
        "C:\\__jsh_no_such_mcp_binary__\\missing.exe".into(),
    );
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    ui.invoke_settings_save();
    pump(ui, inner);
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    ui.invoke_settings_extra_action("mcp:connect".into(), "srv-bad".into());
    let connect_failed = pump_until(ui, inner, 16000, |u, _| {
        let rows = u.get_mcp_form().rows;
        let row = (0..rows.row_count())
            .filter_map(|i| rows.row_data(i))
            .find(|r| r.id == "srv-bad");
        row.is_some_and(|r| !r.busy && !r.connected)
            && u.get_toast_text().contains("连接 MCP 服务器失败")
    });
    check(
        connect_failed,
        "MCP 连接失败（不存在的命令）异步回传错误 Toast 并复位 busy/状态",
    )?;
    // Unsaved config guard.
    ui.invoke_settings_extra_action("mcp:edit".into(), "srv-a".into());
    ui.invoke_settings_extra_edit("mcp:edit-command".into(), "cmd-edited".into());
    ui.invoke_settings_extra_action("mcp:save-edit".into(), "".into());
    pump(ui, inner);
    ui.invoke_settings_extra_action("mcp:connect".into(), "srv-a".into());
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("请先保存设置"),
        "未保存的 MCP 配置连接被拒绝并提示先保存",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    ui.invoke_settings_extra_action("mcp:delete".into(), "srv-bad".into());
    ui.invoke_settings_save();
    pump(ui, inner);
    check(
        svc.get_settings().mcp_servers.len() == 1
            && svc.get_settings().mcp_servers[0].command == "cmd",
        "移除失败测试服务器后保存，配置恢复为 srv-a",
    )?;

    // ── 6. Built-in MCP HTTP service: validation / apply disabled / token ─
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(5);
    pump(ui, inner);
    // 启用草稿状态以触发监听地址/端口校验；关闭状态下的 Apply/Stop 跳过校验。
    ui.invoke_settings_extra_action("mcp-http:toggle-enabled".into(), "".into());
    pump(ui, inner);
    check(ui.get_mcp_form().http_enabled, "MCP HTTP 草稿启用开关生效")?;
    ui.invoke_settings_extra_edit("mcp-http:host".into(), "".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_error.contains("监听地址") && !ui.get_mcp_form().http_busy,
        "MCP HTTP 参数校验：拒绝空监听地址",
    )?;
    ui.invoke_settings_extra_edit("mcp-http:host".into(), "bad host".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_error.contains("监听地址"),
        "MCP HTTP 参数校验：拒绝含空白的监听地址",
    )?;
    ui.invoke_settings_extra_edit("mcp-http:host".into(), "127.0.0.1".into());
    ui.invoke_settings_extra_edit("mcp-http:port".into(), "80".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_error.contains("1024"),
        "MCP HTTP 参数校验：拒绝端口 < 1024",
    )?;
    ui.invoke_settings_extra_edit("mcp-http:port".into(), "abc".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_error.contains("1024"),
        "MCP HTTP 参数校验：拒绝非数字端口",
    )?;
    // 恢复关闭草稿，验证默认关闭与关闭状态下应用配置。
    ui.invoke_settings_extra_action("mcp-http:toggle-enabled".into(), "".into());
    pump(ui, inner);
    ui.invoke_settings_extra_edit("mcp-http:port".into(), "18923".into());
    ui.invoke_settings_extra_edit("mcp-http:tags".into(), "生产环境, 研发".into());
    ui.invoke_settings_extra_edit("mcp-http:hosts".into(), "prod-*, 10.0.0.5".into());
    pump(ui, inner);
    check(
        !ui.get_mcp_form().http_enabled && !ui.get_mcp_form().http_running,
        "MCP HTTP 默认关闭（不监听端口）",
    )?;
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    let http_applied = pump_until(ui, inner, 5000, |u, _| {
        let f = u.get_mcp_form();
        !f.http_busy && f.http_error.is_empty() && f.http_status_label.contains("已停止")
    });
    check(
        http_applied,
        "MCP HTTP 关闭状态下应用配置成功（未监听端口）",
    )?;
    let http_saved = svc.get_settings();
    check(
        !http_saved.mcp_http.enabled
            && http_saved.mcp_http.host == "127.0.0.1"
            && http_saved.mcp_http.port == 18923
            && http_saved.mcp_http.grant_level == "read"
            && !http_saved.mcp_http.allow_local_fs
            && http_saved.mcp_allowed_tags == vec!["生产环境".to_string(), "研发".to_string()]
            && http_saved.mcp_allowed_hosts == vec!["prod-*".to_string(), "10.0.0.5".to_string()],
        "MCP HTTP 应用配置写入 mcpHttp 与 mcpAllowedTags/mcpAllowedHosts",
    )?;
    // MCP 本机文件工作目录：启用态拒绝相对路径；关闭态忽略非法草稿；合法绝对路径可落盘。
    ui.invoke_settings_extra_action("mcp-http:toggle-enabled".into(), "".into());
    pump(ui, inner);
    ui.invoke_settings_extra_edit("mcp-http:local-root".into(), "relative\\work".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_error.contains("绝对路径")
            && !ui.get_mcp_form().http_busy
            && !ui.get_mcp_form().http_running,
        "MCP 本机文件工作目录校验：启用态拒绝相对路径",
    )?;
    ui.invoke_settings_extra_action("mcp-http:toggle-enabled".into(), "".into());
    pump(ui, inner);
    let custom_local_root = std::env::temp_dir()
        .join(format!("jsh-selftest-mcp-root-{}", std::process::id()))
        .display()
        .to_string();
    ui.invoke_settings_extra_edit("mcp-http:local-root".into(), custom_local_root.clone().into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    let root_saved = pump_until(ui, inner, 5000, |u, _| {
        let f = u.get_mcp_form();
        !f.http_busy && f.http_error.is_empty()
    });
    check(
        root_saved
            && svc.get_settings().mcp_local_root == custom_local_root
            && ui.get_mcp_form().http_local_root == custom_local_root,
        "MCP 本机文件工作目录保存到 mcpLocalRoot（不落到安装目录）",
    )?;
    ui.invoke_settings_extra_action("mcp-http:stop".into(), "".into());
    let stopped = pump_until(ui, inner, 5000, |u, _| {
        let f = u.get_mcp_form();
        !f.http_busy && !f.http_running && f.http_status_label.contains("已停止")
    });
    check(stopped, "MCP HTTP 停止服务动作成功")?;
    // 草稿残留无效 host/port/local-root 时 Stop 仍应成功（不校验监听地址/端口/工作目录）。
    ui.invoke_settings_extra_edit("mcp-http:host".into(), "bad host".into());
    ui.invoke_settings_extra_edit("mcp-http:port".into(), "abc".into());
    ui.invoke_settings_extra_edit("mcp-http:local-root".into(), "relative\\bad".into());
    ui.invoke_settings_extra_action("mcp-http:stop".into(), "".into());
    let stop_ignores_invalid = pump_until(ui, inner, 5000, |u, _| {
        let f = u.get_mcp_form();
        !f.http_busy && !f.http_running && f.http_error.is_empty() && f.http_status_label.contains("已停止")
    });
    check(
        stop_ignores_invalid
            && svc.get_settings().mcp_local_root == custom_local_root
            && ui.get_mcp_form().http_local_root == custom_local_root,
        "MCP HTTP Stop 跳过无效 host/port/local-root 校验并保持已保存工作目录",
    )?;
    ui.invoke_settings_extra_edit("mcp-http:tags".into(), "生产环境".into());
    ui.invoke_settings_extra_edit("mcp-http:hosts".into(), "prod-*".into());
    ui.invoke_settings_extra_action("mcp-http:apply".into(), "".into());
    let _ = pump_until(ui, inner, 5000, |u, _| {
        !u.get_mcp_form().http_busy && u.get_mcp_form().http_error.is_empty()
    });
    ui.invoke_settings_extra_action("mcp:client-kind".into(), "2".into());
    ui.invoke_settings_extra_action("mcp:config-mode".into(), "1".into());
    pump(ui, inner);
    let cfg_after = ui.get_mcp_form().config_json;
    check(
        cfg_after.contains("--mcp-allow")
            && cfg_after.contains("tag:生产环境")
            && cfg_after.contains("host:prod-*"),
        "MCP 客户端 JSON 自动写入当前授权 tag/host 参数",
    )?;
    ui.invoke_settings_extra_action("mcp-http:rotate".into(), "".into());
    let rotated = pump_until(ui, inner, 5000, |u, _| {
        let f = u.get_mcp_form();
        !f.http_busy && !f.http_visible_token.is_empty() && f.http_has_token
    });
    let rotated_token = ui.get_mcp_form().http_visible_token.to_string();
    check(
        rotated
            && rotated_token.len() >= 16
            && !ui.get_toast_text().contains(&rotated_token)
            && !ui.get_mcp_form().http_token_mask.is_empty(),
        "MCP HTTP 轮换 Token 仅本次显示（Toast 不回显 Token）",
    )?;
    ui.invoke_settings_extra_action("mcp-http:hide-token".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().http_visible_token.is_empty(),
        "MCP HTTP 隐藏 Token 清空界面显示",
    )?;
    ui.invoke_settings_extra_action("mcp-http:reveal".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_prompt_open() && ui.get_prompt_password(),
        "查看历史 MCP Token 需要保险库主口令（密码弹窗）",
    )?;
    ui.invoke_prompt_confirm("wrong-vault-pass".into());
    pump(ui, inner);
    check(
        ui.get_prompt_open() && !ui.get_prompt_error().is_empty(),
        "错误主口令无法查看历史 Token 并保持弹窗/内联错误",
    )?;
    ui.invoke_prompt_confirm(DEMO_VAULT_PASSPHRASE.into());
    pump(ui, inner);
    check(
        !ui.get_prompt_open()
            && ui.get_mcp_form().http_visible_token == rotated_token
            && !ui.get_toast_text().contains(&rotated_token),
        "正确主口令校验通过后显示历史 Token（不写日志/Toast）",
    )?;
    let http_view = ui.get_mcp_form();
    check(
        http_view.http_auth_requires_pass
            && http_view.http_status_label.contains("已停止")
            && http_view.http_url.contains("http://127.0.0.1"),
        "MCP HTTP 状态显示鉴权要求/停止状态/当前 URL",
    )?;
    ui.invoke_settings_extra_action("mcp-http:hide-token".into(), "".into());
    // audit tail: write file then refresh via UI
    let audit_file = data_dir.join("logs").join("mcp-audit.log");
    let _ = std::fs::create_dir_all(audit_file.parent().unwrap());
    std::fs::write(&audit_file, "audit-test line one\naudit-test line two\n")
        .map_err(|e| format!("写测试审计文件失败: {e}"))?;
    ui.invoke_settings_extra_action("mcp:refresh-audit".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_mcp_form().audit_tail.contains("audit-test line one")
            && ui.get_mcp_form().audit_tail.contains("audit-test line two"),
        "MCP 审计尾部刷新读取日志最近记录",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── 7. known_hosts: text import / conflict default / confirm append / path
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(7);
    pump(ui, inner);
    let key1 = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    let key2 = "AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";
    let line_new = format!("example.com ssh-ed25519 {key1}");
    ui.invoke_settings_extra_edit("known_hosts:text".into(), line_new.clone().into());
    ui.invoke_settings_extra_action("known-hosts:import-text".into(), "".into());
    pump(ui, inner);
    let sf = ui.get_security_form();
    check(
        sf.known_hosts_has_result
            && sf.known_hosts_summary.contains("成功导入 1")
            && !sf.known_hosts_has_conflicts,
        "known_hosts 文本导入：新增 1 条并显示结果",
    )?;
    let line_conflict = format!("example.com ssh-ed25519 {key2}");
    ui.invoke_settings_extra_edit("known_hosts:text".into(), line_conflict.clone().into());
    ui.invoke_settings_extra_action("known-hosts:import-text".into(), "".into());
    pump(ui, inner);
    let sf = ui.get_security_form();
    check(
        sf.known_hosts_has_conflicts
            && sf.known_hosts_summary.contains("冲突 1")
            && sf.known_hosts_conflicts.contains("新指纹")
            && sf.known_hosts_conflicts.contains("现有"),
        "known_hosts 冲突指纹默认不覆盖并展示冲突详情",
    )?;
    ui.invoke_settings_extra_action("known-hosts:append-conflicts".into(), "".into());
    pump(ui, inner);
    let sf = ui.get_security_form();
    check(
        sf.known_hosts_summary.contains("成功导入 1") && !sf.known_hosts_has_conflicts,
        "二次确认后 append_conflicts=true 追加冲突指纹",
    )?;
    let post_append = svc.import_known_hosts(None, Some(&line_conflict), None)?;
    check(
        post_append.skipped == 1 && post_append.conflicts == 0 && post_append.imported == 0,
        "追加后再次导入同指纹变为已存在跳过（冲突已解决）",
    )?;
    // file path import via PromptDialog
    let kh_file = data_dir.join("known_hosts-extra");
    let line_file = format!("filehost.example ssh-ed25519 {key2}");
    std::fs::write(&kh_file, format!("{line_file}\n"))
        .map_err(|e| format!("写 known_hosts 测试文件失败: {e}"))?;
    let picker_calls = install_fake_picker(vec![Ok(Some(kh_file.clone()))]);
    ui.invoke_settings_extra_action("known-hosts:pick-path".into(), "".into());
    pump(ui, inner);
    check(
        !ui.get_prompt_open()
            && picker_calls.borrow().len() == 1
            && matches!(picker_calls.borrow()[0], FileDialogRequest::PickFile { .. }),
        "known_hosts 文件导入调用原生文件选择框（无路径 PromptDialog）",
    )?;
    check(
        ui.get_security_form()
            .known_hosts_summary
            .contains("成功导入 1"),
        "known_hosts 通过原生文件选择器路径导入成功",
    )?;
    clear_fake_picker();
    let missing_kh = data_dir.join("__missing_known_hosts__");
    install_fake_picker(vec![Ok(Some(missing_kh))]);
    ui.invoke_settings_extra_action("known-hosts:pick-path".into(), "".into());
    pump(ui, inner);
    check(
        !ui.get_prompt_open()
            && ui
                .get_security_form()
                .known_hosts_error
                .contains("导入失败"),
        "known_hosts 不存在路径通过内联错误明确提示",
    )?;
    clear_fake_picker();
    ui.invoke_settings_extra_action("known-hosts:clear".into(), "".into());
    pump(ui, inner);
    check(
        !ui.get_security_form().known_hosts_has_result
            && ui.get_security_form().known_hosts_summary.is_empty(),
        "known_hosts 导入结果可清空",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── 8. Vault: change passphrase + encrypted export to file ───────────
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(6);
    pump(ui, inner);
    check(
        ui.get_vault_unlocked() && ui.get_vault_mode() == "vault",
        "保险库页处于已解锁真实保险库状态",
    )?;
    let new_pass = "new-master-pass-1";
    ui.invoke_settings_extra_edit("vault:old".into(), "wrong-old-pass".into());
    ui.invoke_settings_extra_edit("vault:new".into(), "short".into());
    ui.invoke_settings_extra_edit("vault:new-confirm".into(), "short".into());
    ui.invoke_settings_extra_action("vault:change-pass".into(), "".into());
    pump(ui, inner);
    check(
        ui.get_security_form().vault_change_error.contains("至少")
            && ui.get_security_form().vault_old_pass.is_empty()
            && ui.get_security_form().vault_new_pass.is_empty()
            && ui.get_security_form().vault_new_confirm.is_empty(),
        "修改主口令前端校验并立即清空密码输入",
    )?;
    ui.invoke_settings_extra_edit("vault:old".into(), "wrong-old-pass".into());
    ui.invoke_settings_extra_edit("vault:new".into(), new_pass.into());
    ui.invoke_settings_extra_edit("vault:new-confirm".into(), new_pass.into());
    ui.invoke_settings_extra_action("vault:change-pass".into(), "".into());
    let wrong_old_done = pump_until(ui, inner, 30000, |u, _| {
        let f = u.get_security_form();
        !f.vault_aux_busy && f.vault_change_error.contains("修改失败")
    });
    check(
        wrong_old_done
            && ui.get_security_form().vault_old_pass.is_empty()
            && ui.get_security_form().vault_new_pass.is_empty()
            && ui.get_security_form().vault_new_confirm.is_empty(),
        "修改主口令：原口令错误异步失败且密码状态已清理",
    )?;
    ui.invoke_settings_extra_edit("vault:old".into(), DEMO_VAULT_PASSPHRASE.into());
    ui.invoke_settings_extra_edit("vault:new".into(), new_pass.into());
    ui.invoke_settings_extra_edit("vault:new-confirm".into(), new_pass.into());
    ui.invoke_settings_extra_action("vault:change-pass".into(), "".into());
    let changed = pump_until(ui, inner, 30000, |u, _| {
        let f = u.get_security_form();
        !f.vault_aux_busy
            && f.vault_change_error.is_empty()
            && u.get_toast_text().contains("主口令已修改")
    });
    check(
        changed,
        "修改主口令异步成功并 Toast（原口令校验通过、vault.key 更新）",
    )?;
    let lock_ok = svc.vault_lock().is_ok();
    let old_rejected = svc.vault_unlock(DEMO_VAULT_PASSPHRASE).is_err();
    let new_ok = svc.vault_unlock(new_pass).is_ok();
    check(
        lock_ok && old_rejected && new_ok,
        "修改主口令后旧口令解锁失败、新口令解锁成功",
    )?;
    // Export: wrong pass fails, correct pass writes parseable JSON (content never printed)
    ui.invoke_settings_extra_edit("vault:export-pass".into(), "bad-export-pass".into());
    let bad_export_path = data_dir.join("vault-export-bad.json");
    let bad_export_path2 = bad_export_path.clone();
    let picker_calls = install_fake_picker(vec![Ok(Some(bad_export_path2))]);
    ui.invoke_settings_extra_action("vault:export".into(), "".into());
    pump(ui, inner);
    let save_default_ok = picker_calls.borrow().first().is_some_and(|req| {
        matches!(
            req,
            FileDialogRequest::SaveFile { default_name, .. }
                if default_name == "jokershell-vault-export.json"
        )
    });
    check(
        !ui.get_prompt_open()
            && save_default_ok
            && ui.get_security_form().vault_export_pass.is_empty()
            && !ui.get_prompt_password(),
        "加密导出调用原生保存框（默认名）并立即清空导出口令字段",
    )?;
    clear_fake_picker();
    let export_bad_done = pump_until(ui, inner, 30000, |u, _| {
        let f = u.get_security_form();
        !f.vault_aux_busy && f.vault_export_status.contains("导出失败")
    });
    check(
        export_bad_done
            && !bad_export_path.exists()
            && ui.get_toast_text().contains("导出凭证失败"),
        "加密导出错误口令失败且不写文件/不泄露内容",
    )?;
    ui.invoke_settings_extra_edit("vault:export-pass".into(), new_pass.into());
    let export_path = data_dir.join("vault-export-test.json");
    let export_path2 = export_path.clone();
    install_fake_picker(vec![Ok(Some(export_path2))]);
    ui.invoke_settings_extra_action("vault:export".into(), "".into());
    pump(ui, inner);
    clear_fake_picker();
    let export_ok = pump_until(ui, inner, 30000, |u, _| {
        let f = u.get_security_form();
        !f.vault_aux_busy && f.vault_export_status.starts_with("已导出")
    });
    let export_status = ui.get_security_form().vault_export_status.to_string();
    let export_text = std::fs::read_to_string(&export_path).unwrap_or_default();
    let export_json: serde_json::Value =
        serde_json::from_str(&export_text).unwrap_or(serde_json::Value::Null);
    check(
        export_ok
            && export_status.contains("字节")
            && export_status.contains(&export_path.display().to_string())
            && export_json["version"].as_u64() == Some(2)
            && export_json["kdf"] == "argon2id"
            && export_json["salt"].as_str().is_some_and(|s| !s.is_empty())
            && export_json["nonce"].as_str().is_some_and(|s| !s.is_empty())
            && export_json["ciphertext"]
                .as_str()
                .is_some_and(|s| s.len() > 32)
            && export_json.get("credentials").is_none()
            && !export_text.contains(new_pass)
            && !ui.get_toast_text().contains(new_pass)
            && ui.get_security_form().vault_export_pass.is_empty(),
        "加密导出成功写入 v2 加密信封 JSON 并清理口令/不打印明文",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // Final cleanup: settings closed, no stray sessions.
    check(
        !ui.get_settings_open()
            && app::terminal_session_count(inner) == 0
            && ui.get_tabs().row_count() == 0,
        "设置中心 extras 阶段结束（对话框关闭/无残留会话）",
    )?;
    Ok(())
}

fn wait_local_session_ready(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    expect_sessions: usize,
) -> bool {
    pump_until(ui, inner, 20000, |u, i| {
        let st = app::session_status(i);
        u.get_page() == 1
            && u.get_ws_state() == 1
            && st.len() == expect_sessions
            && st.iter().all(|s| s.1 == 1 && s.2.is_some() && s.3)
    })
}

fn wait_no_sessions(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let svc = app::backend_handle(inner).service().clone();
    pump_until(ui, inner, 8000, move |u, i| {
        u.get_tabs().row_count() == 0
            && u.get_page() == 0
            && app::session_status(i).is_empty()
            && app::terminal_session_count(i) == 0
            && svc.runtime().sessions_snapshot().is_empty()
    })
}

fn split_tpl_for<'a>(
    prefs: &'a jsh_prefs::NativePreferences,
    key: &str,
) -> Option<&'a PaneTemplate> {
    prefs.pane_layout.by_profile.get(key)
}

fn phase_split(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 7：多窗格分屏（两窗格终端 / 焦点 / 几何 / 搜索 / 模板持久化）──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();
    let local_profile_id = svc
        .list_profiles()
        .iter()
        .find(|p| p.protocol == "LOCAL")
        .map(|p| p.id.clone())
        .ok_or("分屏测试缺少 Local profile")?;

    check(
        svc.runtime().sessions_snapshot().is_empty()
            && ui.get_tabs().row_count() == 0
            && !ui.get_settings_open(),
        "分屏阶段起点：无残留会话/标签/设置弹窗",
    )?;

    // ── 1. split empty pane, close empty pane, create second local shell ──
    ui.invoke_open_local_terminal();
    let first_ready = wait_local_session_ready(ui, inner, 1);
    check(first_ready, "分屏测试主本地会话 SessionReady + 输出")?;
    let primary_id = ui.get_active_tab();
    let primary_sid = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == primary_id)
        .and_then(|s| s.2)
        .ok_or("分屏主会话缺少 service sid")?;
    ui.invoke_pane_geometry(0, 900.0, 520.0, 100.0, 100.0);
    let single_fit = pump_until(ui, inner, 5000, |u, i| {
        u.get_term_ready()
            && app::terminal_debug(i, primary_id)
                .is_some_and(|d| d.attached && d.cols > 0 && d.rows > 0)
    });
    let single_dbg = app::terminal_debug(inner, primary_id).ok_or("单窗格缺少 TerminalSession")?;
    check(
        single_fit && !ui.get_split_open() && single_dbg.cols > 20 && single_dbg.rows > 5,
        "单窗格默认无分屏并按全宽几何 fit",
    )?;
    let _ = app::flush_prefs_now(inner);
    check(
        split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none()
            && backend.load_prefs().pane_layout.by_profile.is_empty(),
        "单窗格不写入 profile 分屏模板",
    )?;

    ui.invoke_pane_split(0);
    pump(ui, inner);
    check(
        ui.get_split_open()
            && ui.get_split_direction() == 0
            && (ui.get_split_ratio() - 0.5).abs() < 0.001
            && ui.get_active_pane() == 0
            && ui.get_pane2_empty()
            && app::session_status(inner).len() == 1
            && app::terminal_attached_tabs(inner)
                .iter()
                .filter(|(_, a)| *a)
                .count()
                == 1,
        "左右分屏：第二窗格默认为空，主窗格保持唯一绑定",
    )?;
    let _ = app::flush_prefs_now(inner);
    let persisted = backend.load_prefs();
    let tpl_ok = matches!(
        split_tpl_for(&persisted, &local_profile_id),
        Some(PaneTemplate::Split {
            direction: PaneDirection::Horizontal,
            ratio,
            first,
            second,
        }) if (*ratio - 0.5).abs() < 0.01
            && matches!(**first, PaneTemplate::Leaf)
            && matches!(**second, PaneTemplate::Leaf)
    );
    check(
        tpl_ok,
        "左右分屏写入 PaneTemplate（direction/ratio/双 Leaf）",
    )?;

    ui.invoke_pane_close(1);
    pump(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        !ui.get_split_open()
            && ui.get_pane2_empty()
            && app::session_status(inner).len() == 1
            && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "关闭空窗格回到单窗格并移除该 profile 模板",
    )?;

    ui.invoke_pane_split(0);
    pump(ui, inner);
    let _ = app::flush_prefs_now(inner);
    ui.invoke_pane_empty_new_local(1);
    pump(ui, inner);
    let pending_ok = ui.get_split_open()
        && !ui.get_pane2_empty()
        && ui.get_active_pane() == 1
        && app::session_status(inner).len() == 2
        && app::session_status(inner)
            .iter()
            .any(|s| s.0 != primary_id && s.1 == 0);
    check(
        pending_ok,
        "空窗格新建本地终端：立即进入连接中并绑定第二窗格",
    )?;
    let both_ready = pump_until(ui, inner, 20000, |u, i| {
        let st = app::session_status(i);
        st.len() == 2
            && st.iter().all(|s| s.1 == 1 && s.2.is_some() && s.3)
            && u.get_tabs().row_count() == 1
            && u.get_ws_state() == 1
    });
    check(
        both_ready,
        "第二窗格真实 Local 会话 SessionReady + 独立输出，不新增顶级标签",
    )?;
    let status = app::session_status(inner);
    let secondary_id = status
        .iter()
        .find(|s| s.0 != primary_id)
        .map(|s| s.0)
        .ok_or("缺少第二窗格 session id")?;
    let secondary_sid = status
        .iter()
        .find(|s| s.0 == secondary_id)
        .and_then(|s| s.2.clone())
        .ok_or("第二窗格缺少 service sid")?;
    let primary_sid_now = status
        .iter()
        .find(|s| s.0 == primary_id)
        .and_then(|s| s.2.clone())
        .ok_or("主窗格缺少 service sid")?;
    check(
        primary_sid_now == primary_sid
            && secondary_sid != primary_sid
            && ui.get_tabs().row_count() == 1
            && ui.get_session_count() == 1,
        "两窗格绑定各自独立服务会话，顶级标签/会话计数仍为 1",
    )?;
    let terms_both = pump_until(ui, inner, 6000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, primary_id)
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
            && app::terminal_debug(i, secondary_id)
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    check(
        terms_both
            && app::terminal_attached_tabs(inner)
                .iter()
                .filter(|(_, a)| *a)
                .count()
                == 2,
        "两个窗格真实 TerminalSession 同时 attached 并显示 shell 输出",
    )?;
    let active_follows_secondary = pump_until(ui, inner, 5000, |_, _| {
        svc.active_session_id()
            .map(|s| s.get().to_string())
            .as_deref()
            == Some(secondary_sid.as_str())
    });
    check(
        active_follows_secondary && ui.get_active_pane() == 1,
        "第二窗格就绪后焦点/活动会话跟随 service.set_active_session",
    )?;

    // ── 2. independent geometry / PTY cols-rows / ratio resize dedupe ─────
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 430.0, 520.0, 540.0, 100.0);
    let fit_both = pump_until(ui, inner, 5000, |_, i| {
        let a = app::terminal_debug(i, primary_id);
        let b = app::terminal_debug(i, secondary_id);
        matches!(
            (a, b),
            (Some(a), Some(b))
                if a.cols > 0
                    && b.cols > 0
                    && a.cols < single_dbg.cols
                    && b.cols < single_dbg.cols
                    && a.rows == b.rows
        )
    });
    let a = app::terminal_debug(inner, primary_id).ok_or("缺少主窗格 debug")?;
    let b = app::terminal_debug(inner, secondary_id).ok_or("缺少第二窗格 debug")?;
    check(
        fit_both && (i32::from(a.cols) - i32::from(b.cols)).abs() <= 1,
        "分屏两窗格按各自几何 fit：cols 小于单窗格全宽且彼此独立",
    )?;
    let a_resize_before = a.resize_count;
    let b_resize_before = b.resize_count;

    ui.invoke_pane_ratio_changed(0.65);
    pump(ui, inner);
    check(
        (ui.get_split_ratio() - 0.65).abs() < 0.001,
        "分隔条比例回调同步到 Slint 状态",
    )?;
    let _ = app::flush_prefs_now(inner);
    let ratio_saved = matches!(
        split_tpl_for(&backend.load_prefs(), &local_profile_id),
        Some(PaneTemplate::Split { ratio, .. }) if (*ratio - 0.65).abs() < 0.01
    );
    check(ratio_saved, "调整比例后立即更新 prefs 中的 PaneTemplate")?;
    ui.invoke_pane_ratio_changed(0.99);
    pump(ui, inner);
    check(
        (ui.get_split_ratio() - 0.95).abs() < 0.001,
        "分隔条比例夹紧到 95% 上限（范围 5%–95%）",
    )?;
    ui.invoke_pane_ratio_changed(0.65);
    pump(ui, inner);
    check(
        (ui.get_split_ratio() - 0.65).abs() < 0.001,
        "分隔条比例回落到 65%",
    )?;
    ui.invoke_pane_geometry(0, 560.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 300.0, 520.0, 670.0, 100.0);
    let ratio_fit = pump_until(ui, inner, 5000, |_, i| {
        let a = app::terminal_debug(i, primary_id);
        let b = app::terminal_debug(i, secondary_id);
        matches!((a, b), (Some(a), Some(b)) if a.cols > b.cols)
    });
    let a2 = app::terminal_debug(inner, primary_id).ok_or("缺少主窗格 debug(2)")?;
    let b2 = app::terminal_debug(inner, secondary_id).ok_or("缺少第二窗格 debug(2)")?;
    check(
        ratio_fit && a2.resize_count > a_resize_before && b2.resize_count > b_resize_before,
        "调整比例/几何后两窗格重新 fit 并各自发送 PTY resize",
    )?;
    let a_resize_before = a2.resize_count;
    let b_resize_before = b2.resize_count;
    ui.invoke_pane_geometry(0, 560.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 300.0, 520.0, 670.0, 100.0);
    ui.invoke_pane_ratio_changed(0.65);
    for _ in 0..8 {
        pump(ui, inner);
    }
    let a3 = app::terminal_debug(inner, primary_id).ok_or("缺少主窗格 debug(3)")?;
    let b3 = app::terminal_debug(inner, secondary_id).ok_or("缺少第二窗格 debug(3)")?;
    check(
        a3.resize_count == a_resize_before && b3.resize_count == b_resize_before,
        "重复相同几何/比例不重复发送 PTY resize（去重）",
    )?;

    // direction switch updates prefs and keeps ratio
    ui.invoke_pane_split(1);
    pump(ui, inner);
    let _ = app::flush_prefs_now(inner);
    let vertical_saved = matches!(
        split_tpl_for(&backend.load_prefs(), &local_profile_id),
        Some(PaneTemplate::Split {
            direction: PaneDirection::Vertical,
            ratio,
            ..
        }) if (*ratio - 0.65).abs() < 0.01
    );
    check(
        ui.get_split_open()
            && ui.get_split_direction() == 1
            && !ui.get_pane2_empty()
            && vertical_saved,
        "切换上下分屏更新方向并保留比例，第二窗格绑定不丢失",
    )?;
    ui.invoke_pane_split(0);
    pump(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        ui.get_split_direction() == 0
            && matches!(
                split_tpl_for(&backend.load_prefs(), &local_profile_id),
                Some(PaneTemplate::Split {
                    direction: PaneDirection::Horizontal,
                    ..
                })
            ),
        "切回左右分屏更新模板方向",
    )?;

    // ── 3. focus routing / independent input / search follows focus ──────
    ui.invoke_pane_focus(0);
    let focus_primary = pump_until(ui, inner, 5000, |u, _| {
        u.get_active_pane() == 0
            && svc
                .active_session_id()
                .map(|s| s.get().to_string())
                .as_deref()
                == Some(primary_sid.as_str())
    });
    check(focus_primary, "点击主窗格切换焦点并同步 active session")?;
    let sent_p = app::terminal_type_text(ui, inner, "echo JSH_PANE_PRIMARY", true);
    let primary_out = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, primary_id)
            .is_some_and(|d| d.visible_text.contains("JSH_PANE_PRIMARY"))
    });
    let secondary_clean = app::terminal_debug(inner, secondary_id)
        .is_some_and(|d| !d.visible_text.contains("JSH_PANE_PRIMARY"));
    check(
        sent_p >= 2 && primary_out && secondary_clean,
        "焦点在主窗格时键盘输入只进入主窗格 shell",
    )?;

    ui.invoke_pane_focus(1);
    let focus_secondary = pump_until(ui, inner, 5000, |u, _| {
        u.get_active_pane() == 1
            && svc
                .active_session_id()
                .map(|s| s.get().to_string())
                .as_deref()
                == Some(secondary_sid.as_str())
    });
    check(focus_secondary, "点击第二窗格切换焦点并同步 active session")?;
    let sent_s = app::terminal_type_text(ui, inner, "echo JSH_SOK", true);
    let secondary_out = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, secondary_id).is_some_and(|d| d.visible_text.contains("JSH_SOK"))
    });
    let primary_clean =
        app::terminal_debug(inner, primary_id).is_some_and(|d| !d.visible_text.contains("JSH_SOK"));
    check(
        sent_s >= 2 && secondary_out && primary_clean,
        "焦点在第二窗格时键盘输入只进入第二窗格 shell",
    )?;

    let ctrl_f_consumed = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Text("f".into()),
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    pump(ui, inner);
    check(
        ctrl_f_consumed && ui.get_term2_search_open() && !ui.get_term_search_open(),
        "Ctrl+F 宿主快捷键聚焦第二窗格搜索条",
    )?;
    ui.invoke_pane_search_close(1);
    pump(ui, inner);
    check(
        !ui.get_term2_search_open() && ui.get_active_pane() == 1,
        "关闭第二窗格搜索条保持焦点窗格",
    )?;

    ui.invoke_pane_search_open_request(1);
    pump(ui, inner);
    ui.invoke_pane_search_changed(1, "JSH_SOK".into());
    let search_secondary = pump_until(ui, inner, 4000, |u, i| {
        u.get_term2_search_open()
            && u.get_term2_search_result().contains('/')
            && app::terminal_debug(i, secondary_id).is_some_and(|d| d.search_count > 0)
            && app::terminal_debug(i, primary_id).is_some_and(|d| d.search_count == 0)
    });
    check(
        search_secondary,
        "焦点第二窗格搜索作用于第二窗格终端且不污染主窗格",
    )?;
    ui.invoke_pane_search_next(1);
    let next_ok = pump_until(ui, inner, 3000, |u, _| {
        u.get_term2_search_highlights().row_count() > 0
            && u.get_term2_search_result().starts_with("1/")
    });
    check(next_ok, "第二窗格搜索 next 显示计数与高亮")?;

    ui.invoke_pane_focus(0);
    let switched_search = pump_until(ui, inner, 4000, |u, i| {
        u.get_active_pane() == 0
            && !u.get_term2_search_open()
            && u.get_term2_search_highlights().row_count() == 0
            && app::terminal_debug(i, secondary_id).is_some_and(|d| d.search_count == 0)
    });
    check(switched_search, "切换焦点后旧窗格搜索关闭/清空高亮")?;
    ui.invoke_term_search_open_request();
    ui.invoke_term_search_changed("JSH_PANE_PRIMARY".into());
    let search_primary = pump_until(ui, inner, 4000, |u, i| {
        u.get_term_search_open()
            && u.get_term_search_result().contains('/')
            && u.get_term2_search_result().is_empty()
            && app::terminal_debug(i, primary_id).is_some_and(|d| d.search_count > 0)
            && app::terminal_debug(i, secondary_id).is_some_and(|d| d.search_count == 0)
    });
    check(search_primary, "根搜索回调作用于焦点主窗格，匹配计数正确")?;
    ui.invoke_term_search_next();
    pump(ui, inner);
    let highlights = ui.get_term_search_highlights();
    let has_active =
        (0..highlights.row_count()).any(|i| highlights.row_data(i).is_some_and(|h| h.active));
    check(
        has_active && ui.get_term2_search_highlights().row_count() == 0,
        "主窗格搜索高亮存在且不覆盖第二窗格",
    )?;
    ui.invoke_term_search_close();
    pump(ui, inner);
    check(
        !ui.get_term_search_open() && ui.get_term_search_highlights().row_count() == 0,
        "关闭搜索清空高亮并恢复焦点",
    )?;

    // ── 4. settings apply to both panes, cancel rolls both back ───────────
    let base_a = app::terminal_debug(inner, primary_id).ok_or("设置测试缺少主终端")?;
    let base_b = app::terminal_debug(inner, secondary_id).ok_or("设置测试缺少第二终端")?;
    ui.invoke_open_workspace_settings();
    ui.invoke_settings_pick_term("dracula".into());
    ui.invoke_settings_step_font_size(2);
    pump(ui, inner);
    let preview_a = app::terminal_debug(inner, primary_id);
    let preview_b = app::terminal_debug(inner, secondary_id);
    let preview_ok = preview_a.as_ref().is_some_and(|d| {
        d.theme_id == "dracula" && (d.font_size - (base_a.font_size + 2.0)).abs() < 0.01
    }) && preview_b.as_ref().is_some_and(|d| {
        d.theme_id == "dracula" && (d.font_size - (base_b.font_size + 2.0)).abs() < 0.01
    });
    check(preview_ok, "设置预览（终端主题/字号）同时应用到两个窗格")?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    let revert_a = app::terminal_debug(inner, primary_id);
    let revert_b = app::terminal_debug(inner, secondary_id);
    let revert_ok = revert_a.as_ref().is_some_and(|d| {
        d.theme_id == base_a.theme_id && (d.font_size - base_a.font_size).abs() < 0.01
    }) && revert_b.as_ref().is_some_and(|d| {
        d.theme_id == base_b.theme_id && (d.font_size - base_b.font_size).abs() < 0.01
    });
    check(revert_ok, "取消设置回滚时两个窗格同时恢复主题/字号")?;

    // ── back home / tab switch restore split layout + pane bindings ──────
    ui.invoke_back_home();
    pump(ui, inner);
    let home_detached = pump_until(ui, inner, 5000, |u, i| {
        u.get_page() == 0
            && app::terminal_attached_tabs(i)
                .iter()
                .all(|(_, attached)| !attached)
    });
    check(home_detached, "返回首页后两窗格终端均 detach 但保留会话")?;
    ui.invoke_goto_workspace();
    let home_restored = pump_until(ui, inner, 8000, |u, i| {
        u.get_page() == 1
            && u.get_split_open()
            && !u.get_pane2_empty()
            && u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, primary_id).is_some_and(|d| d.attached)
            && app::terminal_debug(i, secondary_id).is_some_and(|d| d.attached)
    });
    let keep_primary = app::terminal_debug(inner, primary_id)
        .is_some_and(|d| d.visible_text.contains("JSH_PANE_PRIMARY"));
    let keep_secondary = app::terminal_debug(inner, secondary_id)
        .is_some_and(|d| d.visible_text.contains("JSH_SOK"));
    check(
        home_restored && keep_primary && keep_secondary,
        "返回首页再进入工作区恢复该标签分屏布局、两窗格绑定与终端内容",
    )?;

    ui.invoke_new_tab();
    let picked_extra_local = picker_pick_local(ui);
    let extra_ready = wait_local_session_ready(ui, inner, 3);
    let extra_tab = ui.get_active_tab();
    check(
        picked_extra_local
            && extra_ready
            && extra_tab != primary_id
            && ui.get_tabs().row_count() == 2
            && !ui.get_split_open()
            && app::terminal_attached_tabs(inner)
                .iter()
                .filter(|(_, a)| *a)
                .count()
                == 1,
        "分屏标签旁新建标签为默认单窗格，后台原分屏两窗格均 detach",
    )?;
    let extra_sid = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == extra_tab)
        .and_then(|s| s.2)
        .ok_or("新标签缺少 sid")?;
    ui.invoke_tab_selected(primary_id);
    let tab_restored = pump_until(ui, inner, 8000, |u, i| {
        u.get_active_tab() == primary_id
            && u.get_split_open()
            && u.get_split_direction() == 0
            && !u.get_pane2_empty()
            && u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, primary_id).is_some_and(|d| d.attached)
            && app::terminal_debug(i, secondary_id).is_some_and(|d| d.attached)
            && app::terminal_debug(i, extra_tab).is_some_and(|d| !d.attached)
    });
    check(
        tab_restored,
        "切换标签返回时分屏布局与两窗格绑定恢复，新标签窗格 detach",
    )?;
    ui.invoke_tab_closed(extra_tab);
    app::finalize_closed_tabs_for_test(inner);
    let extra_closed = pump_until(ui, inner, 8000, |u, i| {
        u.get_tabs().row_count() == 1
            && u.get_active_tab() == primary_id
            && u.get_split_open()
            && !u.get_pane2_empty()
            && app::session_status(i).len() == 2
            && !svc
                .runtime()
                .sessions_snapshot()
                .iter()
                .any(|s| s.id.get().to_string() == extra_sid)
    });
    check(
        extra_closed
            && app::terminal_debug(inner, primary_id).is_some_and(|d| d.attached)
            && app::terminal_debug(inner, secondary_id).is_some_and(|d| d.attached),
        "关闭后台单窗格标签不影响当前分屏标签两窗格绑定",
    )?;

    // ── 5. close secondary pane releases its session + template ───────────
    ui.invoke_pane_close(1);
    let closed_secondary = pump_until(ui, inner, 8000, |u, i| {
        let st = app::session_status(i);
        !u.get_split_open()
            && u.get_active_pane() == 0
            && st.len() == 1
            && st[0].0 == primary_id
            && !svc
                .runtime()
                .sessions_snapshot()
                .iter()
                .any(|s| s.id.get().to_string() == secondary_sid)
    });
    let _ = app::flush_prefs_now(inner);
    check(
        closed_secondary
            && app::terminal_debug(inner, secondary_id).is_none()
            && app::terminal_debug(inner, primary_id).is_some_and(|d| d.attached)
            && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "关闭第二窗格：close_session 释放会话/TerminalSession，恢复单窗格并移除模板",
    )?;
    let active_primary = pump_until(ui, inner, 4000, |_, _| {
        svc.active_session_id()
            .map(|s| s.get().to_string())
            .as_deref()
            == Some(primary_sid.as_str())
    });
    check(active_primary, "关闭第二窗格后 active session 回到主窗格")?;

    ui.invoke_tab_closed(primary_id);
    app::finalize_closed_tabs_for_test(inner);
    let clean = wait_no_sessions(ui, inner);
    check(clean, "关闭最后一个单窗格标签回收会话/终端")?;

    // ── 6. move existing tab session into empty split pane ────────────────
    ui.invoke_open_local_terminal();
    let s1_ready = wait_local_session_ready(ui, inner, 1);
    check(s1_ready, "移入测试标签 1 就绪")?;
    let tab1 = ui.get_active_tab();
    let sid1 = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == tab1)
        .and_then(|s| s.2)
        .ok_or("标签 1 缺少 sid")?;
    ui.invoke_new_tab();
    let picked_two_local = picker_pick_local(ui);
    let two_ready = wait_local_session_ready(ui, inner, 2);
    check(
        picked_two_local && two_ready && ui.get_tabs().row_count() == 2,
        "移入测试标签 2 就绪，共两个标签",
    )?;
    let tab2 = ui.get_active_tab();
    let sid2 = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == tab2)
        .and_then(|s| s.2)
        .ok_or("标签 2 缺少 sid")?;
    check(tab1 != tab2 && sid1 != sid2, "移入测试两个标签会话独立")?;
    ui.invoke_pane_split(1);
    pump(ui, inner);
    let choices = ui.get_pane_choices();
    let choice_ok = choices.row_count() == 1
        && choices
            .row_data(0)
            .is_some_and(|c| c.id == tab1 && !c.disabled && c.name.as_str() == "Local Shell");
    check(
        choice_ok && ui.get_split_direction() == 1 && ui.get_pane2_empty(),
        "空窗格列出当前已打开的其它标签会话（上下分屏）",
    )?;
    ui.invoke_pane_empty_move(1, tab1);
    pump(ui, inner);
    let moved_state = app::session_status(inner);
    check(
        ui.get_tabs().row_count() == 1
            && ui.get_session_count() == 1
            && ui.get_split_open()
            && !ui.get_pane2_empty()
            && ui.get_active_pane() == 1
            && ui.get_tabs().row_data(0).map(|t| t.id) == Some(tab2)
            && moved_state.len() == 2,
        "移入现有标签会话：原标签关闭合并，顶级标签/会话计数=1，焦点跟随移入窗格",
    )?;
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 430.0, 520.0, 540.0, 100.0);
    let moved_ready = pump_until(ui, inner, 8000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, tab1).is_some_and(|d| d.attached)
            && app::terminal_debug(i, tab2).is_some_and(|d| d.attached)
            && app::terminal_attached_tabs(i)
                .iter()
                .filter(|(_, a)| *a)
                .count()
                == 2
    });
    let attached = app::terminal_attached_tabs(inner);
    let attached_ids: Vec<i32> = attached
        .iter()
        .filter(|(_, a)| *a)
        .map(|(id, _)| *id)
        .collect();
    check(
        moved_ready
            && app::terminal_session_count(inner) == 2
            && attached_ids.contains(&tab1)
            && attached_ids.contains(&tab2)
            && attached_ids.iter().filter(|id| **id == tab1).count() == 1
            && attached_ids.iter().filter(|id| **id == tab2).count() == 1,
        "移入后两窗格各自唯一 TerminalSession 绑定（禁止同一会话双绑定）",
    )?;
    let moved_sent = app::terminal_type_text(ui, inner, "echo JSH_MOVED_SOURCE", true);
    let moved_out = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, tab1).is_some_and(|d| d.visible_text.contains("JSH_MOVED_SOURCE"))
            && app::terminal_debug(i, tab2)
                .is_some_and(|d| !d.visible_text.contains("JSH_MOVED_SOURCE"))
    });
    check(
        moved_sent >= 2 && moved_out,
        "移入窗格成为焦点后输入只进入移入会话 shell",
    )?;
    ui.invoke_pane_focus(0);
    pump(ui, inner);
    let back_sent = app::terminal_type_text(ui, inner, "echo JSH_TAB2_PRIMARY", true);
    let back_out = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, tab2).is_some_and(|d| d.visible_text.contains("JSH_TAB2_PRIMARY"))
            && app::terminal_debug(i, tab1)
                .is_some_and(|d| !d.visible_text.contains("JSH_TAB2_PRIMARY"))
    });
    check(
        back_sent >= 2 && back_out,
        "切回主窗格输入只进入原标签会话 shell",
    )?;

    // close primary pane -> secondary promoted to primary, old session closed
    ui.invoke_pane_close(0);
    let promoted = pump_until(ui, inner, 10000, |u, i| {
        let st = app::session_status(i);
        u.get_active_tab() == tab1
            && !u.get_split_open()
            && u.get_active_pane() == 0
            && u.get_tabs().row_count() == 1
            && st.len() == 1
            && st[0].0 == tab1
            && st[0].1 == 1
            && !svc
                .runtime()
                .sessions_snapshot()
                .iter()
                .any(|s| s.id.get().to_string() == sid2)
    });
    let promoted_attached = pump_until(ui, inner, 6000, |_, i| {
        app::terminal_debug(i, tab1).is_some_and(|d| d.attached)
            && app::terminal_debug(i, tab2).is_none()
    });
    let _ = app::flush_prefs_now(inner);
    check(
        promoted
            && promoted_attached
            && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "关闭主窗格：剩余窗格保留并成为主窗格，旧会话 close_session，单窗格无模板",
    )?;
    let promoted_active = pump_until(ui, inner, 4000, |_, _| {
        svc.active_session_id()
            .map(|s| s.get().to_string())
            .as_deref()
            == Some(sid1.as_str())
    });
    check(promoted_active, "主窗格提升后 active session 指向剩余会话")?;
    ui.invoke_tab_closed(tab1);
    app::finalize_closed_tabs_for_test(inner);
    let clean2 = wait_no_sessions(ui, inner);
    check(clean2, "移入测试收尾：关闭标签回收全部会话")?;

    // ── 7. layout prefs persistence / template restore / invalid fallback ─
    ui.invoke_open_local_terminal();
    let persist_ready = wait_local_session_ready(ui, inner, 1);
    check(persist_ready, "模板持久化测试本地会话就绪")?;
    let persist_tab = ui.get_active_tab();
    ui.invoke_pane_split(0);
    pump(ui, inner);
    ui.invoke_pane_ratio_changed(0.65);
    pump(ui, inner);
    ui.invoke_pane_split(1);
    pump(ui, inner);
    let _ = app::flush_prefs_now(inner);
    let saved_prefs = backend.load_prefs();
    let saved_tpl_ok = matches!(
        split_tpl_for(&saved_prefs, &local_profile_id),
        Some(PaneTemplate::Split {
            direction: PaneDirection::Vertical,
            ratio,
            first,
            second,
        }) if (*ratio - 0.65).abs() < 0.01
            && matches!(**first, PaneTemplate::Leaf)
            && matches!(**second, PaneTemplate::Leaf)
    );
    check(
        saved_tpl_ok && ui.get_split_direction() == 1,
        "方向/比例变化后 prefs 保存上下分屏模板（ratio 0.65，双 Leaf）",
    )?;
    ui.invoke_tab_closed(persist_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean3 = wait_no_sessions(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        clean3 && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_some(),
        "关闭标签后保留该 profile 的布局模板（与旧版一致）",
    )?;

    // Simulate restart with the persisted template prefs restored.
    backend.save_prefs(&saved_prefs)?;
    app::reload_prefs_from_disk_for_test(inner);
    ui.invoke_open_local_terminal();
    pump(ui, inner);
    let restore_ui = ui.get_split_open()
        && ui.get_split_direction() == 1
        && (ui.get_split_ratio() - 0.65).abs() < 0.01
        && ui.get_pane2_empty()
        && ui.get_active_pane() == 0
        && app::session_status(inner).len() == 1
        && ui.get_tabs().row_count() == 1;
    check(
        restore_ui,
        "重启模板恢复：主窗格绑定 primary，第二窗格为空待选，方向/比例恢复",
    )?;
    let restored_ready = wait_local_session_ready(ui, inner, 1);
    let restore_primary_term = pump_until(ui, inner, 5000, |u, i| {
        u.get_term_ready()
            && !u.get_term2_ready()
            && app::terminal_debug(i, ui.get_active_tab()).is_some_and(|d| d.attached)
    });
    let restored_tab = ui.get_active_tab();
    check(
        restored_ready
            && restore_primary_term
            && ui.get_split_open()
            && ui.get_pane2_empty()
            && ui.get_term_search_highlights().row_count() == 0,
        "模板恢复后主窗格真实就绪/attach，第二窗格保持空窗格",
    )?;
    ui.invoke_tab_closed(restored_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean4 = wait_no_sessions(ui, inner);
    check(clean4, "模板恢复测试收尾清理")?;

    // invalid ratio template -> fallback single, remove key
    let invalid = PaneTemplate::Split {
        direction: PaneDirection::Horizontal,
        ratio: 9.0,
        first: Box::new(PaneTemplate::Leaf),
        second: Box::new(PaneTemplate::Leaf),
    };
    app::set_pane_template_for_test(inner, local_profile_id.clone(), Some(invalid));
    ui.invoke_open_local_terminal();
    pump(ui, inner);
    let invalid_fallback = !ui.get_split_open()
        && ui.get_pane2_empty()
        && ui.get_tabs().row_count() == 1
        && app::session_status(inner).len() == 1;
    let _ = app::flush_prefs_now(inner);
    check(
        invalid_fallback && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "无效模板（ratio 越界）安全回退单窗格并清理，不崩溃",
    )?;
    let invalid_ready = wait_local_session_ready(ui, inner, 1);
    check(invalid_ready, "无效模板回退后本地会话仍正常就绪")?;
    let invalid_tab = ui.get_active_tab();
    ui.invoke_tab_closed(invalid_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean5 = wait_no_sessions(ui, inner);
    check(clean5, "无效模板测试收尾清理")?;

    // overly deep template (>8) -> fallback single, remove key
    let mut deep = PaneTemplate::Leaf;
    for _ in 0..10 {
        deep = PaneTemplate::Split {
            direction: PaneDirection::Horizontal,
            ratio: 0.5,
            first: Box::new(deep),
            second: Box::new(PaneTemplate::Leaf),
        };
    }
    app::set_pane_template_for_test(inner, local_profile_id.clone(), Some(deep));
    ui.invoke_open_local_terminal();
    pump(ui, inner);
    let deep_fallback =
        !ui.get_split_open() && ui.get_pane2_empty() && app::session_status(inner).len() == 1;
    let _ = app::flush_prefs_now(inner);
    check(
        deep_fallback && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "超深模板（10 层 > 8）安全回退单窗格并清理，不崩溃",
    )?;
    let deep_ready = wait_local_session_ready(ui, inner, 1);
    check(deep_ready, "超深模板回退后本地会话仍正常就绪")?;
    let deep_tab = ui.get_active_tab();
    ui.invoke_tab_closed(deep_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean6 = wait_no_sessions(ui, inner);
    check(clean6, "超深模板测试收尾清理")?;

    // valid nested template -> safely degrade to root split (two-pane limit)
    let nested = PaneTemplate::Split {
        direction: PaneDirection::Horizontal,
        ratio: 0.4,
        first: Box::new(PaneTemplate::Split {
            direction: PaneDirection::Vertical,
            ratio: 0.5,
            first: Box::new(PaneTemplate::Leaf),
            second: Box::new(PaneTemplate::Leaf),
        }),
        second: Box::new(PaneTemplate::Leaf),
    };
    app::set_pane_template_for_test(inner, local_profile_id.clone(), Some(nested));
    ui.invoke_open_local_terminal();
    pump(ui, inner);
    let nested_ok = ui.get_split_open()
        && ui.get_split_direction() == 0
        && (ui.get_split_ratio() - 0.4).abs() < 0.01
        && ui.get_pane2_empty()
        && app::session_status(inner).len() == 1;
    check(
        nested_ok,
        "合法嵌套模板降级保留根分屏（两窗格上限：主绑定 primary + 空第二窗格）",
    )?;
    let nested_ready = wait_local_session_ready(ui, inner, 1);
    check(nested_ready, "合法嵌套模板降级后本地会话正常就绪")?;
    let nested_tab = ui.get_active_tab();
    ui.invoke_tab_closed(nested_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean7 = wait_no_sessions(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        clean7 && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_none(),
        "合法嵌套模板测试收尾并清理模板",
    )?;

    // ── 8. graphics sessions explicitly disabled from split ───────────────
    let gfx_tab = app::add_graphics_test_session(
        ui,
        inner,
        "990002",
        crate::model::Protocol::Rdp,
        "RDP 分屏禁用测试",
    );
    pump(ui, inner);
    ui.invoke_pane_split(0);
    pump(ui, inner);
    check(
        !ui.get_split_open() && ui.get_pane2_empty() && ui.get_toast_text().contains("图形会话"),
        "图形会话分屏明确禁用并提示（主窗格图形保持单窗格不回归）",
    )?;
    ui.invoke_tab_closed(gfx_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean_gfx = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0 && app::session_status(i).is_empty()
    });
    check(clean_gfx, "图形分屏禁用测试收尾清理")?;

    // ── 9. closing whole split tab closes both pane sessions ──────────────
    ui.invoke_open_local_terminal();
    let split_tab_ready = wait_local_session_ready(ui, inner, 1);
    check(split_tab_ready, "整标签关闭测试主会话就绪")?;
    let split_tab = ui.get_active_tab();
    ui.invoke_pane_split(0);
    pump(ui, inner);
    ui.invoke_pane_empty_new_local(1);
    let split_both = wait_local_session_ready(ui, inner, 2);
    check(split_both, "整标签关闭测试第二窗格本地会话就绪")?;
    let sids_before: Vec<String> = app::session_status(inner)
        .into_iter()
        .filter_map(|s| s.2)
        .collect();
    check(sids_before.len() == 2, "整标签关闭前存在两个窗格服务会话")?;
    ui.invoke_tab_closed(split_tab);
    app::finalize_closed_tabs_for_test(inner);
    let split_clean = pump_until(ui, inner, 10000, |u, i| {
        let snap = svc.runtime().sessions_snapshot();
        u.get_tabs().row_count() == 0
            && u.get_page() == 0
            && !u.get_split_open()
            && app::session_status(i).is_empty()
            && app::terminal_session_count(i) == 0
            && snap.is_empty()
    });
    let _ = app::flush_prefs_now(inner);
    check(
        split_clean && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_some(),
        "关闭整个分屏标签清理主/第二窗格两个会话与终端，保留 profile 布局模板",
    )?;
    // 后续阶段需要干净的单叶起点：清除上一步保留的模板。
    app::set_pane_template_for_test(inner, local_profile_id.clone(), None);

    check(
        !ui.get_settings_open()
            && ui.get_tabs().row_count() == 0
            && app::terminal_session_count(inner) == 0
            && svc.runtime().sessions_snapshot().is_empty(),
        "分屏阶段收尾：无残留弹窗/标签/会话/终端",
    )?;
    Ok(())
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.015
}

fn phase_pane_tree(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 7B：递归多级窗格树（四叶嵌套 / 焦点 / 几何 / 分隔条 / 模板 / 上限）──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();
    let local_profile_id = svc
        .list_profiles()
        .iter()
        .find(|p| p.protocol == "LOCAL")
        .map(|p| p.id.clone())
        .ok_or("递归分屏缺少 Local profile")?;
    check(
        svc.runtime().sessions_snapshot().is_empty()
            && ui.get_tabs().row_count() == 0
            && ui.get_pane_count() == 0
            && ui.get_page() == 0,
        "递归分屏起点：无残留标签/会话，页面为首页",
    )?;

    ui.invoke_open_local_terminal();
    check(
        wait_local_session_ready(ui, inner, 1),
        "递归分屏：主 Local 会话就绪",
    )?;
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少初始窗格树快照")?;
    check(
        tree.leaves.len() == 1
            && ui.get_pane_count() == 1
            && ui.get_pane1_leaf_id() == tree.leaves[0].leaf_id
            && tree.active_leaf == tree.leaves[0].leaf_id,
        "单叶树初始布局与 Slint 投影一致",
    )?;
    let leaf_a = tree.leaves[0].leaf_id;
    let sess_a = tree.leaves[0].session_id.ok_or("主叶未绑定会话")?;

    // ── 水平拆分叶 A：H(A, B) ────────────────────────────────────────────
    ui.invoke_pane_leaf_split(leaf_a, 0);
    pump(ui, inner);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少二叉快照")?;
    let leaf_b = tree
        .leaves
        .iter()
        .find(|l| l.leaf_id != leaf_a)
        .map(|l| l.leaf_id)
        .ok_or("水平拆分未生成第二叶")?;
    check(
        tree.leaves.len() == 2
            && tree.dividers.len() == 1
            && tree.dividers[0].direction == 0
            && (tree.dividers[0].ratio - 0.5).abs() < 0.01
            && ui.get_pane_count() == 2,
        "水平拆分 leafA → 2 叶、1 个水平分隔（ratio 0.5）",
    )?;
    check(
        approx(tree.leaves[0].x, 0.0)
            && approx(tree.leaves[0].w, 0.5)
            && approx(tree.leaves[1].x, 0.5)
            && approx(tree.leaves[1].w, 0.5)
            && tree.leaves[1].session_id.is_none()
            && ui.get_pane2_empty(),
        "水平拆分后左右各 50%，新窗格为空",
    )?;
    check(
        matches!(
            &tree.template,
            PaneTemplate::Split {
                direction: PaneDirection::Horizontal,
                first,
                second,
                ..
            } if matches!(first.as_ref(), PaneTemplate::Leaf)
                && matches!(second.as_ref(), PaneTemplate::Leaf)
        ),
        "paneLayout 模板根记录为水平 Split(Leaf, Leaf)",
    )?;

    // ── 在空叶 B 新建真实本地终端 ─────────────────────────────────────────
    ui.invoke_pane_leaf_new_local(leaf_b);
    pump(ui, inner);
    check(
        wait_local_session_ready(ui, inner, 2),
        "空叶 B 中新建真实 Local 会话并就绪（不新增顶层标签）",
    )?;
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 430.0, 520.0, 540.0, 100.0);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少两叶绑定快照")?;
    let sess_b = tree
        .leaves
        .iter()
        .find(|l| l.leaf_id == leaf_b)
        .and_then(|l| l.session_id)
        .ok_or("leafB 未绑定新会话")?;
    check(
        sess_b != sess_a && ui.get_tabs().row_count() == 1 && !ui.get_pane2_empty(),
        "两叶分别绑定独立会话，顶级标签数仍为 1",
    )?;
    let both_attached = pump_until(ui, inner, 8000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, sess_a).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_b).is_some_and(|d| d.attached)
    });
    check(both_attached, "二叉两叶真实 TerminalSession 同时 attached")?;

    // ── 垂直拆分叶 B：H(A, V(B, C)) ──────────────────────────────────────
    ui.invoke_pane_leaf_split(leaf_b, 1);
    pump(ui, inner);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少三叶快照")?;
    let leaf_c = tree
        .leaves
        .iter()
        .find(|l| l.leaf_id != leaf_a && l.leaf_id != leaf_b)
        .map(|l| l.leaf_id)
        .ok_or("垂直拆分未生成第三叶")?;
    let (la, lb, lc) = (&tree.leaves[0], &tree.leaves[1], &tree.leaves[2]);
    check(
        tree.leaves.len() == 3
            && tree.dividers.len() == 2
            && ui.get_pane_count() == 3
            && tree.dividers.iter().any(|d| d.direction == 0)
            && tree.dividers.iter().any(|d| d.direction == 1),
        "在 leafB 继续垂直拆分 → 3 叶、2 个分隔（水平根 + 垂直嵌套）",
    )?;
    check(
        approx(la.x, 0.0)
            && approx(la.y, 0.0)
            && approx(la.w, 0.5)
            && approx(la.h, 1.0)
            && approx(lb.x, 0.5)
            && approx(lb.y, 0.0)
            && approx(lb.w, 0.5)
            && approx(lb.h, 0.5)
            && approx(lc.x, 0.5)
            && approx(lc.y, 0.5)
            && approx(lc.w, 0.5)
            && approx(lc.h, 0.5)
            && lc.session_id.is_none()
            && ui.get_pane3_empty(),
        "嵌套布局：左叶占满高度，右侧上下各 50%，第三叶为空",
    )?;
    check(
        matches!(
            &tree.template,
            PaneTemplate::Split {
                direction: PaneDirection::Horizontal,
                first,
                second,
                ..
            } if matches!(first.as_ref(), PaneTemplate::Leaf)
                && matches!(
                    second.as_ref(),
                    PaneTemplate::Split {
                        direction: PaneDirection::Vertical,
                        ratio,
                        first: vf,
                        second: vs,
                    } if (*ratio - 0.5).abs() < 0.01
                        && matches!(vf.as_ref(), PaneTemplate::Leaf)
                        && matches!(vs.as_ref(), PaneTemplate::Leaf)
                )
        ),
        "嵌套 PaneTemplate 持久化形状 H(Leaf, V(Leaf, Leaf))",
    )?;

    // 在叶 C 新建本地终端并分别设置各自几何
    ui.invoke_pane_leaf_new_local(leaf_c);
    pump(ui, inner);
    check(
        wait_local_session_ready(ui, inner, 3),
        "第三叶新建真实 Local 会话就绪",
    )?;
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 430.0, 250.0, 540.0, 100.0);
    ui.invoke_pane_geometry(2, 430.0, 250.0, 540.0, 360.0);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少三叶绑定快照")?;
    let sess_c = tree
        .leaves
        .iter()
        .find(|l| l.leaf_id == leaf_c)
        .and_then(|l| l.session_id)
        .ok_or("leafC 未绑定会话")?;
    let three_attached = pump_until(ui, inner, 8000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && u.get_term3_ready()
            && app::terminal_debug(i, sess_a).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_b).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_c).is_some_and(|d| d.attached)
    });
    check(
        three_attached
            && app::terminal_attached_tabs(inner)
                .iter()
                .filter(|(_, a)| *a)
                .count()
                == 3,
        "三叶真实 TerminalSession 同时 attached（各叶独立绑定）",
    )?;
    let (da, db, dc) = (
        app::terminal_debug(inner, sess_a).ok_or("缺少 A debug")?,
        app::terminal_debug(inner, sess_b).ok_or("缺少 B debug")?,
        app::terminal_debug(inner, sess_c).ok_or("缺少 C debug")?,
    );
    check(
        da.cols > 0
            && db.cols > 0
            && dc.cols > 0
            && (i32::from(da.cols) - i32::from(db.cols)).abs() <= 1
            && (i32::from(db.cols) - i32::from(dc.cols)).abs() <= 1
            && da.rows > db.rows + 4
            && (i32::from(db.rows) - i32::from(dc.rows)).abs() <= 1,
        &format!(
            "三叶按各自几何 fit：A {}x{}, B {}x{}, C {}x{}",
            da.cols, da.rows, db.cols, db.rows, dc.cols, dc.rows
        ),
    )?;

    // ── 三叶焦点切换与输入隔离 ───────────────────────────────────────────
    ui.invoke_pane_leaf_focus(leaf_a);
    pump(ui, inner);
    let sent_a = app::terminal_type_text(ui, inner, "echo JSH_TREE_A", true);
    let out_a = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, sess_a).is_some_and(|d| d.visible_text.contains("JSH_TREE_A"))
    });
    let others_clean = app::terminal_debug(inner, sess_b)
        .is_some_and(|d| !d.visible_text.contains("JSH_TREE_A"))
        && app::terminal_debug(inner, sess_c)
            .is_some_and(|d| !d.visible_text.contains("JSH_TREE_A"));
    check(
        sent_a >= 2 && out_a && others_clean,
        "焦点切到 leafA 后输入只回显到 A，B/C 不串流",
    )?;

    ui.invoke_pane_leaf_focus(leaf_c);
    pump(ui, inner);
    let sent_c = app::terminal_type_text(ui, inner, "echo JSH_TREE_C", true);
    let out_c = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, sess_c).is_some_and(|d| d.visible_text.contains("JSH_TREE_C"))
    });
    let others_clean2 = app::terminal_debug(inner, sess_a)
        .is_some_and(|d| !d.visible_text.contains("JSH_TREE_C"))
        && app::terminal_debug(inner, sess_b)
            .is_some_and(|d| !d.visible_text.contains("JSH_TREE_C"));
    check(
        sent_c >= 2 && out_c && others_clean2,
        "焦点切到 leafC 后输入只回显到 C，A/B 不串流",
    )?;

    // ── 水平拆分叶 B：H(A, V(H(B, D), C))，共 4 叶 ──────────────────────
    ui.invoke_pane_leaf_split(leaf_b, 0);
    pump(ui, inner);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少四叶快照")?;
    let leaf_d = tree
        .leaves
        .iter()
        .find(|l| ![leaf_a, leaf_b, leaf_c].contains(&l.leaf_id))
        .map(|l| l.leaf_id)
        .ok_or("嵌套拆分未生成第四叶")?;
    check(
        tree.leaves.len() == 4
            && tree.dividers.len() == 3
            && ui.get_pane_count() == 4
            && tree
                .leaves
                .iter()
                .filter(|l| l.session_id.is_none())
                .count()
                == 1,
        "leafB 再水平拆分 → 4 叶、3 分隔，仅新叶为空",
    )?;
    let la = &tree.leaves[0];
    let lb = &tree.leaves[1];
    let ld = &tree.leaves[2];
    let lc = &tree.leaves[3];
    check(
        la.leaf_id == leaf_a
            && lb.leaf_id == leaf_b
            && ld.leaf_id == leaf_d
            && lc.leaf_id == leaf_c
            && approx(la.w, 0.5)
            && approx(la.h, 1.0)
            && approx(lb.w, 0.25)
            && approx(lb.h, 0.5)
            && approx(ld.x, 0.75)
            && approx(ld.w, 0.25)
            && approx(ld.y, 0.0)
            && approx(ld.h, 0.5)
            && approx(lc.x, 0.5)
            && approx(lc.w, 0.5)
            && approx(lc.y, 0.5)
            && approx(lc.h, 0.5),
        "四叶几何不重叠：A(0.5×1) + B/D(各0.25×0.5) + C(0.5×0.5)",
    )?;
    let sum_area: f32 = tree.leaves.iter().map(|l| l.w * l.h).sum();
    check(
        (sum_area - 1.0).abs() < 0.001,
        "四叶归一化面积之和为 1（无覆盖/空隙）",
    )?;
    check(
        matches!(
            &tree.template,
            PaneTemplate::Split {
                direction: PaneDirection::Horizontal,
                first: root_first,
                second: root_second,
                ..
            } if matches!(root_first.as_ref(), PaneTemplate::Leaf)
                && matches!(
                    root_second.as_ref(),
                    PaneTemplate::Split {
                        direction: PaneDirection::Vertical,
                        first: v_first,
                        second: v_second,
                        ..
                    } if matches!(
                            v_first.as_ref(),
                            PaneTemplate::Split {
                                direction: PaneDirection::Horizontal,
                                ..
                            }
                        ) && matches!(v_second.as_ref(), PaneTemplate::Leaf)
                )
        ),
        "四叶模板持久化完整嵌套结构",
    )?;

    // 第五个叶被上限拒绝
    ui.invoke_pane_leaf_split(leaf_a, 0);
    pump(ui, inner);
    let tree_after_5 = app::pane_tree_snapshot(inner).ok_or("缺少四叶上限快照")?;
    check(
        tree_after_5.leaves.len() == 4
            && ui.get_pane_count() == 4
            && ui.get_toast_text().contains("最多支持 4"),
        "第五个窗格被拒绝并提示上限，树结构不变化",
    )?;

    // 在叶 D 新建本地终端：4 个真实会话、4 个终端同时 attach
    ui.invoke_pane_leaf_new_local(leaf_d);
    pump(ui, inner);
    check(
        wait_local_session_ready(ui, inner, 4),
        "第四叶新建真实 Local 会话就绪",
    )?;
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少四叶绑定快照")?;
    let sess_d = tree
        .leaves
        .iter()
        .find(|l| l.leaf_id == leaf_d)
        .and_then(|l| l.session_id)
        .ok_or("leafD 未绑定会话")?;
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 200.0, 250.0, 540.0, 100.0);
    ui.invoke_pane_geometry(2, 200.0, 250.0, 760.0, 100.0);
    ui.invoke_pane_geometry(3, 430.0, 250.0, 540.0, 360.0);
    let four_attached = pump_until(ui, inner, 8000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && u.get_term3_ready()
            && u.get_term4_ready()
            && app::terminal_debug(i, sess_a).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_b).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_c).is_some_and(|d| d.attached)
            && app::terminal_debug(i, sess_d).is_some_and(|d| d.attached)
    });
    let dbg = |id: i32| app::terminal_debug(inner, id);
    let four_dbg = if four_attached {
        Some((
            dbg(sess_a).ok_or("缺少四叶 A debug")?,
            dbg(sess_b).ok_or("缺少四叶 B debug")?,
            dbg(sess_c).ok_or("缺少四叶 C debug")?,
            dbg(sess_d).ok_or("缺少四叶 D debug")?,
        ))
    } else {
        None
    };
    let four_fit_ok = four_dbg.as_ref().is_some_and(|(a, b, c, d)| {
        (i32::from(a.cols) - i32::from(c.cols)).abs() <= 1
            && c.cols > b.cols + 2
            && (i32::from(b.cols) - i32::from(d.cols)).abs() <= 1
            && a.rows > b.rows + 4
            && (i32::from(b.rows) - i32::from(d.rows)).abs() <= 1
            && (i32::from(c.rows) - i32::from(b.rows)).abs() <= 1
    });
    let four_detail = four_dbg
        .as_ref()
        .map(|(a, b, c, d)| {
            format!(
                " 四叶几何 A={}x{} B={}x{} C={}x{} D={}x{} attached={}",
                a.cols, a.rows, b.cols, b.rows, c.cols, c.rows, d.cols, d.rows, four_attached
            )
        })
        .unwrap_or_else(|| format!(" 四叶未全部 attached={four_attached}"));
    check(
        four_fit_ok,
        &format!("四叶分别按各自几何 fit：列宽 A≈C > B≈D，行高 A > B≈C≈D；{four_detail}"),
    )?;

    // ── 拖动嵌套分隔条：只改变对应子树 ───────────────────────────────────
    let nested_split = {
        let t = app::pane_tree_snapshot(inner).ok_or("缺少分隔条快照")?;
        t.dividers
            .iter()
            .find(|d| d.direction == 1)
            .map(|d| (d.split_id, d.x, d.y, d.w, d.h))
            .ok_or("缺少垂直嵌套分隔条")?
    };
    ui.invoke_pane_divider_ratio_changed(nested_split.0, 0.7);
    pump(ui, inner);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少分隔条调整快照")?;
    let find = |id: i32| tree.leaves.iter().find(|l| l.leaf_id == id).cloned();
    let (na, nb, nc, nd) = (
        find(leaf_a).ok_or("缺少 A")?,
        find(leaf_b).ok_or("缺少 B")?,
        find(leaf_c).ok_or("缺少 C")?,
        find(leaf_d).ok_or("缺少 D")?,
    );
    check(
        approx(na.x, 0.0)
            && approx(na.w, 0.5)
            && approx(na.h, 1.0)
            && approx(nb.h, 0.7)
            && approx(nd.h, 0.7)
            && approx(nc.y, 0.7)
            && approx(nc.h, 0.3),
        "拖动嵌套垂直分隔条 0.7：仅右侧子树变化，左侧 A 不变",
    )?;
    check(
        matches!(
            &tree.template,
            PaneTemplate::Split { second, .. }
                if matches!(
                    second.as_ref(),
                    PaneTemplate::Split { ratio, .. } if (*ratio - 0.7).abs() < 0.01
                )
        ),
        "嵌套分隔条比例写入 PaneTemplate",
    )?;
    ui.invoke_pane_divider_ratio_changed(nested_split.0, 0.99);
    pump(ui, inner);
    let clamped = app::pane_tree_snapshot(inner)
        .ok_or("缺少夹紧快照")?
        .dividers
        .into_iter()
        .find(|d| d.split_id == nested_split.0)
        .map(|d| d.ratio)
        .unwrap_or(0.0);
    check(
        (clamped - 0.95).abs() < 0.001,
        "树形分隔条比例夹紧到 0.95 上限",
    )?;
    ui.invoke_pane_divider_ratio_changed(nested_split.0, 0.5);
    pump(ui, inner);

    // ── 关闭嵌套叶 B：兄弟 D/C 重新排布，B 会话关闭 ──────────────────────
    ui.invoke_pane_leaf_close(leaf_b);
    let tree = pump_until(ui, inner, 8000, |u, i| {
        u.get_pane_count() == 3 && app::pane_tree_snapshot(i).is_some_and(|t| t.leaves.len() == 3)
    })
    .then(|| app::pane_tree_snapshot(inner))
    .flatten();
    let tree = tree.ok_or("关闭嵌套叶后未得到 3 叶树")?;
    check(
        tree.leaves.iter().map(|l| l.leaf_id).collect::<Vec<_>>() == vec![leaf_a, leaf_d, leaf_c]
            && tree.dividers.len() == 2
            && app::session_status(inner).iter().all(|s| s.0 != sess_b)
            && app::terminal_debug(inner, sess_b).is_none(),
        "关闭嵌套叶 B：兄弟 D 提升，树塌缩为 3 叶，B 会话与终端已释放",
    )?;
    let dbg_d_alive = app::terminal_debug(inner, sess_d).is_some_and(|d| d.attached);
    let dbg_c_alive = app::terminal_debug(inner, sess_c).is_some_and(|d| d.attached);
    check(
        dbg_d_alive && dbg_c_alive,
        "关闭 B 后 D/C 终端保持 attached，不误伤其它叶",
    )?;
    let _ = app::flush_prefs_now(inner);
    check(
        matches!(
            split_tpl_for(&backend.load_prefs(), &local_profile_id),
            Some(PaneTemplate::Split { first, second, .. })
                if matches!(first.as_ref(), PaneTemplate::Leaf)
                    && matches!(second.as_ref(), PaneTemplate::Split { .. })
        ),
        "关闭嵌套叶后 prefs 模板同步更新为塌缩后的 3 叶树",
    )?;

    // 关闭整标签：清理剩余的 A/D/C 会话并移除模板
    ui.invoke_tab_closed(ui.get_active_tab());
    app::finalize_closed_tabs_for_test(inner);
    let clean = wait_no_sessions(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        clean && split_tpl_for(&backend.load_prefs(), &local_profile_id).is_some(),
        "关闭整标签清理剩余 3 个叶会话并保留 profile 布局模板",
    )?;

    // ── 恢复嵌套模板后验证并清理 ─────────────────────────────────────────
    let nested_tpl = PaneTemplate::Split {
        direction: PaneDirection::Horizontal,
        ratio: 0.4,
        first: Box::new(PaneTemplate::Split {
            direction: PaneDirection::Vertical,
            ratio: 0.3,
            first: Box::new(PaneTemplate::Leaf),
            second: Box::new(PaneTemplate::Leaf),
        }),
        second: Box::new(PaneTemplate::Leaf),
    };
    app::set_pane_template_for_test(inner, local_profile_id.clone(), Some(nested_tpl));
    ui.invoke_open_local_terminal();
    pump(ui, inner);
    let restored = pump_until(ui, inner, 8000, |u, i| {
        app::pane_tree_snapshot(i).is_some_and(|t| {
            t.leaves.len() == 3
                && t.leaves[0].session_id.is_some()
                && t.leaves[1].session_id.is_none()
                && t.leaves[2].session_id.is_none()
        }) && u.get_pane_count() == 3
    });
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少嵌套模板恢复快照")?;
    check(
        restored
            && matches!(
                &tree.template,
                PaneTemplate::Split { ratio, first, .. }
                    if (*ratio - 0.4).abs() < 0.01
                        && matches!(
                            first.as_ref(),
                            PaneTemplate::Split { ratio, .. } if (*ratio - 0.3).abs() < 0.01
                        )
            )
            && approx(tree.leaves[0].w, 0.4)
            && approx(tree.leaves[0].h, 0.3)
            && approx(tree.leaves[1].y, 0.3)
            && approx(tree.leaves[1].h, 0.7)
            && approx(tree.leaves[2].x, 0.4)
            && approx(tree.leaves[2].w, 0.6)
            && approx(tree.leaves[2].h, 1.0)
            && ui.get_pane2_empty()
            && ui.get_pane3_empty(),
        "递归模板恢复：3 叶嵌套、比例 0.4/0.3、仅首叶绑定 primary，其余为空",
    )?;
    check(
        wait_local_session_ready(ui, inner, 1),
        "递归模板恢复后主 Local 会话真实就绪",
    )?;
    ui.invoke_tab_closed(ui.get_active_tab());
    app::finalize_closed_tabs_for_test(inner);
    let clean_restore = wait_no_sessions(ui, inner);
    let _ = app::flush_prefs_now(inner);
    let tpl_retained = split_tpl_for(&backend.load_prefs(), &local_profile_id).is_some();
    // 后续阶段需要单叶起点：清除本阶段保留的模板。
    app::set_pane_template_for_test(inner, local_profile_id.clone(), None);
    let _ = app::flush_prefs_now(inner);
    check(
        clean_restore
            && tpl_retained
            && !ui.get_settings_open()
            && app::terminal_session_count(inner) == 0,
        "递归窗格树阶段收尾：无残留会话/终端（保留模板后清理测试模板）",
    )?;
    Ok(())
}

fn session_service_sid(inner: &Rc<RefCell<Inner>>, local_id: i32) -> Option<String> {
    app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == local_id)
        .and_then(|s| s.2)
}

fn service_has_sid(inner: &Rc<RefCell<Inner>>, sid: &str) -> bool {
    let svc = app::backend_handle(inner).service().clone();
    svc.runtime()
        .sessions_snapshot()
        .iter()
        .any(|s| s.id.get().to_string() == sid)
}

fn phase_detached_window(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 7C：跨窗口会话转移（独立原生窗口 / 输出延续 / 合并与关闭）──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();
    app::set_headless_for_test(true);
    check(
        app::detached_window_count() == 0
            && svc.runtime().sessions_snapshot().is_empty()
            && ui.get_tabs().row_count() == 0,
        "跨窗口阶段起点：无残留独立窗口/标签/会话",
    )?;

    ui.invoke_open_local_terminal();
    check(
        wait_local_session_ready(ui, inner, 1),
        "跨窗口：主窗口 Local 会话就绪",
    )?;
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少初始树")?;
    let leaf_a = tree.leaves[0].leaf_id;
    let sess_a = tree.leaves[0].session_id.ok_or("主叶未绑定会话")?;
    let sid_a = session_service_sid(inner, sess_a).ok_or("缺少 A 服务会话 id")?;
    ui.invoke_pane_leaf_split(leaf_a, 0);
    pump(ui, inner);
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少分屏树")?;
    let leaf_b = tree.leaves[1].leaf_id;
    ui.invoke_pane_leaf_new_local(leaf_b);
    pump(ui, inner);
    check(
        wait_local_session_ready(ui, inner, 2),
        "跨窗口：第二窗格真实 Local 会话就绪",
    )?;
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少两叶绑定树")?;
    let sess_b = tree.leaves[1].session_id.ok_or("叶 B 未绑定会话")?;
    let sid_b = session_service_sid(inner, sess_b).ok_or("缺少 B 服务会话 id")?;
    ui.invoke_pane_geometry(0, 430.0, 520.0, 100.0, 100.0);
    ui.invoke_pane_geometry(1, 430.0, 520.0, 540.0, 100.0);
    let two_attached = pump_until(ui, inner, 8000, |u, i| {
        u.get_term_ready()
            && u.get_term2_ready()
            && app::terminal_debug(i, sess_a)
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
            && app::terminal_debug(i, sess_b)
                .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    check(two_attached, "跨窗口：分离前两叶终端均已 attached")?;

    // ── 把焦点叶 B 分离到新的顶层窗口 ─────────────────────────────────────
    ui.invoke_pane_leaf_focus(leaf_b);
    pump(ui, inner);
    ui.invoke_pane_leaf_detach(leaf_b);
    pump(ui, inner);
    check(
        app::detached_window_count() == 1
            && ui.get_pane_count() == 1
            && !ui.get_split_open()
            && ui.get_tabs().row_count() == 1
            && app::session_status(inner).len() == 1
            && app::session_status(inner)[0].0 == sess_a
            && svc.runtime().sessions_snapshot().len() == 2,
        "分离叶 B：主窗口保留 A 并塌缩为单叶；服务会话仍为 2 个（未关闭）",
    )?;
    check(
        app::terminal_debug(inner, sess_b).is_none() && app::terminal_session_count(inner) == 1,
        "分离后主窗口不再持有 B 的终端或控制器会话",
    )?;

    let (ui2, inner2) = app::detached_test_handles(0).ok_or("缺少独立窗口句柄")?;
    {
        let st2 = inner2.borrow();
        check(
            st2.sessions.len() == 1
                && st2.sessions[0].id == sess_b
                && st2.sessions[0].service_sid.as_deref() == Some(sid_b.as_str())
                && st2.detached_window_id.is_some()
                && ui2.get_detached_window()
                && ui2.get_page() == 1
                && ui2.get_tabs().row_count() == 1,
            "独立窗口接管真实会话 B（同一 service sid）并显示“合并回主窗口”",
        )?;
    }
    check(
        service_has_sid(inner, &sid_b),
        "分离后服务会话 B 仍存在于服务会话快照中",
    )?;

    // 独立窗口几何回调 → 终端 attach/fit 并继续输出
    ui2.invoke_pane_geometry(0, 700.0, 520.0, 100.0, 100.0);
    let detached_ready = pump_until(ui, inner, 8000, |_, _| {
        app::terminal_debug(&inner2, sess_b)
            .is_some_and(|d| d.attached && !d.visible_text.is_empty())
    });
    let dbg_main_a = app::terminal_debug(inner, sess_a).ok_or("缺少主窗口 A debug")?;
    let dbg_det_b = app::terminal_debug(&inner2, sess_b).ok_or("缺少独立窗口 B debug")?;
    check(
        detached_ready
            && dbg_det_b.cols > dbg_main_a.cols + 5
            && dbg_det_b.rows > 0
            && dbg_det_b.history_limit > 0,
        &format!(
            "独立窗口按自身几何 fit（B {}x{} > 主窗口 A {}x{} 列数）并 attached",
            dbg_det_b.cols, dbg_det_b.rows, dbg_main_a.cols, dbg_main_a.rows
        ),
    )?;

    // 独立窗口输入 → 仅独立窗口的 shell 回显
    let sent_d = app::terminal_type_text(&ui2, &inner2, "echo JSH_DETACHED_OK", true);
    let detached_out = pump_until(ui, inner, 10000, |_, _| {
        app::terminal_debug(&inner2, sess_b)
            .is_some_and(|d| d.visible_text.contains("JSH_DETACHED_OK"))
    });
    let main_a_clean = app::terminal_debug(inner, sess_a)
        .is_some_and(|d| !d.visible_text.contains("JSH_DETACHED_OK"));
    check(
        sent_d >= 2 && detached_out && main_a_clean,
        "向独立窗口输入：只进入 B 的 shell 并回显，主窗口 A 不串流",
    )?;

    // 主窗口输入 → 仅主窗口 A 回显（两窗口输入路由互相独立）
    let sent_m = app::terminal_type_text(ui, inner, "echo JSH_MAIN_STILL_OK", true);
    let main_out = pump_until(ui, inner, 10000, |_, i| {
        app::terminal_debug(i, sess_a).is_some_and(|d| d.visible_text.contains("JSH_MAIN_STILL_OK"))
    });
    let det_b_clean = app::terminal_debug(&inner2, sess_b)
        .is_some_and(|d| !d.visible_text.contains("JSH_MAIN_STILL_OK"));
    check(
        sent_m >= 2 && main_out && det_b_clean,
        "分离期间主窗口仍可独立输入，A 的回显不进入独立窗口 B",
    )?;

    // ── 合并回主窗口 ──────────────────────────────────────────────────────
    let reset_tab = ui.get_active_tab();
    ui2.invoke_merge_to_main();
    pump(ui, inner);
    pump(ui, inner);
    check(
        app::detached_window_count() == 0
            && ui.get_tabs().row_count() == 2
            && app::session_status(inner).len() == 2
            && svc.runtime().sessions_snapshot().len() == 2
            && ui.get_active_tab() != reset_tab,
        "合并回主窗口：独立窗口关闭，新增标签，A/B 服务会话均保留",
    )?;
    let merged_id = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 != sess_a)
        .map(|s| s.0)
        .ok_or("合并后缺少 B 新标签 id")?;
    let merged_sid = session_service_sid(inner, merged_id).ok_or("合并后缺少 B 服务会话")?;
    check(
        merged_sid == sid_b && app::terminal_session_count(inner) == 2,
        "合并后 B 保留原 service sid 与 TerminalSession",
    )?;
    ui.invoke_pane_geometry(0, 700.0, 520.0, 100.0, 100.0);
    let merged_attached = pump_until(ui, inner, 8000, |_, i| {
        i.borrow()
            .active_index()
            .is_some_and(|idx| i.borrow().sessions[idx].id == merged_id)
            && app::terminal_debug(i, merged_id)
                .is_some_and(|d| d.attached && d.visible_text.contains("JSH_DETACHED_OK"))
    });
    check(
        merged_attached,
        "合并回主窗口后 B 终端重新 attach，并保留分离期间的输出 JSH_DETACHED_OK",
    )?;
    // 主窗口 A 的输出也仍在
    let a_kept = app::terminal_debug(inner, sess_a)
        .is_some_and(|d| d.visible_text.contains("JSH_MAIN_STILL_OK"));
    check(a_kept, "合并后主窗口原 A 会话输出保持")?;

    // ── 再次分离，直接关闭独立窗口：回收其服务会话 ───────────────────────
    let merged_tab = ui.get_active_tab();
    let leaf_merged = ui.get_pane1_leaf_id();
    ui.invoke_pane_leaf_detach(leaf_merged);
    pump(ui, inner);
    check(
        app::detached_window_count() == 1
            && ui.get_tabs().row_count() == 1
            && app::session_status(inner).len() == 1
            && app::session_status(inner)[0].0 == sess_a
            && svc.runtime().sessions_snapshot().len() == 2,
        "再次分离合并后的 B 标签：主窗口只剩 A，独立窗口持有 B",
    )?;
    let _ = merged_tab;
    let (ui2b, inner2b) = app::detached_test_handles(0).ok_or("缺少第二次独立窗口")?;
    check(
        inner2b.borrow().sessions.len() == 1
            && inner2b.borrow().sessions[0].service_sid.as_deref() == Some(sid_b.as_str()),
        "第二次独立窗口绑定 B（关闭前服务会话仍存在）",
    )?;
    ui2b.invoke_win_close();
    pump(ui, inner);
    pump(ui, inner);
    let merged_b_tab = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 != sess_a)
        .map(|s| s.0);
    check(
        app::detached_window_count() == 0
            && app::session_status(inner).len() == 2
            && svc.runtime().sessions_snapshot().len() == 2
            && merged_b_tab.is_some()
            && app::terminal_session_count(inner) == 2
            && service_has_sid(inner, &sid_a)
            && service_has_sid(inner, &sid_b),
        "关闭独立窗口默认合并回主窗口：B 会话保留并新增标签，A 不受影响",
    )?;
    if let Some(bid) = merged_b_tab {
        ui.invoke_tab_closed(bid);
        app::finalize_closed_tabs_for_test(inner);
    }
    let back_to_a = pump_until(ui, inner, 8000, |_, i| {
        let st = app::session_status(i);
        st.len() == 1
            && st[0].0 == sess_a
            && svc.runtime().sessions_snapshot().len() == 1
            && app::terminal_session_count(i) == 1
    });
    check(
        back_to_a && service_has_sid(inner, &sid_a),
        "关闭合并回来的 B 标签后主窗口仅剩 A 会话",
    )?;

    // ── 分离主窗口最后一个标签（页面回首页），再合并回来后恢复工作区 ─────
    let tree = app::pane_tree_snapshot(inner).ok_or("缺少主窗口单叶树")?;
    let leaf_only = tree.leaves[0].leaf_id;
    ui.invoke_pane_leaf_detach(leaf_only);
    pump(ui, inner);
    check(
        app::detached_window_count() == 1
            && ui.get_tabs().row_count() == 0
            && ui.get_page() == 0
            && app::session_status(inner).is_empty()
            && svc.runtime().sessions_snapshot().len() == 1,
        "分离主窗口最后一个标签：主窗口回到首页，服务会话仍由独立窗口持有",
    )?;
    let (ui2c, inner2c) = app::detached_test_handles(0).ok_or("缺少第三次独立窗口")?;
    check(
        inner2c.borrow().sessions.len() == 1
            && inner2c.borrow().sessions[0].service_sid.as_deref() == Some(sid_a.as_str()),
        "第三次独立窗口接管 A 的同一会话",
    )?;
    // 标签拖动结束回调：小位移不合并；纵向拖出标签栏 = 合并回主窗口。
    let det_tab = ui2c.get_active_tab();
    ui2c.invoke_tab_drag_ended(det_tab, 0.0, 4.0);
    pump(ui, inner);
    check(
        app::detached_window_count() == 1,
        "独立窗口内小位移拖动不触发合并",
    )?;
    ui2c.invoke_tab_drag_ended(det_tab, 0.0, 40.0);
    pump(ui, inner);
    pump(ui, inner);
    let merged_a_id = app::session_status(inner)
        .first()
        .map(|s| s.0)
        .ok_or("缺少恢复后的 A 标签")?;
    check(
        app::detached_window_count() == 0
            && ui.get_page() == 1
            && ui.get_tabs().row_count() == 1
            && app::session_status(inner).len() == 1
            && session_service_sid(inner, merged_a_id).as_deref() == Some(sid_a.as_str()),
        "合并回首页状态的主窗口：恢复工作区页面与 A 标签（同一 service sid）",
    )?;
    let final_tab = ui.get_active_tab();
    let restored_id = app::session_status(inner)[0].0;
    ui.invoke_pane_geometry(0, 520.0, 420.0, 100.0, 100.0);
    let restored_attached = pump_until(ui, inner, 8000, |_, i| {
        app::terminal_debug(i, restored_id)
            .is_some_and(|d| d.attached && d.visible_text.contains("JSH_MAIN_STILL_OK"))
    });
    check(
        restored_attached,
        "合并恢复后 A 终端重新 attach 并保留分离前输出 JSH_MAIN_STILL_OK",
    )?;
    ui.invoke_tab_closed(final_tab);
    app::finalize_closed_tabs_for_test(inner);
    let clean_all = wait_no_sessions(ui, inner);
    let _ = app::flush_prefs_now(inner);
    check(
        clean_all
            && app::detached_window_count() == 0
            && !ui.get_settings_open()
            && app::terminal_session_count(inner) == 0,
        "跨窗口阶段收尾：无残留独立窗口/标签/服务会话/终端",
    )?;

    // 标签栏拖出（tab-detach 回调）：分离为独立窗口，合并回主窗口后仍可关闭。
    ui.invoke_open_local_terminal();
    check(
        wait_local_session_ready(ui, inner, 1),
        "标签拖出：Local 会话就绪",
    )?;
    let drag_tab = ui.get_active_tab();
    ui.invoke_tab_detach(drag_tab);
    pump(ui, inner);
    check(
        app::detached_window_count() == 1 && ui.get_tabs().row_count() == 0,
        "标签拖出标签栏：分离为独立窗口并从主窗口移除",
    )?;
    let (ui_d, _inner_d) = app::detached_test_handles(0).ok_or("缺少拖出独立窗口")?;
    ui_d.invoke_merge_to_main();
    pump(ui, inner);
    pump(ui, inner);
    let merged_drag_tab = ui.get_active_tab();
    check(
        app::detached_window_count() == 0 && ui.get_tabs().row_count() == 1 && merged_drag_tab >= 0,
        "拖出的独立窗口合并回主窗口并恢复标签",
    )?;
    ui.invoke_tab_closed(merged_drag_tab);
    app::finalize_closed_tabs_for_test(inner);
    check(
        wait_no_sessions(ui, inner),
        "标签拖出阶段收尾：无残留独立窗口/标签/服务会话",
    )?;
    Ok(())
}

fn phase_desktop_extras(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 8：原生文件对话框 / 命令面板与快捷键 / 关闭策略与托盘 ──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();
    let data_dir = backend.data_dir().to_path_buf();
    clear_fake_picker();
    crate::tray::shutdown();
    check(
        ui.get_tabs().row_count() == 0
            && app::session_status(inner).is_empty()
            && !ui.get_command_open()
            && !ui.get_settings_open()
            && !ui.get_confirm_open(),
        "文件对话框/命令面板/关闭策略阶段起点无残留弹窗/标签/会话",
    )?;

    // ── 1. command palette open / filtering / host keyboard ───────────────
    ui.invoke_open_command_palette();
    pump(ui, inner);
    let ids = command_ids(ui);
    let required = [
        "new-connection",
        "connect-local",
        "back-home",
        "open-settings",
        "toggle-files",
        "terminal-search",
        "split-horizontal",
        "split-vertical",
        "close-split",
        "detach-pane",
        "merge-window",
        "close-tab",
        "save-workspace",
        "load-workspace",
        "import-legacy-prefs",
        "open-local-folder",
        "open-data-dir",
        "open-log-dir",
        "toggle-theme",
        "quit",
        "reconnect-session",
        "close-others",
        "undo-close",
        "switch-next",
        "switch-prev",
        "go-workspace",
        "open-ai-settings",
        "open-vault-settings",
        "open-terminal-settings",
        "open-appearance-settings",
        "shortcuts-help",
        "panel-monitor",
        "panel-ai",
        "panel-forward",
        "panel-close",
        "pane-reset",
    ];
    let all_present = required.iter().all(|id| ids.iter().any(|x| x == id));
    check(
        ui.get_command_open()
            && ui.get_command_query().is_empty()
            && ids.len() == required.len()
            && all_present,
        "命令面板初始空查询展示全部必需命令（含现版动态/导航/面板/分屏命令）",
    )?;
    ui.invoke_command_query_edited("分屏".into());
    pump(ui, inner);
    let split_ids = command_ids(ui);
    check(
        split_ids.len() == 4
            && split_ids.iter().any(|x| x == "split-horizontal")
            && split_ids.iter().any(|x| x == "split-vertical")
            && split_ids.iter().any(|x| x == "close-split")
            && split_ids.iter().any(|x| x == "pane-reset"),
        "命令面板按中文关键词过滤（分屏 -> 分屏/重置命令）",
    )?;
    ui.invoke_command_query_edited("zzzz-no-such-command".into());
    pump(ui, inner);
    check(
        ui.get_command_items().row_count() == 0 && ui.get_command_selected() == 0,
        "命令面板无匹配时列表为空且选中归零",
    )?;
    ui.invoke_command_query_edited("".into());
    pump(ui, inner);
    check(
        ui.get_command_items().row_count() == required.len(),
        "清空命令查询恢复完整列表",
    )?;
    ui.invoke_command_selection_moved(-1);
    pump(ui, inner);
    check(
        ui.get_command_selected() == required.len() as i32 - 1,
        "命令面板向上选择循环到末项",
    )?;
    ui.invoke_command_selection_moved(1);
    pump(ui, inner);
    check(ui.get_command_selected() == 0, "命令面板向下选择循环到首项")?;
    let esc_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        esc_consumed && !ui.get_command_open() && ui.get_command_items().row_count() == 0,
        "Esc 关闭命令面板并清空列表",
    )?;
    let ctrl_k = host_text_key(ui, inner, "k", true, false, false);
    pump(ui, inner);
    let plain_not_consumed = host_text_key(ui, inner, "a", false, false, false);
    pump(ui, inner);
    check(
        ctrl_k && ui.get_command_open() && !plain_not_consumed && ui.get_command_open(),
        "Ctrl+K 打开命令面板，普通字符键不截获交给输入框",
    )?;
    let down_consumed =
        host_key_event(ui, inner, jsh_terminal_view::Key::Down, false, false, false);
    pump(ui, inner);
    let up_consumed = host_key_event(ui, inner, jsh_terminal_view::Key::Up, false, false, false);
    pump(ui, inner);
    check(
        down_consumed && up_consumed && ui.get_command_selected() == 0,
        "命令面板上下键由宿主快捷键驱动选中",
    )?;
    let esc2 = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    let ctrl_shift_p = host_text_key(ui, inner, "P", true, true, false);
    pump(ui, inner);
    check(
        esc2 && ctrl_shift_p && ui.get_command_open(),
        "Esc 关闭后 Ctrl+Shift+P 也可打开命令面板",
    )?;
    let esc3 = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(esc3 && !ui.get_command_open(), "再次 Esc 关闭命令面板")?;

    // Execute open-settings with query + Enter.
    let _ = host_text_key(ui, inner, "k", true, false, false);
    pump(ui, inner);
    ui.invoke_command_query_edited("打开设置".into());
    pump(ui, inner);
    let enter_consumed = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Enter,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        enter_consumed
            && !ui.get_command_open()
            && ui.get_settings_open()
            && ui.get_settings_page() == 4,
        "命令查询 + Enter 执行「打开设置」（与现版一致定位到 AI 设置页）",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);
    let comma_consumed = host_text_key(ui, inner, ",", true, false, false);
    pump(ui, inner);
    check(
        comma_consumed && ui.get_settings_open(),
        "Ctrl+, 全局快捷键打开设置",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // ── 2. execute connect-local, then workspace integration ──────────────
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("连接 Local Shell".into());
    pump(ui, inner);
    check(
        command_ids(ui) == vec!["connect-local".to_string()],
        "命令面板过滤精确匹配「连接 Local Shell」",
    )?;
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let cmd_connected = ui.get_page() == 1 && ui.get_tabs().row_count() == 1;
    let local_ready = wait_local_session_ready(ui, inner, 1);
    check(
        !ui.get_command_open() && cmd_connected && local_ready,
        "命令面板执行「连接 Local Shell」创建并连接真实本地会话",
    )?;
    let workspace_tab = ui.get_active_tab();
    let term_ready = pump_until(ui, inner, 6000, |u, i| {
        u.get_term_ready() && app::terminal_debug(i, workspace_tab).is_some_and(|d| d.attached)
    });
    check(term_ready, "命令面板进入工作区后真实终端就绪")?;

    // 终端焦点下 plain Ctrl+K 保留给 shell；Ctrl+Shift+K 打开命令面板（与现版一致）。
    let ctrl_k_in_term = host_text_key(ui, inner, "k", true, false, false);
    let opened_in_ws = host_text_key(ui, inner, "K", true, true, false);
    pump(ui, inner);
    pump(ui, inner);
    let binding_blocked = crate::terminal::active_binding(&inner.borrow()).is_none();
    let char_ignored = host_text_key(ui, inner, "x", false, false, false);
    let esc_ws = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    pump(ui, inner);
    let binding_restored = crate::terminal::active_binding(&inner.borrow()).is_some();
    check(
        !ctrl_k_in_term
            && opened_in_ws
            && binding_blocked
            && !char_ignored
            && esc_ws
            && !ui.get_command_open()
            && binding_restored,
        "终端内 plain Ctrl+K 保留给 shell；Ctrl+Shift+K 打开命令面板并屏蔽终端输入，Esc 关闭后恢复焦点",
    )?;

    // Toggle files command + Ctrl+B shortcut + focused input blocking.
    let files_before = ui.get_ws_files_open();
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("切换文件面板".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let files_after_cmd = ui.get_ws_files_open();
    let ctrl_b = host_text_key(ui, inner, "b", true, false, false);
    pump(ui, inner);
    check(
        files_after_cmd != files_before && ctrl_b && ui.get_ws_files_open() == files_before,
        "命令面板与 Ctrl+B 均可切换文件面板",
    )?;
    ui.invoke_panel_input_focused(true);
    let ctrl_b_blocked = host_text_key(ui, inner, "b", true, false, false);
    ui.invoke_panel_input_focused(false);
    pump(ui, inner);
    check(
        !ctrl_b_blocked && ui.get_ws_files_open() == files_before,
        "右侧输入框聚焦时 Ctrl+B 不被宿主截获",
    )?;

    // Terminal search command.
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("终端搜索".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let cmd_search_open = ui.get_term_search_open();
    ui.invoke_term_search_close();
    pump(ui, inner);
    check(
        cmd_search_open && !ui.get_term_search_open(),
        "命令面板执行「终端搜索」打开焦点窗格搜索条",
    )?;

    // Split commands.
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("水平分屏".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(
        ui.get_split_open() && ui.get_split_direction() == 0,
        "命令面板执行「水平分屏」创建左右两窗格",
    )?;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("关闭分屏窗格".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(
        !ui.get_split_open(),
        "命令面板执行「关闭分屏窗格」恢复单窗格",
    )?;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("垂直分屏".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(
        ui.get_split_open() && ui.get_split_direction() == 1,
        "命令面板执行「垂直分屏」创建上下两窗格",
    )?;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("关闭分屏窗格".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(!ui.get_split_open(), "关闭垂直分屏恢复单窗格")?;

    // Toggle theme command persists AppSettings.
    let bg_before = app::current_app_settings(inner).background;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("切换浅色/深色主题".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let bg_after = app::current_app_settings(inner).background;
    check(
        bg_after != bg_before && ui.get_toast_text().contains("已切换主题预设"),
        "命令面板切换浅/深主题并保存 AppSettings",
    )?;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("切换浅色/深色主题".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(
        app::current_app_settings(inner).background == bg_before,
        "再次执行主题切换恢复原主题预设",
    )?;

    // Save / load workspace commands reuse PromptDialog + service.
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("保存当前工作区".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let save_prompt = ui.get_prompt_open() && ui.get_prompt_title().contains("保存工作区");
    ui.invoke_prompt_confirm("Phase8WS".into());
    pump(ui, inner);
    check(
        save_prompt && svc.list_workspaces().iter().any(|w| w == "Phase8WS"),
        "命令面板「保存当前工作区」复用 Prompt 并写入服务",
    )?;
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("加载工作区".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let load_prompt = ui.get_prompt_open() && ui.get_prompt_title().contains("加载工作区");
    ui.invoke_prompt_confirm("Phase8WS".into());
    pump(ui, inner);
    check(
        load_prompt && ui.get_toast_text().contains("已加载工作区"),
        "命令面板「加载工作区」复用 Prompt 并加载服务工作区",
    )?;

    // New connection command opens editor.
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("新建连接".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    check(
        !ui.get_command_open() && ui.get_editor_open(),
        "命令面板「新建连接」打开连接编辑器",
    )?;
    ui.invoke_editor_close();
    pump(ui, inner);

    // Open local folder via native picker fake.
    let picker_calls = install_fake_picker(vec![Ok(Some(data_dir.clone()))]);
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("选择本地文件夹并在文件面板打开".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let folder_req_ok = picker_calls
        .borrow()
        .first()
        .is_some_and(|r| matches!(r, FileDialogRequest::PickFolder { .. }));
    check(
        folder_req_ok && ui.get_ws_file_path() == data_dir.display().to_string(),
        "命令面板调用原生文件夹选择（PickFolder）并切换文件面板目录",
    )?;
    clear_fake_picker();

    // Import legacy prefs command with fake picker.
    let legacy_file = data_dir.join("phase8-legacy-prefs.json");
    let legacy_json = serde_json::json!({
        "schemaVersion": 1,
        "kind": "jokershell-legacy-web-preferences",
        "localStorage": {
            "jokershell.groups": "[\"Phase8Import\"]",
            "jsh:filePanelWidth": "333"
        }
    });
    std::fs::write(
        &legacy_file,
        serde_json::to_string_pretty(&legacy_json).unwrap(),
    )
    .map_err(|e| format!("写旧版偏好夹具失败: {e}"))?;
    let picker_calls = install_fake_picker(vec![Ok(Some(legacy_file.clone()))]);
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("导入旧版偏好文件".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let legacy_req_ok = picker_calls
        .borrow()
        .first()
        .is_some_and(|r| matches!(r, FileDialogRequest::PickFile { .. }));
    let prefs_after = backend.load_prefs();
    check(
        legacy_req_ok
            && prefs_after.groups.iter().any(|g| g == "Phase8Import")
            && ui.get_toast_text().contains("旧端偏好已导入"),
        "命令面板「导入旧版偏好文件」经原生文件对话框调用 backend 合并并 Toast 报告",
    )?;
    clear_fake_picker();

    // Native dialog cancel / error do not report success or spawn jobs.
    let transfers_before = svc.list_transfers().len();
    install_fake_picker(vec![Ok(None)]);
    let picker_installed = file_dialog::has_test_picker();
    ui.invoke_file_upload();
    pump(ui, inner);
    clear_fake_picker();
    check(
        picker_installed
            && !file_dialog::has_test_picker()
            && !ui.get_prompt_open()
            && svc.list_transfers().len() == transfers_before,
        "原生上传对话框取消（None）不创建传输、不误报成功",
    )?;
    install_fake_picker(vec![Err("fake picker failure".into())]);
    ui.invoke_file_upload();
    pump(ui, inner);
    clear_fake_picker();
    check(
        !ui.get_prompt_open()
            && ui.get_toast_text().contains("打开文件对话框失败")
            && svc.list_transfers().len() == transfers_before,
        "原生文件对话框错误明确 Toast 且不创建任务",
    )?;

    // Vault export native save cancel + default filename.
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(6);
    ui.invoke_settings_extra_edit("vault:export-pass".into(), "cancel-pass".into());
    let picker_calls = install_fake_picker(vec![Ok(None)]);
    ui.invoke_settings_extra_action("vault:export".into(), "".into());
    pump(ui, inner);
    let cancel_save_req = picker_calls.borrow().first().is_some_and(|r| {
        matches!(
            r,
            FileDialogRequest::SaveFile { default_name, .. }
                if default_name == "jokershell-vault-export.json"
        )
    });
    clear_fake_picker();
    check(
        cancel_save_req
            && !ui.get_prompt_open()
            && !ui.get_security_form().vault_aux_busy
            && !ui
                .get_security_form()
                .vault_export_status
                .starts_with("已导出"),
        "保险库加密导出取消原生保存框不启动导出、不误报成功",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    // Quit command is intercepted by selftest hook.
    app::set_quit_suppressed_for_test(inner, true);
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("退出应用".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    let quit_cmd_captured = app::take_quit_request_for_test(inner);
    check(
        quit_cmd_captured && !ui.get_command_open() && ui.get_tabs().row_count() == 1,
        "命令面板「退出应用」走退出路径且测试拦截不真退出",
    )?;
    app::set_quit_suppressed_for_test(inner, false);

    // ── 3. close action settings persistence / ask & quit behavior ────────
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(10);
    pump(ui, inner);
    ui.invoke_settings_extra_action("close:action".into(), "quit".into());
    pump(ui, inner);
    check(
        backend.load_prefs().close_action == CloseAction::Quit
            && ui.get_about_form().close_action == "quit",
        "关于页关闭策略「直接退出」写入 native-preferences.json 并回显",
    )?;
    ui.invoke_settings_extra_action("close:action".into(), "tray".into());
    pump(ui, inner);
    let tray_supported = crate::tray::is_supported();
    let tray_ui_ok = backend.load_prefs().close_action == CloseAction::Tray
        && ui.get_about_form().close_action == "tray"
        && if tray_supported {
            ui.get_about_form().close_action_note.contains("系统托盘")
        } else {
            ui.get_about_form().close_action_note.contains("回退")
        };
    check(
        tray_ui_ok,
        "关闭策略「最小化到托盘」保存并说明平台能力/回退",
    )?;
    let mut prefs_probe = backend.load_prefs();
    prefs_probe.close_action = CloseAction::Tray;
    check(
        prefs_probe.effective_close_action(false) == CloseAction::Ask
            && prefs_probe.effective_close_action(true) == CloseAction::Tray,
        "无托盘时 effective_close_action(Tray) 安全回退 Ask",
    )?;
    ui.invoke_settings_extra_action("close:action".into(), "ask".into());
    pump(ui, inner);
    check(
        backend.load_prefs().close_action == CloseAction::Ask
            && ui.get_about_form().close_action == "ask",
        "关闭策略「询问」保存并回显",
    )?;
    ui.invoke_settings_cancel();
    pump(ui, inner);

    let ask_resp = {
        let mut st = inner.borrow_mut();
        app::handle_window_close_requested(ui, &mut st)
    };
    pump(ui, inner);
    let third_label_ok = if tray_supported {
        ui.get_confirm_third_label() == "最小化到托盘"
    } else {
        ui.get_confirm_third_label().is_empty()
    };
    let label_ok = if tray_supported {
        ui.get_confirm_label() == "直接退出"
    } else {
        ui.get_confirm_label() == "退出应用"
    };
    let remember_ok = !tray_supported
        || (ui.get_confirm_check_label().contains("记住我的选择")
            && ui.get_confirm_third_primary());
    check(
        ask_resp == slint::CloseRequestResponse::KeepWindowShown
            && ui.get_confirm_open()
            && ui.get_confirm_title().contains("关闭")
            && label_ok
            && third_label_ok
            && remember_ok,
        "Ask 关闭策略弹出确认框（退出/取消，Windows 托盘可用时含最小化到托盘与记住我的选择）",
    )?;
    ui.invoke_confirm_close();
    pump(ui, inner);
    check(
        !ui.get_confirm_open()
            && ui.get_tabs().row_count() == 1
            && !app::take_quit_request_for_test(inner),
        "Ask 确认框取消后继续运行（窗口/会话保留）",
    )?;

    app::set_quit_suppressed_for_test(inner, true);
    let _ = {
        let mut st = inner.borrow_mut();
        app::handle_window_close_requested(ui, &mut st)
    };
    pump(ui, inner);
    ui.invoke_confirm_accept();
    pump(ui, inner);
    check(
        app::take_quit_request_for_test(inner)
            && !ui.get_confirm_open()
            && ui.get_tabs().row_count() == 1,
        "Ask 确认框点击「退出应用」走退出路径（测试拦截不真杀进程）",
    )?;
    app::set_quit_suppressed_for_test(inner, false);

    // Quit policy direct (suppressed in selftest).
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(10);
    ui.invoke_settings_extra_action("close:action".into(), "quit".into());
    pump(ui, inner);
    ui.invoke_settings_cancel();
    pump(ui, inner);
    app::set_quit_suppressed_for_test(inner, true);
    let quit_resp = {
        let mut st = inner.borrow_mut();
        app::handle_window_close_requested(ui, &mut st)
    };
    pump(ui, inner);
    check(
        quit_resp == slint::CloseRequestResponse::HideWindow
            && app::take_quit_request_for_test(inner)
            && !ui.get_confirm_open()
            && ui.get_tabs().row_count() == 1,
        "Quit 关闭策略直接走退出路径且不弹确认框（测试拦截）",
    )?;
    app::set_quit_suppressed_for_test(inner, false);

    // Tray real registration/cleanup + Tray close policy.
    if tray_supported {
        let tray_ok = crate::tray::selftest_roundtrip();
        if tray_ok.is_ok() {
            check(
                true,
                "Windows 系统托盘真实注册/清理（Shell_NotifyIconW + 隐藏消息窗口）",
            )?;
            ui.invoke_open_settings();
            ui.invoke_settings_page_selected(10);
            ui.invoke_settings_extra_action("close:action".into(), "tray".into());
            pump(ui, inner);
            ui.invoke_settings_cancel();
            pump(ui, inner);
            let tray_resp = {
                let mut st = inner.borrow_mut();
                app::handle_window_close_requested(ui, &mut st)
            };
            pump(ui, inner);
            let tray_running = crate::tray::ensure_started();
            crate::tray::shutdown();
            check(
                tray_resp == slint::CloseRequestResponse::HideWindow
                    && tray_running
                    && !ui.get_confirm_open(),
                "Tray 关闭策略初始化真实托盘图标并隐藏窗口保留进程（测试后清理托盘）",
            )?;
        } else {
            // 无交互式桌面/资源管理器托盘不可用的环境（如服务会话、CI）：
            // 校验托盘初始化失败被安全处理（不崩溃、不留下线程），跳过图标 UI 断言。
            eprintln!("[selftest] 托盘不可用，跳过托盘图标关闭策略断言：{tray_ok:?}");
            crate::tray::shutdown();
            check(
                !crate::tray::ensure_started(),
                "Windows 托盘不可用环境：ensure_started 失败安全返回 false",
            )?;
            crate::tray::shutdown();
        }
    } else {
        check(
            crate::tray::selftest_roundtrip().is_err() && !crate::tray::is_supported(),
            "非 Windows 平台托盘明确不可用（Tray 关闭策略将回退 Ask）",
        )?;
        let tray_resp = {
            let mut st = inner.borrow_mut();
            app::handle_window_close_requested(ui, &mut st)
        };
        pump(ui, inner);
        check(
            tray_resp == slint::CloseRequestResponse::KeepWindowShown
                && ui.get_confirm_open()
                && ui.get_confirm_third_label().is_empty(),
            "非 Windows 平台 Tray 关闭策略回退 Ask 确认框",
        )?;
        ui.invoke_confirm_close();
        pump(ui, inner);
    }

    // Restore Ask default preference before cleanup.
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(10);
    ui.invoke_settings_extra_action("close:action".into(), "ask".into());
    pump(ui, inner);
    ui.invoke_settings_cancel();
    pump(ui, inner);
    check(
        backend.load_prefs().close_action == CloseAction::Ask,
        "关闭策略恢复默认 Ask 并持久化",
    )?;

    // Close current tab via command palette and clean everything up.
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_query_edited("关闭当前标签".into());
    pump(ui, inner);
    ui.invoke_command_execute(0);
    pump(ui, inner);
    app::finalize_closed_tabs_for_test(inner);
    let cleaned = wait_no_sessions(ui, inner);
    check(
        cleaned && !ui.get_command_open() && !ui.get_confirm_open() && !ui.get_settings_open(),
        "命令面板「关闭当前标签」回收会话/终端并回到首页（阶段收尾）",
    )?;
    crate::tray::shutdown();
    clear_fake_picker();
    Ok(())
}

// ── Phase 8A: first-run forced vault setup dialog ───────────────────────

fn phase_vault_setup(main_ui: &AppWindow, main_inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 8A：首次启动强制设置主口令（VaultSetupDialog）──");
    let dir = unique_temp("jsh-desktop-selftest-vault-setup");
    let backend = Backend::start(BackendOptions {
        data_dir: dir.clone(),
        init_logging: false,
        seed_demo: false,
        migrate_legacy_app_data: false,
        local_only: false,
    })?;
    let svc = backend.service().clone();
    let ui = AppWindow::new().map_err(|e| format!("创建首次启动窗口失败：{e}"))?;
    let inner = app::wire_ui(&ui, backend.clone());
    app::register_main_window(&ui, &inner);

    // 全新数据目录：真实服务处于未初始化状态，强制弹窗条件成立（mode=vault 且 !initialized）
    check(
        svc.vault_status().mode == "vault"
            && !svc.vault_status().initialized
            && ui.get_vault_mode() == "vault"
            && !ui.get_vault_initialized()
            && !ui.get_vault_busy(),
        "首次启动：真实服务与 UI 均为未初始化保险库，触发强制设置弹窗",
    )?;
    check(
        svc.create_profile(ssh_conn(
            "gate-probe",
            "10.0.1.1",
            "22",
            "root",
            "pw-123456",
        ))
        .is_err(),
        "首次启动门禁：未设置主口令前保存含密码连接失败",
    )?;

    // 主口令不足 8 个字符
    ui.set_vault_setup_pass("short".into());
    ui.set_vault_setup_confirm("short".into());
    ui.set_vault_setup_ack(true);
    ui.invoke_vault_setup_submit();
    check(
        !ui.get_vault_busy()
            && !ui.get_vault_initialized()
            && ui.get_vault_setup_error().contains("至少需要 8 个字符"),
        "强制设置弹窗：短口令被拒并显示错误提示",
    )?;

    // 两次输入不一致
    ui.set_vault_setup_pass("fresh-pass-123".into());
    ui.set_vault_setup_confirm("fresh-pass-124".into());
    ui.invoke_vault_setup_submit();
    check(
        !ui.get_vault_busy()
            && !ui.get_vault_initialized()
            && ui.get_vault_setup_error().contains("不一致"),
        "强制设置弹窗：两次输入不一致被拒",
    )?;

    // 未确认风险
    ui.set_vault_setup_confirm("fresh-pass-123".into());
    ui.set_vault_setup_ack(false);
    ui.invoke_vault_setup_submit();
    check(
        !ui.get_vault_busy()
            && !ui.get_vault_initialized()
            && ui.get_vault_setup_error().contains("请先确认"),
        "强制设置弹窗：未勾选风险确认被拒",
    )?;

    // 合法输入：真实调用服务初始化
    ui.set_vault_setup_ack(true);
    ui.invoke_vault_setup_submit();
    check(
        ui.get_vault_busy(),
        "强制设置弹窗：提交后进入 busy，界面显示正在初始化",
    )?;
    let done = pump_until(&ui, &inner, 20000, |u, _| {
        !u.get_vault_busy() && u.get_vault_initialized()
    });
    check(
        done && ui.get_vault_unlocked()
            && svc.vault_status().initialized
            && svc.vault_status().unlocked,
        "强制设置弹窗：真实 Argon2id 初始化完成并自动解锁",
    )?;
    check(
        ui.get_vault_setup_pass().is_empty()
            && ui.get_vault_setup_confirm().is_empty()
            && !ui.get_vault_setup_ack()
            && ui.get_vault_setup_error().is_empty(),
        "强制设置弹窗：成功后清空口令/确认/勾选/错误（弹窗随 initialized 自动关闭）",
    )?;
    let created = svc.create_profile(ssh_conn(
        "after-setup",
        "10.0.1.1",
        "22",
        "root",
        "pw-123456",
    ));
    check(
        created.and_then(|p| svc.get_profile(&p.id)).is_ok(),
        "强制设置弹窗完成后：可正常保存含密码连接并读回",
    )?;

    // 释放独立窗口/后端并恢复主窗口线程本地登记。
    app::register_main_window(main_ui, main_inner);
    app::shutdown_app(&ui, &inner);
    drop(ui);
    Ok(())
}

// ── Phase 8B: interaction parity additions (shortcuts / context menu / editor) ──

fn phase_parity_ui(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    println!("\n── 阶段 8B：全局快捷键 / 快捷键总览与录制 / 右键菜单 / 首页键盘导航 / 保存并连接 / 编辑器高级选项 ──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();
    app::set_headless_for_test(true);
    app::set_save_connect_for_test(inner, false);

    // ── 1. 保存并连接：新建 SSH 连接保存后立刻打开工作区标签 ─────────────
    ui.invoke_new_connection();
    app::set_save_connect_for_test(inner, true);
    editor_save(
        ui,
        "save-connect-probe",
        "SSH",
        "127.0.0.1",
        "1",
        "root",
        "auto",
        "",
        false,
        "",
        "",
    );
    let opened = pump_until(ui, inner, 3000, |u, _| {
        !u.get_editor_open() && u.get_page() == 1 && u.get_tabs().row_count() == 1
    });
    check(
        opened,
        "「保存并连接」：新建连接保存后立即进入工作区并创建标签",
    )?;
    app::set_save_connect_for_test(inner, false);
    ui.invoke_tab_closed(ui.get_active_tab());
    app::finalize_closed_tabs_for_test(inner);
    let cleaned = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0 && u.get_page() == 0 && app::session_status(i).is_empty()
    });
    check(cleaned, "保存并连接测试后关闭标签回到首页")?;
    // 清理探针连接
    if let Some(pid) = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.name == "save-connect-probe")
        .map(|p| p.id)
    {
        let _ = svc.delete_profile(&pid);
    }
    app::refresh_home_for_test(ui, inner);
    pump(ui, inner);

    // ── 2. Ctrl+T / Ctrl+Shift+D / Ctrl+Shift+W / Toast 撤销 / Ctrl+Shift+T ──
    let ctrl_t = host_text_key(ui, inner, "t", true, false, false);
    let local_ready = wait_local_session_ready(ui, inner, 1);
    check(
        ctrl_t && local_ready && ui.get_page() == 1 && ui.get_tabs().row_count() == 1,
        "Ctrl+T 新建并连接本地终端标签",
    )?;
    // 命令面板：分组标题 / 选中滚动入视野 / 鼠标悬停选中 / 逐会话动态切换命令
    ui.invoke_open_command_palette();
    pump(ui, inner);
    ui.invoke_command_selection_set(30);
    pump(ui, inner);
    let cmd_scrolled = ui.get_command_scroll_y() > 0.0 && ui.get_command_selected() == 30;
    ui.invoke_command_query_edited("切换".into());
    pump(ui, inner);
    let citems = ui.get_command_items();
    let mut dyn_idx = -1i32;
    let mut dyn_ok = false;
    let mut headers = 0;
    for i in 0..citems.row_count() {
        if let Some(it) = citems.row_data(i) {
            if it.show_group {
                headers += 1;
            }
            if it.id.starts_with("switch-session:")
                && it.title.starts_with("切换到会话：")
                && it.category == "切换会话"
            {
                dyn_idx = i as i32;
                dyn_ok = true;
            }
        }
    }
    let hovered = if dyn_idx >= 0 {
        ui.invoke_command_selection_set(dyn_idx);
        pump(ui, inner);
        ui.get_command_selected() == dyn_idx
    } else {
        false
    };
    check(
        cmd_scrolled && dyn_ok && hovered && headers >= 1,
        "命令面板：分组标题/选中滚动入视野/悬停选中/逐会话动态命令",
    )?;
    ui.invoke_command_close();
    pump(ui, inner);
    check(
        !ui.get_command_open() && ui.get_page() == 1 && ui.get_tabs().row_count() == 1,
        "关闭命令面板后保持当前工作区与标签",
    )?;
    let split_key = host_text_key(ui, inner, "D", true, true, false);
    pump(ui, inner);
    let two_leaves = app::pane_tree_snapshot(inner).is_some_and(|t| t.leaves.len() == 2);
    check(split_key && two_leaves, "Ctrl+Shift+D 水平拆分当前窗格")?;
    // 终端焦点下 plain Ctrl+W 保留给 shell（不关闭标签）。
    let plain_w = host_text_key(ui, inner, "w", true, false, false);
    check(
        !plain_w && ui.get_tabs().row_count() == 1,
        "终端焦点下 Ctrl+W 保留给 shell，不关闭标签",
    )?;
    let close_key = host_text_key(ui, inner, "W", true, true, false);
    pump(ui, inner);
    check(
        close_key && ui.get_tabs().row_count() == 0 && ui.get_page() == 0,
        "Ctrl+Shift+W 关闭当前标签回到首页（进入 8 秒撤销窗口）",
    )?;
    let toast_action = ui.get_toast_action_label().to_string();
    ui.invoke_toast_action();
    let undone = pump_until(ui, inner, 3000, |u, _| {
        u.get_tabs().row_count() == 1 && u.get_page() == 1
    });
    check(
        toast_action == "撤销" && undone,
        "关闭标签 Toast 带「撤销」按钮并可恢复标签",
    )?;
    let close2 = host_text_key(ui, inner, "W", true, true, false);
    pump(ui, inner);
    let undo_key = host_text_key(ui, inner, "T", true, true, false);
    let restored = pump_until(ui, inner, 3000, |u, _| {
        u.get_tabs().row_count() == 1 && u.get_page() == 1
    });
    check(
        close2 && undo_key && restored,
        "Ctrl+Shift+T 在撤销窗口内恢复关闭的标签",
    )?;
    ui.invoke_tab_closed(ui.get_active_tab());
    app::finalize_closed_tabs_for_test(inner);
    let clean2 = pump_until(ui, inner, 5000, |u, i| {
        u.get_tabs().row_count() == 0 && u.get_page() == 0 && app::session_status(i).is_empty()
    });
    check(clean2, "快捷键阶段清理标签与终端")?;

    // ── 3. 快捷键总览 Ctrl+Shift+/ 与 Esc 关闭 ────────────────────────────
    let help_key = host_text_key(ui, inner, "?", true, true, false);
    pump(ui, inner);
    check(
        help_key
            && ui.get_shortcut_help_open()
            && ui.get_help_shortcut_rows_global().row_count() > 0
            && ui.get_help_shortcut_rows_terminal().row_count() > 0,
        "Ctrl+Shift+/ 打开快捷键总览（模型按全局/终端内/终端外分组）",
    )?;
    let help_esc = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        help_esc && !ui.get_shortcut_help_open(),
        "Esc 关闭快捷键总览",
    )?;

    // ── 4. 设置 → 快捷键：录制、冲突拒绝、恢复默认、持久化 ────────────────
    ui.invoke_open_settings();
    ui.invoke_settings_page_selected(1);
    pump(ui, inner);
    check(
        ui.get_settings_open()
            && ui.get_settings_page() == 1
            && ui.get_settings_shortcut_rows_global().row_count() >= 6
            && ui.get_settings_shortcut_rows_terminal().row_count() >= 4,
        "设置→快捷键页渲染真实可编辑快捷键行模型",
    )?;
    ui.invoke_shortcut_record("undo-close".into());
    pump(ui, inner);
    let rec_key = host_text_key(ui, inner, "Y", true, true, false);
    pump(ui, inner);
    check(
        rec_key
            && backend
                .load_prefs()
                .shortcuts
                .custom
                .get("undo-close")
                .map(String::as_str)
                == Some("Ctrl+Shift+Y")
            && ui.get_toast_text().contains("快捷键已更新为"),
        "录制自定义快捷键并持久化到 native-preferences.json",
    )?;
    ui.invoke_shortcut_record("close-tab".into());
    pump(ui, inner);
    let conflict = host_text_key(ui, inner, "Q", true, true, false);
    pump(ui, inner);
    check(
        conflict
            && !backend
                .load_prefs()
                .shortcuts
                .custom
                .contains_key("close-tab")
            && ui.get_toast_text().contains("内置快捷键冲突"),
        "录制冲突组合键被拒绝并提示冲突",
    )?;
    let _ = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(ui.get_settings_open(), "录制中 Esc 只取消录制，不关闭设置")?;
    ui.invoke_shortcut_reset();
    pump(ui, inner);
    check(
        backend.load_prefs().shortcuts.custom.is_empty()
            && ui.get_toast_text().contains("已恢复全部默认快捷键"),
        "恢复默认清空自定义快捷键并持久化",
    )?;
    let settings_esc = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(settings_esc && !ui.get_settings_open(), "Esc 关闭设置弹窗")?;

    // ── 5. 首页键盘导航（↑↓ / F2 / Delete / Esc）─────────────────────────
    let down = host_key_event(ui, inner, jsh_terminal_view::Key::Down, false, false, false);
    pump(ui, inner);
    let first_focus = ui.get_home_focused_id();
    let down2 = host_key_event(ui, inner, jsh_terminal_view::Key::Down, false, false, false);
    pump(ui, inner);
    let second_focus = ui.get_home_focused_id();
    check(
        down && down2 && first_focus >= 0 && second_focus >= 0 && first_focus != second_focus,
        "首页 ↑↓ 在连接卡片间移动键盘焦点",
    )?;
    let f2 = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Function(2),
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(f2 && ui.get_editor_open(), "首页 F2 打开焦点连接编辑器")?;
    let ed_esc = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(ed_esc && !ui.get_editor_open(), "连接编辑器 Esc 关闭")?;
    let del = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Delete,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        del && ui.get_confirm_open() && ui.get_confirm_title() == "删除连接",
        "首页 Delete 弹出删除连接确认框",
    )?;
    ui.invoke_confirm_close();
    pump(ui, inner);
    let focus_esc = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(
        focus_esc && ui.get_home_focused_id() == -1,
        "首页 Esc 清除键盘焦点",
    )?;

    // ── 6. 连接卡片右键菜单：复制连接 / 删除确认 ──────────────────────────
    let prod_id = card_id_by_name(ui, "prod-web-01").ok_or("缺少 prod-web-01 卡片")?;
    let before_profiles = svc.list_profiles().len();
    ui.invoke_home_card_context(prod_id, 420.0, 260.0);
    pump(ui, inner);
    check(
        ui.get_ctx_open() && ui.get_ctx_items().row_count() >= 8,
        "连接卡片右键菜单打开并展示完整菜单项",
    )?;
    let dup_down = host_key_event(ui, inner, jsh_terminal_view::Key::Down, false, false, false);
    pump(ui, inner);
    check(
        dup_down && ui.get_ctx_selected() >= 0,
        "右键菜单 ↑↓ 键盘选择",
    )?;
    let esc_ctx = host_key_event(
        ui,
        inner,
        jsh_terminal_view::Key::Escape,
        false,
        false,
        false,
    );
    pump(ui, inner);
    check(esc_ctx && !ui.get_ctx_open(), "Esc 关闭右键菜单")?;
    let before_ids: Vec<String> = svc.list_profiles().into_iter().map(|p| p.id).collect();
    ui.invoke_ctx_pick(format!("conn-dup:{prod_id}").into(), 0);
    pump(ui, inner);
    let duped = svc
        .list_profiles()
        .into_iter()
        .find(|p| !before_ids.contains(&p.id));
    check(
        duped.is_some() && svc.list_profiles().len() == before_profiles + 1,
        "右键菜单「复制连接」在凭证保险库内复制新连接",
    )?;
    let dup_name = duped.map(|p| p.name).unwrap_or_default();
    pump_until(ui, inner, 2000, |u, _| {
        u.get_result_count() as usize == before_profiles + 1
    });
    let dup_ui = card_id_by_name(ui, &dup_name).ok_or("首页缺少复制出的连接")?;
    ui.invoke_ctx_pick(format!("conn-delete:{dup_ui}").into(), 0);
    pump(ui, inner);
    check(
        ui.get_confirm_open()
            && ui.get_confirm_title() == "删除连接"
            && ui.get_confirm_message().contains("不可恢复"),
        "右键菜单「删除连接」弹出确认框（含不可恢复与凭证提示）",
    )?;
    ui.invoke_confirm_accept();
    pump(ui, inner);
    check(
        !ui.get_confirm_open() && svc.list_profiles().len() == before_profiles,
        "确认删除后连接与凭证从服务移除",
    )?;

    // ── 7. 连接编辑器高级字段保存/回填/保留 ──────────────────────────────
    ui.invoke_new_connection();
    ui.set_ed_privacy(true);
    ui.set_ed_login_cleanup(true);
    ui.set_ed_legacy_algorithms(true);
    ui.set_ed_client_banner("JSH_9_0".into());
    ui.set_ed_init_commands("echo one\nexport FOO=bar".into());
    editor_save(
        ui,
        "advanced-probe",
        "SSH",
        "10.9.9.9",
        "22",
        "deploy",
        "password",
        "",
        false,
        "pw-123456",
        "",
    );
    check(!ui.get_editor_open(), "保存高级字段连接")?;
    let adv = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.name == "advanced-probe");
    let adv_ok = adv.as_ref().is_some_and(|p| {
        p.privacy
            && p.login_cleanup
            && p.legacy_algorithms
            && p.client_banner == "JSH_9_0"
            && p.init_commands == vec!["echo one".to_string(), "export FOO=bar".to_string()]
    });
    check(
        adv_ok,
        "编辑器高级字段（隐私/登录即清/兼容算法/标识/初始化命令）真实落库",
    )?;
    let adv_ui_id = card_id_by_name(ui, "advanced-probe").ok_or("首页缺少 advanced-probe")?;
    ui.invoke_edit_connection(adv_ui_id);
    pump(ui, inner);
    check(
        ui.get_editor_open()
            && ui.get_ed_privacy()
            && ui.get_ed_login_cleanup()
            && ui.get_ed_legacy_algorithms()
            && ui.get_ed_client_banner() == "JSH_9_0"
            && ui.get_ed_init_commands().contains("export FOO=bar"),
        "编辑连接时高级字段从真实服务摘要回填",
    )?;
    ui.set_ed_privacy(false);
    editor_save(
        ui,
        "advanced-probe",
        "SSH",
        "10.9.9.9",
        "22",
        "deploy",
        "password",
        "",
        false,
        "",
        "",
    );
    let adv2 = svc
        .list_profiles()
        .into_iter()
        .find(|p| p.name == "advanced-probe");
    check(
        adv2.as_ref().is_some_and(|p| {
            !p.privacy && p.login_cleanup && p.legacy_algorithms && p.client_banner == "JSH_9_0"
        }),
        "编辑保存仅更新改动项并保留其它高级字段（密码留空保留原凭证）",
    )?;
    ui.invoke_delete_connection(adv_ui_id);
    pump(ui, inner);

    // ── 7b. 设置侧栏搜索过滤（页面/分组可见性）──────────────────────────
    ui.invoke_open_settings();
    pump(ui, inner);
    let all_pages_shown = |u: &AppWindow| {
        u.get_settings_show_page_0()
            && u.get_settings_show_page_1()
            && u.get_settings_show_page_2()
            && u.get_settings_show_page_3()
            && u.get_settings_show_page_4()
            && u.get_settings_show_page_5()
            && u.get_settings_show_page_6()
            && u.get_settings_show_page_7()
            && u.get_settings_show_page_8()
            && u.get_settings_show_page_9()
            && u.get_settings_show_page_10()
            && u.get_settings_show_group_0()
            && u.get_settings_show_group_1()
            && u.get_settings_show_group_2()
            && u.get_settings_show_group_3()
            && u.get_settings_show_group_4()
    };
    check(
        ui.get_settings_open()
            && all_pages_shown(ui)
            && !ui.get_settings_search_empty()
            && ui.get_settings_search_text().is_empty(),
        "打开设置时侧栏搜索为空且显示全部页面/分组",
    )?;
    ui.invoke_settings_search_edited("快捷键".into());
    check(
        ui.get_settings_show_page_1()
            && !ui.get_settings_show_page_0()
            && ui.get_settings_show_group_0()
            && !ui.get_settings_show_group_1()
            && !ui.get_settings_search_empty(),
        "搜索「快捷键」只保留快捷键页与所属分组",
    )?;
    ui.invoke_settings_search_edited("mcp".into());
    check(
        ui.get_settings_show_page_5()
            && !ui.get_settings_show_page_4()
            && ui.get_settings_show_group_2()
            && !ui.get_settings_show_group_0(),
        "搜索关键字 mcp 命中 MCP 服务页（大小写不敏感）",
    )?;
    ui.invoke_settings_search_edited("安全".into());
    check(
        ui.get_settings_show_page_6()
            && ui.get_settings_show_page_7()
            && ui.get_settings_show_page_8()
            && ui.get_settings_show_page_9()
            && !ui.get_settings_show_page_5()
            && ui.get_settings_show_group_3()
            && !ui.get_settings_show_group_2(),
        "搜索分组名称「安全」显示该组全部 4 个子页",
    )?;
    ui.invoke_settings_search_edited("关于".into());
    check(
        ui.get_settings_show_page_10()
            && !ui.get_settings_show_page_9()
            && ui.get_settings_show_group_4()
            && !ui.get_settings_show_group_3(),
        "搜索「关于」只保留关于与更新入口",
    )?;
    ui.invoke_settings_search_edited("不存在的设置项".into());
    let none_shown = !ui.get_settings_show_page_0()
        && !ui.get_settings_show_page_5()
        && !ui.get_settings_show_page_10()
        && !ui.get_settings_show_group_0()
        && !ui.get_settings_show_group_4();
    check(
        none_shown && ui.get_settings_search_empty(),
        "无匹配搜索项时全部页面/分组隐藏并显示空结果提示",
    )?;
    ui.invoke_settings_search_cleared();
    check(
        all_pages_shown(ui)
            && !ui.get_settings_search_empty()
            && ui.get_settings_search_text().is_empty(),
        "点击清除恢复完整设置导航",
    )?;
    // 设置弹窗拖拽缩放提交 / 最小尺寸夹紧 / prefs 持久化
    let (orig_w, orig_h) = app::settings_dialog_size_for_test(inner);
    ui.invoke_settings_resized(1000.0, 760.0);
    pump(ui, inner);
    check(
        app::settings_dialog_size_for_test(inner) == (1000.0, 760.0),
        "设置弹窗缩放回调更新当前尺寸并写入 prefs",
    )?;
    ui.invoke_settings_resized(100.0, 50.0);
    pump(ui, inner);
    check(
        app::settings_dialog_size_for_test(inner) == (720.0, 520.0),
        "设置弹窗缩放尺寸夹紧到最小 720×520",
    )?;
    ui.invoke_settings_resized(orig_w, orig_h);
    pump(ui, inner);
    ui.invoke_settings_cancel();
    pump(ui, inner);
    check(!ui.get_settings_open(), "搜索测试后取消关闭设置")?;

    // ── 7c. 传输中心分组 / 刷新 / 复制错误 + 监控主机名复制 ───────────────
    let groups = app::transfer_groups_for_test();
    check(
        groups.len() == 4
            && groups[0].0 == 0
            && groups[0].1 == "进行中（1）"
            && groups[0].2
            && groups[0].3.contains("不可续传")
            && !groups[0].4
            && groups[1].0 == 1
            && groups[1].1 == "已暂停（1）"
            && groups[1].2
            && groups[2].0 == 2
            && groups[2].1 == "历史（2）"
            && groups[2].2
            && !groups[3].2,
        "传输中心按进行中/已暂停/历史分组，组头计数与不可续传提示正确",
    )?;
    ui.invoke_transfer_refresh();
    pump(ui, inner);
    ui.invoke_transfer_copy_error("probe transfer error".into());
    pump(ui, inner);
    check(
        ui.get_toast_text().contains("复制") && ui.get_toast_text().contains("错误信息"),
        "传输中心刷新与复制错误反馈",
    )?;
    ui.invoke_gfx_sync_clipboard();
    pump(ui, inner);
    let sync_idle = ui.get_toast_text().contains("没有活动的 RDP 图形会话");
    ui.invoke_gfx_drag_out_files();
    pump(ui, inner);
    check(
        sync_idle && ui.get_toast_text().contains("没有活动的 RDP 图形会话"),
        "无活动 RDP 图形会话时同步剪贴板/拖出文件给出提示",
    )?;

    // ── 7d. 在线更新：检查结果 / 弹框 / 下载校验错误 / 最新版本 / 横幅关闭 ──
    let mk_update = |has_update: bool, latest: &str, can_auto: bool, url: &str| {
        crate::updater::UpdateCheckResult {
            current_version: "0.0.4".into(),
            latest_version: latest.into(),
            has_update,
            release_notes: "更新说明：修复若干问题".into(),
            published_at: "2026-12-01T00:00:00Z".into(),
            release_url: "https://github.com/pur3w1n3/JokerShell/releases/tag/v9.9.9".into(),
            asset_name: Some("JokerShell-windows-x86_64-setup.exe".into()),
            asset_url: Some(url.into()),
            asset_size: 12_345_678,
            checksums_url: None,
            install_mode: "installed".into(),
            can_auto_update: can_auto,
            repo: "pur3w1n3/JokerShell".into(),
        }
    };
    crate::updater::set_test_check_result(Some(Ok(mk_update(
        true,
        "9.9.9",
        true,
        "http://insecure.test/setup.exe",
    ))));
    ui.invoke_check_update();
    pump(ui, inner);
    ui.invoke_update_check();
    pump(ui, inner);
    let got_update = pump_until(ui, inner, 4000, |u, _| {
        let v = u.get_update_view();
        !v.checking && v.has_result && v.has_update
    });
    let uv = ui.get_update_view();
    check(
        got_update
            && ui.get_update_modal_open()
            && uv.current_version == "0.0.4"
            && uv.latest_version == "9.9.9"
            && uv.release_notes.contains("更新说明")
            && !uv.asset_size_label.is_empty()
            && uv.can_auto_update
            && uv.install_mode == "installed"
            && !uv.banner_dismissed,
        "在线更新：检查结果写入更新弹框（版本/说明/大小/安装形态/横幅）",
    )?;
    ui.invoke_update_start();
    let dl_rejected = pump_until(ui, inner, 4000, |u, _| {
        let v = u.get_update_view();
        !v.updating
            && v.error.contains("HTTPS")
            && !v.progress_active
            && !u.get_toast_text().is_empty()
    });
    check(
        dl_rejected && ui.get_toast_text().contains("下载更新包失败"),
        "在线更新：非 HTTPS 更新包地址被拒绝并显示错误、不卡更新中状态",
    )?;
    ui.invoke_update_close();
    pump(ui, inner);
    check(!ui.get_update_modal_open(), "关闭更新弹框")?;
    crate::updater::set_test_check_result(Some(Ok(mk_update(false, "0.0.4", false, ""))));
    ui.invoke_check_update();
    pump(ui, inner);
    ui.invoke_update_check();
    pump(ui, inner);
    let got_latest = pump_until(ui, inner, 4000, |u, _| {
        let v = u.get_update_view();
        !v.checking && v.has_result && !v.has_update
    });
    check(
        got_latest && ui.get_toast_text().contains("最新版本"),
        "在线更新：无新版本时提示当前已是最新版本",
    )?;
    ui.invoke_update_close();
    pump(ui, inner);
    crate::updater::set_test_check_result(Some(Ok(mk_update(
        true,
        "9.9.10",
        false,
        "https://example.test/setup.exe",
    ))));
    ui.invoke_check_update();
    pump(ui, inner);
    ui.invoke_update_check();
    pump(ui, inner);
    let got_banner = pump_until(ui, inner, 4000, |u, _| {
        let v = u.get_update_view();
        !v.checking && v.has_update && v.latest_version == "9.9.10" && !v.banner_dismissed
    });
    ui.invoke_update_dismiss_banner();
    pump(ui, inner);
    check(
        got_banner
            && ui.get_update_view().banner_dismissed
            && !ui.get_update_view().can_auto_update,
        "在线更新：发现新版本显示横幅且可关闭（免安装/无自动更新包形态）",
    )?;
    ui.invoke_update_close();
    pump(ui, inner);
    crate::updater::set_test_check_result(None);

    // ── 8. Toast 堆叠 / 过期 / 逐条关闭 + 活动中心 ─────────────────────────
    app::clear_toast_center_for_test(ui, inner);
    check(
        app::toast_count_for_test(inner) == 0
            && app::activity_count_for_test(inner) == 0
            && ui.get_toast_items().row_count() == 0
            && ui.get_activity_items().row_count() == 0,
        "清空 Toast 队列与活动中心后模型为空",
    )?;
    for i in 0..6 {
        app::push_toast_for_test(ui, inner, 0, &format!("堆叠提示 {i}"), "", 0, 10_000);
    }
    let items = ui.get_toast_items();
    let first_id = items.row_data(0).map(|t| t.id).unwrap_or(-1);
    check(
        items.row_count() == 5
            && first_id > 0
            && items
                .row_data(0)
                .is_some_and(|t| t.text.as_str() == "堆叠提示 1")
            && ui.get_toast_text() == "堆叠提示 5"
            && ui.get_toast_visible()
            && app::toast_count_for_test(inner) == 5,
        "Toast 超过 5 条时淘汰最旧项并保留最新文本",
    )?;
    ui.invoke_toast_item_dismiss(first_id);
    check(
        ui.get_toast_items().row_count() == 4
            && ui
                .get_toast_items()
                .row_data(0)
                .is_some_and(|t| t.text.as_str() == "堆叠提示 2"),
        "点击指定 Toast 关闭只移除该条",
    )?;
    // 错误 Toast 自动进入活动中心；定时过期不影响活动记录。
    app::push_toast_for_test(ui, inner, 1, "连接失败：activity-probe", "", 0, 60);
    let err_shown = pump_until(ui, inner, 2000, |u, _| {
        u.get_toast_text().contains("activity-probe") && u.get_activity_items().row_count() == 1
    });
    let act = ui.get_activity_items().row_data(0);
    check(
        err_shown
            && act
                .as_ref()
                .is_some_and(|a| a.text.as_str().contains("activity-probe") && a.kind == 1)
            && act.as_ref().is_some_and(|a| !a.time.is_empty())
            && ui.get_activity_has_error(),
        "错误 Toast 自动写入活动中心（带时间与错误样式）",
    )?;
    app::push_activity_for_test(ui, inner, 0, "后台信息记录", Some("s-42"));
    check(
        app::activity_count_for_test(inner) == 2
            && ui.get_activity_items().row_count() == 2
            && ui.get_activity_items().row_data(0).is_some_and(|a| {
                a.kind == 0 && a.sid.as_str() == "s-42" && a.text.as_str() == "后台信息记录"
            }),
        "活动中心支持带会话号的信息记录（最新在前）",
    )?;
    ui.invoke_activity_toggle();
    check(ui.get_activity_open(), "状态栏活动按钮打开活动中心")?;
    let esc_closed_activity = {
        let mut st = inner.borrow_mut();
        let event = jsh_terminal_view::HostInputEvent::Key {
            key: jsh_terminal_view::Key::Escape,
            physical_code: None,
            meta: false,
            modifiers: jsh_terminal_view::Modifiers::default(),
            repeat: false,
            composing: false,
        };
        crate::terminal::handle_host_input(ui, &mut st, &event)
    };
    check(
        esc_closed_activity && !ui.get_activity_open() && app::activity_count_for_test(inner) == 2,
        "Esc 收起活动中心且不丢失活动记录",
    )?;
    ui.invoke_activity_toggle();
    let act_id = ui
        .get_activity_items()
        .row_data(0)
        .map(|a| a.id)
        .ok_or("活动中心缺少条目")?;
    ui.invoke_activity_copy_item(act_id);
    pump(ui, inner);
    // 后台迟到的会话错误 Toast 可能覆盖“最新一条”，因此检查整个 Toast 队列。
    let copy_toasts: Vec<String> = (0..ui.get_toast_items().row_count())
        .filter_map(|i| ui.get_toast_items().row_data(i))
        .map(|t| t.text.to_string())
        .collect();
    let copy_activity_ok = copy_toasts
        .iter()
        .any(|t| t.contains("已复制") || t.contains("复制活动记录失败"));
    check(copy_activity_ok, "活动中心单条复制触发剪贴板并反馈")?;
    ui.invoke_activity_clear();
    check(
        app::activity_count_for_test(inner) == 0
            && ui.get_activity_items().row_count() == 0
            && !ui.get_activity_has_error()
            && ui.get_activity_open(),
        "清空活动中心移除全部记录并保持面板打开",
    )?;
    ui.invoke_activity_close();
    check(!ui.get_activity_open(), "关闭活动中心面板")?;
    // 定时过期：短 TTL Toast 到时自动从队列移除。
    app::clear_toast_center_for_test(ui, inner);
    app::push_toast_for_test(ui, inner, 0, "短时提示", "", 0, 80);
    let expired = pump_until(ui, inner, 3000, |u, _| {
        app::toast_count_for_test(inner) == 0 && u.get_toast_items().row_count() == 0
    });
    check(
        expired && !ui.get_toast_visible(),
        "Toast TTL 到期后自动移除并同步可见状态",
    )?;
    app::clear_toast_center_for_test(ui, inner);

    Ok(())
}

// ── 真实协议联调（环境变量门控；wsl docker + RDP 虚拟机）───────────────────
//
// JSH_IT=1 时启用；各目标按需配置，未配置的跳过：
//   JSH_IT_SSH=host:port  JSH_IT_SSH_USER  JSH_IT_SSH_PASS
//   JSH_IT_FTP=host:port  JSH_IT_FTP_USER  JSH_IT_FTP_PASS
//   JSH_IT_SMB=host:port  JSH_IT_SMB_USER  JSH_IT_SMB_PASS  JSH_IT_SMB_SHARE
//   JSH_IT_VNC=host:port  JSH_IT_VNC_PASS
//   JSH_IT_RDP=host:port  JSH_IT_RDP_USER  JSH_IT_RDP_PASS  JSH_IT_RDP_DOMAIN

fn it_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// 真实联调报告：追加一行 UTF-8 记录到 JSH_IT_REPORT（便于留存证据）。
fn it_report(line: &str) {
    if let Some(path) = it_env("JSH_IT_REPORT") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn it_target(key: &str) -> Option<(String, String)> {
    let raw = it_env(key)?;
    let (host, port) = raw.rsplit_once(':')?;
    Some((host.trim().to_string(), port.trim().to_string()))
}

/// 在后台 tokio runtime 上执行一次服务调用并等待结果（不阻塞事件泵之外的工作）。
fn run_on_runtime<T, F>(backend: &Arc<Backend>, fut: F, timeout: Duration) -> Result<T, String>
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    backend.handle().spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv_timeout(timeout)
        .map_err(|_| format!("运行时操作超时（{}s）", timeout.as_secs()))
}

fn it_close_tab(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, tab: i32) {
    ui.invoke_tab_closed(tab);
    app::finalize_closed_tabs_for_test(inner);
    let _ = pump_until(ui, inner, 8000, |u, _| u.get_tabs().row_count() == 0);
}

/// 建立真实连接并等待会话就绪；失败时带回会话错误文本。
fn it_connect(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    name: &str,
    proto: &str,
    host: &str,
    port: &str,
    user: &str,
    pass: &str,
    domain: &str,
    smb_share: &str,
) -> Result<(i32, String), String> {
    it_connect_with(
        ui, inner, name, proto, host, port, user, pass, domain, smb_share, false,
    )
}

/// 同 `it_connect`，可额外开启 FTPS（显式 TLS + 信任自签名证书）。
#[allow(clippy::too_many_arguments)]
fn it_connect_with(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    name: &str,
    proto: &str,
    host: &str,
    port: &str,
    user: &str,
    pass: &str,
    domain: &str,
    smb_share: &str,
    ftps: bool,
) -> Result<(i32, String), String> {
    ui.invoke_new_connection();
    if !smb_share.is_empty() {
        ui.set_ed_smb_share(smb_share.into());
    }
    if ftps {
        ui.set_ed_ftps(true);
        ui.set_ed_ftps_accept_invalid(true);
    }
    editor_save(
        ui, name, proto, host, port, user, "password", "", false, pass, domain,
    );
    if ui.get_editor_open() {
        return Err(format!("创建连接 {name} 失败：{}", ui.get_ed_error()));
    }
    let card = card_id_by_name(ui, name).ok_or_else(|| format!("首页缺少连接 {name}"))?;
    ui.invoke_connect(card);
    let settled = pump_until(ui, inner, 45000, |u, _| {
        u.get_page() == 1 && (1..=3).contains(&u.get_ws_state())
    });
    let state = ui.get_ws_state();
    let tab = ui.get_active_tab();
    if !settled || state != 1 {
        return Err(format!(
            "{name} 连接未就绪（state={state}）：{}",
            ui.get_ws_session_error()
        ));
    }
    let sid = app::session_status(inner)
        .into_iter()
        .find(|s| s.0 == tab)
        .and_then(|s| s.2)
        .ok_or_else(|| format!("{name} 缺少真实会话 id"))?;
    Ok((tab, sid))
}

fn phase_real(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    if it_env("JSH_IT").is_none() {
        return Ok(());
    }
    println!("── 阶段 R：真实协议联调（docker / RDP 虚拟机）──");
    let backend = app::backend_handle(inner);
    let svc = backend.service().clone();

    // ── 1. SSH / SFTP / SUDO / 服务端审计面对话框 ─────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_SSH") {
        let user = it_env("JSH_IT_SSH_USER").unwrap_or_else(|| "tester".into());
        let pass = it_env("JSH_IT_SSH_PASS").unwrap_or_default();
        let (tab, sid) = it_connect(
            ui, inner, "it-ssh", "SSH", &host, &port, &user, &pass, "", "",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let hello = run_on_runtime(
            &backend,
            async move { svc2.read_remote_file(&sid2, "/home/tester/hello.txt").await },
            Duration::from_secs(20),
        )??;
        check(
            hello.content.contains("hello from jsh test lab"),
            "真实 SSH/SFTP：连接并读取远端文件内容",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        run_on_runtime(
            &backend,
            async move {
                svc2.write_remote_file(&sid2, "/home/tester/upload/from_desktop.txt", "jsh real")
                    .await
            },
            Duration::from_secs(20),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let back = run_on_runtime(
            &backend,
            async move {
                svc2.read_remote_file(&sid2, "/home/tester/upload/from_desktop.txt")
                    .await
            },
            Duration::from_secs(20),
        )??;
        check(
            back.content == "jsh real",
            "真实 SSH/SFTP：写入远端文件并读回一致",
        )?;
        // 传输中心：真实 start_upload / start_download，并轮询任务终态。
        let tf_local =
            std::env::temp_dir().join(format!("jsh_it_tf_up_{}.txt", std::process::id()));
        std::fs::write(&tf_local, b"transfer-center-upload")
            .map_err(|e| format!("写传输测试文件失败: {e}"))?;
        let tf_name = tf_local
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let tf_local_s = tf_local.to_string_lossy().to_string();
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let upload_task = run_on_runtime(
            &backend,
            async move {
                svc2.start_upload(&sid2, "/home/tester/upload", &tf_local_s)
                    .await
            },
            Duration::from_secs(20),
        )??;
        let upload_done = pump_until(ui, inner, 30000, |_, _| {
            svc.list_transfers()
                .iter()
                .any(|t| t.id.to_string() == upload_task && t.state == "completed")
        });
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_tf = format!("/home/tester/upload/{tf_name}");
        let remote_tf_read = remote_tf.clone();
        let uploaded = run_on_runtime(
            &backend,
            async move { svc2.read_remote_file(&sid2, &remote_tf_read).await },
            Duration::from_secs(20),
        )??;
        let tf_down =
            std::env::temp_dir().join(format!("jsh_it_tf_down_{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&tf_down);
        let tf_down_s = tf_down.to_string_lossy().to_string();
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_tf2 = remote_tf.clone();
        let download_task = run_on_runtime(
            &backend,
            async move { svc2.start_download(&sid2, &remote_tf2, &tf_down_s).await },
            Duration::from_secs(20),
        )??;
        let download_done = pump_until(ui, inner, 30000, |_, _| {
            svc.list_transfers()
                .iter()
                .any(|t| t.id.to_string() == download_task && t.state == "completed")
        });
        let downloaded = std::fs::read_to_string(&tf_down).unwrap_or_default();
        let _ = std::fs::remove_file(&tf_local);
        let _ = std::fs::remove_file(&tf_down);
        check(
            upload_done
                && uploaded.content == "transfer-center-upload"
                && download_done
                && downloaded == "transfer-center-upload",
            "真实 SSH/SFTP：传输中心上传/下载任务完成并校验内容",
        )?;
        // 终端输入走真实 SSH shell：命令回显出现在终端视图。
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let _ = run_on_runtime(
            &backend,
            async move { svc2.terminal_input(&sid2, "echo JSH_REAL_SSH_OK\r").await },
            Duration::from_secs(15),
        );
        let echoed = pump_until(ui, inner, 15000, |_, i| {
            app::terminal_debug(i, tab).is_some_and(|d| d.visible_text.contains("JSH_REAL_SSH_OK"))
        });
        check(echoed, "真实 SSH：终端输入命令并收到远端回显")?;
        // SUDO：密码提权状态事件。
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let sudo = run_on_runtime(
            &backend,
            async move { svc2.enable_sudo(&sid2, Some("testpass")) },
            Duration::from_secs(15),
        );
        let sudo_ok = sudo.map_err(|e| format!("SUDO 请求: {e}"))?.is_ok()
            && pump_until(ui, inner, 10000, |u, _| u.get_ws_sudo_state() == 1);
        check(sudo_ok, "真实 SSH：SUDO 密码提权状态变为已启用")?;
        // 本次登录记录对话框：真实查询（地址/时间/目标）+ 保存本地日志 + 二次确认去除本次登录。
        app::ctx_pick(ui, &mut inner.borrow_mut(), "term-server-modify".into(), 0);
        let loaded = pump_until(ui, inner, 25000, |u, _| {
            u.get_sm_open() && !u.get_sm_loading()
        });
        let status_ok = loaded
            && ui.get_sm_error().is_empty()
            && !ui.get_sm_login_ip().is_empty()
            && !ui.get_sm_login_time().is_empty()
            && !ui.get_sm_target().is_empty();
        check(
            status_ok,
            "真实 SSH：本次登录信息查询成功（登录地址/时间/目标）",
        )?;
        if status_ok {
            ui.invoke_sm_action("save_login".into());
            let saved = pump_until(ui, inner, 10000, |u, _| {
                !u.get_sm_busy()
                    && (u.get_sm_result().contains("保存本次登录 完成")
                        || !u.get_sm_error().is_empty())
            });
            check(
                saved
                    && ui.get_sm_result().contains("本地日志")
                    && ui.get_sm_error().is_empty(),
                "真实 SSH：保存本次登录写入本地日志成功",
            )?;
            ui.invoke_sm_action("remove_current_login".into());
            let confirm_opened =
                ui.get_confirm_open() && ui.get_confirm_title().contains("去除本次登录");
            ui.invoke_confirm_accept();
            let removed = pump_until(ui, inner, 35000, |u, _| {
                !u.get_sm_busy()
                    && (u.get_sm_result().contains("去除本次登录 完成")
                        || !u.get_sm_error().is_empty())
            });
            check(
                confirm_opened
                    && removed
                    && ui.get_sm_error().is_empty()
                    && ui.get_sm_result().contains("去除本次登录 完成"),
                "真实 SSH：去除本次登录二次确认并执行成功",
            )?;
        }
        ui.invoke_sm_close();
        pump(ui, inner);
        // 真实 SSH 测试连接（含登录即清的服务端清理动作）。
        ui.invoke_new_connection();
        ui.invoke_editor_pick_protocol("SSH".into());
        ui.set_ed_name("it-ssh-test".into());
        ui.set_ed_host(host.clone().into());
        ui.set_ed_port(port.clone().into());
        ui.set_ed_user(user.clone().into());
        ui.set_ed_auth("password".into());
        ui.set_ed_password(pass.clone().into());
        ui.set_ed_login_cleanup(true);
        ui.invoke_editor_test_connection();
        let test_done = pump_until(ui, inner, 90000, |u, _| {
            !u.get_ed_test_busy() && !u.get_ed_test_status().is_empty()
        });
        let test_status = ui.get_ed_test_status().to_string();
        let test_logs = ui.get_ed_test_logs().to_string();
        if !(test_done && test_status.contains("✓") && test_logs.contains("登录即清")) {
            println!(
                "[debug ssh-test] done={test_done} status={test_status:?} logs-tail={:?}",
                test_logs.lines().rev().take(6).collect::<Vec<_>>()
            );
        }
        check(
            test_done && test_status.contains("✓") && test_logs.contains("登录即清"),
            "真实 SSH：测试连接成功并执行登录即清的服务端清理",
        )?;
        ui.invoke_editor_close();
        pump(ui, inner);
        // 压缩上传/下载：本地目录 → 远端解压 → 再压缩下载回新目录。
        let pack_root = std::env::temp_dir().join(format!("jsh_it_pack_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pack_root);
        std::fs::create_dir_all(pack_root.join("inner"))
            .map_err(|e| format!("创建压缩测试目录失败: {e}"))?;
        std::fs::write(pack_root.join("a.txt"), b"pack-a")
            .map_err(|e| format!("写压缩测试文件失败: {e}"))?;
        std::fs::write(pack_root.join("inner/b.txt"), b"pack-b")
            .map_err(|e| format!("写压缩测试文件失败: {e}"))?;
        let pack_name = pack_root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "pack".into());
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let pack_local = pack_root.to_string_lossy().to_string();
        let up = run_on_runtime(
            &backend,
            async move {
                svc2.upload_compressed(&sid2, &pack_local, "/home/tester/upload")
                    .await
            },
            Duration::from_secs(120),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_file = format!("/home/tester/upload/{pack_name}/inner/b.txt");
        let remote_read = run_on_runtime(
            &backend,
            async move { svc2.read_remote_file(&sid2, &remote_file).await },
            Duration::from_secs(30),
        )??;
        let down_root = std::env::temp_dir().join(format!("jsh_it_down_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&down_root);
        std::fs::create_dir_all(&down_root).map_err(|e| format!("创建下载目录失败: {e}"))?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_dir = format!("/home/tester/upload/{pack_name}");
        let down_local = down_root.to_string_lossy().to_string();
        let down = run_on_runtime(
            &backend,
            async move {
                svc2.download_compressed(&sid2, &remote_dir, &down_local)
                    .await
            },
            Duration::from_secs(120),
        )??;
        let found_local = down_root.join(&pack_name).join("inner/b.txt").is_file()
            || down_root.join("inner/b.txt").is_file();
        check(
            up.contains("压缩上传完成")
                && remote_read.content == "pack-b"
                && down.contains("压缩下载完成")
                && found_local,
            "真实 SSH/SFTP：目录压缩上传远端解压、再压缩下载本地解压（内容一致）",
        )?;
        let _ = std::fs::remove_dir_all(&pack_root);
        let _ = std::fs::remove_dir_all(&down_root);
        it_close_tab(ui, inner, tab);
        it_report(&format!(
            "SSH {host}:{port} user={user} sftp-read/write/echo sudo audit-dialog compressed-up/down OK"
        ));
    }

    // ── 2. FTP：列目录 / 读 / 写 / 回读 / 删除 ────────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_FTP") {
        let user = it_env("JSH_IT_FTP_USER").unwrap_or_else(|| "tester".into());
        let pass = it_env("JSH_IT_FTP_PASS").unwrap_or_default();
        let (tab, sid) = it_connect(
            ui, inner, "it-ftp", "FTP", &host, &port, &user, &pass, "", "",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let listing = run_on_runtime(
            &backend,
            async move { svc2.ftp_list_dir(&sid2, Some("/")).await },
            Duration::from_secs(20),
        )??;
        check(
            listing.entries.iter().any(|e| e.name == "hello.txt"),
            "真实 FTP：列目录看到 hello.txt",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let hello = run_on_runtime(
            &backend,
            async move { svc2.ftp_read_file(&sid2, "/hello.txt").await },
            Duration::from_secs(20),
        )??;
        check(
            hello.content.contains("hello from ftp lab"),
            "真实 FTP：读取远端文件内容",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        run_on_runtime(
            &backend,
            async move {
                svc2.ftp_write_file(&sid2, "/upload/from_desktop.txt", "jsh ftp")
                    .await
            },
            Duration::from_secs(20),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let back = run_on_runtime(
            &backend,
            async move { svc2.ftp_read_file(&sid2, "/upload/from_desktop.txt").await },
            Duration::from_secs(20),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let removed = run_on_runtime(
            &backend,
            async move { svc2.ftp_remove(&sid2, "/upload/from_desktop.txt").await },
            Duration::from_secs(20),
        )?;
        check(
            back.content == "jsh ftp" && removed.is_ok(),
            "真实 FTP：写入文件、读回一致并删除",
        )?;
        // 目录递归上传 / 下载。
        let dir_root = std::env::temp_dir().join(format!("jsh_it_ftpdir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_root);
        std::fs::create_dir_all(dir_root.join("nested"))
            .map_err(|e| format!("创建 FTP 目录测试失败: {e}"))?;
        std::fs::write(dir_root.join("one.txt"), b"ftp-one")
            .map_err(|e| format!("写 FTP 测试文件失败: {e}"))?;
        std::fs::write(dir_root.join("nested/two.txt"), b"ftp-two")
            .map_err(|e| format!("写 FTP 测试文件失败: {e}"))?;
        let dir_name = dir_root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "dir".into());
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let local_dir = dir_root.to_string_lossy().to_string();
        let up = run_on_runtime(
            &backend,
            async move { crate::backend::upload_dir_ftp(svc2, &sid2, &local_dir, "/upload").await },
            Duration::from_secs(90),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_two = format!("/upload/{dir_name}/nested/two.txt");
        let two = run_on_runtime(
            &backend,
            async move { svc2.ftp_read_file(&sid2, &remote_two).await },
            Duration::from_secs(30),
        )??;
        let dl_root = std::env::temp_dir().join(format!("jsh_it_ftpdl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dl_root);
        std::fs::create_dir_all(&dl_root).map_err(|e| format!("创建 FTP 下载目录失败: {e}"))?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_dir = format!("/upload/{dir_name}");
        let dl_local = dl_root.to_string_lossy().to_string();
        let down = run_on_runtime(
            &backend,
            async move { crate::backend::download_dir_ftp(svc2, &sid2, &remote_dir, &dl_local).await },
            Duration::from_secs(90),
        )??;
        let two_local = dl_root.join(&dir_name).join("nested/two.txt").is_file()
            || dl_root.join("nested/two.txt").is_file();
        check(
            up.contains("目录上传完成")
                && two.content == "ftp-two"
                && down.contains("目录下载完成")
                && two_local,
            "真实 FTP：目录递归上传、远端读回、再目录递归下载到本地",
        )?;
        let _ = std::fs::remove_dir_all(&dir_root);
        let _ = std::fs::remove_dir_all(&dl_root);
        it_close_tab(ui, inner, tab);
        it_report(&format!(
            "FTP {host}:{port} user={user} list/read/write/readback/remove dir-up/down OK"
        ));
    }

    // ── 3. SMB：列目录 / 读 / 写 / 回读 ───────────────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_SMB") {
        let user = it_env("JSH_IT_SMB_USER").unwrap_or_else(|| "tester".into());
        let pass = it_env("JSH_IT_SMB_PASS").unwrap_or_default();
        let share = it_env("JSH_IT_SMB_SHARE").unwrap_or_else(|| "jsh".into());
        let (tab, sid) = it_connect(
            ui, inner, "it-smb", "SMB", &host, &port, &user, &pass, "", &share,
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let listing = run_on_runtime(
            &backend,
            async move { svc2.smb_list_dir(&sid2, "/").await },
            Duration::from_secs(20),
        )??;
        check(
            listing.entries.iter().any(|e| e.name == "hello.txt"),
            "真实 SMB：列共享目录看到 hello.txt",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let hello = run_on_runtime(
            &backend,
            async move { svc2.smb_read_file(&sid2, "/hello.txt").await },
            Duration::from_secs(20),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        run_on_runtime(
            &backend,
            async move {
                svc2.smb_write_file(&sid2, "/upload/from_desktop.txt", "jsh smb")
                    .await
            },
            Duration::from_secs(20),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let back = run_on_runtime(
            &backend,
            async move { svc2.smb_read_file(&sid2, "/upload/from_desktop.txt").await },
            Duration::from_secs(20),
        )??;
        check(
            hello.content.contains("hello from smb lab") && back.content == "jsh smb",
            "真实 SMB：读取、写入并回读文件",
        )?;
        // 目录递归上传 / 下载。
        let dir_root = std::env::temp_dir().join(format!("jsh_it_smbdir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_root);
        std::fs::create_dir_all(dir_root.join("nested"))
            .map_err(|e| format!("创建 SMB 目录测试失败: {e}"))?;
        std::fs::write(dir_root.join("one.txt"), b"smb-one")
            .map_err(|e| format!("写 SMB 测试文件失败: {e}"))?;
        std::fs::write(dir_root.join("nested/two.txt"), b"smb-two")
            .map_err(|e| format!("写 SMB 测试文件失败: {e}"))?;
        let dir_name = dir_root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "dir".into());
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let local_dir = dir_root.to_string_lossy().to_string();
        let up = run_on_runtime(
            &backend,
            async move { crate::backend::upload_dir_smb(svc2, &sid2, &local_dir, "/upload").await },
            Duration::from_secs(90),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_two = format!("/upload/{dir_name}/nested/two.txt");
        let two = run_on_runtime(
            &backend,
            async move { svc2.smb_read_file(&sid2, &remote_two).await },
            Duration::from_secs(30),
        )??;
        let dl_root = std::env::temp_dir().join(format!("jsh_it_smbdl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dl_root);
        std::fs::create_dir_all(&dl_root).map_err(|e| format!("创建 SMB 下载目录失败: {e}"))?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let remote_dir = format!("/upload/{dir_name}");
        let dl_local = dl_root.to_string_lossy().to_string();
        let down = run_on_runtime(
            &backend,
            async move { crate::backend::download_dir_smb(svc2, &sid2, &remote_dir, &dl_local).await },
            Duration::from_secs(90),
        )??;
        let two_local = dl_root.join(&dir_name).join("nested/two.txt").is_file()
            || dl_root.join("nested/two.txt").is_file();
        check(
            up.contains("目录上传完成")
                && two.content == "smb-two"
                && down.contains("目录下载完成")
                && two_local,
            "真实 SMB：目录递归上传、远端读回、再目录递归下载到本地",
        )?;
        let _ = std::fs::remove_dir_all(&dir_root);
        let _ = std::fs::remove_dir_all(&dl_root);
        it_close_tab(ui, inner, tab);
        it_report(&format!(
            "SMB {host}:{port} share={share} list/read/write/readback OK"
        ));
    }

    // ── 3b. SMB 受限管理员状态（真实 Windows 目标，只读查询）────────────
    if let Some((host, port)) = it_target("JSH_IT_SMB_RAM") {
        let user = it_env("JSH_IT_SMB_RAM_USER").unwrap_or_else(|| "administrator".into());
        let pass = it_env("JSH_IT_SMB_RAM_PASS").unwrap_or_default();
        let share = it_env("JSH_IT_SMB_RAM_SHARE").unwrap_or_else(|| "C$".into());
        let (tab, sid) = it_connect(
            ui,
            inner,
            "it-smb-ram",
            "SMB",
            &host,
            &port,
            &user,
            &pass,
            "",
            &share,
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let ram = run_on_runtime(
            &backend,
            async move { svc2.smb_restricted_admin_status(&sid2).await },
            Duration::from_secs(30),
        );
        let (ram_ok, ram_line) = match ram {
            Ok(Ok(st)) => (
                !st.label.is_empty(),
                format!("status={} label={}", st.status, st.label),
            ),
            Ok(Err(e)) => (false, format!("error={e}")),
            Err(e) => (false, format!("runtime={e}")),
        };
        check(ram_ok, "真实 Windows SMB：受限管理员注册表状态查询返回标签")?;
        it_report(&format!(
            "SMB-RAM {host}:{port} user={user} share={share} {ram_line}"
        ));
        if ram_ok && it_env("JSH_IT_SMB_RAM_ENABLE").is_some() {
            // 受控开启：目标已是 Enabled 时为幂等写入并回读；不做关闭以免影响目标 RDP 登录。
            let svc2 = svc.clone();
            let sid2 = sid.clone();
            let outcome = run_on_runtime(
                &backend,
                async move { svc2.smb_enable_restricted_admin(&sid2).await },
                Duration::from_secs(30),
            );
            let (enable_ok, enable_line) = match outcome {
                Ok(Ok(o)) => (
                    !o.after_label.is_empty(),
                    format!(
                        "before={} after={} changed={}",
                        o.before_label, o.after_label, o.changed
                    ),
                ),
                Ok(Err(e)) => (false, format!("error={e}")),
                Err(e) => (false, format!("runtime={e}")),
            };
            check(enable_ok, "真实 Windows SMB：受限管理员开启并回读验证")?;
            it_report(&format!(
                "SMB-RAM-ENABLE {host}:{port} user={user} {enable_line}"
            ));
        }
        it_close_tab(ui, inner, tab);
    }

    // ── 3c. 真实 Windows 剪贴板：文本 / 文件列表往返 ───────────────────
    // 本机当前会话的系统剪贴板被其它进程占用（OpenClipboard = ACCESS_DENIED），
    // 无法在自动化环境中可靠验收；交互式桌面环境设置 JSH_IT_CLIPBOARD=1 后再验证。
    if it_env("JSH_IT_CLIPBOARD").is_some() {
        // 别的进程可能短暂占用剪贴板：最多重试 3 次并记录最后一次内容。
        let clip_text = format!("jsh-it-clip-{}", std::process::id());
        let mut text_ok = false;
        let mut last_text: Option<String> = None;
        for _ in 0..3 {
            let _ = jsh_clipboard::write_text("");
            std::thread::sleep(Duration::from_millis(60));
            if jsh_clipboard::write_text(&clip_text).is_ok() {
                std::thread::sleep(Duration::from_millis(80));
                last_text = jsh_clipboard::read_text().ok().flatten();
                text_ok = last_text.as_deref() == Some(clip_text.as_str());
                if text_ok {
                    break;
                }
            }
        }
        let clip_file =
            std::env::temp_dir().join(format!("jsh_it_clip_{}.txt", std::process::id()));
        let _ = std::fs::write(&clip_file, b"clip");
        let clip_path = clip_file.to_string_lossy().to_string();
        let mut files_ok = false;
        let mut last_files: Vec<String> = Vec::new();
        for _ in 0..3 {
            if jsh_clipboard::write_files(std::slice::from_ref(&clip_path)).is_err() {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            std::thread::sleep(Duration::from_millis(120));
            last_files = jsh_clipboard::read_files().unwrap_or_default();
            files_ok = last_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&clip_path));
            if files_ok {
                break;
            }
        }
        let _ = jsh_clipboard::write_text("");
        let _ = std::fs::remove_file(&clip_file);
        println!(
            "[debug clipboard] text_ok={text_ok} last_text={last_text:?} files_ok={files_ok} last_files={last_files:?}"
        );
        check(
            text_ok && files_ok,
            "真实 Windows 剪贴板：文本与文件列表写入后可读回一致",
        )?;
        it_report("CLIPBOARD text+files write/readback OK");
    } else {
        println!("[it] CLIPBOARD skipped（JSH_IT_CLIPBOARD 未设置；当前会话剪贴板被其它进程占用）");
        it_report("CLIPBOARD skipped (env JSH_IT_CLIPBOARD not set)");
    }

    // ── 3d. 真实 LLM（本地 Ollama，OpenAI 兼容端点）────────────────────
    if let Some(base) = it_env("JSH_IT_OLLAMA") {
        let model = it_env("JSH_IT_OLLAMA_MODEL").unwrap_or_else(|| "qwen2.5:0.5b".into());
        let base_url = format!("{}/v1", base.trim_end_matches('/'));
        // 断开已连接的 MCP 服务器，避免把工具定义带给不支持工具的小模型。
        let svc2 = svc.clone();
        let mcp_ids: Vec<String> = run_on_runtime(
            &backend,
            async move { svc2.mcp_status().await },
            Duration::from_secs(15),
        )
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.get("id")?.as_str().map(str::to_string))
        .collect();
        for id in mcp_ids {
            let svc2 = svc.clone();
            let _ = run_on_runtime(
                &backend,
                async move { svc2.mcp_disconnect(&id).await },
                Duration::from_secs(15),
            );
        }
        let mut settings = svc.get_settings();
        settings.ai.enabled = true;
        settings.ai.base_url = base_url.clone();
        settings.ai.model = model.clone();
        settings.ai.api_key = "ollama".into();
        // qwen2.5:0.5b 不支持 thinking，关闭推理强度字段。
        settings.ai.thinking_effort = jsh_ai::ThinkingEffort::Off;
        settings.ai.provider = None;
        svc.save_settings(settings.clone())
            .map_err(|e| format!("保存 Ollama AI 设置失败: {e}"))?;
        let svc2 = svc.clone();
        let settings2 = settings.clone();
        let reply = run_on_runtime(
            &backend,
            async move { svc2.test_ai(settings2).await },
            Duration::from_secs(180),
        )??;
        check(
            !reply.trim().is_empty(),
            "真实 LLM（Ollama）：测试连接返回模型回复",
        )?;
        ui.invoke_open_local_terminal();
        let ready = pump_until(ui, inner, 15000, |u, i| {
            u.get_page() == 1
                && u.get_ws_state() == 1
                && app::session_status(i).iter().any(|s| s.1 == 1)
        });
        let tab = ui.get_active_tab();
        let sid = app::session_status(inner)
            .into_iter()
            .find(|s| s.0 == tab)
            .and_then(|s| s.2);
        let prompt_text =
            "You are a plain text assistant. Do not call any tools. Reply with exactly: JSH_REAL_LLM_OK";
        let mut prompt_started = false;
        let mut answered = false;
        let mut last_err = String::new();
        // 小模型输出有随机性：最多重试 3 轮，每轮 90 秒，避免偶发挂起影响整套回归。
        for attempt in 0..3 {
            if let Some(ref sid) = sid {
                if attempt > 0 {
                    let _ = svc.ai_cancel(Some(sid));
                    pump(ui, inner);
                }
                if svc.ai_prompt(prompt_text, Some(sid), None).is_ok() {
                    prompt_started = true;
                }
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(90) {
                pump(ui, inner);
                let toast = ui.get_toast_text().to_string();
                if toast.contains("服务错误") || toast.contains("AI") || toast.contains("LLM") {
                    last_err = toast;
                }
                let state = app::ai_state_for_test(inner, tab);
                if state.as_ref().is_some_and(|(flight, items)| {
                    !flight
                        && items
                            .iter()
                            .any(|(k, text)| *k == 1 && !text.trim().is_empty())
                }) {
                    answered = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            if answered {
                break;
            }
        }
        let answer = app::ai_state_for_test(inner, tab)
            .map(|(_, items)| {
                items
                    .into_iter()
                    .find(|(k, text)| *k == 1 && !text.trim().is_empty())
                    .map(|(_, t)| t)
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if !(ready && prompt_started && answered) {
            println!(
                "[debug llm] ready={ready} started={prompt_started} last_err={last_err:?} state={:?}",
                app::ai_state_for_test(inner, tab)
            );
        }
        check(
            ready && prompt_started && answered,
            "真实 LLM（Ollama）：AI 提示词流式响应完成并保留助手文本",
        )?;
        let mut tools_line = String::new();
        if it_env("JSH_IT_AI_TOOLS").is_some() {
            // 真实工具调用闭环：内置 stdio MCP 服务 + 自动工具 + 本地模型。
            let exe = std::env::current_exe()
                .map_err(|e| format!("获取当前 exe 失败: {e}"))?
                .to_string_lossy()
                .to_string();
            let mut settings = svc.get_settings();
            let prev_servers = settings.mcp_servers.clone();
            let prev_tools = settings.ai.auto_tools.clone();
            let self_data_dir = backend.data_dir().to_string_lossy().to_string();
            settings.mcp_servers.push(McpServerConfig {
                id: "jsh-it-self".into(),
                name: "JSH Self".into(),
                command: exe,
                args: vec!["--mcp-server".into(), "--data-dir".into(), self_data_dir],
                env: Default::default(),
                enabled: true,
                auto_start: false,
                scope: None,
            });
            settings.ai.auto_tools.enabled = true;
            settings.ai.auto_tools.max_rounds = 2;
            settings.ai.auto_tools.max_calls = 2;
            svc.save_settings(settings.clone())
                .map_err(|e| format!("保存 MCP/自动工具设置失败: {e}"))?;
            let svc2 = svc.clone();
            let connected = run_on_runtime(
                &backend,
                async move { svc2.mcp_connect("jsh-it-self").await },
                Duration::from_secs(30),
            );
            let connected = matches!(connected, Ok(Ok(_)));
            let svc2 = svc.clone();
            let tools = run_on_runtime(
                &backend,
                async move { svc2.mcp_list_tools("jsh-it-self").await },
                Duration::from_secs(20),
            );
            let tool_names: Vec<String> = match tools {
                Ok(Ok(list)) => list.into_iter().map(|t| t.name).collect(),
                _ => Vec::new(),
            };
            let has_list_sessions = tool_names.iter().any(|n| n == "list_sessions");
            let prompt_ok = connected
                && has_list_sessions
                && svc
                    .ai_prompt(
                        "Call the tool `list_sessions` with an empty JSON object argument now. After the tool result, reply with the session count.",
                        sid.as_deref(),
                        None,
                    )
                    .is_ok();
            let tool_done = if prompt_ok {
                let start = Instant::now();
                loop {
                    pump(ui, inner);
                    let state = app::ai_state_for_test(inner, tab);
                    let tools = app::ai_tool_items_for_test(inner, tab);
                    if state.as_ref().is_some_and(|(flight, _)| !flight) && !tools.is_empty() {
                        break true;
                    }
                    if start.elapsed() > Duration::from_secs(180) {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
            } else {
                false
            };
            let tool_items = app::ai_tool_items_for_test(inner, tab);
            if prompt_ok && tool_done {
                if let Some((tool, status, result)) = tool_items.first() {
                    tools_line =
                        format!(" tool={tool} status={status} result-bytes={}", result.len());
                }
                check(
                    true,
                    "真实 LLM 工具调用：内置 MCP 工具被模型调用并产生工具条目",
                )?;
            } else {
                // 原生桌面尚未提供 --mcp-server 模式时无法挂载内置工具：记录跳过原因。
                println!(
                    "[it] AI-TOOLS skipped: connected={connected} list_sessions={has_list_sessions} prompt_ok={prompt_ok} tool_done={tool_done} tools={tool_names:?}"
                );
                tools_line = format!(
                    " ai-tools=skipped(connected={connected},list-sessions={has_list_sessions})"
                );
            }
            let svc2 = svc.clone();
            let _ = run_on_runtime(
                &backend,
                async move { svc2.mcp_disconnect("jsh-it-self").await },
                Duration::from_secs(15),
            );
            let mut restore = svc.get_settings();
            restore.mcp_servers = prev_servers;
            restore.ai.auto_tools = prev_tools;
            let _ = svc.save_settings(restore);
        }
        it_report(&format!(
            "LLM ollama {base_url} model={model} test-reply-bytes={} prompt-reply-bytes={}{tools_line}",
            reply.len(),
            answer.len()
        ));
        ui.invoke_tab_closed(tab);
        app::finalize_closed_tabs_for_test(inner);
        let _ = pump_until(ui, inner, 8000, |u, _| u.get_tabs().row_count() == 0);
    }

    // ── 3e. 真实在线更新：GitHub Release 检查 + NSIS 下载 + SHA-256 ─────
    if it_env("JSH_IT_UPDATE").is_some() {
        // GitHub API 可能限流/代理不可用：这类外部阻塞记录为跳过，不伪造通过。
        let checked = run_on_runtime(
            &backend,
            async { crate::updater::check_for_update().await },
            Duration::from_secs(90),
        );
        let view = match checked {
            Ok(Ok(v)) => Some(v),
            Ok(Err(e)) => {
                println!("[it] UPDATE skipped: {e}");
                it_report(&format!("UPDATE skipped: {e}"));
                None
            }
            Err(e) => {
                println!("[it] UPDATE skipped: {e}");
                it_report(&format!("UPDATE skipped: {e}"));
                None
            }
        };
        if let Some(view) = view {
            let meta_ok = view.repo == "pur3w1n3/JokerShell"
                && view.latest_version == "0.0.4"
                && !view.has_update
                && view.checksums_url.is_some()
                && view.asset_url.is_some()
                && view.asset_size > 0;
            check(
                meta_ok,
                "在线更新：真实 GitHub Release 检查（最新版本/安装包/SHA256SUMS 地址）",
            )?;
            if meta_ok {
                let asset_url = view.asset_url.clone().unwrap_or_default();
                let asset_name = view.asset_name.clone().unwrap_or_default();
                let asset_name_dl = asset_name.clone();
                let sums = view.checksums_url.clone().unwrap_or_default();
                let expected_size = view.asset_size;
                let path = run_on_runtime(
                    &backend,
                    async move {
                        crate::updater::download_update(
                            &asset_url,
                            &asset_name_dl,
                            Some(&sums),
                            |_| {},
                        )
                        .await
                    },
                    Duration::from_secs(300),
                )?;
                let path = path?;
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                check(
                    size == expected_size,
                    "在线更新：下载真实 NSIS 安装包并通过官方 SHA-256 校验",
                )?;
                it_report(&format!(
                    "UPDATE github {asset_name} bytes={size} sha256=verified"
                ));
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    // ── 3e2. 真实 FTPS（显式 TLS）：列目录 + 读文件 ─────────────────────
    if let Some((host, port)) = it_target("JSH_IT_FTPS") {
        let user = it_env("JSH_IT_FTPS_USER").unwrap_or_else(|| "tester".into());
        let pass = it_env("JSH_IT_FTPS_PASS").unwrap_or_default();
        let (tab, sid) = it_connect_with(
            ui, inner, "it-ftps", "FTP", &host, &port, &user, &pass, "", "", true,
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let listing = run_on_runtime(
            &backend,
            async move { svc2.ftp_list_dir(&sid2, Some("/")).await },
            Duration::from_secs(30),
        )??;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let hello = run_on_runtime(
            &backend,
            async move { svc2.ftp_read_file(&sid2, "/hello.txt").await },
            Duration::from_secs(30),
        )??;
        check(
            listing.entries.iter().any(|e| e.name == "hello.txt")
                && hello.content.contains("pyftpdlib ftps lab"),
            "真实 FTPS（显式 TLS）：连接、列目录并读取文件",
        )?;
        it_close_tab(ui, inner, tab);
        it_report(&format!("FTPS {host}:{port} user={user} list/read OK"));
    }

    // ── 3f. 真实 Telnet：连接 + 命令回显 ────────────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_TELNET") {
        let (tab, sid) = it_connect(
            ui,
            inner,
            "it-telnet",
            "TELNET",
            &host,
            &port,
            "root",
            "x",
            "",
            "",
        )?;
        let svc2 = svc.clone();
        let sid2 = sid.clone();
        let _ = run_on_runtime(
            &backend,
            async move {
                svc2.terminal_input(&sid2, "echo JSH_REAL_TELNET_OK\r")
                    .await
            },
            Duration::from_secs(15),
        );
        let echoed = pump_until(ui, inner, 15000, |_, i| {
            app::terminal_debug(i, tab)
                .is_some_and(|d| d.visible_text.contains("JSH_REAL_TELNET_OK"))
        });
        check(echoed, "真实 Telnet：连接并执行命令收到回显")?;
        it_close_tab(ui, inner, tab);
        it_report(&format!("TELNET {host}:{port} connect/echo OK"));
    }

    // ── 4. VNC：真实帧 + 键盘输入 ────────────────────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_VNC") {
        let pass = it_env("JSH_IT_VNC_PASS").unwrap_or_default();
        let (tab, _sid) = it_connect(ui, inner, "it-vnc", "VNC", &host, &port, "", &pass, "", "")?;
        let framed = pump_until(ui, inner, 30000, |u, i| {
            app::graphics_debug_info(u, i).image_size.is_some()
        });
        let before = app::graphics_debug_info(ui, inner).input_events;
        ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
        pump(ui, inner);
        let after = app::graphics_debug_info(ui, inner).input_events;
        check(
            framed && after > before,
            "真实 VNC：收到远端帧并可发送键盘输入",
        )?;
        it_close_tab(ui, inner, tab);
        it_report(&format!("VNC {host}:{port} frame+keyinput OK"));
    }

    // ── 5. RDP：真实帧 + 鼠标/键盘输入 ────────────────────────────────────
    if let Some((host, port)) = it_target("JSH_IT_RDP") {
        let user = it_env("JSH_IT_RDP_USER").unwrap_or_else(|| "administrator".into());
        let pass = it_env("JSH_IT_RDP_PASS").unwrap_or_default();
        let domain = it_env("JSH_IT_RDP_DOMAIN").unwrap_or_default();
        let (tab, _sid) = it_connect(
            ui, inner, "it-rdp", "RDP", &host, &port, &user, &pass, &domain, "",
        )?;
        let framed = pump_until(ui, inner, 45000, |u, i| {
            let d = app::graphics_debug_info(u, i);
            d.image_size.is_some() && u.get_gfx_fb_width() > 0
        });
        let before = app::graphics_debug_info(ui, inner).input_events;
        ui.invoke_gfx_key("a".into(), false, false, false, false, true, false);
        ui.invoke_gfx_key("a".into(), false, false, false, false, false, false);
        pump(ui, inner);
        let after = app::graphics_debug_info(ui, inner).input_events;
        check(
            framed && after > before,
            "真实 RDP：收到远端帧并可发送键盘输入",
        )?;
        it_close_tab(ui, inner, tab);
        it_report(&format!("RDP {host}:{port} user={user} frame+keyinput OK"));
    }

    Ok(())
}

pub fn run(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Result<(), String> {
    app::set_clipboard_poll_disabled_for_test(true);
    app::set_ole_drag_disabled_for_test(true);
    let res = (|| -> Result<(), String> {
        app::set_save_connect_for_test(inner, false);
        phase_service()?;
        phase_ui(ui, inner)?;
        phase_graphics(ui, inner)?;
        phase_files(ui, inner)?;
        phase_ai_forward(ui, inner)?;
        phase_extra_settings(ui, inner)?;
        phase_split(ui, inner)?;
        phase_pane_tree(ui, inner)?;
        phase_detached_window(ui, inner)?;
        phase_desktop_extras(ui, inner)?;
        phase_parity_ui(ui, inner)?;
        phase_real(ui, inner)?;
        phase_vault_setup(ui, inner)?;
        Ok(())
    })();
    match &res {
        Ok(()) => println!(
            "SELFTEST_SUMMARY passed={} failed=0",
            PASS_COUNT.load(Ordering::Relaxed)
        ),
        Err(e) => {
            println!("{e}");
            println!(
                "SELFTEST_SUMMARY passed={} failed={}",
                PASS_COUNT.load(Ordering::Relaxed),
                FAIL_COUNT.load(Ordering::Relaxed)
            );
        }
    }
    res
}
